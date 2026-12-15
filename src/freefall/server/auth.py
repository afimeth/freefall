"""Who may open a session: the opt-in fleet listener and its tokens.

Defaults do not change: `freefall serve` listens on loopback with no token.
The fleet listener ([fleet].listen or --fleet-listen) is opt-in and accepts
only clients that send

    Authorization: Bearer <token hex>
    X-Freefall-Machine: <machine>

on the WebSocket upgrade. The check runs in websockets' process_request hook,
before the upgrade and before any JSON is parsed: sha256(token) is compared
with [fleet.tokens][machine] using hmac.compare_digest, and anything else is
a 401 with no detail. Five failures from one address within 60 s refuse that
address for 300 s. Tokens are never logged or stored; only their hashes are
in the user config (`freefall fleet token <machine>`).

On the loopback listener a client without a token may only claim the brain
host's own machine name ([fleet].machine); a token for another machine is
checked the same way as on the fleet listener.
"""

from __future__ import annotations

import hashlib
import hmac
import ipaddress
import logging
import re
import time
from dataclasses import dataclass
from http import HTTPStatus

from ..config import MACHINE_PATTERN

log = logging.getLogger("freefall.fleet")

TAILNET_V4 = ipaddress.ip_network("100.64.0.0/10")
TAILNET_V6 = ipaddress.ip_network("fd7a:115c:a1e0::/48")
MACHINE_HEADER = "X-Freefall-Machine"
FAILURES_ALLOWED = 5
FAILURE_WINDOW_S = 60.0
BLOCK_S = 300.0


def hash_token(token: str) -> str:
    return "sha256:" + hashlib.sha256(token.encode()).hexdigest()


def valid_machine(name) -> bool:
    return isinstance(name, str) and re.match(MACHINE_PATTERN, name) is not None and "\n" not in name


def is_tailnet(ip) -> bool:
    ip = ipaddress.ip_address(ip)
    if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped:
        ip = ip.ipv4_mapped
    return ip in (TAILNET_V4 if ip.version == 4 else TAILNET_V6)


def split_hostport(value: str) -> tuple[str, int]:
    value = value.strip()
    if value.startswith("["):
        host, sep, port = value[1:].partition("]:")
    else:
        host, sep, port = value.rpartition(":")
    if not sep or not host or not port.isdigit() or not 0 < int(port) < 65536:
        raise ValueError(f"fleet listen address must be HOST:PORT, got {value!r}")
    return host, int(port)


def check_listen(value: str, fleet) -> tuple[str, int]:
    """(host, port) for the fleet listener, or ValueError saying why not.

    Refuses an empty token table, the wildcard addresses, host names, and
    any address outside loopback and the tailnet ranges unless
    allow_any_interface is set.
    """
    host, port = split_hostport(value)
    if not fleet.tokens:
        raise ValueError("the fleet listener needs at least one machine token: run `freefall fleet token <machine>`")
    try:
        ip = ipaddress.ip_address(host)
    except ValueError:
        raise ValueError(f"fleet listen host must be an IP address, got {host!r}") from None
    if ip.is_unspecified:
        raise ValueError(f"the fleet listener never binds {host} (every interface); use the tailnet address")
    if not (ip.is_loopback or is_tailnet(ip) or fleet.allow_any_interface):
        raise ValueError(f"{host} is not a loopback or tailnet (100.64.0.0/10, fd7a:115c:a1e0::/48) address; "
                         "set [fleet] allow_any_interface = true to bind it anyway")
    return host, port


@dataclass
class Grant:
    """What the upgrade proved: the machine a token was checked for, if any."""

    machine: str | None
    loopback: bool


class RateLimit:
    def __init__(self, clock=time.monotonic):
        self.clock = clock
        self.failures: dict[str, list[float]] = {}
        self.blocked: dict[str, float] = {}

    def refused(self, ip: str) -> bool:
        until = self.blocked.get(ip)
        if until is None:
            return False
        if self.clock() >= until:
            del self.blocked[ip]
            return False
        return True

    def fail(self, ip: str) -> None:
        now = self.clock()
        recent = [t for t in self.failures.get(ip, []) if now - t < FAILURE_WINDOW_S] + [now]
        self.failures[ip] = recent
        if len(recent) >= FAILURES_ALLOWED:
            self.blocked[ip] = now + BLOCK_S
            self.failures.pop(ip, None)


def _bearer(headers) -> str | None:
    values = headers.get_all("Authorization")
    if len(values) != 1:
        return None if not values else ""
    scheme, _, token = values[0].partition(" ")
    return token.strip() if scheme == "Bearer" else ""


def token_ok(fleet, machine: str, token: str) -> bool:
    expected = fleet.tokens.get(machine)
    presented = hash_token(token)
    # Compare even for an unknown machine so timing does not tell names apart.
    return hmac.compare_digest(presented.encode(), (expected or "sha256:" + "0" * 64).encode()) and expected is not None


def check_upgrade(request, cfg, *, peer: str | None = None, fleet_listener: bool = True,
                  limiter: RateLimit | None = None):
    """None to go on with the upgrade, or (HTTPStatus, reason) to refuse it.

    Also returns the Grant through `request.freefall_grant` when it lets the
    request through. Every refusal is logged without the token.
    """
    fleet = cfg.fleet
    ip = peer or "?"
    loopback = False
    try:
        loopback = ipaddress.ip_address(ip).is_loopback
    except ValueError:
        pass
    if limiter is not None and limiter.refused(ip):
        log.warning("fleet: refused %s (too many failed attempts)", ip)
        return HTTPStatus.TOO_MANY_REQUESTS, "too many failed attempts"
    token = _bearer(request.headers)
    machines = request.headers.get_all(MACHINE_HEADER)
    if not fleet_listener and token is None and not machines:
        request.freefall_grant = Grant(None, loopback)  # plain loopback client, as before
        return None

    def refuse(why):
        log.warning("fleet: 401 for %s: %s", ip, why)
        if limiter is not None:
            limiter.fail(ip)
        return HTTPStatus.UNAUTHORIZED, "unauthorized"

    if len(machines) != 1 or not valid_machine(machines[0]):
        return refuse("missing or bad machine header")
    machine = machines[0]
    if not token:
        return refuse(f"no token for {machine}")
    if not token_ok(fleet, machine, token):
        return refuse(f"bad token for {machine}")
    request.freefall_grant = Grant(machine, loopback)
    log.info("fleet: %s authenticated from %s", machine, ip)
    return None


def claim_allowed(grant: Grant | None, machine: str, cfg) -> str | None:
    """None when a session may claim `machine`, else why not."""
    if grant is not None and grant.machine is not None:
        return None if grant.machine == machine else "the session's machine differs from the authenticated one"
    if not cfg.fleet.machine:
        return "fleet mode is not configured on this brain ([fleet] machine)"
    if grant is None or not grant.loopback:
        return "a fleet client needs a token"
    if machine != cfg.fleet.machine:
        return f"a loopback client without a token may only be {cfg.fleet.machine}"
    return None


class RedactAuthorization(logging.Filter):
    """websockets logs every request header at DEBUG ("< %s: %s"), the
    Authorization header (the fleet token) included. Replace its value."""

    def filter(self, record):
        args = record.args
        if isinstance(args, tuple) and len(args) == 2 and str(args[0]).strip().lower() == "authorization":
            record.args = (args[0], "<redacted>")
        return True


def redact_server_log(logger=None):
    """Install RedactAuthorization on the websockets server logger (once)."""
    logger = logger or logging.getLogger("websockets.server")
    if not any(isinstance(f, RedactAuthorization) for f in logger.filters):
        logger.addFilter(RedactAuthorization())
    return logger


class Authenticator:
    """process_request hooks for the two listeners, sharing one rate limit."""

    def __init__(self, cfg):
        self.cfg = cfg
        self.limiter = RateLimit()
        redact_server_log()  # tokens never reach a log, even with DEBUG logging on

    def _hook(self, fleet_listener):
        def process_request(connection, request):
            peer = connection.remote_address[0] if connection.remote_address else None
            refusal = check_upgrade(request, self.cfg, peer=peer, fleet_listener=fleet_listener,
                                    limiter=self.limiter)
            if refusal is None:
                connection.freefall_grant = request.freefall_grant
                return None
            status, reason = refusal
            response = connection.respond(status, reason + "\n")
            if status == HTTPStatus.UNAUTHORIZED:
                response.headers["WWW-Authenticate"] = "Bearer"
            return response

        return process_request

    @property
    def loopback(self):
        return self._hook(False)

    @property
    def fleet(self):
        return self._hook(True)
