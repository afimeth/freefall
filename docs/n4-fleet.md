# Fleet mode: one brain, several machines

One Freefall brain serves clients on several of your machines. You type or say a
request on any of them; the brain works out which screen it is for, runs it
there, and reports back where you are. When it can't tell, it asks
"Which screen?".

Daily use on msi and monster (units, `freefall-say`, `freefall-stop`): `docs/n4-fleet-usage.md`.
Design and rationale: `docs/n4-linux-fleet-design.md` (part B). Protocol details:
`protocol/README.md`.

## What stays the same

- `freefall serve` still listens on `127.0.0.1:8765` only, with no token. Fleet
  mode is opt-in.
- Each machine keeps its own safety: its own mode (dry-run unless you choose
  otherwise), drive consent, Private-mode binding, confirmations, and Esc twice.
  A routed task always runs with **the target machine's** mode; the machine you
  typed on can never raise it.
- The brain never sends one machine's screen to another. The routing decision is
  text-only.

## Set up

### 1. On the brain host (for example msi)

Make a token for every other machine. The token is printed **once**; only its
sha256 goes into your user config:

```
freefall fleet token monster
```

Then add the fleet section to `~/.config/freefall/config.toml` (fleet settings are
ignored in a `./freefall.toml` in the working directory):

```toml
[fleet]
machine = "msi"                    # this host's own client name (joins over loopback, no token)
listen  = "100.92.190.20:8767"     # the tailnet address; omit to keep fleet loopback-only
ask_timeout_s = 45                 # how long "Which screen?" waits for an answer
# decider = "openai-compatible:router"   # optional; default is the session decider

[fleet.tokens]                     # written by `freefall fleet token`
monster = "sha256:..."

[fleet.aliases]                    # optional spoken names
laptop = "msi"
```

Start the brain. `--fleet-listen HOST:PORT` overrides `listen`:

```
freefall serve --provider openai-compatible:vision --fleet-listen 100.92.190.20:8767
```

It prints where the fleet listener is and which machines it accepts. It refuses
to start the listener when:

- `[fleet.tokens]` is empty;
- the address is `0.0.0.0` or `::` (every interface), or a host name;
- the address is outside loopback and the tailnet ranges (`100.64.0.0/10`,
  `fd7a:115c:a1e0::/48`), unless you set `allow_any_interface = true`.

`freefall fleet list` shows the configured machines and, when the brain is
running, the connected ones with their screens.

### 2. On every other machine (for example monster)

Put the token in a file only you can read:

```
umask 077; mkdir -p ~/.config/freefall
cat > ~/.config/freefall/fleet-token     # paste the token, then Ctrl-D
```

The client refuses a token file that group or others can read. Then start the
client:

```
freefall-linux --fleet --machine monster --brain ws://100.92.190.20:8767/v1/session --mode background
```

The client keeps running: it reconnects with back-off (1, 2, 4 ... 30 s) when the
brain restarts, and sends no frames until the brain picks this machine for a task.
If the brain rejects the token it stops with exit code 3 and doesn't retry.
If the screen stream itself ends (you stopped sharing in the tray, the output went
away) it stops with exit code 1 (`capture_ended`) instead of reconnecting with a dead
capture; run it under a service manager that restarts it to reopen the capture.

### 3. On the brain host itself

Its own client joins over loopback without a token, under the name in
`[fleet] machine`:

```
freefall-linux --fleet --machine msi
```

A loopback client that claims any other name is refused unless it sends that
machine's token, so a local process can't pose as monster.

## Client flags

| Flag | Meaning |
|---|---|
| `--fleet` | Join the brain's fleet as one machine |
| `--machine NAME` | Machine name (`a-z`, `0-9`, `-`, max 32). Default: the host name, lowercased |
| `--token-file PATH` | Default `~/.config/freefall/fleet-token` (must be mode 0600) |
| `--brain URL` | `ws://HOST:PORT/v1/session`. A host other than loopback needs a token and a tailnet address |
| `--allow-remote-brain` | Allow a brain outside the tailnet ranges (still needs the token) |
| `--no-requests` | Requests typed on this machine always run here, never elsewhere |
| `--display N` | The display to capture first |
| `--interactive-approval` | Let portal consent dialogs show (off for unattended machines) |
| `--text TEXT` | Send one request, print what happens, exit when it ends |
| `--mode drive --drive-consent` | Drive mode, only on a test machine whose `~/.config/freefall/client.toml` (mode 0600) has `[client]` `allow_headless_drive = true` |

Without `--text`, every line on stdin is a request.

## Asking for a screen

The brain decides in this order:

1. **Answer to a pending "Which screen?"**: a machine or screen name
   (`monster`, `monster screen 2`, `DP-1`), an ordinal (`first`, `second`,
   `birinci`, `ikinci`) or your own screen (`here`, `this one`, `burada`, `bu`).
   An answer that doesn't match gets the question once more, then the request is
   dropped (`fleet_ask_timeout`). Nobody answering within `ask_timeout_s` also drops it.
2. **A machine named in the request**, which is then removed from the task text:
   - English: `on monster, open Kate`, `open Kate on monster`, `monster: open Kate`
   - Turkish: `monster'da Kate'i aç`, `monsterda ...`, `msi'de ...`
   - A screen too: `on monster screen 2, ...`, `on monster DP-1, ...`
   - Aliases from `[fleet.aliases]`.
   - A request that starts like an address to a machine that doesn't exist
     (`on apache, ...`) gets "I don't know a machine called apache" plus the list
     (`fleet_unknown_machine`).
3. **Only one screen** connected: that one.
4. **The one machine whose Private-mode app** is named in the request.
5. **A follow-up** within 120 s that starts with `and`, `then`, `now`, `şimdi`,
   `sonra`: the screen used last.
6. **The decider**, text only, with the screens listed. It must be at least 70 %
   sure; otherwise:
7. **It asks**: "Which screen: monster (DP-1) or msi (eDP-1)?" as a normal `say`
   (so voice and headless clients hear it) plus a `fleet.ask` for UIs.

## While a task runs on another machine

- The machine you typed on gets `routed to monster:1: ...` and then monster's
  messages, task states and errors, marked `[monster]`.
- **Esc twice where you are** stops the task on the other machine too.
- If the other machine disconnects mid-task, you get `fleet_target_left`.
- A machine runs one task at a time. A request for a busy machine gets
  `fleet_busy`; different machines can work at the same time.
- Confirmations stay on the machine that acts. A machine without a UI denies
  them, which is the safe default.
- Frames flow from the target only while it's focused, and for 10 s after the
  task in case a follow-up comes.

## MCP control

With several machines connected, MCP control requests name the machine:
`{"op": "observe", "machine": "monster"}`. Without a name, the old rule applies
(exactly one connected app). `{"op": "fleet_list"}` returns the roster.

## Security notes

- The fleet listener accepts only clients that send `Authorization: Bearer <token>`
  and `X-Freefall-Machine: <name>`. The brain checks them before the WebSocket
  upgrade and answers 401 with no detail otherwise. Five failures from one
  address within 60 s block that address for 300 s (429).
- An authenticated connection may only join as the machine its token belongs to.
- Tokens never appear in URLs, logs or error messages. The brain stores only their
  sha256. To revoke a machine, delete its line under `[fleet.tokens]` and restart
  the brain; `freefall fleet token <machine>` again replaces it.
- Traffic is plain `ws://` inside the tailnet, which WireGuard encrypts. `wss://`
  is a later step.

## Local models

With a local OpenAI-compatible server (llama.cpp, vLLM) and a thinking model,
turn thinking off or every planner turn spends `max_tokens` on reasoning and
writes no command: `model_thinking = false` in the config (or
`FREEFALL_MODEL_THINKING=0`). `decider = "structured:openai-compatible:MODEL"`
uses the same server for safety checks, `step_done` and the screen choice.

A small decider is often sure of itself and picks the machine you typed on
instead of asking. To be asked "Which screen?" whenever a request names no
machine, set `decider = "local"` under `[fleet]`.

## Drive mode with a target app (Linux)

A Private-mode frame shows the target's window even when another window covers
it, but drive input lands on whatever is in front. The Linux client refuses
drive input for a bound target unless the target's window is active
(`off_target_window`); the brain then replans, and `open "App"` brings a
running app's window forward (KWin) instead of starting a second copy.

## Known limits

- Live mode (`live.start`) is not routed; it runs on the machine that started it.
- The decider sees only the request text and the screen list, not the screens.
- The planner prompt follows the client's OS (`session.create` client name):
  a Linux client gets the Linux prompt whatever the brain host runs.
- A client refused at `session.create` (for example a wrong `--machine` over
  loopback) keeps retrying with back-off; check the brain's output.
