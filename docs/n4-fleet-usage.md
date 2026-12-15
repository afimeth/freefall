# Freefall fleet: daily use

One brain on msi plans for every machine. Each machine runs a client that shares
its screen with the brain and acts on it. Reference: `docs/n4-fleet.md`.

## What runs where

| Machine | Unit | State | Mode |
|---|---|---|---|
| msi | `freefall-brain.service` | enabled, running | plans only, never touches the screen |
| msi | `freefall-client.service` | installed, **off** | you start it |
| monster | `freefall-client.service` | enabled, running | dry-run |
| msi | `freefall-android.service` | enabled, running | dry-run for oppo, tab, mediabox (oppo may be switched to drive) |

- Brain: `~/Projects/freefall-n4/.venv/bin/freefall serve`. It listens on
  `127.0.0.1:8765` for msi's own client and on `100.92.190.20:8767` (tailnet only,
  token required) for the other machines.
- Models: n4-modeld at `http://127.0.0.1:8795/v1`, `vision` for the planner and the
  safety checks, thinking off. No cloud keys.
- Config: `~/.config/freefall/config.toml` (0600). It holds only the sha256 of each
  machine's token.
- Client: `~/.local/bin/freefall-linux`, started by `~/.local/bin/freefall-client-run`.
  Flags for each machine are in
  `~/.config/systemd/user/freefall-client.service.d/machine.conf`.

## Modes

- **dry-run** (the default): the client plans and reports and touches nothing.
- **background**: the client acts inside one app through AT-SPI and never moves the
  pointer. It needs `--private APP`, and that app must be running when the client
  starts. Without a bound app, every action is refused with `no_target_app`.
- **drive**: real pointer and keys. Only for a test machine; see `docs/n4-fleet.md`.

To change a machine's mode, edit its flags and restart the client:

```
systemctl --user edit freefall-client
#   [Service]
#   Environment="FREEFALL_CLIENT_ARGS=--machine msi --mode background --private kate --interactive-approval"
systemctl --user restart freefall-client
```

## Use msi too

```
systemctl --user start freefall-client     # until you stop it or log out
systemctl --user enable freefall-client    # optional: start it at every login
```

The first start shows KDE's screen-share dialog. Pick the screen (in Private mode,
the app's window). The approval is saved in `~/.local/state/freefall`.

For one session bound to an app, run the client in a terminal instead and type
requests into it. Stop the unit first, because only one client can be called `msi`:

```
freefall-linux --fleet --machine msi --mode background --private kate --interactive-approval
```

## Talk to it

The Linux client takes **text only**. It has no microphone or push-to-talk yet;
voice is a feature of the macOS app.

- If the client runs as a unit, send requests from any terminal on that machine:
  ```
  freefall-say "on monster, open Kate"
  ```
  It prints the client's replies for 30 s (`FREEFALL_SAY_WAIT=0` sends only).
- If the client runs in a terminal, type a line and press Enter.

## Which screen

- Name the machine and the request goes there:
  - `on monster, ...`, `... on monster`, `monster: ...`
  - `monster'da ...`
  - `on monster screen 2, ...`
  - `laptop` is an alias for msi.
- If you name no machine and only one screen is connected, it runs there.
- If you name no machine and several screens are connected, the brain asks
  "Which screen: monster (eDP-1) or msi (eDP-1)?". Answer with the same command:
  `freefall-say monster`, or `here`, `first`, `ikinci`. With no answer in 45 s,
  the request is dropped.
- A machine you name that is not connected gets "monster is not connected".
- Check what is connected (on msi):
  ```
  ~/Projects/freefall-n4/.venv/bin/freefall fleet list
  ```

## Add a machine

1. On msi, make a token. It is printed once, and only its hash is stored:
   ```
   ~/Projects/freefall-n4/.venv/bin/freefall fleet token NAME > /tmp/NAME.token
   ```
   Then restart the brain: `systemctl --user restart freefall-brain`.
2. Copy the token over, then delete the local copy:
   ```
   ssh NAME 'umask 077; mkdir -p ~/.config/freefall; cat > ~/.config/freefall/fleet-token' < /tmp/NAME.token
   shred -u /tmp/NAME.token
   ```
3. Copy the client files to the machine:
   - `clients/target/release/freefall-linux`, built with
     `cargo build --locked --release --manifest-path clients/Cargo.toml -p freefall-linux`
   - `scripts/n4/freefall-client-run` and `scripts/n4/freefall-say`

   Put all three in `~/.local/bin` there.
4. Put `scripts/n4/systemd/freefall-client.service` in `~/.config/systemd/user/`, then:
   ```
   systemctl --user edit freefall-client
   #   [Service]
   #   Environment="FREEFALL_CLIENT_ARGS=--machine NAME --brain ws://100.92.190.20:8767/v1/session --mode dry-run --interactive-approval"
   systemctl --user enable --now freefall-client
   ```
   Approve the screen-share dialog once on that machine. After that, drop
   `--interactive-approval` if nobody will be at it.

To revoke a machine, delete its line under `[fleet.tokens]` in msi's config and
restart the brain.

## Stop

- **One task, from msi:** `freefall-stop` (every machine) or `freefall-stop monster`.
- **A machine:** `systemctl --user stop freefall-client` on that machine. The task
  there ends with `fleet_target_left`.
- **Everything:**
  ```
  systemctl --user stop freefall-client freefall-brain             # msi
  ssh monster 'systemctl --user stop freefall-client'
  ```
  While the brain is down, monster's client keeps retrying every 30 s and does
  nothing else.
- **Esc twice:** not available on Linux yet. Wayland doesn't let the client see
  keys meant for other apps, and the Meta+Esc stop shortcut
  (`clients/linux/src/input/escape.rs`) is not wired into the client. Use
  `freefall-stop` or stop the unit.

## Logs

- Brain: `journalctl --user -u freefall-brain -f`
- Client (on each machine): `journalctl --user -u freefall-client -f`
- One JSONL per client session: `~/.freefall/runs/` on msi. It holds turns, the
  model's commands, timings and safety verdicts, but no screenshots.
- Models: `journalctl --user -u n4-modeld -f`

## Android devices

One process on msi, `~/.local/bin/freefall-android` (unit
`freefall-android.service`), joins the fleet once per Android device and drives
each through adb. Each device is its own fleet machine, so `on oppo, open
settings` routes to the Oppo and "which screen?" lists `oppo:phone`,
`tab:tablet` and `mediabox:tv`.

- Build and install on msi:
  ```
  cargo build --locked --release --manifest-path clients/Cargo.toml -p freefall-android
  install -m 755 clients/target/release/freefall-android ~/.local/bin/freefall-android
  cp scripts/n4/systemd/freefall-android.service ~/.config/systemd/user/
  ```
- Config: `~/.config/freefall/android.toml` (mode 0600). It has an `[android]`
  section (brain URL, adb path, scrcpy server/version, `max_edge`,
  `jpeg_quality`, `gone_after_s`) and one `[device.NAME]` section per device
  with `serial`, `screen`, `mode` (`dry-run` or `drive`), `policy`
  (`playground`, `harmless`, `nav-only` or `observe`), `token_file`, optional
  `open_allow`, `reconnect_hook`, `compose_guard_px`,
  `extra_compose_packages`, `extra_deny_labels`, and `enabled = false` to skip
  a device.
- Tokens: one per device,
  `(umask 077; ~/Projects/freefall-n4/.venv/bin/freefall fleet token NAME > ~/.config/freefall/fleet-token-NAME)`
  (mode 0600), with the hash in msi's `[fleet.tokens]`. Adding a token needs a
  brain restart (monster reconnects on its own). A `mode = "drive"` device also
  needs `[client] allow_headless_drive = true` in `~/.config/freefall/client.toml`
  (mode 0600).
- Policies are the real input limit: `observe` sends nothing, `nav-only` allows
  HOME/BACK only on the launcher with nothing playing, `harmless` allows only
  HOME/BACK and opening packages in `open_allow`, and `playground` allows all
  input subject to keyguard, compose-area, deny-label and fresh-capture checks.
  A `mode = "drive"` device with `policy = "observe"` is refused as pointless.
- Start and check:
  ```
  systemctl --user enable --now freefall-android
  freefall-android --check                  # table: adb state, policy, mode, one screencap
  freefall-android --only oppo --check
  ```
  `--check` sends no input and does not join the fleet. Use `--only NAME,NAME`
  to run a subset; `--config PATH` overrides the config path.
- Each device binds to the stand-in app `android-NAME`, which is the whole
  device screen. If a device reboots its binding changes and the supervisor
  restarts that device's session; if adb is offline for `gone_after_s` the
  machine leaves the roster and returns when adb is back.
- Exit codes: 0 on SIGTERM/SIGINT, 2 on a config/CLI error or when every device
  stopped on a config/policy refusal, 3 when every device stopped on a rejected
  token, 1 on any other all-devices-stopped failure.
- Deployed state (2026-12-15): all three devices run `mode = "dry-run"`.
  `~/.config/freefall/client.toml` has `allow_headless_drive = true`, so the
  Oppo (policy `playground`) can act after you set its `mode = "drive"` in
  `android.toml` and run `systemctl --user restart freefall-android`. The tab
  stays `harmless` and the mediabox stays `observe`.
- Talk to a device from any connected client: `freefall-say "on oppo, open
  settings"` (on monster, or on msi while `freefall-client` runs). Name the
  device: `on oppo, ...`, `on tab, ...`, `on mediabox, ...`, `oppo'da ...`.
  With no name, "Which screen?" lists them (up to 6 options).
- `open "App"` resolves the label or package (Turkish aliases such as
  `Ayarlar` included) and starts it with `cmd package resolve-activity` /
  `am start`; a request that is only "open X" runs instantly with no model
  turn. In dry-run it reports `ok` and starts nothing.
- Safety, enforced on the device side: a fresh focus read and a fresh capture
  before every tap; taps compared against every frame grabbed since the last
  batch; Enter, confirm and focus-moving keys refused in chat/compose apps and
  in the notification shade; taps refused in the bottom `compose_guard_px`
  (300) of compose screens; deny labels (send, call, buy, pay, install,
  sign out, remove account, delete, reset and their Turkish forms).
- The Oppo is currently on adb over USB as serial `495b5c9e` (`adb devices -l`
  shows `CPH1931 usb:1-8`); set `serial = "495b5c9e"` in `android.toml`, or use
  its TCP address `100.95.129.85:5555` once wireless adb is re-enabled
  (`adb connect 100.95.129.85:5555` does not bring it up now).
- Logs: `journalctl --user -u freefall-android -f`. Stop with
  `systemctl --user stop freefall-android`.

## Known limits

- n4-modeld keeps either `vision` or `brain` loaded on msi's GPU, not both. When
  another agent (for example opencode on monster) uses `brain`, each Freefall
  turn can wait 15–45 s while `vision` loads again, and safety checks fall back
  to the local rules after 2.5 s.
- The 9B vision model often repeats a correct action until it runs out of turns
  (`max_turns`), and it sometimes clicks by coordinates in background mode, where
  clicks are refused.
- The "Which screen?" question is English only.
- Android: an instant `open` takes about 5 s on the Oppo (open plus its
  safety checks); each model turn takes 7-15 s. Capture is `screencap | gzip
  -1` over adb (about 1-2 s a frame); a `uiautomator dump` takes 2-4 s, so the
  UI tree can lag a fast-changing screen. scrcpy is used only for input, is
  started on demand, and stops after 5 idle minutes.
- Android: on the 9B model, multi-step tasks (calculator arithmetic) often
  end in `max_turns` even when the result is on screen.
- Android: taps inside a focusable PopupWindow (overflow menus, spinners) are
  refused as "unknown focus"; in adb-input fallback a double tap probably lands
  as two single taps.
- Mediabox: video players (SmartTube) can show as a black frame to screencap.
