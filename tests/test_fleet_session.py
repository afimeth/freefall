"""Two fleet clients on one Hub over loopback WebSockets: a request typed on
A runs on B. Fake model and decider."""

import asyncio
import json
from io import BytesIO

from PIL import Image
from websockets.asyncio.client import connect
from websockets.asyncio.server import serve

from freefall.config import Config, FleetConfig
from freefall.server import Hub, auth
from freefall.server.session import HEADER

TOKEN = "d" * 64


def config():
    return Config(provider="fake:demo", decider="fake", stt="fake:search", max_seconds=20,
                  fleet=FleetConfig(machine="msi", tokens={"monster": auth.hash_token(TOKEN)}))


def jpeg():
    buf = BytesIO()
    Image.new("RGB", (128, 96), "white").save(buf, "JPEG")
    return buf.getvalue()


class Client:
    """A scripted fleet client: frames while focused, acks commands unless held."""

    def __init__(self, ws, machine):
        self.ws, self.machine = ws, machine
        self.events = []
        self.seq = 0
        self.hold = False
        self.closed = asyncio.Event()
        self.task = asyncio.get_running_loop().create_task(self.loop())

    @classmethod
    async def open(cls, port, machine, token=None, display=1):
        headers = {"Authorization": f"Bearer {token}", auth.MACHINE_HEADER: machine} if token else {}
        ws = await connect(f"ws://127.0.0.1:{port}/v1/session", additional_headers=headers, proxy=None)
        await ws.send(json.dumps({"type": "session.create", "data": {
            "client": "test/0", "mode": "dry-run", "modes": ["dry-run"],
            "displays": [{"id": display, "width_pt": 1280, "height_pt": 800, "scale": 1, "origin": [0, 0]}],
            "capabilities": ["fleet"],
            "fleet": {"v": 1, "machine": machine, "screens": [{"display": display, "name": f"{machine}-out"}]}}}))
        c = cls(ws, machine)
        await c.wait("session.created")
        return c

    async def send(self, kind, **data):
        await self.ws.send(json.dumps({"type": kind, "data": data}))

    async def loop(self):
        try:
            async for msg in self.ws:
                ev = json.loads(msg)
                self.events.append(ev)
                d = ev["data"]
                if ev["type"] == "fleet.focus" and d["active"]:
                    self.seq += 1
                    await self.ws.send(HEADER.pack(1, 0.5, self.seq) + jpeg())
                    await self.send("media.frame.meta", seq=self.seq, width=128, height=96, display=d["display"],
                                    scale=0.1)
                elif ev["type"] == "computer.commands" and not self.hold:
                    await self.send("computer.command.results", results=[
                        dict(cmd_id=c["cmd_id"], ok=True, at=1.0, observed={"via": "dry-run", "planned": []})
                        for c in d["cmds"]])
        except Exception:
            pass
        finally:
            self.closed.set()

    def of(self, kind, **match):
        return [e["data"] for e in self.events if e["type"] == kind
                and all(e["data"].get(k) == v for k, v in match.items())]

    def kinds(self):
        return [e["type"] for e in self.events]

    async def wait(self, kind, timeout=10, **match):
        async with asyncio.timeout(timeout):
            while not self.of(kind, **match):
                await asyncio.sleep(0.01)
        return self.of(kind, **match)[-1]


async def hub_and_port(stack):
    hub = Hub(config())
    server = await stack.enter_async_context(
        serve(hub.websocket, "127.0.0.1", 0, origins=[None], process_request=hub.auth.loopback))
    return hub, server.sockets[0].getsockname()[1]


def run(coro):
    asyncio.run(coro)


async def pair(stack):
    hub, port = await hub_and_port(stack)
    a = await Client.open(port, "msi")
    b = await Client.open(port, "monster", TOKEN)
    await a.wait("fleet.roster")
    async with asyncio.timeout(5):
        while len((a.of("fleet.roster") or [{}])[-1].get("screens", [])) < 2:
            await asyncio.sleep(0.01)
    return hub, port, a, b


def test_request_on_a_runs_on_b_with_status_mirrored_to_a():
    from contextlib import AsyncExitStack

    async def go():
        async with AsyncExitStack() as stack:
            hub, port, a, b = await pair(stack)
            roster = a.of("fleet.roster")[-1]
            assert roster["self"] == "msi" and {s["machine"] for s in roster["screens"]} == {"msi", "monster"}
            await a.send("input.text.append", text="on monster, show me a dry run")
            done = await a.wait("task.updated", machine="monster", state="done", timeout=15)
            assert done["title"] == "show me a dry run"
            routed = a.of("fleet.routed")[0]
            assert (routed["machine"], routed["display"], routed["text"]) == ("monster", 1, "show me a dry run")
            kinds = b.kinds()
            assert "fleet.focus" in kinds and "computer.commands" in kinds
            assert kinds.index("fleet.focus") < kinds.index("computer.commands")
            assert not a.of("computer.commands"), "nothing runs on the origin"
            assert a.of("say", machine="monster"), a.events
            assert a.of("computer.label.updated", machine="monster")
            assert not [e for e in b.events if e["type"] in ("say", "task.updated") and "machine" in e["data"]]
            await b.wait("fleet.focus", active=False, timeout=15)  # frames stop after the task (grace period)
            for c in (a, b):
                await c.ws.close()
    hub_focus_grace(go)


def hub_focus_grace(go, grace=0.05):
    import freefall.server.fleet as fleet_mod

    old = fleet_mod.FOCUS_GRACE_S
    fleet_mod.FOCUS_GRACE_S = grace
    try:
        run(go())
    finally:
        fleet_mod.FOCUS_GRACE_S = old


def test_nack_on_a_stops_the_task_on_b():
    from contextlib import AsyncExitStack

    async def go():
        async with AsyncExitStack() as stack:
            hub, port, a, b = await pair(stack)
            b.hold = True  # B never acknowledges: the task waits on it
            await a.send("input.text.append", text="on monster, show me a dry run")
            await b.wait("computer.commands")
            target = hub.fleet.members["monster"]
            assert target.job and not target.job.done()
            await a.send("computer.input.nack", scope="escape", cmd_ids=[], released=[])
            await a.wait("task.updated", machine="monster", state="stopped")
            async with asyncio.timeout(5):
                while not target.job.done():
                    await asyncio.sleep(0.01)
            assert b.of("computer.label.updated", label="Paused")
            for c in (a, b):
                await c.ws.close()
    hub_focus_grace(go)


def test_b_leaving_mid_task_gives_fleet_target_left_on_a():
    from contextlib import AsyncExitStack

    async def go():
        async with AsyncExitStack() as stack:
            hub, port, a, b = await pair(stack)
            b.hold = True
            await a.send("input.text.append", text="on monster, show me a dry run")
            await b.wait("computer.commands")
            await b.ws.close()
            err = await a.wait("error", code="fleet_target_left")
            assert err["machine"] == "monster"
            async with asyncio.timeout(5):
                while "monster" in hub.fleet.members:
                    await asyncio.sleep(0.01)
            roster = a.of("fleet.roster")[-1]
            assert [s["machine"] for s in roster["screens"]] == ["msi"]
            await a.ws.close()
    hub_focus_grace(go)


def test_a_duplicate_machine_replaces_the_old_session():
    from contextlib import AsyncExitStack

    async def go():
        async with AsyncExitStack() as stack:
            hub, port, a, b = await pair(stack)
            old = hub.fleet.members["monster"]
            b2 = await Client.open(port, "monster", TOKEN)
            await asyncio.wait_for(b.closed.wait(), 5)
            assert b.ws.close_code == 4000 and b.ws.close_reason == "replaced"
            assert hub.fleet.members["monster"] is not old
            await a.send("input.text.append", text="on monster, show me a dry run")
            await a.wait("task.updated", machine="monster", state="done", timeout=15)
            assert b2.of("computer.commands") and not b.of("computer.commands")
            for c in (a, b2):
                await c.ws.close()
    hub_focus_grace(go)


def test_mcp_control_addresses_a_machine():
    from contextlib import AsyncExitStack

    async def go():
        async with AsyncExitStack() as stack:
            hub, port, a, b = await pair(stack)

            async def control(req):
                reader = asyncio.StreamReader()
                reader.feed_data(json.dumps(req).encode() + b"\n")
                reader.feed_eof()

                class W:
                    data = b""

                    def write(self, d):
                        W.data += d

                    async def drain(self):
                        pass

                    def close(self):
                        pass

                await hub.control(reader, W())
                return json.loads(W.data)

            assert "name the machine" in (await control({"op": "tasks"}))["error"]
            assert (await control({"op": "tasks", "machine": "monster"})) == {"value": []}
            assert (await control({"op": "set_mode", "mode": "dry-run", "machine": "msi"})) == {"value": {"mode": "dry-run"}}
            assert "fleet_unknown_machine" in (await control({"op": "tasks", "machine": "apache"}))["error"]
            listing = (await control({"op": "fleet_list"}))["value"]
            assert listing["members"] == ["monster", "msi"] and listing["configured"] == ["monster", "msi"]
            for c in (a, b):
                await c.ws.close()
    hub_focus_grace(go)
