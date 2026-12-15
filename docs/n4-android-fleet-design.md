# n4-android: Android devices as fleet machines

One Rust process on msi (`clients/android`, binary `freefall-android`) joins the
Freefall fleet once per Android device and drives each device through adb and a
control-only scrcpy-server. Each device is its own fleet machine, so "on oppo, open
settings" routes to the Oppo and "which screen?" lists `oppo`, `tab` and `mediabox`.

Read first: `docs/n4-linux-fleet-design.md` (the Linux client and fleet mode),
`docs/n4-fleet.md`, `docs/n4-fleet-usage.md`, `protocol/freefall-protocol.v1.json`,
`clients/core/src/{backend,fleet,runner,session,privacy,plan}.rs`.

## 0. Facts this design rests on (checked 2026-12-15, read-only)

| | tab | mediabox | oppo |
|---|---|---|---|
| adb serial | 100.68.242.35:5555 | 100.118.43.71:5555 | 100.95.129.85:5555 |
| Model / Android / SDK | SM-T800, LineageOS 18.1 (11), 30 | HP4416-TVplus, 14, 34 | CPH1931, 10 (task text; **not checked**, device offline) |
| ABI | armeabi-v7a | armeabi-v7a | not checked |
| Screen (`wm size`, density) | 2560x1600, 320 | 1920x1080, 320 | not checked |
| `exec-out screencap -p` | ~1.15 s | 0.98-1.77 s | not measured |
| raw `screencap` | 5.3 s, 16 MB | 3.2 s, 8.3 MB | not measured |
| `exec-out uiautomator dump /dev/tty` | **10.6 s**, 43 nodes | 4.1 s, 12 nodes (works during playback) | not measured |
| Notes | root via magisk `su`; app labels are Turkish (`Ayarlar` = com.android.settings) | owner may be watching (SmartTube PlaybackActivity in front at survey time) | agents' playground; `oppo` helper's `tapel` already does element taps |

- scrcpy 5.1 is installed (`/usr/bin/scrcpy`, server at `/usr/share/scrcpy/scrcpy-server`).
  `scrcpy -s tab --list-apps` ran the server on the tab (~3 s) and left nothing behind.
- The Oppo was unreachable during the survey (tailscale offline, `adb connect` timed
  out, `oppo up` did not bring it back). Everything Oppo-specific below is unverified.
- Latency numbers are from two passes over the tailnet. Any latency claim in this doc
  is a target, to be measured in the first build step.

## 1. Shape

```
msi: freefall-android (one process, user unit freefall-android.service)
 ├─ main thread: config, signal handling, supervisor
 ├─ device thread "oppo"     -> runner-like setup -> core::fleet::run_fleet(machine=oppo,  token=fleet-token-oppo)
 │    └─ uitree worker thread (background uiautomator dumps)
 ├─ device thread "tab"      -> ... machine=tab,      token=fleet-token-tab
 └─ device thread "mediabox" -> ... machine=mediabox, token=fleet-token-mediabox
          │
          └─ ws://127.0.0.1:8765/v1/session  (msi brain, loopback, one WebSocket per device)
```

- **One connection is one machine.** `run_fleet` already reconnects with backoff
  (1 to 30 s), stops for good on a 401 and on `capture_ended`. Each device thread calls
  it with its own `runner::Args` (`fleet: true`, `machine`, `token_file`,
  `requests: false`, `mode`, `drive_consent`) and its own `RealSetup`.
- `requests: false` for every device: stdin cannot be shared between machines. Requests
  come from the other fleet members (monster, `freefall-say` on msi).
- **Tokens.** On loopback a client may claim another machine's name only with that
  machine's token (`src/freefall/server/auth.py`). Each device gets one:
  `.venv/bin/freefall fleet token oppo > ~/.config/freefall/fleet-token-oppo` (mode 0600),
  likewise for `tab` and `mediabox`. Only the hash stays in msi's `[fleet.tokens]`. The
  brain reads tokens at start, so adding them needs one brain restart, which briefly
  drops monster (it reconnects on its own). That is an ops step for whoever deploys,
  not part of the build packages.
- **No core change is needed** for v1. Two points make that work:
  - A **stand-in binding** per device (section 3), so core sends element tables and
    runs element lines.
  - The core `Launcher` is a plain `fn(&str)` pointer and cannot carry a device. The
    device thread sets a **thread-local current device** before calling `run_fleet`.
    `run_fleet`, `Client::run` and the launcher all run on that same thread, so
    `launch::open_app(name)` reads the device from the thread-local. A unit test pins
    this. Cleaner later: change core's `Launcher` to `Arc<dyn Fn(&str) -> ... + Send + Sync>`.
- `Backends` holds non-`Send` boxes, so each device thread builds its own setup inside
  the thread.

### Crate layout (`clients/android`)

```
clients/android/
  Cargo.toml              freefall-android, bin freefall-android
  src/main.rs             parse args, load config, spawn device threads, signals, exit code
  src/lib.rs              pub mods, CLIENT_NAME = "freefall-android/0.1", device_setup()
  src/config.rs           android.toml parser (small TOML subset) and validation
  src/supervisor.rs       per-device thread loop: wait for adb, setup, run_fleet, restart rules
  src/device.rs           Device, Shared state, UiNode, CachedTree, Thumb, binding, ProcessProbe, thread-local current device
  src/adb.rs              Adb runner (timeouts, connect, shell, exec-out, push, forward, focus, boot id) + AdbRunner trait
  src/testing.rs          FakeAdb (canned outputs by argument pattern) for every package's tests
  src/capture.rs          Capture impl: screencap | gzip -1 -> raw decode -> scale -> JPEG; display bounds; screen-on; thumbnails
  src/image.rs            PNG decode, box downscale, grayscale thumbnail, JPEG encode
  src/input.rs            Input impl: PlannedEvent -> taps/swipes/keys/text; safe_tap/safe_key/safe_text
  src/scrcpy.rs           control-only scrcpy-server client (start, forward, messages, stop)
  src/keys.rs             Freefall key names -> Android keycodes and meta state
  src/launch.rs           open "App": aliases, label cache, resolve-activity, am start
  src/safety.rs           policy checks (keyguard, compose guard, deny labels, nav-only, fresh capture)
  src/uitree.rs           uiautomator dump, XML -> UiNode, background worker, fingerprint match
  src/ax.rs               Accessibility impl: UiNode -> AxNode mapping, act() via fresh dump + safe_tap
  tests/*.rs, examples/*_probe.rs
scripts/n4/systemd/freefall-android.service
```

Dependencies (all pinned exactly in `clients/Cargo.toml`):

- Reused: `freefall-client-core`, `serde_json =1.0.157`, `jpeg-encoder =0.7.1`,
  `libc =0.2.191` (SIGTERM/SIGINT flag only).
- New: `png =0.18.1` (rust-version 1.73) to decode screencap output and
  `roxmltree =0.21.3` (rust-version 1.60) to parse uiautomator XML. Both are pure Rust
  and already in `~/.cargo`. The workspace minimum stays 1.87.
- Not used: `adb_client` (needs rustc 1.90), any H.264 decoder (section 4.3), `toml`
  (the config is a small subset, parsed by hand like `client.toml`), `tokio`.

The crate is a workspace member: `members = ["core", "windows", "linux", "android"]`.
It uses only std, adb and sockets, so it compiles on any OS, but it is meant for msi.

## 2. Config: `~/.config/freefall/android.toml`

The file must be mode 0600 (`runner::check_private`). Supported syntax: `[section]`,
`[device.NAME]`, `key = "string"`, `key = true|false`, `key = 123`,
`key = ["a", "b"]`, and `#` comments. Anything else is an error that names the line.

```toml
[android]
brain = "ws://127.0.0.1:8765/v1/session"
adb = "/usr/bin/adb"
scrcpy_server = "/usr/share/scrcpy/scrcpy-server"
scrcpy_version = "5.1"          # must equal the server jar's version exactly
max_edge = 1568                 # JPEG long edge, as on Linux
jpeg_quality = 80
gone_after_s = 60               # adb offline this long -> capture_ended (leave the roster)

[device.oppo]
serial = "100.95.129.85:5555"
screen = "phone"                # roster screen name: "oppo:phone"
mode = "drive"                  # dry-run | drive (drive also needs client.toml allow_headless_drive)
policy = "playground"           # playground | harmless | nav-only | observe
token_file = "~/.config/freefall/fleet-token-oppo"
reconnect_hook = ""             # optional command run (100 s timeout, at most every 5 min) when adb stays offline; unverified for `oppo up`
compose_guard_px = 300
extra_compose_packages = []
extra_deny_labels = []

[device.tab]
serial = "100.68.242.35:5555"
screen = "tablet"
mode = "drive"
policy = "harmless"
open_allow = ["com.android.settings", "com.android.calculator2", "com.android.deskclock"]
token_file = "~/.config/freefall/fleet-token-tab"

[device.mediabox]
serial = "100.118.43.71:5555"
screen = "tv"
mode = "dry-run"
policy = "observe"              # nav-only when input is wanted (HOME/BACK on the launcher only)
token_file = "~/.config/freefall/fleet-token-mediabox"
```

Validation: the machine name (section key) matches `^[a-z0-9][a-z0-9-]{0,31}$`
(`protocol::valid_machine`). Serials are unique. `mode = "drive"` with
`policy = "observe"` is refused as pointless. A device with `enabled = false` is skipped.
A `mode = "drive"` device needs `runner::headless_drive_allowed(config_path("client.toml"))`,
the same rule every headless fleet client follows. Without it that one device fails to
start and the others still run.

Command line: `freefall-android [--config PATH] [--only NAME[,NAME]] [--check]`.
`--check` loads the config, runs `adb get-state` and a single `screencap` per device,
prints a table, and exits without joining the fleet.

## 3. Binding, scope and what the brain sees

Core sends element tables (`ax.elements`) and runs `press #N` / `type #N` / `focus #N`
only when the session has a bound target (`CaptureScope::Private`). The brain accepts
`ax.elements` only from a session with a `target_app`. A phone has no window to bind
to, so each device uses a **stand-in binding** that covers the whole screen:

- `TargetBinding { pid: 0x4E34_0000 | (fnv1a(serial) & 0xFFFF), start_time: fnv1a64(boot_id) }`,
  where `boot_id` comes from `adb shell cat /proc/sys/kernel/random/boot_id`.
- `Args.private = Some(format!("android-{machine}"))`, so `target_app` is
  `android-oppo`. That string is chosen not to collide with ordinary words in
  request text: the brain's fleet router matches `target_app` as a whole word, and a
  plain `tab` would capture "open a new tab".
- `Capture::windows()` returns one `WindowInfo { owner: binding, rect: [0, 0, w, h], on_screen }`.
  `on_screen = false` while the display is off (`dumpsys power` `mWakefulness=Asleep`
  or `Dozing`), so core logs "no frame: NoTargetWindow" instead of sending black frames.
- `Frame.owner = Some(binding)` on every grab.
- `ProcessProbe::start_time(pid)` returns `Some(device.binding.start_time)` while the
  boot id that was read last matches. The capture path re-reads the boot id after every
  adb reconnect. When it changes (the device rebooted), `grab` returns
  `capture_ended: device rebooted`. `run_fleet` then returns, and the supervisor builds
  a fresh setup with the new binding (section 8). Core's `FrameGuard` would latch for
  the rest of the session anyway, so restarting the session is the only way out.
- `displays()`: one display, `id 1`, `width_pt`/`height_pt` = current device pixels
  (rotation-aware: the size of the last screencap, or `wm size` with
  `dumpsys input` `SurfaceOrientation` before the first one), `scale 1`, `origin [0, 0]`.
  Global points are device pixels. `display_bounds(1)` returns the current rotated
  size each time, so a rotation mid-session changes the region core sends in
  `media.frame.meta`.
- Modes: `background` would allow `open` only for the target app itself
  (`session::run_open`), so devices that take input run in `drive` mode with
  `--drive-consent` semantics (`Args.drive_consent = true` once `client.toml` allows
  headless drive). The device **policy** (section 6) is the real limit on what input
  may do. `dry-run` devices plan only.

**Brain changes** (small, in package D):

- `src/freefall/brain/prompt.py`: `client_os()` maps the `freefall-android` prefix to
  `"android"`, and `_platform_prompt("android")` returns a new `_ANDROID_PROMPT`.
  Without it the model gets the brain host's (Linux) prompt with ctrl shortcuts. The
  prompt says:
  - it is a touch device;
  - `click X Y` is a tap, `drag` is a swipe and `scroll` scrolls;
  - `press escape` is Back and `press home` is Home;
  - `open "App"` launches apps, and `press #N` / `type #N "text"` on elements are
    preferred over coordinates;
  - there are no ctrl/cmd shortcuts;
  - the target app `android-NAME` is the whole device.
- `src/freefall/act/keys.py`: alias `"back": "escape"`, so `press back` is accepted.
  `escape` and `home` are already in `SAFE_KEYS`.
- Tests for both in `tests/` (pytest under `.venv`).

## 4. Capture

### 4.1 v1: periodic `screencap | gzip -1` (raw decode)

- `grab(1, plan)`:
  1. `adb -s S exec-out "screencap | gzip -1"` with a 6 s timeout.
  2. Decode the gzip payload, then the raw screencap header (little-endian width,
     height, format and, on Android 10+, colorspace: 16 bytes; 12 bytes on older
     releases). Formats 1/2 are RGBA/RGBX, 3 is RGB_888, 4 is RGB_565 and 5 is
     BGRA_8888. A plain PNG or raw payload is still accepted (older output, tests).
  3. Box-downscale to `max_edge` on the long side and encode a JPEG at `jpeg_quality`.
  - Region and keep are always the full screen (the stand-in window), so no masking or
    cropping is needed. Assert that `plan.region` equals `[0, 0, w, h]`, else
    `capture_stale: display size changed` (the next frame uses the new bounds).
- From the same decoded image, store into `Shared`:
  - `size` (device px),
  - `last_thumb` (grayscale, 1/8 scale, for the fresh-capture check and the tree
    fingerprint),
  - `frame_map` (frame px to device px, `sx = w_dev / w_jpeg`),
  - `focus` (from `adb.focus()`, read right after the screencap).
- Raw `screencap` piped through `gzip -1` on the device is faster than PNG over the
  tailnet: measured on the tab at 2.04 s and 6.28 MB gzip, against about 4.75 s for the
  PNG (about 2.3x faster). Oppo over USB takes 0.71 s / 0.90 MB; the mediabox 0.98 s.
- FLAG_SECURE windows come back black. That is fine: nothing secret is sent.
- Frames are sent only while the brain has focused the machine (`fleet.focus{active}`),
  at most one per second plus one after each command batch. That is core behaviour and
  needs no change. With a ~2 s screencap on the tab, the effective rate is about one
  frame every 2.1-2.5 s.

### 4.2 Errors

| condition | error | effect |
|---|---|---|
| adb command fails while the device is `offline`/missing, for less than `gone_after_s` | `capture_stale: adb offline (SERIAL)` | session error; `run_fleet` reconnects with backoff |
| offline for `gone_after_s` or longer | `capture_ended: adb device gone (SERIAL)` | `run_fleet` returns; supervisor waits for adb, then restarts (machine leaves the roster meanwhile) |
| boot id changed | `capture_ended: device rebooted` | as above, with a fresh binding |
| screencap decode failed (gzip/raw/PNG), empty output | `capture_stale: bad screencap (...)` | reconnect |
| screen off | no error; `windows()` reports `on_screen=false` | no frame, logged |

### 4.3 Later: the scrcpy video stream (not in v1)

Freefall wants about one JPEG per second, and only while a machine is focused. The
video path would need:

- a per-device persistent stream: scrcpy-server with `video=true audio=false control=true
  video_codec=h264 max_size=1568 max_fps=2`, its own forward socket, and a reader thread;
- an H.264 decoder: `openh264` (C, built with cc) or system libav through FFI, keeping
  only the latest decoded frame and encoding it to JPEG on demand;
- encoder load on the armv7 devices (the tab encoding 2560x1600, the mediabox while
  playing video).

It pays off only if screencap latency turns out to be the bottleneck in real tasks. Plan
it as an optional `capture = "scrcpy-video"` per device after v1 has measured numbers
for the Oppo and the tab. The mediabox stays on screencap.

## 5. Input

### 5.1 Transport: control-only scrcpy-server, `adb shell input` fallback

Started lazily on the first input of a session, one server per device, owned by
`scrcpy.rs`:

```
adb -s S push /usr/share/scrcpy/scrcpy-server /data/local/tmp/scrcpy-server.jar
adb -s S shell CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / \
    com.genymobile.scrcpy.Server 5.1 scid=<8 hex digits, random, < 2^31> \
    tunnel_forward=true video=false audio=false control=true \
    send_device_meta=false send_dummy_byte=true cleanup=true power_on=false
adb -s S forward tcp:<free port> localabstract:scrcpy_<scid>
connect 127.0.0.1:<port>, read 1 dummy byte (retry connect up to 2 s while the server starts)
```

- The version argument must equal the jar's version (`5.1`). On a mismatch the server
  exits with an error, which gets surfaced as `input_unavailable: scrcpy version`.
- With no video and no virtual display, `Controller` takes raw device-pixel
  coordinates, so control works without the video stream. The touch message still
  carries the screen size: send the current rotated `Shared.size`.
- Lifecycle:
  - The server exits when the control socket closes (our process ends, or `stop()`).
  - `stop()` closes the socket, kills the `adb shell` child and runs
    `adb forward --remove tcp:<port>`.
  - Idle for 5 minutes: stop.
  - SIGTERM/SIGINT: main sets a flag; each device's `scrcpy::stop_all()` runs before exit.
  - `--check` and tests never leave a server running.
- On a broken socket: one restart attempt, then fall back to `adb shell input` for the
  rest of the session, with `observed.via` set to `adb-input`.

Control messages (big-endian; `scrcpy.rs` encodes them, with byte-exact unit tests):

| type | id | layout |
|---|---|---|
| INJECT_KEYCODE | 0 | u8 type, u8 action (0 down, 1 up), u32 keycode, u32 repeat, u32 metastate (14 bytes) |
| INJECT_TEXT | 1 | u8 type, u32 len, UTF-8 (len <= 300) |
| INJECT_TOUCH_EVENT | 2 | u8 type, u8 action (0 down, 1 up, 2 move), u64 pointer id (-2 = generic finger), i32 x, i32 y, u16 screen w, u16 screen h, u16 pressure (0xffff down/move, 0 up), u32 action_button, u32 buttons (32 bytes) |
| INJECT_SCROLL_EVENT | 3 | u8 type, i32 x, i32 y, u16 w, u16 h, i16 hscroll, i16 vscroll (fixed-point, 1.0 = 0x7fff), u32 buttons (21 bytes) |
| SET_CLIPBOARD | 9 | u8 type, u64 sequence, u8 paste (1), u32 len, UTF-8 |

INJECT_TEXT goes through the virtual keyboard's key map, so characters it cannot
produce (likely Turkish ç ş ğ ı ö ü, emoji) are dropped with only a server-side warning.
Text that is not printable ASCII therefore goes through SET_CLIPBOARD with paste=1.
That overwrites the device clipboard, which is acceptable only under the `playground`
policy, the only one that allows text.

`adb shell input` fallback:

- `input tap X Y`, `input swipe X1 Y1 X2 Y2 MS`, `input keyevent N`;
- `input text` for ASCII only, with spaces as `%s` and shell metacharacters escaped
  (a unit test covers quotes, `&`, `;`, `$`, backticks);
- non-ASCII text: refused in fallback mode (`text_unsupported`).

### 5.2 Mapping `PlannedEvent` to Android

Coordinates come from core as global points, which here are device pixels.

- `MouseMove` + `MouseDown{left}` + `MouseUp{left}` at the same point (within 10 px):
  a **tap** (touch down, touch up). If there is a move between down and up: a
  **swipe** (down, moves interpolated every 16 ms, up). `drag` lines become swipes.
- A double click: one full safety check for the pair, then two taps 80 ms apart
  as a single injected gesture (no check between them).
- `right` button: a long press (down, 600 ms, up). `middle`: refused (`unsupported_on_android`).
- `Scroll{dx, dy}`: INJECT_SCROLL_EVENT at the last pointer position, one ±1.0 step
  per notch, up to 10. Fallback: a swipe of 300 px per notch.
- `KeyDown`/`KeyUp`: `keys.rs` maps Freefall names to keycodes, with modifiers going
  into metastate:
  - letters 29-54, digits 7-16;
  - `return`/`enter` 66, `delete`/`backspace` 67, `forwarddelete` 112, `tab` 61, `space` 62;
  - **`escape` 4 (BACK)**, **`home` 3 (HOME)**;
  - arrows 19-22, `pageup` 92, `pagedown` 93, `end` 123;
  - `volumeup` 24, `volumedown` 25, `mute` 164;
  - `shift` 59 (META_SHIFT_ON), `control` 113 (META_CTRL_ON), `option`/`alt` 57
    (META_ALT_ON), `cmd` 117 (META_META_ON);
  - punctuation from the US key map;
  - an unknown name is refused (`unknown_key`).
- `Unicode{text}`: printable ASCII in chunks of up to 300 bytes through INJECT_TEXT;
  anything else through SET_CLIPBOARD paste (section 5.1).
- `Sleep{ms}`: sleep.

`Input::name()` returns `"scrcpy"`. `post` returns `scrcpy` or `adb-input`.

### 5.3 The safe entry points (shared with `ax.rs`)

`input.rs` exports these. Every input path, raw or element, goes through them:

```rust
pub fn safe_tap(dev: &Device, x: i32, y: i32, node: Option<&UiNode>) -> Result<&'static str, String>;
pub fn safe_swipe(dev: &Device, from: (i32, i32), to: (i32, i32), ms: u64) -> Result<&'static str, String>;
pub fn safe_key(dev: &Device, keycode: u32, meta: u32) -> Result<&'static str, String>;
pub fn safe_text(dev: &Device, text: &str) -> Result<&'static str, String>;
```

Each one runs `safety::check(dev, &Action)` (section 6) and then injects.

## 6. Safety rules, in code (`safety.rs`)

The owner's rule after a stale tap sent a message: capture fresh before every tap,
prefer element actions from a fresh dump, and never send, call, buy or change
accounts or settings during tests.

```rust
pub enum Action<'a> { Tap { x: i32, y: i32, node: Option<&'a UiNode> }, Swipe { .. }, Key { code: u32 }, Text { len: usize }, Open { package: &'a str } }
pub fn check(dev: &Device, a: &Action) -> Result<(), String>;
```

Checks, in order. The first failure refuses, with the error as the command result:

1. **Mode.** In `dry-run`, nothing reaches `check` (core plans only).
2. **Policy:**

   | policy | allows |
   |---|---|
   | `observe` | nothing: `policy_refused: observe-only device` |
   | `nav-only` | `Key` HOME or BACK only, and only when the front package is the device's home activity (`cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.HOME`, cached per session) and no media session is playing (`dumpsys media_session`: no `state=PlaybackState {state=3`). Everything else is refused. |
   | `harmless` | `Open` for packages in `open_allow`, and `Key` HOME/BACK. Taps, swipes and text are refused. |
   | `playground` | everything, subject to rules 3-7 |

3. **Keyguard.** Refuse anything but `Key` HOME/BACK while the lock screen shows (`dumpsys window` `mShowingLockscreen=true` / `isKeyguardShowing=true`, or `mDreamingLockscreen=true` on older builds; parsing tests use fixtures per Android version). Refuse `Open` too, since a PIN pad sits behind it. `keyguard_refused`.
4. **Open deny-list.** `Open` of dialer, messaging, contacts, wallet/pay and store-purchase activities is refused under every policy. Default packages: `com.android.dialer`, `com.google.android.dialer`, `com.samsung.android.dialer`, `com.android.contacts`, `com.android.mms`, `com.google.android.apps.messaging`, `com.samsung.android.messaging`, `com.whatsapp`, `org.telegram.messenger`, `com.coloros.mms`, `com.google.android.apps.walletnfcrel`. Add `extra_compose_packages` from the config.
5. **Compose guard and fresh focus.** `Tap`/`Swipe`, `Text` and Enter (`Key` 66 or 160) re-read `dumpsys window` fresh (`adb.focus_with_window`) before deciding; they do not trust `Shared.focus` alone. Fail closed with a `compose_guard:` error when the window shows notification-shade/StatusBar/RemoteInput focus (`adb::shade_or_remote_input_focused`), when the parsed focus is unknown or non-app (`mCurrentFocus` is `NotificationShade`, `StatusBar`, `RemoteInput`, `null`, ...), or when the package is `com.android.systemui`. HOME, BACK and other non-enter keys are not subject to this focus validation.
   - For `Tap`/`Swipe`, after the fresh focus check, when the fresh package is in the compose list (rule 4's packages plus `com.google.android.gm`, `com.instagram.android`, `com.discord`, `com.facebook.orca`, plus extras): refuse when `y >= height - compose_guard_px` (bottom 300 px by default). `compose_guard: tap in the send area of PKG`. The task text may lift this ("the task is to send"), but no protocol field carries that yet, so v1 always refuses there. Lifting it needs a later per-task flag.
   - For `Text` and Enter, the fresh focus must also equal `Shared.focus` (the focus recorded at the last sent frame); otherwise refuse `stale_target: front app changed since the frame` (`STALE_FOCUS`). Enter is additionally refused in a compose package (`compose_guard: enter in PKG`); Text is allowed in non-compose apps after these checks.
   - A same-spot double tap is one full `safety::check` (all rules) for the pair followed by a single injected gesture: down/up, 80 ms, down/up over the scrcpy socket, or one `input tap X Y; sleep 0.08; input tap X Y` shell command in adb-input fallback. There is no second dumpsys/screencap check between the two taps. `check_repeat_tap` also runs the full `check`.
6. **Deny labels.** For `Tap`, take `node` (element press), else the node under (x, y) in the latest `CachedTree` whose fingerprint matches the current screen. If that node, or its clickable ancestor, has text or content-desc matching (case- and diacritic-insensitive, whole word): `send`, `gönder`, `call`, `ara`, `buy`, `satın al`, `pay`, `öde`, `purchase`, `subscribe`, `abone ol`, `install`, `yükle`, `sign out`, `çıkış yap`, `remove account`, `hesabı kaldır`, `delete`, `sil`, `reset`, `sıfırla`, plus `extra_deny_labels`: refuse with `deny_label: "Send"`. Settings changes cannot be detected in general. The test plans (section 10) avoid them, and toggles (checkable nodes) inside `com.android.settings` are refused as a narrow rule.
7. **Fresh capture before every tap or swipe:**
   - Read `adb.focus()` fresh. If it differs from `Shared.focus` (recorded at the last sent frame), or from the focus of any frame in the per-device recent-frame ring (`capture.rs`, `RECENT_FRAME_LIMIT = 16`, recorded on every capture grab), refuse `stale_target: front app changed since the frame`. The ring is cleared at the end of each `AndroidInput::post` (`capture::clear_recent`), so only frames grabbed during the current command batch are compared; a refusal resets it to the fresh frame (`capture::reset_recent`).
   - Take a fresh `screencap | gzip -1` (raw decode, section 4.1) and build its 1/8 grayscale thumbnail. Compare it with `Shared.last_thumb` and with the thumbnail of every frame in the recent-frame ring in a 31x31-cell window around the tap point (in thumbnail cells). If the mean absolute difference is over 12/255 against any of them: `stale_target: screen changed under the tap point since the frame`. Swipes compare windows around both ends.
   - On refusal, update `Shared` from the fresh capture and reset the recent-frame ring to that fresh frame. The brain gets a new frame after the batch anyway (core sends one after each command batch).
   - This costs about one screencap per tap (0.7 s on oppo over USB, about 2 s on the tab). Phone safety wins over speed here.
   - Element presses also do this. Their fresh uiautomator dump (section 7) checks the element, and the fresh capture checks the pixels.

Rules 3-7 are pure functions over (state, fixture output) with unit tests, and every
refusal string has a test. `--check` prints each device's policy.

No input ever goes to msi: the client injects only into the devices, over adb, and
opens no window.

## 7. UI tree (`uitree.rs`, `ax.rs`)

### 7.1 Dumping

- `adb -s S exec-out uiautomator dump /dev/tty` (no file on the device). The output is
  the XML followed by `UI hierchary dumped to: /dev/tty`; strip from the last `</hierarchy>`.
- One dump at a time per device (a mutex). Timeout 20 s (the tab takes 10.6 s). Retry
  once on `ERROR: could not get idle state` (animations).
- Because a dump can take 10 s, it must not block the frame loop. A **background worker
  thread per device** dumps whenever the screen fingerprint changes:
  - The fingerprint is a 64-bit hash of (focus, last_thumb quantised to 16 levels).
  - The worker stores `CachedTree { fingerprint, focus, at, roots }` in `Shared`.
- `Accessibility::tree(target, region, frame)` returns the cached tree when its
  fingerprint equals the current one. Otherwise it waits up to 1.5 s for the worker,
  then returns an empty list. Core then sends no elements for that frame, the model
  works from pixels, and the next frame gets them. A tree is never returned for a
  screen it was not dumped from.
- `act()` always does a **fresh synchronous dump** before acting (section 7.3).

### 7.2 Mapping to `AxNode`

Rects are converted from device px to frame px with `frame / region`. Mapping by node
attributes:

| uiautomator | AxNode |
|---|---|
| `class` ends with `EditText` / `AutoCompleteTextView`, or `editable` | role `field`; `value` = text; `placeholder` = `hint` attribute when present (newer dumps), else none |
| `Button`, `ImageButton`, `*Button`, `FloatingActionButton` | `button` |
| `CheckBox`, `Switch`, `ToggleButton`, other `checkable=true` | `checkbox` |
| `RadioButton` | `radio` |
| `Spinner` | `combobox` |
| `SeekBar` | `slider` |
| class contains `Tab` (`TabView`, `TabWidget` child) | `tab` |
| clickable container whose parent is `RecyclerView`/`ListView`/`GridView` | `row`; title = first two descendant texts joined with " · " |
| other clickable container, no own text | `button`; title from descendant texts |
| `TextView` | `text` |
| `ImageView` | `image` (clickable: `button`) |
| anything else with children | `group` |

- `title` = `text`, `label` = `content-desc`, `id` = the part of `resource-id` after `:id/`.
- `enabled` = `enabled`. `secure` = `password="true"`, so neither the node nor its
  subtree is listed (core's `element_table`).
- `owner` = the stand-in binding. Nodes whose `package` is not the front package and is
  not `com.android.systemui` (status/nav bar) are dropped.
- Core caps the table at 150 elements and orders it.

### 7.3 `act(target, element, action)`

1. Fresh dump. Find the node whose mapped role/title/label/id equal the element's and
   whose frame-px rect is within 2 px. If there is none: `stale_target`.
2. `Press`: `input::safe_tap(dev, centre_x, centre_y, Some(node))`. Returns `ax-press`.
3. `Focus`: editable nodes only: `safe_tap` at the centre. Returns `ax-focus`. Others:
   `unsupported_on_android`.
4. `Insert(text)`: an editable node, not password: `safe_tap` to focus, wait 150 ms, then
   `safe_text`. Returns `ax-insert`.

Core re-reads `tree()` before `act()` (`session::run_element`). That call can return the
cache when the screen is unchanged. The fresh dump inside `act()` is the real check.

## 8. `open "App"` (`launch.rs`)

The launcher is `launch::open_app(name) -> Result<&'static str, String>`. It reads the
device from the thread-local and resolves the name in this order:

1. An exact package name (contains a `.` and `pm path PKG` succeeds).
2. An English alias table, mapping each name to candidate packages; the first one
   installed wins:
   - settings: `com.android.settings`;
   - calculator: `com.google.android.calculator`, `com.android.calculator2`,
     `com.coloros.calculator`, `com.oppo.calculator`,
     `com.sec.android.app.popupcalculator`;
   - clock: `com.google.android.deskclock`, `com.android.deskclock`,
     `com.coloros.alarmclock`;
   - notes: `com.coloros.note`, `com.google.android.keep`;
   - files: `com.google.android.documentsui`, `com.android.documentsui`,
     `com.coloros.filemanager`;
   - browser/chrome: `com.android.chrome`, `org.lineageos.jelly`;
   - camera, gallery, youtube, smarttube, play store: `com.android.vending`.
   - The table lives in `launch.rs` with tests. Turkish labels (`Ayarlar`, `Saat`,
     `Hesap Makinesi`) resolve through step 3.
3. App labels: a cache filled once per session by running scrcpy-server with
   `list_apps=true` (one-shot; parse its `- Label  package` lines, as
   `scrcpy --list-apps` prints them). Matching is case- and diacritic-insensitive:
   equal first, then starts-with, then core's `same_app` rule. Several matches give
   `ambiguous_app: A, B`; none gives `app_not_found`.
4. Launch:
   - `cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER PKG` gives the component (last line).
   - Then `am start -n COMPONENT -a android.intent.action.MAIN -c android.intent.category.LAUNCHER -f 0x10200000`.
   - When the package is already in front (`adb.focus()`), return `noop` and launch
     nothing. Otherwise return `am-start`.
   - **Never `monkey -p PKG 1`**: it injects a random event. A test greps the crate for
     `monkey`.
5. Before launching, `safety::check(dev, &Action::Open { package })` runs (policy,
   keyguard, deny-list).

## 9. Reconnect and supervision (`supervisor.rs`)

Per device thread:

```
loop {
  wait_online(dev)        // adb get-state every 2-60 s (backoff); for host:port serials `adb connect`;
                          // reconnect_hook at most every 5 min when configured
  read boot id, wm size; build Device + RealSetup (binding from boot id)
  set thread-local current device
  match run_fleet(CLIENT_NAME, &args, setup) {
    Err(AUTH_REJECTED)          => log "token rejected for NAME"; stop this device for good
    Err(e) if capture_ended(e)  => log; scrcpy::stop(dev); continue   // device gone or rebooted
    Err(e) (policy/config)      => log; stop this device for good
    Ok(())                      => continue
  }
  sleep 5 s
}
```

- Short adb drops (less than `gone_after_s`) stay inside `run_fleet`: `capture_stale`
  ends the WebSocket session, and core reconnects with its 1 to 30 s backoff.
- Long drops make the machine leave the roster, so "which screen?" does not list a dead
  phone.
- `adb.rs` never runs `adb kill-server` or `adb disconnect` for other serials: the adb
  server on msi is shared with other tools.
- Process exit codes:
  - 0 on SIGTERM/SIGINT, after `scrcpy::stop_all()` and removing our forwards;
  - 2 on a config error;
  - 3 when every device stopped on a rejected token;
  - otherwise the process keeps running while at least one device thread is alive.
- The unit is `scripts/n4/systemd/freefall-android.service`, a user unit on msi:
  - `ExecStart=%h/.local/bin/freefall-android`, `After=freefall-brain.service`;
  - `Restart=on-failure`, `RestartPreventExitStatus=2 3`;
  - no stdin pipe (`requests=false`).
  - Enabling it is a deploy step, not part of the build.

## 10. Testing

- **Unit tests** (any OS, no devices) with `testing::FakeAdb`: config parsing; message
  bytes; key mapping; event to gesture planning; every safety refusal; focus/keyguard/
  media parsers with fixtures per Android version (10, 11, 14); PNG to JPEG sizes;
  thumbnail diffs; uiautomator XML to AxNode (synthetic fixtures, no real personal
  data); app resolution order; the thread-local launcher; the no-`monkey` grep.
- **Workspace checks**: `cargo build --locked`, `cargo test --locked -p freefall-android`,
  and `cargo clippy` clean, from `clients/`.
- **Live** (msi, devices on adb). One package at a time on a device, never in parallel.
  - **oppo** (playground): `--check`; capture; tree; open Settings; open Calculator;
    type into a notes app (`type #N "hello"`); press back/home. Return to the home
    screen at the end. Blocked until the Oppo is back on adb.
  - **tab** (harmless): capture; tree; open Settings, then HOME; open Calculator, then
    HOME. No taps.
  - **mediabox** (observe): capture and tree only. Any input (HOME/BACK) only when a
    fresh capture shows the launcher with nothing playing, and only under `nav-only`.
  - **Cleanup** after every live run: devices on the home screen;
    `adb shell pgrep -f com.genymobile.scrcpy.Server` empty; `adb forward --list` holds
    none of our ports.
  - Nothing opens a window on msi, and nothing injects input on msi.
- **End-to-end** with the live brain: after tokens and a brain restart (an ops
  decision; it drops monster briefly),
  `freefall-say "which screen?"` lists `oppo:phone`, `tab:tablet` and `mediabox:tv`,
  and `freefall-say "on oppo, open settings"` routes to the Oppo.
- No Python scripts are added (owner rule: new tooling in Rust or shell). The Python
  brain changes in package D are covered by the existing pytest suite.
- Keep disks lean: delete `clients/target` at the end of each package and keep only
  the installed binary in `~/.local/bin`.

## 11. Open risks (to settle in the first build step)

- ColorOS (Oppo) may block injection from the shell user unless the developer option
  "Disable permission monitoring" is set. This affects scrcpy and `adb shell input`
  alike. Not verified.
- scrcpy-server control-only mode on the tab's armv7 Android 11: `--list-apps` ran;
  touch injection has not been tried.
- How often `uiautomator dump` fails to reach idle on the Oppo; dump time on the Oppo.
- Keyguard and screen-state strings differ between Android versions; fixtures come from
  the real devices.
- Clipboard paste for non-ASCII text needs Android 7+ (all three devices qualify).
  Whether ColorOS shows a clipboard toast is unknown.
- The model sees a whole device as `target_app android-NAME`. The Android prompt has to
  say so, or the model may refuse to leave "the app".

## 12. Work packages (disjoint files)

Each package works in its own clone of `n4-linux` and commits locally with
`-c user.name=n4-agent -c user.email=n4-agent@localhost` (no push, no PR). The shared
contract (`device.rs`, `adb.rs`, `testing.rs`, `lib.rs` mod lines) is owned by package
D. **D lands its contract commit first** (small: types, signatures, FakeAdb, empty
module files). A, B and C branch from it. Until it exists, a package may stub the
contract locally in a commit marked `[local-wiring, drop]`. Nobody but D edits
`clients/Cargo.toml`, `clients/Cargo.lock`, `clients/android/Cargo.toml`,
`clients/android/src/{lib,main,config,supervisor,device,adb,testing}.rs`.

The contract D lands first (`device.rs` / `adb.rs`):

```rust
// adb.rs
pub trait AdbRunner: Send + Sync { fn run(&self, args: &[String], timeout: Duration) -> Result<Vec<u8>, String>; }
pub struct Adb { /* bin, serial, runner: Arc<dyn AdbRunner> */ }
pub enum AdbState { Device, Offline, Unauthorized, Missing }
impl Adb {
    pub fn new(bin: &Path, serial: &str) -> Adb;
    pub fn with_runner(serial: &str, r: Arc<dyn AdbRunner>) -> Adb;
    pub fn serial(&self) -> &str;
    pub fn state(&self) -> AdbState;
    pub fn connect(&self) -> Result<(), String>;
    pub fn shell(&self, cmd: &str, timeout: Duration) -> Result<String, String>;
    pub fn exec_out(&self, cmd: &str, timeout: Duration) -> Result<Vec<u8>, String>;
    pub fn push(&self, local: &Path, remote: &str) -> Result<(), String>;
    pub fn forward(&self, port: u16, remote: &str) -> Result<(), String>;
    pub fn forward_remove(&self, port: u16) -> Result<(), String>;
    pub fn spawn_shell(&self, cmd: &str) -> Result<std::process::Child, String>;
    pub fn focus(&self) -> Result<Option<String>, String>;   // "pkg/activity"
    pub fn boot_id(&self) -> Result<String, String>;
}
pub const ADB_OFFLINE: &str = "adb_offline"; // prefix of errors caused by an unreachable device

// device.rs
pub struct Device { pub name: String, pub cfg: DeviceConfig, pub adb: Adb, pub binding: TargetBinding,
                    pub shared: Mutex<Shared>, pub boot_id: String }
pub struct Shared { pub size: (u32, u32), pub last_thumb: Option<Thumb>, pub frame_map: Option<FrameMap>,
                    pub focus: Option<String>, pub tree: Option<CachedTree>, pub offline_since: Option<Instant> }
pub struct Thumb { pub w: u32, pub h: u32, pub px: Vec<u8> }           // grayscale, 1/8 scale
pub struct FrameMap { pub dev: (u32, u32), pub frame: (u32, u32) }
pub struct UiNode { pub class: String, pub package: String, pub text: String, pub desc: String, pub res_id: String,
                    pub hint: String, pub bounds: [i32; 4], pub clickable: bool, pub enabled: bool, pub editable: bool,
                    pub password: bool, pub checkable: bool, pub children: Vec<UiNode> }  // bounds = x1,y1,x2,y2 device px
pub struct CachedTree { pub fingerprint: u64, pub focus: String, pub at: Instant, pub roots: Vec<UiNode> }
pub fn node_at(roots: &[UiNode], x: i32, y: i32) -> Option<&UiNode>;   // deepest node containing the point
pub fn fingerprint(focus: &str, thumb: &Thumb) -> u64;
pub fn set_current(dev: Arc<Device>); pub fn current() -> Option<Arc<Device>>;   // thread-local
pub struct BootProbe(pub Arc<Device>);  impl ProcessProbe for BootProbe { .. }
```

| Key | Owns | Delivers |
|---|---|---|
| **A capture** | `clients/android/src/capture.rs`, `src/image.rs`, `tests/capture_*.rs`, `examples/capture_probe.rs` | `pub struct AndroidCapture` implementing `Capture` (gzip-compressed raw screencap to JPEG, display bounds/rotation, screen-on window, Shared updates, the error table in 4.2); `image::{decode_png, decode_raw_screencap, downscale, thumb, to_jpeg}`; `pub fn fresh_thumb(dev) -> Result<Thumb, String>` for safety rule 7. Live: capture tab and mediabox (read-only), timings printed by the probe. |
| **B input + open + safety** | `src/input.rs`, `src/scrcpy.rs`, `src/keys.rs`, `src/launch.rs`, `src/safety.rs`, `tests/input_*.rs`, `tests/launch_*.rs`, `tests/safety_*.rs`, `examples/input_probe.rs` | `pub struct AndroidInput` implementing `Input`; `safe_tap/safe_swipe/safe_key/safe_text` (5.3); the scrcpy control client with lifecycle and adb-input fallback; `launch::open_app` (section 8); `safety::check` (section 6). Uses `capture::fresh_thumb` (A) behind a function signature; stub it until A lands. Live: tab open Settings/Calculator then HOME; the Oppo once it is back. Stop every server it started. |
| **C uitree + ax** | `src/uitree.rs`, `src/ax.rs`, `tests/uitree_*.rs`, `tests/ax_*.rs`, `tests/fixtures/uiautomator/*.xml`, `examples/uitree_probe.rs` | Dump, parse with roxmltree, the background worker and fingerprint matching (7.1); `pub struct AndroidAx` implementing `Accessibility` with the 7.2 mapping and 7.3 `act` through `input::safe_tap/safe_text` (B; stub until it lands). Live: tree on tab and mediabox (read-only), dump timings. |
| **D fleet/main/config + brain** | `clients/Cargo.toml`, `clients/Cargo.lock`, `clients/android/Cargo.toml`, `src/lib.rs`, `src/main.rs`, `src/config.rs`, `src/supervisor.rs`, `src/device.rs`, `src/adb.rs`, `src/testing.rs`, `tests/config_*.rs`, `tests/supervisor_*.rs`, `scripts/n4/systemd/freefall-android.service`, `docs/n4-fleet-usage.md` (Android section), `src/freefall/brain/prompt.py`, `src/freefall/act/keys.py`, `tests/` (Python, prompt/keys only) | The contract commit first; then the config parser (section 2), `device_setup()` building `RealSetup` from A/B/C, the supervisor (section 9), signals and exit codes, `--check`, the systemd unit, the brain's Android prompt and the `back` alias with pytest coverage. The final wiring of A+B+C into `device_setup` happens here after they land. |

**Merge order**:

1. D's contract commit.
2. A, B and C in any order (B and C call A's/B's functions through stubs until the real
   ones land).
3. D's wiring and lock file. One `cargo build` without `--locked` to add `png` and
   `roxmltree` to `Cargo.lock`; review the lock diff (no `image`, no `tokio`, no
   second `png`), then `--locked` again.
4. `make test-clients test-brain` on msi, the live checks in section 10, and
   `rm -rf clients/target` once `freefall-android` is installed to `~/.local/bin`.

Deploy steps that are not package work, and that need the owner's or the
orchestrator's go-ahead:

- mint the three tokens;
- add `allow_headless_drive` to msi's `client.toml` if it is not there;
- restart the brain (monster reconnects);
- enable `freefall-android.service`.
