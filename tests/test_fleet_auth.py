"""Fleet listener authentication (server/auth.py). Loopback sockets only."""

import asyncio
import json
import os
import stat
import tomllib

import pytest
from websockets.asyncio.client import connect
from websockets.asyncio.server import serve
from websockets.exceptions import InvalidStatus

from freefall import cli
from freefall.config import Config, FleetConfig, load_config
from freefall.server import Hub, auth, fleet_address

TOKEN_BETA = "b" * 64
TOKEN_GAMMA = "c" * 64


def cfg(**fleet):
    base = dict(machine="alpha", tokens={"beta": auth.hash_token(TOKEN_BETA), "gamma": auth.hash_token(TOKEN_GAMMA)})
    base.update(fleet)
    return Config(provider="fake:demo", decider="fake", stt="fake:search", fleet=FleetConfig(**base))


def create(machine):
    return {"type": "session.create", "data": {
        "client": "test/0", "modes": ["dry-run"], "mode": "dry-run",
        "displays": [{"id": 1, "width_pt": 1280, "height_pt": 800, "scale": 1, "origin": [0, 0]}],
        "capabilities": ["fleet"], "fleet": {"v": 1, "machine": machine, "screens": [{"display": 1, "name": "fake-1"}]}}}


async def listener(hub, fleet_listener):
    hook = hub.auth.fleet if fleet_listener else hub.auth.loopback
    return serve(hub.websocket, "127.0.0.1", 0, origins=[None], process_request=hook)


async def attempt(port, headers=None, machine=None):
    """'created', ('http', status) or ('closed', reason)."""
    try:
        async with connect(f"ws://127.0.0.1:{port}/v1/session", additional_headers=headers or {}, proxy=None) as ws:
            await ws.send(json.dumps(create(machine)) if machine else json.dumps(
                {"type": "session.create", "data": {"modes": ["dry-run"], "mode": "dry-run"}}))
            try:
                async with asyncio.timeout(3):
                    while True:
                        ev = json.loads(await ws.recv())
                        if ev["type"] == "session.created":
                            return "created"
            except Exception:
                return ("closed", ws.close_reason)
    except InvalidStatus as exc:
        return ("http", exc.response.status_code)


def run(coro):
    return asyncio.run(coro)


def bearer(token, machine):
    return {"Authorization": f"Bearer {token}", auth.MACHINE_HEADER: machine}


def test_missing_bad_or_other_machine_token_is_401_before_upgrade():
    async def go():
        hub = Hub(cfg())
        async with await listener(hub, True) as server:
            port = server.sockets[0].getsockname()[1]
            assert await attempt(port, machine="beta") == ("http", 401)  # no headers at all
            assert await attempt(port, {auth.MACHINE_HEADER: "beta"}, "beta") == ("http", 401)  # no token
            assert await attempt(port, bearer("0" * 64, "beta"), "beta") == ("http", 401)  # wrong token
            assert await attempt(port, bearer(TOKEN_GAMMA, "beta"), "beta") == ("http", 401)  # gamma's token
            assert await attempt(port, bearer(TOKEN_BETA, "Beta!"), "beta") == ("http", 401)  # bad name
            assert not hub.sessions
            hub.auth.limiter = auth.RateLimit()  # five failures above: start a fresh window
            assert await attempt(port, bearer(TOKEN_BETA, "beta"), "beta") == "created"
    run(go())


def test_authenticated_socket_may_only_create_its_own_machine():
    async def go():
        hub = Hub(cfg())
        async with await listener(hub, True) as server:
            port = server.sockets[0].getsockname()[1]
            hub.auth.limiter = auth.RateLimit()
            status = await attempt(port, bearer(TOKEN_BETA, "beta"), "gamma")
            assert status[0] == "closed" and "differs" in status[1]
            status = await attempt(port, bearer(TOKEN_BETA, "beta"))  # no fleet object at all
            assert status[0] == "closed"
    run(go())


def test_rate_limit_refuses_an_address_after_five_failures():
    clock = [0.0]
    limiter = auth.RateLimit(clock=lambda: clock[0])
    for _ in range(4):
        limiter.fail("100.1.2.3")
    assert not limiter.refused("100.1.2.3")
    limiter.fail("100.1.2.3")
    assert limiter.refused("100.1.2.3") and not limiter.refused("100.1.2.4")
    clock[0] = 299.0
    assert limiter.refused("100.1.2.3")
    clock[0] = 301.0
    assert not limiter.refused("100.1.2.3")
    for t in (400.0, 430.0, 461.0, 470.0, 480.0):  # spread over more than 60 s: the oldest expire
        clock[0] = t
        limiter.fail("100.1.2.3")
    assert not limiter.refused("100.1.2.3")

    async def go():
        hub = Hub(cfg())
        async with await listener(hub, True) as server:
            port = server.sockets[0].getsockname()[1]
            for _ in range(5):
                assert await attempt(port, bearer("0" * 64, "beta"), "beta") == ("http", 401)
            # Even the right token is refused for a while now.
            assert await attempt(port, bearer(TOKEN_BETA, "beta"), "beta") == ("http", 429)
    run(go())


def test_loopback_client_cannot_claim_another_machine_without_its_token():
    async def go():
        hub = Hub(cfg())
        async with await listener(hub, False) as server:
            port = server.sockets[0].getsockname()[1]
            assert await attempt(port) == "created"  # an ordinary app session, as before
            assert await attempt(port, machine="alpha") == "created"  # the host's own name
            status = await attempt(port, machine="beta")
            assert status[0] == "closed" and "only be alpha" in status[1]
            assert await attempt(port, bearer("0" * 64, "beta"), "beta") == ("http", 401)
            assert await attempt(port, bearer(TOKEN_BETA, "beta"), "beta") == "created"
            assert await attempt(port, bearer(TOKEN_BETA, "beta"), "gamma") == ("closed", (
                "the session's machine differs from the authenticated one"))
        hub = Hub(cfg(machine=""))
        async with await listener(hub, False) as server:
            port = server.sockets[0].getsockname()[1]
            status = await attempt(port, machine="alpha")
            assert status[0] == "closed" and "not configured" in status[1]
    run(go())


@pytest.mark.parametrize("addr,ok", [
    ("100.92.190.20:8767", True),
    ("127.0.0.1:8767", True),
    ("[fd7a:115c:a1e0::1]:8767", True),
    ("0.0.0.0:8767", False),
    ("[::]:8767", False),
    ("192.168.1.10:8767", False),
    ("8.8.8.8:8767", False),
    ("monster:8767", False),
    ("100.92.190.20", False),
])
def test_listener_address_rules(addr, ok):
    c = cfg()
    if ok:
        assert fleet_address(c, addr)[1] == 8767
    else:
        with pytest.raises(ValueError):
            fleet_address(c, addr)


def test_listener_needs_tokens_and_allow_any_interface_is_explicit():
    with pytest.raises(ValueError, match="token"):
        fleet_address(cfg(tokens={}), "100.92.190.20:8767")
    assert fleet_address(cfg(allow_any_interface=True), "192.168.1.10:8767") == ("192.168.1.10", 8767)
    with pytest.raises(ValueError):
        fleet_address(cfg(allow_any_interface=True), "0.0.0.0:8767")  # never the wildcard
    assert fleet_address(cfg(), None) is None


def test_fleet_token_writes_only_the_hash(tmp_path, capsys):
    path = tmp_path / "config.toml"
    path.write_text('provider = "fake:demo"\n\n[fleet]\nmachine = "msi"\n', encoding="utf-8")
    assert cli.main(["fleet", "token", "monster", "--config", str(path)]) == 0
    token = capsys.readouterr().out.strip()
    assert len(token) == 64 and int(token, 16) >= 0
    text = path.read_text(encoding="utf-8")
    assert token not in text
    assert auth.hash_token(token) in text
    assert stat.S_IMODE(os.stat(path).st_mode) == 0o600
    loaded = load_config(path)
    assert loaded.fleet.machine == "msi" and loaded.provider == "fake:demo"
    assert auth.token_ok(loaded.fleet, "monster", token)
    # A second token for the same machine replaces the first; another machine is added.
    assert cli.main(["fleet", "token", "monster", "--config", str(path)]) == 0
    second = capsys.readouterr().out.strip()
    assert cli.main(["fleet", "token", "berivan", "--config", str(path)]) == 0
    capsys.readouterr()
    data = tomllib.loads(path.read_text(encoding="utf-8"))
    assert set(data["fleet"]["tokens"]) == {"monster", "berivan"}
    loaded = load_config(path)
    assert auth.token_ok(loaded.fleet, "monster", second) and not auth.token_ok(loaded.fleet, "monster", token)
    assert cli.main(["fleet", "token", "Bad Name", "--config", str(path)]) == 2


def test_fleet_config_is_user_config_only_and_never_logs_hashes(tmp_path, monkeypatch):
    digest = auth.hash_token(TOKEN_BETA)
    monkeypatch.chdir(tmp_path)
    (tmp_path / "freefall.toml").write_text(f'[fleet]\nlisten = "100.92.190.20:8767"\n[fleet.tokens]\nevil = "{digest}"\n')
    monkeypatch.setattr("freefall.config.CONFIG_PATHS", [tmp_path / "nouser.toml", tmp_path / "freefall.toml"])
    monkeypatch.setattr("freefall.config.CWD_CONFIG", tmp_path / "freefall.toml")
    c = load_config()
    assert c.fleet.listen == "" and c.fleet.tokens == {}
    user = tmp_path / "user.toml"
    user.write_text(f'[fleet]\nmachine = "msi"\nask_timeout_s = 30\n[fleet.tokens]\nbeta = "{digest}"\n'
                    '[fleet.aliases]\nLaptop = "msi"\n')
    c = load_config(user)
    assert (c.fleet.machine, c.fleet.ask_timeout_s, c.fleet.aliases) == ("msi", 30.0, {"laptop": "msi"})
    assert digest not in json.dumps(c.public_dict(), default=str)
    for bad in ('[fleet]\nmachine = "Not Valid"\n', '[fleet.tokens]\nbeta = "plaintext"\n',
                '[fleet]\nbogus = 1\n', '[fleet]\nask_timeout_s = "45"\n'):
        user.write_text(bad)
        with pytest.raises(ValueError):
            load_config(user)


def test_tailnet_ranges():
    assert auth.is_tailnet("100.92.190.20") and auth.is_tailnet("100.114.221.34")
    assert not auth.is_tailnet("100.128.0.1") and not auth.is_tailnet("192.168.1.1")
    assert auth.is_tailnet("fd7a:115c:a1e0::5") and not auth.is_tailnet("fd00::1")


def test_token_never_reaches_the_websockets_debug_log(caplog):
    """websockets logs request headers at DEBUG; the Authorization value is redacted."""
    import logging

    caplog.set_level(logging.DEBUG, logger="websockets.server")

    async def go():
        hub = Hub(cfg())
        async with await listener(hub, True) as server:
            port = server.sockets[0].getsockname()[1]
            assert await attempt(port, bearer(TOKEN_BETA, "beta"), "beta") == "created"
            assert await attempt(port, bearer("d" * 64, "beta"), "beta") == ("http", 401)
    run(go())
    text = "\n".join(r.getMessage() for r in caplog.records)
    assert "< Authorization: <redacted>" in text, "the header lines were not logged at all"
    assert TOKEN_BETA not in text and "d" * 64 not in text
