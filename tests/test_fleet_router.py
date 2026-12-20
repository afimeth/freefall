"""Fleet routing (server/fleet.py): which screen a request is for. Fake
model and decider, in-memory sessions, no sockets."""

import asyncio
import json
from io import BytesIO

import pytest
from PIL import Image

from freefall.config import Config, FleetConfig
from freefall.decide.base import Answer
from freefall.server.fleet import Ask, Fleet, Reject, Route, parse_hint
from freefall.server.session import HEADER, Session


class FakeWS:
    def __init__(self):
        self.text = []
        self.queue = asyncio.Queue()
        self.closed = None

    async def send(self, msg):
        if isinstance(msg, str):
            ev = json.loads(msg)
            self.text.append(ev)
            await self.queue.put(ev)

    async def close(self, code=1000, reason=""):
        self.closed = (code, reason)

    def kinds(self):
        return [e["type"] for e in self.text]

    def of(self, kind):
        return [e["data"] for e in self.text if e["type"] == kind]


class StubDecider:
    name = "stub"

    def __init__(self, choice=None, p=None, fail=False):
        self.choice, self.p, self.fail = choice, p, fail
        self.calls = []

    async def decide(self, questions, *, text="", images=(), state=None):
        self.calls.append((questions, text, len(images)))
        if self.fail:
            raise RuntimeError("no model")
        q = questions[0]
        choice = next((o for o in q.options if self.choice and o.startswith(self.choice)), q.options[-1])
        a = Answer(q.name, q.kind, choice=choice, backend=self.name)
        if self.p is not None:
            a.probabilities = {o: (self.p if o == choice else (1 - self.p) / (len(q.options) - 1)) for o in q.options}
        return [a]


def config(**fleet):
    return Config(provider="fake:demo", decider="fake", stt="fake:search", max_seconds=10, drive_allowed=True,
                  fleet=FleetConfig(machine="msi", **fleet))


def jpeg():
    buf = BytesIO()
    Image.new("RGB", (128, 96), "white").save(buf, "JPEG")
    return buf.getvalue()


async def member(fl, machine, screens=((1, "eDP-1", 1920, 1200),), target_app=None, mode="dry-run", modes=None):
    ws = FakeWS()
    s = Session(fl.cfg, ws)
    data = {
        "client": "test/0", "mode": mode, "modes": modes or ["dry-run", mode],
        "displays": [{"id": d, "width_pt": w, "height_pt": h, "scale": 1, "origin": [0, 0]} for d, _, w, h in screens],
        "capabilities": ["fleet"],
        "fleet": {"v": 1, "machine": machine, "screens": [{"display": d, "name": n} for d, n, _, _ in screens]},
    }
    if mode == "drive":
        data["drive_consent"] = True
    if target_app:
        data["target_app"] = target_app
    await s.create(data)
    await fl.join(s)
    return s


async def fleet3(decider=None, **fleet):
    fl = Fleet(config(**fleet), decider=decider or StubDecider(), focus_grace_s=0)
    msi = await member(fl, "msi")
    monster = await member(fl, "monster", screens=((1, "DP-1", 2560, 1440), (2, "HDMI-A-1", 1920, 1080)))
    berivan = await member(fl, "berivan", screens=((1, "HDMI-1", 1920, 1080),), target_app="Kate")
    return fl, msi, monster, berivan


def run(coro):
    return asyncio.run(coro)


# ------------------------------------------------------------------ explicit hints
NAMES = {"msi", "monster", "berivan", "laptop"}


@pytest.mark.parametrize("text,machine,num,out,rest", [
    ("on monster, open Kate", "monster", None, None, "open Kate"),
    ("On Monster open Kate", "monster", None, None, "open Kate"),
    ("at msi: type hello", "msi", None, None, "type hello"),
    ("monster: open Kate", "monster", None, None, "open Kate"),
    ("open Kate on monster", "monster", None, None, "open Kate"),
    ("open Kate on monster screen 2", "monster", 2, None, "open Kate"),
    ("on monster DP-1, open Kate", "monster", None, "dp-1", "open Kate"),
    ("open Kate monster:", "monster", None, None, "open Kate"),
    ("monster'da Kate'i aç", "monster", None, None, "Kate'i aç"),
    ("monsterda Kate'i aç", "monster", None, None, "Kate'i aç"),
    ("msi'de terminali aç", "msi", None, None, "terminali aç"),
    ("msi'da firefox aç", "msi", None, None, "firefox aç"),
    ("Kate'i monster’da aç", "monster", None, None, "Kate'i aç"),
    ("on laptop, open Files", "laptop", None, None, "open Files"),
    ("open Kate", None, None, None, "open Kate"),
    ("open the monsters folder", None, None, None, "open the monsters folder"),
])
def test_explicit_hints_in_english_and_turkish_are_stripped(text, machine, num, out, rest):
    h = parse_hint(text, NAMES)
    assert (h.machine, h.num, h.out, h.text) == (machine, num, out, rest)


def test_route_table():
    async def go():
        fl, msi, monster, berivan = await fleet3(aliases={"laptop": "msi"})
        r = fl.router
        cases = [
            ("on monster, open Kate", monster, 1, "open Kate"),
            ("on monster screen 2, open Kate", monster, 2, "open Kate"),
            ("on monster HDMI-A-1, open Kate", monster, 2, "open Kate"),
            ("monster'da Kate'i aç", monster, 1, "Kate'i aç"),
            ("on laptop, open Files", msi, 1, "open Files"),
            ("save the file in Kate", berivan, 1, "save the file in Kate"),  # the one declared target_app
        ]
        for text, target, display, rest in cases:
            d = await r.route(msi, text)
            assert isinstance(d, Route), (text, d)
            assert (d.target, d.display, d.text) == (target, display, rest), text
        bad = await r.route(msi, "on monster screen 7, open Kate")
        assert isinstance(bad, Reject) and bad.code == "fleet_no_screen"
        unknown = await r.route(msi, "on apache, open Kate")
        assert isinstance(unknown, Reject) and unknown.code == "fleet_unknown_machine"
        assert "berivan, monster, msi" in unknown.message
        assert isinstance(await r.route(msi, "open Firefox"), Ask)  # the default stub says "ask"
    run(go())


def test_configured_machine_that_is_offline_is_not_unknown():
    async def go():
        fl = Fleet(config(tokens={"apache": "sha256:" + "0" * 64}), decider=StubDecider(fail=True), focus_grace_s=0)
        msi = await member(fl, "msi")
        await member(fl, "monster")
        d = await fl.router.route(msi, "on apache, open Kate")
        assert isinstance(d, Reject) and d.code == "fleet_unknown_machine"
        assert d.message.startswith("apache is not connected")
    run(go())


def test_single_screen_needs_no_question():
    async def go():
        fl = Fleet(config(), decider=StubDecider(fail=True), focus_grace_s=0)
        msi = await member(fl, "msi")
        d = await fl.router.route(msi, "open Kate")
        assert isinstance(d, Route) and d.target is msi and d.display == 1
        alone = Fleet(config(), focus_grace_s=0)
        monster = await member(alone, "monster", screens=((1, "DP-1", 2560, 1440),))
        assert (await alone.router.route(monster, "type hello")).target is monster
    run(go())


def test_sticky_follow_up_and_decider_confidence():
    async def go():
        dec = StubDecider("monster:1", p=0.9)
        fl, msi, monster, berivan = await fleet3(decider=dec)
        r = fl.router
        d = await r.route(msi, "open a terminal")  # decider, confident
        assert isinstance(d, Route) and d.target is monster and d.display == 1
        q = dec.calls[-1][0][0]
        assert q.name == "target_screen" and q.kind == "choice" and q.options[-1] == "ask"
        assert "monster:2 HDMI-A-1 1920x1080" in q.options and dec.calls[-1][2] == 0  # text only, no frames
        dec.p = 0.5  # low confidence: ask
        assert isinstance(await r.route(msi, "open a terminal"), Ask)
        dec.p = None  # no probability reported: ask
        assert isinstance(await r.route(msi, "open a terminal"), Ask)
        dec.fail = True
        assert isinstance(await r.route(msi, "open a terminal"), Ask)
        # Sticky: the last route of this origin, for a follow-up.
        r.state(msi).last = ("monster", 2, r.clock())
        d = await r.route(msi, "then press ctrl+s")
        assert isinstance(d, Route) and (d.target, d.display) == (monster, 2)
        d = await r.route(msi, "şimdi kaydet")
        assert isinstance(d, Route) and d.target is monster
        assert isinstance(await r.route(msi, "open a terminal"), Ask)  # not a follow-up: still asks
        dec.fail, dec.choice, dec.p = False, "ask", 0.95
        await r.route(msi, "type more")
        assert "last request went to monster:2" in dec.calls[-1][0][0].instructions
        r.state(msi).last = ("monster", 2, r.clock() - 121)
        assert isinstance(await r.route(msi, "then press ctrl+s"), Ask)  # sticky expired
    run(go())


# ------------------------------------------------------------------ asking
@pytest.mark.parametrize("answer,machine,display", [
    ("monster", "monster", 1),
    ("monster screen 2", "monster", 2),
    ("monster'da", "monster", 1),
    ("HDMI-A-1", "monster", 2),
    ("the first one", "berivan", 1),
    ("ikinci", "monster", 1),
    ("burada", "msi", 1),
    ("here", "msi", 1),
    ("bu", "msi", 1),
])
def test_answers_by_name_ordinal_or_here(answer, machine, display):
    async def go():
        fl, msi, monster, berivan = await fleet3()
        started = []

        async def start(self, text, **kw):
            started.append((self.fleet_machine, self.display, text))
            raise ValueError("stop here")

        for s in (msi, monster, berivan):
            s.start = start.__get__(s)
        await fl.router.handle(msi, "type hello world")
        ask = msi.ws.of("fleet.ask")[-1]
        assert ask["question"].startswith("Which screen:") and len(ask["options"]) == 4
        assert any(d["text"] == ask["question"] for d in msi.ws.of("say"))  # headless clients hear it too
        await fl.router.handle(msi, answer)
        assert started == [(machine, display, "type hello world")]
        assert fl.router.state(msi).ask is None
    run(go())


def test_fleet_choice_unmatched_reply_and_timeout():
    async def go():
        fl, msi, monster, berivan = await fleet3(ask_timeout_s=0.2)
        started = []

        async def start(self, text, **kw):
            started.append((self.fleet_machine, self.display, text))
            raise ValueError("stop here")

        for s in (msi, monster, berivan):
            s.start = start.__get__(s)
        await fl.router.handle(msi, "type hello")
        ask = msi.ws.of("fleet.ask")[-1]
        with pytest.raises(ValueError):
            await fl.router.choice(msi, {"ask_id": "nope", "machine": "monster", "display": 1})
        await fl.router.choice(msi, {"ask_id": ask["ask_id"], "machine": "monster", "display": 2})
        assert started[-1] == ("monster", 2, "type hello")
        # An unmatched reply asks once more, then gives up.
        await fl.router.handle(msi, "type hello")
        await fl.router.handle(msi, "banana")
        assert len(msi.ws.of("fleet.ask")) == 3
        await fl.router.handle(msi, "banana")
        assert msi.ws.of("error")[-1]["code"] == "fleet_ask_timeout"
        # A reply that is a new request with its own machine replaces the question.
        await fl.router.handle(msi, "type hello")
        await fl.router.handle(msi, "on berivan, open Kate")
        assert started[-1] == ("berivan", 1, "open Kate")
        # Nobody answers in time.
        await fl.router.handle(msi, "type hello")
        await asyncio.sleep(0.4)
        assert msi.ws.of("error")[-1]["code"] == "fleet_ask_timeout"
        assert fl.router.state(msi).ask is None
    run(go())


def test_unknown_machine_says_which_exist():
    async def go():
        fl, msi, monster, berivan = await fleet3()
        await fl.router.handle(msi, "on apache, open Kate")
        assert msi.ws.of("error")[-1]["code"] == "fleet_unknown_machine"
        assert "monster" in msi.ws.of("say")[-1]["text"]
        assert not monster.ws.of("fleet.focus")
    run(go())


# ------------------------------------------------------------------ running
async def serve_target(s, frames=True):
    """Answer like a dry-run client: a frame after each focus, acks for commands."""
    seq = 0
    while True:
        ev = await s.ws.queue.get()
        if ev["type"] == "fleet.focus" and ev["data"]["active"] and frames:
            seq += 1
            await asyncio.sleep(0.01)
            s.media(HEADER.pack(1, 0.5, seq) + jpeg())
        elif ev["type"] == "computer.commands":
            results = [dict(cmd_id=c["cmd_id"], ok=True, at=1.0, observed={"via": c["mode"]}) for c in ev["data"]["cmds"]]
            await s.receive(json.dumps({"type": "computer.command.results", "data": {"results": results}}))


def test_busy_target_gives_fleet_busy():
    async def go():
        fl, msi, monster, berivan = await fleet3()
        monster.job = asyncio.get_running_loop().create_future()  # a task is running there
        await fl.router.handle(msi, "on monster, open Kate")
        assert msi.ws.of("error")[-1]["code"] == "fleet_busy"
        assert not monster.ws.of("fleet.focus")
        assert fl.roster()[1]["busy"] is True
        monster.job.cancel()
    run(go())


def test_drive_origin_routed_to_dry_run_target_sends_dry_run_only():
    async def go():
        fl = Fleet(config(), decider=StubDecider(), focus_grace_s=0)
        msi = await member(fl, "msi", mode="drive", modes=["dry-run", "drive"])
        monster = await member(fl, "monster", screens=((1, "DP-1", 2560, 1440),))
        assert msi.mode == "drive" and monster.mode == "dry-run"
        server = asyncio.create_task(serve_target(monster))
        desc = await fl.router.handle(msi, "on monster, show me a dry run")
        assert desc["title"] == "show me a dry run"
        await asyncio.wait_for(monster.job, 10)
        await asyncio.sleep(0.05)
        server.cancel()
        cmds = [c for d in monster.ws.of("computer.commands") for c in d["cmds"]]
        assert cmds and all(c["mode"] == "dry-run" for c in cmds)
        assert not msi.ws.of("computer.commands")
        assert monster.ws.kinds().index("fleet.focus") < monster.ws.kinds().index("computer.commands")
        assert msi.ws.of("fleet.routed")[0] == {"v": 1, "task_id": desc["task_id"], "machine": "monster",
                                                 "display": 1, "text": "show me a dry run"}
        mirrored = [e for e in msi.ws.text if e["data"].get("machine") == "monster"]
        assert {"say", "task.updated", "computer.label.updated"} <= {e["type"] for e in mirrored}
        assert not [e for e in monster.ws.text if "machine" in e["data"] and e["type"] != "fleet.roster"]
        # The planner hears which screen it is on, and nothing else about the fleet.
        hints = monster.brain().hints
        assert "Screen: monster:1 (DP-1, 2560x1440). Other screens exist; act only on this one." in hints
        await asyncio.sleep(0.05)
        assert monster.ws.of("fleet.focus")[-1] == {"v": 1, "display": 1, "active": False}
    run(go())


def test_requests_false_runs_only_on_its_own_machine():
    async def go():
        fl, msi, monster, berivan = await fleet3()
        msi.fleet_requests = False
        started = []

        async def start(self, text, **kw):
            started.append(self.fleet_machine)
            raise ValueError("stop")

        msi.start = start.__get__(msi)
        await fl.router.handle(msi, "on monster, open Kate")
        assert started == ["msi"]
    run(go())


def test_racing_requests_cannot_move_a_running_task_to_another_screen():
    """Two origins route to one target at the same moment: the second gets
    fleet_busy and neither the target's display nor its client focus moves
    under the task that won."""
    async def go():
        fl, msi, monster, berivan = await fleet3()
        send = monster.ws.send

        async def slow_send(msg):  # a real socket yields on send
            await asyncio.sleep(0)
            await send(msg)

        monster.ws.send = slow_send
        first = asyncio.create_task(fl.router.handle(msi, "on monster screen 1, open Kate"))
        second = asyncio.create_task(fl.router.handle(berivan, "on monster screen 2, open Files"))
        await asyncio.gather(first, second)
        assert monster.job is not None and not monster.job.done()
        assert monster.display == 1
        focus = monster.ws.of("fleet.focus")
        assert focus == [{"v": 1, "display": 1, "active": True}], focus
        assert berivan.ws.of("error")[-1]["code"] == "fleet_busy"
        monster.job.cancel()
        await asyncio.gather(monster.job, return_exceptions=True)
    run(go())


def test_ask_question_lists_five_screens_without_another_one():
    async def go():
        fl = Fleet(config(), decider=StubDecider(), focus_grace_s=0)
        oppo = await member(
            fl,
            "oppo",
            screens=(
                (1, "a", 1080, 2400),
                (2, "b", 1080, 2400),
                (3, "c", 1080, 2400),
                (4, "d", 1080, 2400),
                (5, "tab", 2560, 1600),
            ),
        )
        ask = Ask("open Settings", [(oppo, d) for d in range(1, 6)])
        q = fl.router.question(ask)
        assert "oppo (tab)" in q and "another one" not in q
        assert "oppo (d)" in q

    run(go())
