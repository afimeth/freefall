# Freefall protocol

`freefall-protocol.v1.json` is the client-brain wire contract as JSON Schema
(draft 2020-12). One WebSocket per session at `ws://127.0.0.1:8765/v1/session`.
Each text frame is one JSON envelope `{type, id, session, ts, data}` and
validates against the schema; binary frames carry media with a 13-byte header
(`x-media`).

## What the file holds

- `$defs/Envelope`: the envelope, the list of event types, and which `data`
  schema each type uses. Brain frames always carry `id`, `session` and `ts`.
- One `$defs` entry per payload, with `x-events` (the event names that use it),
  `x-direction` (`client-to-brain` or `brain-to-client`), `x-swift` (the
  Swift type) and `examples`.
- `x-media`, `x-modes` (`dry-run` is the default), `x-capabilities`,
  `x-client-errors`, `x-fleet-errors` and `x-observed-via`: the enumerations
  clients share.
- `x-endpoint`: the default loopback URL, and for fleet mode the example URL
  and the two upgrade headers.

Unknown fields are rejected (`additionalProperties: false`), so a field added
on one side and not here fails the tests.

## Who checks it

| Implementation | Test |
|---|---|
| Python brain | `tests/test_protocol_spec.py`: the events the brain receives and emits match the spec, emitted keyword fields are known, every frame of a fake dry-run session validates, the media header and modes match |
| Swift client | `tests/test_protocol_spec.py` reads `Protocol.swift` (events, fields, JSON types, what may be null); `ProtocolSpecTests.swift` decodes every example into the Swift types |
| Rust clients | `clients/core/tests/spec.rs`: events, media header, modes, client payload keys, brain examples parse |

`make test-protocol` runs all three.

## Changing the protocol

1. Edit the schema first, with an example for any new payload.
2. Update the brain, the Swift client and `clients/core/src/protocol.rs`.
3. `make test-protocol`. A new optional field keeps v1; removing or renaming a
   field, or changing what a field means, needs v2 at a new path.

## Fleet mode (one brain, several machines)

Additive to v1 (`docs/n4-fleet.md` is the how-to):

- `session.create.fleet` `{v: 1, machine, screens: [{display, name}], requests?}`
  together with capability `fleet`. Without both nothing changes.
- Brain to client, only for sessions with capability `fleet`: `fleet.roster`
  (all screens, after `session.created` and on every join or leave),
  `fleet.ask` (which screen; always paired with a `say` of the same question),
  `fleet.focus` (switch the capture display, start or stop frames) and
  `fleet.routed` (where a request went). Client to brain: `fleet.choice`, a UI
  answer to `fleet.ask`. These defs have no `x-swift`: the Swift client only
  declares their names.
- `say`, `computer.label.updated`, `task.updated` and `error` may carry
  `machine` on copies relayed to the machine the request came from.
- Error codes: `fleet_unknown_machine`, `fleet_busy`, `fleet_no_screen`,
  `fleet_ask_timeout`, `fleet_target_left`.
- The opt-in fleet listener checks `Authorization: Bearer <token>` and
  `X-Freefall-Machine: <name>` on the upgrade (401 before any JSON). On the
  loopback listener a client without a token may only claim the brain host's
  own machine name.

## Rules every client keeps

- Dry-run is the default mode: plan every event, post nothing.
- Full-screen capture is the default; Private mode binds to one app instance
  (pid plus start time) and fails closed (no window, no frame; a foreign frame
  or a reused pid stops capture for good).
- Accessibility reads only the bound target. Secure text fields and everything
  under them are never read or listed. Another app's name never goes to the
  brain (`client.state.frontmost_app` is the target's name or null).
- Esc twice stops everything (`computer.input.nack` with scope `escape`).
- A client without UI denies every `confirm.request`.
- The brain listens on loopback only unless the user opts into the fleet
  listener, which takes only token-authenticated clients on tailnet addresses.
