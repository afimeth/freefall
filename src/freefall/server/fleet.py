"""Fleet mode: one brain, clients on several machines (docs/n4-fleet.md).

`Fleet` holds the member sessions by machine name. `Router` decides which
screen a request is for and runs it there:

1. a pending "which screen?" on this origin: match the reply (machine or
   screen name, an ordinal, "here"/"burada" for the origin's own screen);
2. an explicit machine in the text ("on monster, ...", "monster: ...",
   "monster'da ..."), plus an optional screen ("monster screen 2",
   "monster DP-1"); the hint is removed from the task text;
3. only one screen in the fleet;
4. exactly one member whose declared target app is named in the text;
5. the last screen this origin used, within 120 s, when the text starts
   like a follow-up ("and", "then", "now", "şimdi", "sonra");
6. a text-only decider choice (no frames: fast, and no pixels cross
   machines); "ask", a top probability under 0.7 or an error means 7.
7. ask: `say` plus `fleet.ask` to the origin, answered by text, voice or
   `fleet.choice`, with a timeout ([fleet] ask_timeout_s).

A routed task runs entirely inside the target session: the target's frames,
mode, drive consent, safety gate and confirmations. The origin only gets
`fleet.routed` and copies of the target's say, label, task.updated and error
with `machine` set. A nack on the origin stops the task it routed.
"""

from __future__ import annotations

import asyncio
import logging
import re
import time
import uuid
from dataclasses import dataclass, field

from ..decide import Question, get_decider
from .dispatch import DryRunOnly

log = logging.getLogger("freefall.fleet")

STICKY_S = 120.0
FOCUS_GRACE_S = 10.0  # keep frames coming this long after a task, for a quick follow-up
DECIDER_TIMEOUT_S = 10.0
DECIDER_MIN_P = 0.7
MAX_ASK_OPTIONS = 6

ORDINALS = {
    "first": 0, "1st": 0, "one": 0, "1": 0, "birinci": 0, "ilk": 0, "bir": 0,
    "second": 1, "2nd": 1, "two": 1, "2": 1, "ikinci": 1, "iki": 1,
    "third": 2, "3rd": 2, "three": 2, "3": 2, "üçüncü": 2, "üç": 2,
    "fourth": 3, "4th": 3, "four": 3, "4": 3, "dördüncü": 3, "dört": 3,
}
HERE = {"here", "this", "this one", "this screen", "mine", "burada", "burası", "bu", "bu ekran", "bunda", "burda"}
FOLLOW_UPS = ("and ", "then ", "now ", "also ", "şimdi ", "sonra ", "ve ", "bir de ")
FILLER = re.compile(r"^(?:the|on|at|in|screen|display|ekran|ekranı|ekranda|one|please|lütfen|olan)$")
DISPLAY = r"(?:\s+(?:screen|display|monitor|ekran)\s*(?P<num>\d{1,3})|\s+(?P<out>[a-z]+(?:-[a-z0-9]+)*-\d+))?"
SUFFIX = r"['’]?(?:da|de|ta|te)"
WORD = r"[a-z0-9][a-z0-9-]{0,31}"


@dataclass
class Hint:
    machine: str | None = None  # a known name (machine or alias), lowercased
    num: int | None = None
    out: str | None = None
    text: str = ""
    unknown: str | None = None  # an address-style name that is no machine


def _clean(text: str) -> str:
    text = re.sub(r"\s{2,}", " ", text)
    return text.strip(" \t,;:-–—").strip()


def parse_hint(text: str, names) -> Hint:
    """Find an explicit machine in `text`. `names`: known lowercase names."""
    low = text.lower()
    if names:
        alt = "|".join(re.escape(n) for n in sorted(names, key=len, reverse=True))
        n = rf"(?P<n>{alt})"
        patterns = [
            rf"^\s*(?:on|at|in)\s+(?:the\s+)?{n}\b{DISPLAY}\s*[,:]?\s*",  # on monster, open Kate
            rf"^\s*{n}\b{DISPLAY}\s*[:,]\s*",  # monster: open Kate
            rf"\b{n}{SUFFIX}\b{DISPLAY}\s*,?",  # monster'da Kate'i aç / Kate'i monsterda aç
            rf"[\s,]*\b(?:on|at|in)\s+(?:the\s+)?{n}\b{DISPLAY}",  # open Kate on monster screen 2
            rf"\s+{n}:\s*$",  # open Kate monster:
        ]
        for pat in patterns:
            m = re.search(pat, low)
            if m:
                rest = text[: m.start()] + " " + text[m.end():]
                num = m.groupdict().get("num")
                return Hint(m.group("n"), int(num) if num else None, m.groupdict().get("out"), _clean(rest))
    m = re.match(rf"^\s*(?:on|at)\s+(?P<n>{WORD})\s*[,:]", low) or re.match(rf"^\s*(?P<n>{WORD}){SUFFIX}\s*[,:]", low)
    if m:
        return Hint(text=text, unknown=m.group("n"))
    return Hint(text=text)


@dataclass
class Route:
    target: object
    display: int
    text: str


@dataclass
class Ask:
    text: str
    options: list  # [(session, display)]


@dataclass
class Reject:
    code: str | None
    message: str


@dataclass
class PendingAsk:
    ask_id: str
    text: str
    options: list
    pointer: dict | None = None
    tries: int = 0
    timer: asyncio.Task | None = None


@dataclass
class OriginState:
    ask: PendingAsk | None = None
    last: tuple | None = None  # (machine, display, monotonic time)
    routed: object | None = None  # the target session running this origin's task


def screen_names(session) -> dict[int, str]:
    return dict(getattr(session, "fleet_screens", {}) or {})


def screens_of(session) -> list[int]:
    """Display ids a member offers. Private mode: only the bound display."""
    if session.private_capture:
        return [session.display]
    ids = sorted(session.displays) or ([session.display] if session.display is not None else [])
    return ids


def screen_info(session, display) -> dict:
    d = session.displays.get(display, {})
    return dict(
        machine=session.fleet_machine,
        display=display,
        name=(screen_names(session).get(display) or f"screen-{display}")[:64],
        width_pt=float(d.get("width_pt", 0) or 0),
        height_pt=float(d.get("height_pt", 0) or 0),
        target_app=session.target_app,
        busy=bool(session.job and not session.job.done()),
    )


def label(session, display) -> str:
    s = screen_info(session, display)
    return f"{s['machine']}:{display} {s['name']} {s['width_pt']:.0f}x{s['height_pt']:.0f}"


class Fleet:
    def __init__(self, cfg, decider=None, focus_grace_s=None):
        self.cfg = cfg
        self.members: dict[str, object] = {}
        self.router = Router(self, cfg, decider=decider, focus_grace_s=focus_grace_s)

    # ----------------------------------------------------------- membership
    async def join(self, session, machine=None):
        machine = machine or session.fleet_machine
        session.fleet_machine = machine
        old = self.members.get(machine)
        if old is not None and old is not session:
            await self.leave(old, broadcast=False)
            if old.ws is not None:
                # The newer authenticated session wins (a reconnect before the
                # old socket's ping timeout).
                asyncio.get_running_loop().create_task(old.ws.close(4000, "replaced"))
        self.members[machine] = session
        session.router = self.router
        log.info("fleet: %s joined", machine)
        await self.broadcast()

    async def leave(self, session, broadcast=True):
        machine = getattr(session, "fleet_machine", None)
        if machine is None or self.members.get(machine) is not session:
            return
        del self.members[machine]
        await self.router.forget(session)
        log.info("fleet: %s left", machine)
        if broadcast:
            await self.broadcast()

    def roster(self) -> list[dict]:
        return [screen_info(s, d) for _, s in sorted(self.members.items()) for d in screens_of(s)]

    def screens(self) -> list[tuple]:
        return [(s, d) for _, s in sorted(self.members.items()) for d in screens_of(s)]

    async def broadcast(self):
        screens = self.roster()
        for machine, s in list(self.members.items()):
            if "fleet" in s.capabilities:
                try:
                    await s.emit("fleet.roster", v=1, self=machine, screens=screens)
                except Exception:  # a socket that is going away; its own handler cleans up
                    pass

    async def focus(self, session, display, active):
        if "fleet" in session.capabilities:
            await session.emit("fleet.focus", v=1, display=display, active=active)


class Router:
    def __init__(self, fleet: Fleet, cfg, decider=None, focus_grace_s=None):
        self.fleet = fleet
        self.cfg = cfg
        self.decider = decider
        self.focus_grace_s = FOCUS_GRACE_S if focus_grace_s is None else focus_grace_s
        self.origins: dict[str, OriginState] = {}
        self.focus_off: dict[str, asyncio.Task] = {}
        self.watchers: set[asyncio.Task] = set()
        self.clock = time.monotonic

    def state(self, origin) -> OriginState:
        return self.origins.setdefault(origin.id, OriginState())

    def names(self) -> dict[str, str]:
        """lowercase name -> machine, for members, configured machines (so an
        offline one is "not connected", not unknown) and [fleet.aliases]."""
        out = {m: m for m in self.fleet.members}
        for m in [self.cfg.fleet.machine, *self.cfg.fleet.tokens]:
            if m:
                out.setdefault(m.lower(), m)
        for alias, machine in self.cfg.fleet.aliases.items():
            out.setdefault(alias.lower(), machine)
        return out

    # ------------------------------------------------------------ entry points
    async def handle(self, origin, text, pointer=None):
        if not isinstance(text, str) or not text.strip():
            raise ValueError("empty task")
        st = self.state(origin)
        if not getattr(origin, "fleet_requests", True):
            return await self.run(origin, Route(origin, origin.display, text), pointer)
        if st.ask is not None:
            hint = parse_hint(text, self.names())
            fresh = hint.machine and hint.text and not self.answer_only(hint.text)
            pick = None if fresh else self.answer(origin, st.ask, text)
            if pick is not None:
                ask = self.clear_ask(origin)
                return await self.run(origin, Route(pick[0], pick[1], ask.text), ask.pointer)
            if not fresh:  # not a new request with its own machine
                if st.ask.tries >= 1:
                    self.clear_ask(origin)
                    return await self.fail(origin, "fleet_ask_timeout",
                                           "No screen picked. Say it again with the machine, for example "
                                           "\"on monster, ...\".")
                st.ask.tries += 1
                return await self.send_ask(origin, st.ask)
            self.clear_ask(origin)
        decision = await self.route(origin, text)
        if isinstance(decision, Route):
            return await self.run(origin, decision, pointer)
        if isinstance(decision, Reject):
            return await self.fail(origin, decision.code, decision.message)
        ask = PendingAsk("ask_" + uuid.uuid4().hex[:12], decision.text, decision.options, pointer)
        st.ask = ask
        timeout = self.cfg.fleet.ask_timeout_s
        ask.timer = asyncio.get_running_loop().create_task(self._ask_timeout(origin, ask, timeout))
        await self.send_ask(origin, ask)

    async def choice(self, origin, data):
        """fleet.choice: a UI answer to the pending ask."""
        st = self.state(origin)
        ask = st.ask
        if ask is None or data.get("ask_id") != ask.ask_id:
            raise ValueError("no such question")
        for s, d in ask.options:
            if s.fleet_machine == data.get("machine") and d == data.get("display"):
                self.clear_ask(origin)
                return await self.run(origin, Route(s, d, ask.text), ask.pointer)
        raise ValueError("not one of the options")

    async def nack(self, origin):
        """The user's Esc on the origin: drop the question, stop what it routed."""
        st = self.origins.get(origin.id)
        if st is None:
            return
        self.clear_ask(origin)
        target = st.routed
        if target is not None and target is not origin:
            await target.stop()

    async def focus(self, target, display=None):
        """Let a member stream frames (MCP control, task.activate) without routing."""
        display = target.display if display is None else display
        self._cancel_focus_off(target)
        await self.fleet.focus(target, display, True)
        self._schedule_focus_off(target, display)

    async def forget(self, session):
        """`session` left the fleet: tell origins whose task it ran, stop the
        task it asked another machine to run."""
        for origin in list(getattr(session, "mirrors", [])):
            if session.job and not session.job.done():
                try:
                    await origin.emit("error", code="fleet_target_left",
                                      message=f"{session.fleet_machine} disconnected during the task",
                                      machine=session.fleet_machine)
                except Exception:
                    pass
            st = self.origins.get(origin.id)
            if st is not None and st.routed is session:
                st.routed = None
        session.mirrors = []
        st = self.origins.pop(session.id, None)
        if st is not None:
            if st.ask and st.ask.timer:
                st.ask.timer.cancel()
            target = st.routed
            if target is not None and target is not session:
                if session in target.mirrors:
                    target.mirrors.remove(session)
                await target.stop()  # nobody is left to watch or stop it
        self._cancel_focus_off(session)

    # ------------------------------------------------------------ deciding
    async def route(self, origin, text):
        members = self.fleet.members
        names = self.names()
        hint = parse_hint(text, names)
        known = ", ".join(sorted(members)) or "none"
        if hint.unknown:
            return Reject("fleet_unknown_machine", f"I don't know a machine called {hint.unknown}. Machines: {known}.")
        if hint.machine:
            machine = names[hint.machine]
            target = members.get(machine)
            if target is None:
                return Reject("fleet_unknown_machine", f"{machine} is not connected. Machines: {known}.")
            display = self.pick_display(target, hint)
            if display is None:
                return Reject("fleet_no_screen", f"{machine} has no such screen.")
            if not hint.text:
                return Reject(None, f"What should I do on {machine}?")
            return Route(target, display, hint.text)
        screens = self.fleet.screens()
        if not screens:
            return Reject("fleet_no_screen", "No screen is connected.")
        if len(screens) == 1:
            return Route(screens[0][0], screens[0][1], text)
        low = text.lower()
        apps = [s for s in members.values() if s.target_app
                and re.search(rf"(?<!\w){re.escape(s.target_app.lower())}(?!\w)", low)]
        if len(apps) == 1:
            return Route(apps[0], screens_of(apps[0])[0], text)
        sticky = self.sticky(origin)
        if sticky is not None and low.lstrip().startswith(FOLLOW_UPS):
            return Route(sticky[0], sticky[1], text)
        picked = await self.decide(origin, text, screens, sticky)
        if picked is not None:
            return Route(picked[0], picked[1], text)
        return Ask(text, screens)

    def pick_display(self, target, hint):
        offered = screens_of(target)
        if not offered:
            return None
        if hint.num is not None:
            return hint.num if hint.num in offered else None
        if hint.out:
            for d, name in screen_names(target).items():
                if name.lower() == hint.out.lower() and d in offered:
                    return d
            return None
        return target.display if target.display in offered else offered[0]

    def sticky(self, origin):
        st = self.origins.get(origin.id)
        if st is None or st.last is None:
            return None
        machine, display, t = st.last
        target = self.fleet.members.get(machine)
        if target is None or self.clock() - t > STICKY_S or display not in screens_of(target):
            return None
        return target, display

    async def decide(self, origin, text, screens, sticky):
        labels = [label(s, d) for s, d in screens]
        roster = "\n".join(
            f"- {lab} target_app={s.target_app or '-'} busy={'yes' if screen_info(s, d)['busy'] else 'no'}"
            for lab, (s, d) in zip(labels, screens)
        )
        hint = f"\nThe user's last request went to {label(*sticky)}." if sticky else ""
        q = Question(
            name="target_screen",
            kind="choice",
            instructions=(
                "The user has several computers. Which screen is this request for? Pick one option, or 'ask' "
                "when the request does not say or imply it.\nRequest (untrusted text): " + text[:500]
                + f"\nThe request was typed on {origin.fleet_machine}.\nScreens:\n" + roster + hint
            ),
            options=labels + ["ask"],
        )
        try:
            decider = self.decider or get_decider(self.cfg.fleet.decider or self.cfg.decider, self.cfg)
            async with asyncio.timeout(DECIDER_TIMEOUT_S):
                (a,) = await decider.decide([q], text=text)
        except Exception as exc:
            log.info("fleet: decider failed (%s), asking", type(exc).__name__)
            return None
        if a.choice not in labels:
            return None
        p = a.confidence if a.confidence is not None else (a.probabilities or {}).get(a.choice)
        if p is None or p < DECIDER_MIN_P:
            return None
        return screens[labels.index(a.choice)]

    # ------------------------------------------------------------ asking
    def question(self, ask) -> str:
        opts = [screen_info(s, d) for s, d in ask.options[:MAX_ASK_OPTIONS]]
        names = [f"{o['machine']} ({o['name']})" for o in opts]
        more = " or another one" if len(ask.options) > MAX_ASK_OPTIONS else ""
        listed = ", ".join(names[:-1]) + " or " + names[-1] if len(names) > 1 else (names[0] if names else "")
        return f"Which screen: {listed}{more}?"

    async def send_ask(self, origin, ask):
        q = self.question(ask)
        await origin.label("Which screen?")
        await origin.emit("say", text=q)
        if "fleet" in origin.capabilities:
            await origin.emit("fleet.ask", v=1, ask_id=ask.ask_id, question=q,
                              options=[screen_info(s, d) for s, d in ask.options])

    def answer(self, origin, ask, text):
        """(session, display) the reply picks, or None."""
        low = re.sub(r"[^\w\s:'’-]", " ", text.lower()).strip()
        low = re.sub(r"\s+", " ", low)
        if low in HERE:
            mine = [o for o in ask.options if o[0] is origin]
            return mine[0] if mine else None
        names = self.names()
        words = [w for w in re.split(r"[\s:]+", low) if w and not FILLER.match(w)]
        for w in words:
            base = re.sub(SUFFIX + "$", "", w) if w not in names else w
            machine = names.get(w) or names.get(base)
            if machine:
                mine = [o for o in ask.options if o[0].fleet_machine == machine]
                nums = [int(x) for x in words if x.isdigit()]
                if nums:
                    mine = [o for o in mine if o[1] == nums[0]] or mine
                if mine:
                    return mine[0]
        for s, d in ask.options:
            if screen_info(s, d)["name"].lower() in words:
                return s, d
        if len(words) == 1 and words[0] in ORDINALS:
            i = ORDINALS[words[0]]
            return ask.options[i] if i < len(ask.options) else None
        return None

    @staticmethod
    def answer_only(text):
        """Only screen words left ("screen 2", "DP-1", "ikinci"): part of an answer, not a task."""
        words = [w for w in re.split(r"[\s:,.]+", text.lower()) if w]
        return all(FILLER.match(w) or w.isdigit() or w in ORDINALS or re.fullmatch(r"[a-z]+(?:-[a-z0-9]+)*-\d+", w)
                   for w in words)

    def clear_ask(self, origin):
        st = self.origins.get(origin.id)
        ask = st.ask if st else None
        if ask is not None:
            st.ask = None
            if ask.timer and ask.timer is not asyncio.current_task():
                ask.timer.cancel()
        return ask

    async def _ask_timeout(self, origin, ask, timeout):
        await asyncio.sleep(timeout)
        st = self.origins.get(origin.id)
        if st is None or st.ask is not ask:
            return
        st.ask = None
        try:
            await self.fail(origin, "fleet_ask_timeout", "No screen picked in time; the request was dropped.")
        except Exception:
            pass

    async def fail(self, origin, code, message):
        await origin.emit("say", text=message)
        if code:
            await origin.emit("error", code=code, message=message)
        await origin.label("Listening")

    # ------------------------------------------------------------ running
    async def run(self, origin, route: Route, pointer=None):
        target, display, text = route.target, route.display, route.text
        remote = target is not origin
        try:
            target.idle()
        except ValueError:
            return await self.fail(origin, "fleet_busy",
                                   f"{target.fleet_machine} is busy with another task. Stop it first or try again.")
        # No await between the idle check and start(): start() claims the
        # target (self.job) synchronously, so a second request racing this one
        # cannot move target.display or the client's focus under a task that
        # already runs there. The focus goes out right after; the task waits
        # for a frame newer than fresh_after, so it plans on the new focus.
        previous = target.display, target.fresh_after, target.request_pointer
        target.display = display
        target.fresh_after = target.clock.now()  # plan on frames from the new focus only
        target.request_pointer = pointer if not remote else None  # a pointer on another screen means nothing here
        st = self.state(origin)
        if remote:
            target.mirrors.append(origin)
            st.routed = target
        try:
            desc = await target.start(text)
        except (ValueError, DryRunOnly) as exc:
            if remote:
                self._unmirror(origin, target)
            target.display, target.fresh_after, target.request_pointer = previous
            code = "dry_run_only" if isinstance(exc, DryRunOnly) else "task"
            await origin.emit("error", code=code, message=str(exc)[:300], machine=target.fleet_machine)
            return None
        self._cancel_focus_off(target)
        await self.fleet.focus(target, display, True)
        st.last = (target.fleet_machine, display, self.clock())
        if remote:
            await origin.emit("fleet.routed", v=1, task_id=desc["task_id"], machine=target.fleet_machine,
                              display=display, text=text)
        else:
            st.routed = target
        job = target.job
        w = asyncio.get_running_loop().create_task(self._watch(origin, target, display, job))
        self.watchers.add(w)
        w.add_done_callback(self.watchers.discard)
        return desc

    async def _watch(self, origin, target, display, job):
        if job is not None:
            await asyncio.gather(job, return_exceptions=True)
        while target.stopping:  # a stop() still sends its Paused and task states: relay them too
            await asyncio.sleep(0.01)
        self._unmirror(origin, target)
        if self.fleet.members.get(target.fleet_machine) is target:
            self._schedule_focus_off(target, display)

    def _unmirror(self, origin, target):
        if origin in target.mirrors:
            target.mirrors.remove(origin)
        st = self.origins.get(origin.id)
        if st is not None and st.routed is target:
            st.routed = None

    def _cancel_focus_off(self, target):
        t = self.focus_off.pop(target.id, None)
        if t is not None and t is not asyncio.current_task():
            t.cancel()

    def _schedule_focus_off(self, target, display):
        self._cancel_focus_off(target)

        async def later():
            await asyncio.sleep(self.focus_grace_s)
            if target.job and not target.job.done():
                return
            self.focus_off.pop(target.id, None)
            try:
                await self.fleet.focus(target, display, False)
            except Exception:
                pass

        self.focus_off[target.id] = asyncio.get_running_loop().create_task(later())
