"""WebSocket sessions and an owner-only local control channel.

Fleet mode (docs/n4-fleet.md) adds an opt-in, token-only listener for
clients on other machines ([fleet].listen); see auth.py and fleet.py.

POSIX uses a unix socket in ~/.freefall (0700). Windows has no asyncio unix
server, so there the control channel is a loopback TCP port; its port and a
random per-run token go to ~/.freefall/control-<port>.json, protected by the
user profile's ACLs, and every request must carry that token.
"""

import asyncio
import hmac
import json
import os
import secrets
import struct
import sys
import tempfile
from contextlib import AsyncExitStack
from pathlib import Path

from websockets.asyncio.server import serve as listen
from websockets.exceptions import ConnectionClosed

from . import auth
from .dispatch import DryRunOnly
from .fleet import Fleet
from .session import Session


def socket_path(port):
    directory = Path.home() / ".freefall"
    if sys.platform == "win32":
        directory.mkdir(parents=True, exist_ok=True)
        return directory / f"control-{port}.json"
    directory.mkdir(mode=0o700, exist_ok=True)
    info = directory.stat()
    if info.st_uid == os.getuid() and info.st_mode & 0o077 and not info.st_mode & 0o022:
        # Made earlier under the default umask: others could read it but never
        # write to it, so nothing can have been planted and tightening is safe.
        directory.chmod(0o700)
        info = directory.stat()
    if info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise PermissionError("~/.freefall must be private (0700)")
    return directory / f"control-{port}.sock"


class Hub:
    def __init__(self, cfg, decider=None):
        self.cfg = cfg
        self.sessions = set()
        self.fleet = Fleet(cfg, decider=decider)
        self.auth = auth.Authenticator(cfg)

    async def websocket(self, ws):
        if ws.request.path != "/v1/session":
            await ws.close(1008, "expected /v1/session")
            return
        s = Session(self.cfg, ws)
        try:
            raw = await asyncio.wait_for(ws.recv(), 10)
            if not isinstance(raw, str):
                raise ValueError
            first = json.loads(raw)
            if not isinstance(first["data"], dict):
                raise ValueError
            if first["type"] != "session.create":
                raise ValueError
            fleet = first["data"].get("fleet")
            if fleet is not None:
                machine = fleet.get("machine") if isinstance(fleet, dict) else None
                why = auth.claim_allowed(getattr(ws, "freefall_grant", None), machine, self.cfg) if isinstance(
                    machine, str) else "invalid fleet"
                if why is not None:
                    await ws.close(1008, why[:120])
                    return
            elif getattr(getattr(ws, "freefall_grant", None), "machine", None) is not None:
                # A token was checked for a machine: that client must join as it.
                await ws.close(1008, "an authenticated client must send fleet")
                return
            await s.create(first["data"])
            self.sessions.add(s)
            if s.fleet_machine:
                await self.fleet.join(s, s.fleet_machine)
            async for msg in ws:
                try:
                    await s.receive(msg)
                except DryRunOnly as exc:
                    await s.emit("error", code="dry_run_only", message=str(exc))
                except (
                    ValueError,
                    TypeError,
                    KeyError,
                    AttributeError,
                    RecursionError,
                    OverflowError,
                    SyntaxError,
                    struct.error,
                    OSError,
                ):
                    await s.emit(
                        "error",
                        code="bad_event",
                        message="Invalid event or busy session",
                    )
        except (ValueError, TypeError, KeyError, IndexError, RecursionError, TimeoutError):
            await ws.close(1008, "invalid session.create or missing consent")
        except ConnectionClosed:
            pass
        finally:
            self.sessions.discard(s)
            await self.fleet.leave(s)
            await s.close()

    async def control(self, reader, writer, *, token=None):
        try:
            req = json.loads(await asyncio.wait_for(reader.readline(), 5))
            if token is not None:  # Windows loopback port: anyone local can connect
                presented = req.pop("token", None) if isinstance(req, dict) else None
                if not isinstance(presented, str) or not hmac.compare_digest(presented, token):
                    raise ValueError("unauthorized")
            if not isinstance(req, dict):
                raise ValueError("invalid request")
            machine = req.pop("machine", None)
            if req.get("op") == "fleet_list":
                result = {"value": dict(machine=self.cfg.fleet.machine or None,
                                        configured=sorted(set(self.cfg.fleet.tokens) | {self.cfg.fleet.machine} - {""}),
                                        members=sorted(self.fleet.members), screens=self.fleet.roster())}
            elif machine is not None:
                # Fleet mode: control requests name the machine they are for.
                target = self.fleet.members.get(machine) if isinstance(machine, str) else None
                if target is None:
                    raise ValueError("fleet_unknown_machine: no connected machine by that name")
                if req.get("op") in ("observe", "run_task", "act"):
                    await self.fleet.router.focus(target)
                result = {"value": await target.call(**req)}
            elif not self.sessions:
                result = {"offline": True}
            elif len(self.sessions) > 1:
                raise ValueError("connect only one app for MCP control (or name the machine in fleet mode)")
            else:
                result = {"value": await next(iter(self.sessions)).call(**req)}
        except ValueError as exc:
            result = {"error": str(exc)}
        except Exception:
            result = {"error": "control request failed"}
        try:
            writer.write(json.dumps(result).encode() + b"\n")
            await writer.drain()
        finally:
            writer.close()


class _WindowsControl:
    """Loopback control server plus its endpoint file, removed on exit."""

    def __init__(self, server, path):
        self.server = server
        self.path = path

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc):
        self.path.unlink(missing_ok=True)
        self.server.close()
        await self.server.wait_closed()
        return False


async def _start_windows_control(hub, path):
    token = secrets.token_hex(32)
    server = await asyncio.start_server(
        lambda r, w: hub.control(r, w, token=token), "127.0.0.1", 0, limit=256 << 10
    )
    path = Path(path)
    tmp = None
    try:
        fd, name = tempfile.mkstemp(dir=str(path.parent), prefix=path.name + ".", suffix=".tmp")
        tmp = Path(name)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(json.dumps({"port": server.sockets[0].getsockname()[1], "token": token}))
        os.replace(tmp, path)
    except BaseException:
        if tmp is not None:
            tmp.unlink(missing_ok=True)
        server.close()
        await server.wait_closed()
        raise
    return _WindowsControl(server, path)


def fleet_address(cfg, override=None):
    """(host, port) of the fleet listener, None when it is off, or ValueError."""
    value = override or cfg.fleet.listen
    return auth.check_listen(value, cfg.fleet) if value else None


async def serve(host, port, cfg, fleet_listen=None):
    hub = Hub(cfg)
    path = socket_path(port)
    fleet_at = fleet_address(cfg, fleet_listen)
    async with AsyncExitStack() as stack:
        await stack.enter_async_context(listen(hub.websocket, host, port, max_size=8 << 20, origins=[None],
                                               process_request=hub.auth.loopback))
        if fleet_at is not None:
            # Token-only: every upgrade is checked in process_request before any JSON is read.
            await stack.enter_async_context(listen(hub.websocket, fleet_at[0], fleet_at[1], max_size=8 << 20,
                                                   origins=[None], process_request=hub.auth.fleet))
        if sys.platform == "win32":
            control = await _start_windows_control(hub, path)
        else:
            control = await asyncio.start_unix_server(hub.control, path)
        async with control:
            await asyncio.Future()
