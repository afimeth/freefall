# n4-linux: real Linux backends and multi-machine fleet mode

Status: design, branch `n4-linux`. Nothing here is implemented yet.
Baseline at the time of writing: brain 539 tests passing, Rust clients 36 passing, the
Linux client runs only with `--fake`.

Two parts:

- **A. Real Linux backends** for KDE Plasma 6 on Wayland: capture, drive input,
  accessibility and background actions behind the existing `Backends` traits.
- **B. Fleet mode**: one brain (on msi) serves clients on several machines over the
  tailnet and picks which screen a request is for. When it can't tell, it asks
  "which screen?".

Then four work packages with disjoint file ownership (`capture`, `input`, `atspi`,
`fleet`), and what the integrator wires.

Hard rules for every package:

- No input injection, pointer movement, focus change or live session on **msi**. All
  live screen and input tests run on **monster**. `--fake` and dry-run on msi are fine.
- Models come from n4-modeld at `http://100.92.190.20:8795/v1`. On msi, go through the
  loopback no-think shim `.n4/nothink_proxy.py` (127.0.0.1:8796). Never use a paid
  cloud key.
- Keep the project's conventions: pin every dependency exactly (`=x.y.z`), commit
  `Cargo.lock`, build with `--locked`, and add a test for every seam.
- Commit locally only. No push, no PR.

---

## 0. Facts checked on 2026-12-15 (read-only)

| Fact | msi | monster |
|---|---|---|
| KWin / xdg-desktop-portal-kde | 6.8.4 / 6.8.4 | 6.8.4 / 6.8.4 |
| xdg-desktop-portal | 1.22.1 | 1.22.1 |
| `org.freedesktop.portal.ScreenCast` | version 6, sources 7 (monitor, window, virtual), cursor modes 7 | **interface missing**: `plasma-xdg-desktop-portal-kde.service` is not running, only `-gtk` |
| `org.freedesktop.portal.RemoteDesktop` | version 2 (persist_mode and restore tokens supported), device types 7, `ConnectToEIS` present | **missing**, same cause |
| libpipewire / clang / libei / at-spi2-core | 1.6.12 / 23.1.7 / 1.6.0 / 2.62.2 | same |
| `/dev/uinput` | `root:input 0660`, user not in `input` | same |
| AT-SPI bus | (not checked) | `org.a11y.Bus` up, KWin owns `org.freedesktop.a11y.Manager`, `toolkit-accessibility` = true |
| KWin D-Bus window info | `org.kde.KWin /KWin getWindowInfo(uuid)` returns `pid`, `x y width height`, `caption`, `resourceClass`, `desktopFile`, `minimized`, `desktops`, `excludeFromCapture`. `/WindowsRunner org.kde.krunner1.Match(query)` returns window ids `0_{uuid}` | same build, not called |

**Monster preflight (capture and input packages, first live step):** run
`systemctl --user start plasma-xdg-desktop-portal-kde && systemctl --user restart xdg-desktop-portal`,
then confirm both portal interfaces with `busctl --user introspect`. If the service
doesn't come up, look at why it's missing from the session start (monster used to run
Hyprland). Fix it in the unit or autostart, not inside Freefall.

Crate versions checked on crates.io. One zbus major version for the whole tree:
`ashpd 0.14.x` requires zbus 6 but `atspi 0.30` requires zbus 5, so we use
`ashpd 0.13.13`, which runs on zbus `^5.13`.

| Crate | Pin | Why |
|---|---|---|
| `zbus` | `=5.19.0`, `default-features = false`, features `["async-io", "blocking-api"]` | KWin and portal D-Bus calls, AT-SPI. The blocking API fits the synchronous `Backends` traits |
| `ashpd` | `=0.13.13`, `default-features = false`, features `["async-io", "screencast", "remote_desktop"]` | Typed ScreenCast and RemoteDesktop portal calls, persist_mode and restore tokens, `open_pipe_wire_remote` |
| `pipewire` | `=0.10.1` | Consumes the ScreenCast node (the fd from the portal). ashpd's own `pipewire` feature stays off so the two don't have to share a version |
| `atspi` | `=0.30.0`, `default-features = false`, features `["proxies", "connection", "zbus"]` | AT-SPI proxies (Accessible, Action, Component, EditableText, Text) and a11y bus discovery |
| `futures-lite` | `=2.7.0` | `block_on` for the async ashpd calls on the backend's own thread |
| `jpeg-encoder` | `=0.7.1` | Pure-Rust JPEG with no C dependency and no `image` stack |
| `libc` | the version already in `Cargo.lock` (pulled by pipewire), pinned exactly | uinput ioctls for the fallback only |

This raises the MSRV: `workspace.package.rust-version` goes from `1.85` to `1.87` (zbus,
ashpd and jpeg-encoder all need 1.87). Both machines have rustc 1.100. Build
dependencies: libpipewire headers, clang and pkg-config are present on both.

---

## A. Real Linux backends (KDE Plasma Wayland)

### A.1 Shape

```
Backends {
  capture: PortalCapture        (package capture)  ScreenCast portal + PipeWire, KWin window list
  ax:      AtspiBackend         (package atspi)    AT-SPI over zbus, target app only
  input:   LinuxInput           (package input)    drive: RemoteDesktop portal (fallback uinput)
                                                   background: delegates to atspi's AtspiBackground
  probe:   proc::ProcProbe      (exists)
}
```

The traits in `clients/core/src/backend.rs` stay exactly as they are. Three
cross-package needs are met through small adapter traits that the integrator
implements in `clients/linux/src/lib.rs`, so no package imports another:

| Need | Declared by | Fulfilled by | Adapter in lib.rs |
|---|---|---|---|
| Global window rectangles of the target, to place AT-SPI window coordinates | `atspi::WindowGeometry` | `capture::kwin` | `KwinGeometry` |
| Background-mode pointer and text events with no pointer use | `input::BackgroundPoster` | `atspi::AtspiBackground::post_events` | `AtspiBg` |
| `open "App"` lines | `freefall_client_core::session::Launcher` (fleet adds it) | `input::launch::open_app` | function pointer |

Every Linux module compiles only under `cfg(target_os = "linux")`. The pure logic
(format conversion, coordinate math, keymaps, token store, KWin reply parsing) sits in
functions with no D-Bus calls and is tested on any OS, the same way `atspi::to_ax` and
`proc::start_time_from_stat` are today.

All backends run their D-Bus and PipeWire work on threads they own. The `Backends`
objects the session calls are plain synchronous handles. The session is single-threaded
and needs no `Send` bound.

### A.2 Capture (ScreenCast portal + PipeWire)

**Session setup** (`capture::portal`), using ashpd on a dedicated thread:

1. `CreateSession`, then `SelectSources` with:
   - `types = MONITOR` for full screen, or `WINDOW` for Private mode
   - `multiple = true` for monitors (one stream per output), `false` for a window
   - `cursor_mode = EMBEDDED`. The model needs to see the pointer; Hidden is the
     alternative if it confuses the planner.
   - `persist_mode = 2` (persistent until revoked), plus `restore_token` if one is stored
2. `Start` with an empty parent window. KDE shows its picker only when there's no valid
   token.
3. Read the returned streams (node id, `position`, `size`, `source_type`) and the new
   `restore_token`.
4. `OpenPipeWireRemote` returns the fd for `pipewire::Context::connect_fd`.

**Restore tokens** (`capture::tokens`):

- Stored in `$XDG_STATE_HOME/freefall/portal-screencast.json` (default
  `~/.local/state/freefall/`). Directory mode 0700, file mode 0600. The store refuses to
  read a file that group or others can access.
- Keyed by `"monitor"`, or by `"window:<desktopFile or resourceClass>"`.
- A token is single-use: every `Start` returns a new one, and it replaces the old one
  atomically (write a temp file, then rename).
- If the token is rejected (the dialog shows again, or `Start` returns code 1 or 2), the
  entry is cleared. With `interactive = false` (fleet clients on unattended machines)
  that is an error ("capture needs a one-time approval on <machine>"), not a dialog that
  waits forever.
- Window tokens may not survive the app restarting; KDE ties them to the window.
  Monitor tokens do survive. Verify both on monster and write down what happened.

**Stream** (`capture::stream`):

- One PipeWire thread per session.
- `EnumFormat` offers `BGRx`, `RGBx`, `xBGR`, `xRGB`, `BGRA` and `RGBA` with SHM/MemFd
  buffers. No DMA-BUF modifiers are offered, so the compositor falls back to mappable
  memory. That avoids GL readback code. Revisit only if KWin refuses.
- Each `process` callback copies the newest buffer into a `Mutex<Option<RawFrame>>`
  slot: stride, format, size, a monotonic timestamp, and the SPA crop/damage meta when
  present. The callback does nothing else.
- `grab()` takes the latest slot and fails with `capture_ended` (the stream ended) if
  it is older than 2 s. KWin sends no buffers while nothing changes, so the first `grab()` after `open`
  waits up to 1 s for a first buffer and then reuses the last one. "Stale" therefore
  means the stream died, not that the screen is idle. Track stream state through the
  PipeWire `state_changed` callback.

**Encoding** (`capture::encode`):

- Pixel format to RGB, then a box-filter downscale so the long edge is at most
  `max_edge` (default 1568), then `jpeg-encoder` at quality 80.
- `Frame.width/height` are the encoded size. Points-to-pixels mapping stays in core
  (`plan::Mapping`).

**Displays** (`displays()` / `display_bounds()`):

- Display ids 1..n follow monitor stream order, and the order is stable between runs by
  sorting on `position` (x, then y).
- `width_pt/height_pt/origin` come from the stream's `position` and `size`, which are
  logical (global compositor coordinates). `scale` = buffer width / logical width.
- `screen_names()` (for fleet) maps id to output name. Use `kscreen-doctor -j` if it is
  present (match on position), otherwise `"screen-<id>"`. Output names never leave the
  client except in the fleet roster, and they are not app names.

**Windows** (`windows()`): only the bound target's windows, from KWin:

- `WindowsRunner.Match(<target app name>)`, then `getWindowInfo(uuid)` for each match.
- Keep only `pid == binding.pid` whose `/proc` start time matches, that are not
  minimized and are on the current desktop.
- `excludeFromCapture == true` means the window is skipped. If every window is skipped,
  `plan_capture` refuses (`no window, no frame`).
- Full-screen mode does not need `windows()`. It returns the target's windows only, or
  `[]`. It never lists every app, because other apps' names must never be read into
  the client more than necessary.

**Private mode** (`--private NAME`):

- `find_target(NAME)` resolves to a `TargetBinding`: KWin `Match` → `pid` →
  `ProcProbe.start_time`. Exactly one pid must match the name (the desktopFile,
  resourceClass or caption contains the name, case-insensitive); otherwise it errors.
- The portal session is a WINDOW source. On first use the user picks the window in
  KDE's dialog; after that the restore token is used.
- After `Start`, the stream's logical `size` must match one of the target's KWin windows
  within ±2 px (decorations included or excluded, whichever matches). If no window
  matches, the user picked a window of another app: close the stream, clear the token,
  and return an error. Fail closed.
- On each `grab()`, look up the matched window's uuid again with `getWindowInfo`. If it
  is gone, or its pid or start time changed, `Frame.owner = None`. The core
  `FrameGuard` then stops capture for good. Otherwise `owner = Some(binding)`.
- `plan.region` must be the window rectangle that KWin reports, so that pixels map to
  global points.
- **Known limitation, documented:** a window stream shows exactly one toplevel.
  Separate dialog windows of the target (for example a Save dialog) are not in the
  frame. Planned follow-up, opt-in, not in this package: `--private-mask`, which takes
  the monitor stream masked to `plan.keep` and subtracts any window above the target in
  KWin's stacking order (needs a KWin script).

**X11** (`capture::x11`): a stub that returns
`Err("X11 capture is not built yet; use a Wayland session")`. The `display::plan` names
stay as they are. An x11rb root grab is an optional follow-up.

### A.3 Drive-mode input (RemoteDesktop portal; uinput fallback)

**Choice: the RemoteDesktop portal is primary.**

- KDE 6.8 implements RemoteDesktop v2 (verified above). The compositor shows its own
  consent dialog and an "is being controlled" indicator.
- `persist_mode = 2` with a restore token means one approval per machine.
- Input goes through KWin, so it works for native Wayland and XWayland apps alike.
- It needs no group membership or root.

**Calls** (`input::portal_rd`), on the input package's own portal session, separate
from capture's (see the coupling note below):

1. `CreateSession`.
2. `SelectDevices(types = KEYBOARD | POINTER, persist_mode = 2, restore_token)`.
3. `ScreenCast.SelectSources` on the same session: `MONITOR`, `multiple = true`. This is
   required: `NotifyPointerMotionAbsolute` addresses a stream, and only a stream's
   logical rectangle maps global points to stream-local ones. We never open these
   streams in PipeWire.
4. `Start`, which stores the new token in
   `$XDG_STATE_HOME/freefall/portal-remote-desktop.json` (same rules as capture's store).

**Mapping `PlannedEvent`** (global logical points from core):

| Event | Portal call |
|---|---|
| `MouseMove{x,y}` | Find the stream whose rect contains (x, y); `NotifyPointerMotionAbsolute(stream, x - sx, y - sy)` |
| `MouseDown/Up{button}` | `NotifyPointerButton(evdev code, 1/0)`: left `0x110`, right `0x111`, middle `0x112` |
| `Scroll{dx,dy}` | `NotifyPointerAxisDiscrete(axis, steps)`: vertical axis 0, horizontal 1. Map the sign the way the Windows port does. |
| `KeyDown/Up{key}` | `NotifyKeyboardKeysym(keysym, 1/0)` using `input::keymap`, a table from core key names to X keysyms. Mirror the Windows `NAMED` list and give each entry the same meaning: `cmd` and `win` → `Super_L`, `option` and `alt` → `Alt_L`, `return` and `enter` → `Return`, and so on. |
| `Unicode{text}` | One `NotifyKeyboardKeysym` press and release per char with keysym `0x01000000 + codepoint` (ASCII printable uses the Latin-1 keysym directly). KWin types the character through its keymap without depending on the layout. Verify on monster with ASCII, Turkish letters (`ğüşıöç`) and emoji. If emoji fail, return a clear error. |
| `Sleep{ms}` | Thread sleep |

- `name()` returns `"portal-remote-desktop"`. `post()` in drive mode returns
  `"hid-events"`.
- **Coupling note:** capture and drive input each have their own portal session. In
  drive mode that means two approvals the first time, then none. Merging them into one
  session is a follow-up and needs a shared portal module, which would break disjoint
  ownership now.

**Fallback: `/dev/uinput`** (`input::uinput`), only with an explicit
`--input-backend uinput`:

- A virtual device with `EV_ABS` (ABS_X/ABS_Y spanning the union of all displays),
  `EV_KEY` (buttons plus a US-layout keycode table) and `EV_REL` wheel.
- Why it is a fallback and not the default: it needs `/dev/uinput` access (the user is
  in neither machine's `input` group), bypasses the compositor's consent and indicator,
  and can't type arbitrary Unicode. `Unicode` events fail with
  `bad_command: unicode needs the portal backend` unless the text is plain ASCII.
- **ydotool is rejected:** it is the same uinput access plus a root daemon and a shared
  socket, so it adds an unauthenticated injection surface for nothing.

**Background mode** (`LinuxInput::post` with `Mode::Background`):

- No pointer, no system input. It delegates to `BackgroundPoster`, and the integrator
  passes atspi's poster.
- Without a target: `Err("no_target_app")`. Without a poster:
  `Err("bad_command: background mode needs AT-SPI")`.
- `name()` in background mode returns `"at-spi-actions"`. `LinuxInput` is built knowing
  the session mode.

**`open "App"`** (`input::launch::open_app(name)`):

- Search `.desktop` files (XDG data dirs) by Name, GenericName or file id,
  case-insensitive. Exactly one match → launch it with `gtk-launch <id>`, or
  `kioclient exec <path>` on KDE. Otherwise `open_not_found`.
- It never runs an arbitrary command line from the brain. Only the `Exec` of a desktop
  file the user installed is run.
- Returns `observed.via = "noop"`; the next frame shows the result.
- Allowed only in background and drive mode. In dry-run it is planned only, and core
  handles that.

**Esc twice** (`input::escape`): optional in this package.

- Binding plain Esc through the GlobalShortcuts portal would take Esc away from every
  app, so it is not acceptable.
- Instead: the GlobalShortcuts portal binds a stop chord (preferred `Meta+Esc`, the user
  can change it in KDE settings). It produces `UserEvent::Escape` twice, so it maps onto
  the core's existing kill-all.
- The deviation from "Esc twice" is documented in the client README.

### A.4 Accessibility (AT-SPI over zbus)

**Connection** (`atspi::bus`):

- `AccessibilityConnection` (atspi crate): a11y bus address from `org.a11y.Bus.GetAddress`.
- If `org.a11y.Status.IsEnabled` is false, return a clear error. `--enable-a11y` sets it.
  Apps started before that need a restart; Qt apps also honour
  `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`.

**Target app only** (`atspi::tree`):

- List the registry root's children (applications). For each, get its bus name's pid
  with `org.freedesktop.DBus.GetConnectionUnixProcessID` on the a11y bus.
- Keep exactly the app with `pid == target.pid` and a matching `/proc` start time
  (through the injected `ProcessProbe`).
- No other application's subtree is walked, and no other app's name is kept or logged.
- Walk breadth-first with caps of 4000 nodes, depth 40 and a 1.5 s deadline. Stop
  descending into `password text` (`to_ax` already drops its children) and into objects
  with `STATE_SHOWING` off.

**Coordinates** (`atspi::coords`):

- On Wayland, `GetExtents(SCREEN)` is not global. Qt and GTK report coordinates relative
  to the window. So always call `GetExtents(WINDOW)`.
- Add the window's global origin, which comes from `WindowGeometry` (KWin frame
  geometry, logical).
- Decoration offset: the toplevel accessible (`frame`/`window` role) reports its client
  size `(cw, ch)`. KWin reports the frame size `(fw, fh)`. Then
  `left = (fw - cw) / 2` and `top = fh - ch - left`.
- Map global points into the pixels of the frame that shows `region` at `frame` size;
  that's the `tree()` contract. These are pure functions with unit tests.
- Verify on monster with Kate and Dolphin: a known button's computed rect must overlap
  the button in a captured frame (IoU > 0.5). Record the numbers in the commit message.

**`act()`** (`atspi::act`): Press, Focus and Insert on a re-read element (core already
re-reads and matches):

- **Press:** `Action.DoAction(i)`, where `i` is the first action named `click`, `press`,
  `activate`, `toggle` or `jump`, else 0. Returns `"ax-press"`.
- **Focus:** `Component.GrabFocus()`. Returns `"ax-focus"`.
- **Insert(text):** the element must not be `password text`. If it has `EditableText`,
  `GrabFocus`, then `InsertText(caret, text)` → `"ax-insert"`, or `SetTextContents`
  when it is empty → `"ax-value"`. Otherwise `Err("bad_command: element is not editable")`.
- Elements are located by matching the core `AxElement` (role, title, label, rect within
  1 px) against a fresh walk. AT-SPI object paths are cached per walk only, never across
  frames.

**Background poster** (`atspi::background`, `AtspiBackground::post_events`):

| Events | Action |
|---|---|
| `MouseMove` + `MouseDown/Up(Left)` [×2 for double] | Convert the point to window coordinates, `Component.GetAccessibleAtPoint` inside the target's toplevel containing the point (recursing down to the deepest child), then Press as above → `"ax-press"`. A point outside every target window → `off_target_window`; no actionable element → `off_target_element`. |
| `Unicode{text}` | Insert into the target's focused `EditableText` (`STATE_FOCUSED`, found in the walk) → `"ax-insert"`. If nothing is focused: `bad_command: no focused field in the target`. |
| `KeyDown/Up(return/enter)` alone | `DoAction` on the focused element's default action if it has one; otherwise refuse. |
| Any other key, scroll, right/middle button, drag | `Err("bad_command: <event> needs drive mode on Linux")` |

These error strings belong to the existing `x-client-errors` set (`off_target_window`,
`off_target_element`, `bad_command`), so the brain already handles them.

### A.5 Tests for part A

| Package | Pure tests (any OS, run by `make test-linux`) | Live checks (monster only, by the package agent, recorded in the commit message) |
|---|---|---|
| capture | Format conversion for all 6 pixel formats incl. stride padding; downscale sizes; JPEG decodes back (dimensions via a tiny header parse); display ordering from stream positions; token store round trip, atomic replace, refusal of a 0644 file; KWin `getWindowInfo` dict parsing (the real reply above as a fixture); Private stream-to-window size match ±2 px; owner check (pid gone or start time changed → `None`) | `cargo run --example capture_probe -- --monitor` and `-- --private kate`: one JPEG each to monster's `/tmp`, dimensions printed, no second dialog on a rerun (token works) |
| input | Keymap coverage: every key in the Windows `NAMED` list and every key `lines.rs` accepts maps to a keysym; Unicode → keysym; global point → (stream, local) across 2 fake outputs incl. negative origins; button and axis codes; `LinuxInput` routing (dry-run never reaches a backend, background without target → `no_target_app`, background → poster, drive → portal mock); `open_app` desktop-file matching on a temp XDG dir | `cargo run --example input_probe` on monster: start a portal session, move to the centre of display 1, type `freefall ğüşıöç` into a scratch Kate document the probe opens itself, press `ctrl+a`. Verify with capture or a screenshot. Never on msi |
| atspi | Coordinate math (window → global → frame px, decorations, scale); pid filtering on a fake registry list; walk caps; action-name choice; background event-to-action mapping table; the protected-text rules (existing test kept) | `cargo run --example atspi_probe -- kate` on monster: element table for Kate printed, `Press` on a menu item and `Insert` into the document, verified from a fresh capture |

---

## B. Fleet mode: one brain, many machines

### B.1 Roles

```
msi (brain host)                                 monster, later others
┌────────────────────────────────────────┐       ┌──────────────────────────┐
│ freefall serve                         │       │ freefall-linux --fleet   │
│  loopback ws 127.0.0.1:8765 (as today) │◄─ws── │  machine = "monster"     │
│  fleet ws 100.92.190.20:8767 (opt-in,  │       │  token file 0600         │
│     token required)                    │       │  capture/input/atspi     │
│  Hub ─ Fleet registry ─ Router         │       └──────────────────────────┘
│  Session per client (unchanged rules)  │
│ freefall-linux --fleet (machine "msi") │──loopback, no token
└────────────────────────────────────────┘
```

- **One brain process** with the existing per-websocket `Session`. A new
  `server/fleet.py` holds a `Fleet` registry, keyed by machine name and holding member
  sessions, plus a `Router`.
- **Requests can come from any client.** The session the request arrived on is the
  **origin**. The session that runs it is the **target**.
- **A routed task runs entirely inside the target session**: the target's frames, mode,
  drive consent, `FrameGuard`, confirmations and element tables. Safety stays per
  client because nothing about the task moves into the origin. The origin only receives
  relayed status.

### B.2 Authentication and listeners

Defaults don't change: `serve` listens on `127.0.0.1:8765`, no token, as today.

Fleet listener (opt-in) in the user config (`~/.config/freefall/config.toml` or
`--config`; never `./freefall.toml`, which must not open sockets):

```toml
[fleet]
machine = "msi"                       # name of the brain host's own local client
listen  = "100.92.190.20:8767"        # opt-in; absent = no fleet listener
ask_timeout_s = 45
[fleet.tokens]                        # machine -> sha256 of its token (hex); tokens never stored here
monster = "sha256:9f2c..."
msi     = "sha256:..."
```

**Listener start checks** (`server/auth.py`):

- Refuse to start the fleet listener unless `[fleet.tokens]` is non-empty.
- Refuse to bind `0.0.0.0` or `::`.
- Refuse an address outside loopback, `100.64.0.0/10` or `fd7a:115c:a1e0::/48` (the
  tailnet ranges) unless `allow_any_interface = true` is set.
- Print the bound address and the machine names it accepts.

**Token**:

- `freefall fleet token <machine>` generates 32 random bytes, prints the token in hex
  **once**, and writes only its `sha256:` hash into the user config.
- The client keeps the token in `~/.config/freefall/fleet-token`, mode 0600, and refuses
  to read it if group or others have any access.

**Handshake**: the client sends `Authorization: Bearer <hex>` and
`X-Freefall-Machine: <name>` on the WebSocket upgrade. The brain checks them in
websockets' `process_request` hook, before upgrading and before any JSON is parsed:

- `hmac.compare_digest(sha256(token), tokens[machine])` → otherwise `401` with no body
  detail.
- 5 failures per source IP within 60 s → that IP is refused for 300 s.
- Every rejection is logged without the token.
- An authenticated socket may only create a session whose `fleet.machine` equals the
  header's machine.

**Loopback listener**:

- Clients there need no token, but may only claim `fleet.machine == [fleet].machine`
  (the host's own name).
- A loopback client that claims another machine name is refused unless it also sends
  that machine's valid token. This stops a local process from impersonating monster.

**Transport encryption**: plain `ws://` inside the tailnet, which WireGuard encrypts
end to end. `wss://` (rustls in the client, ssl in websockets) is a follow-up. The
protocol's `x-endpoint.listen` text changes to: "loopback by default; the opt-in fleet
listener accepts only token-authenticated clients on tailnet addresses".

**Client transport** (`clients/core/src/transport.rs`):

- `loopback_addr` stays.
- Add `remote_addr(url, token: Option<&str>, allow_any: bool)`. It accepts a
  non-loopback host only when a token is present **and** the resolved IPs are all in the
  tailnet ranges, unless `allow_any` is set (`--allow-remote-brain`), which still needs
  a token.
- Credentials in the URL stay refused. The token goes only in the header and never into
  logs.
- `WsTransport::connect_with(url, headers, timeout)` builds the request with
  `tungstenite::client::IntoClientRequest` and adds the headers.

### B.3 Protocol changes (v1, additive)

Following `protocol/README.md`: every change is a new optional field or a new event, so
the protocol stays `x-version 1`, path `/v1/session`. The fleet objects carry their own
`v: 1` so they can evolve without bumping the whole protocol. Brain-to-client fleet
events go only to sessions that announced capability `"fleet"`. Older clients never see
them.

**New capability**: `"fleet"` joins `x-capabilities`.

**`SessionCreate.fleet`** (optional, client-to-brain):

```json
"fleet": {
  "type": "object", "additionalProperties": false, "required": ["v", "machine", "screens"],
  "properties": {
    "v":       {"const": 1},
    "machine": {"type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,31}$"},
    "screens": {"type": "array", "maxItems": 16, "items": {"$ref": "#/$defs/FleetScreenName"}},
    "requests": {"type": "boolean", "description": "this client may send requests that get routed to other machines (default true)"}
  }
}
```

`FleetScreenName = {display: DisplayId, name: string ≤ 64}`. Sizes come from the
existing `displays` array; names are separate so the shared `Display`/`DisplayInfo`
struct stays unchanged.

**New events.** Defs get `x-events`, `x-direction` and `examples`, and **no `x-swift`**
(Linux-first; the Swift static test then requires only the event names).

| Event | Direction | Data | Meaning |
|---|---|---|---|
| `fleet.roster` | brain → client | `{v:1, self: machine, screens: [FleetScreen]}` | Sent after `session.created` and on every join or leave. `FleetScreen = {machine, display, name, width_pt, height_pt, target_app?: string\|null, busy: bool}`. `target_app` is only the Private-mode target the client itself declared, never another app's name |
| `fleet.ask` | brain → client (origin) | `{v:1, ask_id, question, options: [FleetScreen]}` | "Which screen?". Always sent together with a normal `say` carrying the same question, so headless and voice clients work without UI |
| `fleet.choice` | client → brain | `{ask_id, machine, display}` | A UI answer to `fleet.ask`. Text and voice answers come in as ordinary `input.text.append` / `input.audio.end` |
| `fleet.focus` | brain → client (target) | `{v:1, display, active: bool}` | Switch the full-screen capture display, start (`active`) or stop streaming frames. Private-mode clients ignore `display` and keep their binding |
| `fleet.routed` | brain → client (origin) | `{v:1, task_id, machine, display, text}` | Where the request went (for the UI and logs) |

**Relay field**: optional `machine` (string) on `say`, `computer.label.updated`,
`task.updated` and `error`. Copies relayed to an origin carry the target machine.
Frames sent to the target itself omit it.

**New error codes** in `error.code` (brain → client): `fleet_unknown_machine`,
`fleet_busy`, `fleet_no_screen`, `fleet_ask_timeout`, `fleet_target_left`.

**Endpoint**: `x-endpoint` gains `"fleet_url_example": "ws://100.92.190.20:8767/v1/session"`
and the header names `Authorization` and `X-Freefall-Machine`.

Update order, per README: schema plus examples first, then the brain, then
`clients/core/src/protocol.rs` (constants and structs; `CLIENT_TO_BRAIN` and
`BRAIN_TO_CLIENT` grow to 16 and 19), then the `Protocol.swift` event names. Then run
`make test-protocol`.

### B.4 Brain changes

**`server/fleet.py`**:

- `Fleet`: `members: dict[str, Session]`, roster building and broadcast, join and leave.
- **Duplicate machine name**: the new authenticated session replaces the old one. The
  old socket is closed with code 4000 "replaced", which handles reconnects that arrive
  before the old socket's ping timeout (websockets `ping_interval` 20 s).
- **Target leaves mid-task**: stop the task and send `error fleet_target_left` to the
  origin.

`Router.route(origin, text, *, voice: bool) -> Route | Ask | Reject`, in this order,
deterministic first:

1. **Pending ask on this origin**: match the reply against the options using machine
   name, display name, ordinal ("first", "second", "birinci", "ikinci"), or "here",
   "this one", "burada", "bu" for the origin's own screen. Unmatched → ask once more,
   then `fleet_ask_timeout`. Timeout `ask_timeout_s` (45 s).
2. **Explicit machine in the text**:
   - English: "on monster", "at msi", "monster:" at the start or end.
   - Turkish locative: `monster'da`, `monsterda`, `msi'de`, `msi'da` (suffixes
     `da/de/ta/te`, with or without an apostrophe).
   - Optional aliases from `[fleet.aliases]`, e.g. `laptop = "msi"`.
   - An optional display: "monster screen 2", "monster DP-1".
   - The hint is removed from the task text ("on monster, open Kate" → "open Kate"). An
     unknown machine name → `say` that lists the machines, plus `fleet_unknown_machine`.
3. **Only one screen in the fleet** → that screen.
4. **Exactly one member whose declared `target_app` is named in the text** → that
   member.
5. **Sticky**: the last routed screen for this origin within 120 s, when the text reads
   as a follow-up (no app name in it, or it starts with "and", "then", "now", "şimdi",
   "sonra"). This is a decider input, not a final rule.
6. **Decider**: one `Question(kind="choice", name="target_screen", options=[labels…, "ask"])`.
   - Labels look like `monster:1 DP-1 2560x1440`.
   - Instructions hold the request, the roster (machine, display name, size,
     `target_app`, busy) and the sticky hint.
   - Text only, no frames: it's fast and leaks no pixels across machines.
   - Uses `[fleet] decider`, default `cfg.decider`.
   - A choice of `"ask"`, a top probability below 0.7, or a decider error → ask.
7. **Ask**: `say(question)` and `fleet.ask` to the origin, label `"Which screen?"`. The
   question names at most 4 options, e.g. "Which screen: monster (DP-1) or msi
   (eDP-1)?". Voice clients speak it through the existing `say`/`voice.out` path, and
   the spoken answer returns as `input.audio.end` and is matched in step 1.

**Running a routed task**:

- `target.idle()`, otherwise `fleet_busy` to the origin. Different targets may run at
  the same time; one task per target.
- Send `fleet.focus {display, active: true}` to the target, set
  `target.fresh_after = now`, then `await target.start(text)`. The target's own
  `validate_mode`, scripted-planner rule, instant commands and safety gate apply
  unchanged. The task uses **the target's** mode; the origin can never raise it.
- `fleet.routed` to the origin. While the task runs, the target's `say`, label,
  `task.updated` and the final `error` are mirrored to the origin with `machine` set.
  This goes through a relay hook on `Session.emit` (a list of mirror sessions, empty by
  default).
- `computer.input.nack` from the origin (the user's Esc twice where they are sitting)
  stops the task it routed on the target. A nack on the target stops it too, as today.
- `confirm.request` stays with the target client. A headless target denies; that is
  the safe default. Relaying confirmations to a UI origin is a later opt-in.
- After the task: `fleet.focus {active: false}` to the target, unless the next routed
  request follows within the sticky window.

**Integration seam in `session.py`**:

- Add `Session.router` (default `None`). With it `None`, behaviour is unchanged.
- In `receive("input.text.append")`, and where `listen()` hands a transcript to
  `start`: if `self.router` is set, call
  `await self.router.handle(self, text, pointer=...)`; otherwise `self.start(text)`.
- `Hub.websocket` sets `s.router` and registers the member when `session.create` carries
  `fleet`.
- The MCP control socket's "connect only one app" check: in fleet mode, control requests
  address `machine` explicitly (`{"machine": "monster", ...}`). Without it, the old
  single-session rule applies.

**Planner context**:

- `brain/prompt.py` gets one optional line when the session is a fleet member:
  `Screen: monster:1 (DP-1, 2560x1440). Other screens exist; act only on this one.`
- No roster details go into the planner prompt beyond that line.

**`cli.py serve`**:

- `--fleet-listen HOST:PORT` overrides `[fleet].listen`. `freefall fleet token <machine>`
  and `freefall fleet list` (prints configured machines and connected members) are new.
- Notes printed at start say whether the fleet listener is on, where, and for which
  machines.

**Model placement** (operational note, not code): n4-modeld has `max_loaded=1` on an
8 GB GPU, and swapping vision and brain costs 9–14 s. Routing therefore avoids models
whenever a deterministic rule decides, and the router decider should be the model that
is already loaded (vision) or the `router` id once its role is confirmed. Moving
"vision" to monster's GPU is a separate decision for the owner.

### B.5 Client changes (Rust core)

**`runner.rs`**:

- New flags:
  - `--fleet`
  - `--machine NAME` (default: the hostname lowercased, checked against the pattern)
  - `--token-file PATH` (default `~/.config/freefall/fleet-token`)
  - `--allow-remote-brain`
  - `--no-requests`
  - `--display N`
  - `--interactive-approval` (lets portal dialogs show; off for unattended fleet clients)
- **`main_with(client_name, real: fn(&Args) -> Result<RealSetup, String>)`**, where
  `RealSetup { backends, binding: Option<TargetBinding>, screen_names: Vec<(u32, String)>, launcher: Option<Launcher> }`.
  `main` stays for the Windows crate. In real (non-fake) runs, `--private` binds to
  `RealSetup.binding` rather than `FAKE_TARGET`.
- **Drive mode from the headless runner** stays refused, except
  `--mode drive --drive-consent` together with `--fleet` on a machine whose
  `[client] allow_headless_drive = true` (in `~/.config/freefall/client.toml`, 0600).
  This exists so live tests on monster can drive; msi never sets it.

**Fleet loop** (`fleet.rs`, `run_fleet`):

- Connect with headers and `session.create` (with `fleet` and capability `"fleet"`).
- Don't stream frames until `fleet.focus{active: true}`. Then capture every 1 s, plus
  right after each command batch, until `active: false`.
- Run commands as today. With `--text` or stdin lines, send `input.text.append`.
- **Reconnect** on close or error with backoff 1, 2, 4, 8, 16, 30 s (±20 % jitter),
  resetting after 60 s connected. A new session is created on reconnect. Anything in
  flight was already failed by the brain.
- **Auth errors don't back off**: HTTP 401 exits with code 3 and the message
  "token rejected by the brain".

**`session.rs`**:

- Handle `fleet.focus` (switch `cfg.scope` display for `FullScreen`; ignore it in
  Private mode), `fleet.roster` (log only), `fleet.ask` (log it; the `say` carries the
  question) and `fleet.routed`.
- Add `Line::Open` support: `lines.rs` learns `open "<name>"`.
  - Dry-run → `{"via":"dry-run","planned":["open <name>"]}`.
  - Otherwise `ClientConfig.launcher: Option<Launcher>`, where
    `type Launcher = fn(&str) -> Result<&'static str, String>`. Without a launcher, the
    old `bad_command: unknown verb open` becomes `bad_command: open is not supported by
    this client`.
  - `safety::check_mode` applies as for any input line. In background mode, open is
    allowed only when the session has a target and the name matches it (same rule as
    the brain's `off_target_app`).
- `ClientConfig` gains `fleet: Option<FleetJoin { machine, screens, requests }>` and
  `launcher`. `ClientConfig::new` keeps safe defaults (`None`).

### B.6 Tests for part B

**Brain (pytest, no sockets except loopback, fake model and decider)**:

- **`test_fleet_auth.py`**:
  - A missing, bad or other machine's token → 401 before upgrade, rate limit kicks in.
  - A loopback client can't claim `monster` without a token.
  - The listener refuses `0.0.0.0` and non-tailnet addresses.
  - Token hashes only in config.
- **`test_fleet_router.py`** (table-driven):
  - Explicit hints in English and Turkish, plus hint stripping.
  - A single screen; target_app match.
  - Ask on low confidence or "ask".
  - Answers by name, ordinal and "burada".
  - Ask timeout; unknown machine.
  - Busy target → `fleet_busy`.
  - The routed task uses the target's mode, not the origin's (an origin in drive with a
    target in dry-run → dry-run commands only).
- **`test_fleet_session.py`**: two fake websocket sessions on one Hub. A request on A
  runs on B: B gets `fleet.focus` then `computer.commands`; A gets `fleet.routed` and
  mirrored `say` and `task.updated` with `machine`. Nack on A stops B's task. B
  disconnecting mid-task gives `fleet_target_left` on A. A duplicate machine replaces
  the old session.
- **`test_protocol_spec.py`** keeps passing. Every new example validates; every emitted
  fleet frame in the fake session validates.

**Rust core**:

- **`clients/core/tests/fleet_fake.rs`** (MemTransport):
  - `fleet.focus` switches the display and starts frames; `active: false` stops them.
  - `open` in dry-run plans; with a launcher it calls it; without one, the new error.
  - `session.create` carries `fleet` and capability `"fleet"` only when configured.
- **`transport.rs` unit tests**:
  - `remote_addr` accepts 100.92.190.20 only with a token.
  - It rejects 192.168.x.x without `--allow-remote-brain`, rejects credentials in the
    URL, and never puts the token in an error string.
- **`spec.rs`**: the event sets match the grown arrays, and the new client payloads fit
  the spec.
- **`brain_e2e.rs`**: an added fleet case starts `fake_brain.py` with a fleet config on
  loopback, connects two fake clients `alpha` and `beta` (the token for `beta`), sends
  "on beta, click Save" from alpha, and asserts the commands ran on beta only.

**Live (after integration, monster plus brain on msi, msi in dry-run/fake only)**:

1. Brain on msi with `--fleet-listen 100.92.190.20:8767`, the no-think shim, provider
   `openai-compatible:vision`.
2. Monster runs `freefall-linux --fleet --machine monster --mode background` with real
   backends.
3. msi runs `freefall-linux --fake --fleet --machine msi --text "on monster, open Kate"`.
4. Kate opens on monster and the msi client prints relayed `say` lines.
5. Then send "type hello" with no hint: it should ask "Which screen?" or stick to
   monster, and the reply "monster" routes it.
6. Record the run logs.

---

## C. Work packages (disjoint ownership)

Each package works in its own clone of `n4-linux`. It may edit `Cargo.toml` and
`Cargo.lock` **locally** to build, but those edits are thrown away at integration; the
integrator applies the canonical block in section D. Nobody edits
`clients/linux/src/lib.rs`, `clients/linux/src/main.rs`, `clients/linux/src/display.rs`,
`clients/linux/src/proc.rs`, any `Cargo.toml` or `Cargo.lock` in a commit meant for
integration. Package code must compile against `pub mod` declarations that the
integrator adds; for local builds a package may add its own `pub mod` line to lib.rs in
an uncommitted change, or in a separate commit marked `[local-wiring, drop]`.

| Key | Owns |
|---|---|
| capture | `clients/linux/src/capture/**`, `clients/linux/tests/capture_*.rs`, `clients/linux/examples/capture_probe.rs` |
| input | `clients/linux/src/input/**`, `clients/linux/tests/input_*.rs`, `clients/linux/examples/input_probe.rs` |
| atspi | `clients/linux/src/atspi.rs`, `clients/linux/src/atspi/**`, `clients/linux/tests/atspi_*.rs`, `clients/linux/examples/atspi_probe.rs` |
| fleet | `protocol/**`, `src/freefall/**` (server, config, cli, brain/prompt.py), `tests/**` (Python), `app/Sources/FreefallCore/Protocol.swift` (event names only), `clients/core/**` (src, tests), `clients/scripts/fake_brain.py`, `docs/n4-fleet.md` (user how-to) |

The design doc itself (`docs/n4-linux-fleet-design.md`) is owned by the integrator.
Packages report deviations in their final summaries.

## D. Integration

**Canonical dependency block.** In `clients/Cargo.toml`, `[workspace.package]`, set
`rust-version = "1.87"`, then add:

```toml
[workspace.dependencies]
zbus = { version = "=5.19.0", default-features = false, features = ["async-io", "blocking-api"] }
ashpd = { version = "=0.13.13", default-features = false, features = ["async-io", "screencast", "remote_desktop"] }
pipewire = "=0.10.1"
atspi = { version = "=0.30.0", default-features = false, features = ["proxies", "connection", "zbus"] }
futures-lite = "=2.7.0"
jpeg-encoder = "=0.7.1"
libc = "=<version already in Cargo.lock>"
```

In `clients/linux/Cargo.toml`:

```toml
[target.'cfg(target_os = "linux")'.dependencies]
zbus.workspace = true
ashpd.workspace = true
pipewire.workspace = true
atspi.workspace = true
futures-lite.workspace = true
jpeg-encoder.workspace = true
libc.workspace = true
```

Then run one `cargo build --workspace` without `--locked` to update `Cargo.lock`. Review
the lock diff (one `zbus` 5.x and no zbus 6, no `image`, no `tokio`) and commit it.
After that, every build uses `--locked` again.

**Wiring in `clients/linux/src/lib.rs`**:

- `pub mod capture; pub mod input;` (`atspi`, `display` and `proc` already exist).
- Two adapters:
  - `struct KwinGeometry;` implementing `atspi::WindowGeometry` with
    `capture::kwin::target_window_rects(binding)`.
  - `struct AtspiBg(atspi::AtspiBackground);` implementing `input::BackgroundPoster`
    with `self.0.post_events(..)`.
- `pub fn real_setup(args: &runner::Args) -> Result<runner::RealSetup, String>`:
  1. `display::detect`: Wayland goes on. X11 returns the capture stub error. None
     returns an error.
  2. `binding = args.private.map(capture::find_target).transpose()?`
  3. `cap = capture::open(PortalCaptureConfig { private, token_dir, max_edge: 1568, jpeg_quality: 80, interactive: args.interactive_approval })?`
  4. `ax = atspi::connect(Box::new(KwinGeometry), Box::new(proc::ProcProbe))?`
  5. `input = input::LinuxInput::new(LinuxInputConfig { mode: args.mode, drive: (args.mode == Drive).then_some(args.input_backend.unwrap_or(DriveBackend::Portal)), token_dir, interactive }, Some(Box::new(AtspiBg(ax.background()))))?`
  6. `screen_names = cap.screen_names()`, `launcher = Some(input::launch::open_app)`.
- Keep `real_backends()` as a thin wrapper, or remove it once `main.rs` uses
  `main_with`.

**`clients/linux/src/main.rs`**: call
`runner::main_with(CLIENT_NAME, freefall_linux::real_setup)`.

**`display.rs`**: the plan names don't change. Optionally make `drive_input` report
`"uinput"` when that fallback is chosen.

**Merge order**: fleet first, because it changes core's runner and session API. Then
capture, input and atspi in any order; they touch only their own directories. Then the
wiring and the lock file. Then `make test-brain test-clients test-protocol` on msi, and
the live checks on monster from A.5 and B.6.
