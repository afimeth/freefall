"""The planner prompt for the Android fleet client (freefall-android)."""
import asyncio

from freefall.brain.prompt import client_os, system_prompt


def test_client_os_maps_freefall_android_to_android():
    assert client_os("freefall-android/0.1") == "android"
    assert client_os("FREEFALL-ANDROID/0.2") == "android"
    assert client_os("freefall-linux/0.1") == "linux"
    assert client_os("freefall-windows/0.1") == "windows"
    assert client_os("Freefall.app/0.2") == "mac"


def test_android_prompt_describes_touch_controls_and_the_whole_device():
    text = system_prompt(os="android")
    assert "Android touch device" in text
    assert "touch device" in text
    assert "click X Y is a tap" in text
    assert "drag" in text and "swipe" in text
    assert "scroll" in text
    assert "press escape is Back" in text
    assert "press home is Home" in text
    assert 'open "App Name"' in text
    assert "press #N" in text
    assert 'type #N "text"' in text
    assert "frame pixels" in text
    assert "Never use a 0-1000 grid and never rescale" in text
    assert "no ctrl or cmd" in text
    assert "android-<machine> is the whole device" in text
    assert "press ctrl+l" not in text
    assert "press cmd+" not in text
    assert "Spotlight" not in text
    for gone in (
        "move X Y",
        "right|middle",
        "double X Y",
        "hold KEY",
        "hold mouse",
        "or open a folder",
        "android-NAME",
    ):
        assert gone not in text, gone


def test_android_prompt_wins_over_the_brain_host_os(monkeypatch):
    from types import SimpleNamespace

    from freefall import platforms

    monkeypatch.setattr(platforms, "sys", SimpleNamespace(platform="darwin"))
    assert "Android touch device" in system_prompt(os="android")
    assert "macOS" not in system_prompt(os="android")
    assert "operates a Linux computer" in system_prompt(os="linux")


def test_session_create_records_client_os_android():
    from freefall.config import Config
    from freefall.server.session import Session

    async def run():
        s = Session(Config())
        emitted = []

        async def emit(kind, **kw):
            emitted.append(kind)

        s.emit = emit
        await s.create({"client": "freefall-android/0.1", "modes": ["dry-run"], "displays": []})
        s.tasks.close()
        return s.client_os, emitted

    os_name, emitted = asyncio.run(run())
    assert os_name == "android"
    assert "session.created" in emitted


def test_android_prompt_uses_the_grid_note_only_when_the_provider_writes_on_the_grid():
    pixels = system_prompt(os="android")
    grid = system_prompt("norm1000", os="android")
    assert "frame pixels" in pixels and "never rescale" in pixels
    assert "0-1000 grid over the attached screenshot" in grid
    assert "never rescale" not in grid


def _run_portrait(script, elements=None, **cfg):
    import asyncio

    from freefall.act.executor import Executor
    from freefall.act.quartz import DryRunBackend
    from freefall.brain import Brain, BrainConfig
    from freefall.capture.ring import FrameRing
    from freefall.clock import SessionClock
    from freefall.decide.fake import FakeDecider
    from freefall.providers.fake import FakeProvider
    from freefall.safety.gate import SafetyGate
    from freefall.safety.killswitch import KillSwitch
    from freefall.types import Frame

    clock = SessionClock()
    ring = FrameRing()
    ring.push(Frame(b"\xff\xd8jpeg", 706, 1568, clock.now()))
    provider = FakeProvider(script=script, chunk=5)
    decider = FakeDecider({"risk": 0, "step_done": 0.9})
    ks = KillSwitch()
    brain = Brain(
        provider=provider,
        decider=decider,
        ring=ring,
        executor=Executor(DryRunBackend(), clock, ks),
        gate=SafetyGate(decider),
        clock=clock,
        killswitch=ks,
        config=BrainConfig(**{"max_turns": 2, "client_os": "android", **cfg}),
        printer=lambda m: None,
        elements=elements,
    )
    return brain, provider, asyncio.run(brain.run("tap the key"))


def test_portrait_android_out_of_range_coordinate_is_rejected_with_feedback():
    _, provider, result = _run_portrait(["click 832 605\n", 'done "ok"\n'])
    assert result.status == "done"
    assert [t.command for t in result.timings] == ['done "ok"']
    feedback = provider.calls[1]["messages"][1].content
    assert "rejected 'click 832 605'" in feedback
    assert "coordinates are frame pixels, the screenshot is 706x1568; prefer press #N" in feedback


def test_after_an_out_of_range_line_later_coordinate_lines_are_rejected_too():
    # The live failure: 588 606 is in-range and was dispatched as pixels,
    # then 828 606 (outside the 706-px width) must not be rescaled onto the
    # grid, and no later coordinate line in the turn may be dispatched.
    _, provider, result = _run_portrait([
        "click 588 606\nclick 828 606\nclick 300 300\n",
        'done "ok"\n',
    ])
    assert result.status == "done"
    assert [t.command for t in result.timings] == ["click 588 606", 'done "ok"']
    feedback = provider.calls[1]["messages"][1].content
    assert "rejected 'click 828 606'" in feedback
    assert "coordinates are frame pixels, the screenshot is 706x1568; prefer press #N" in feedback
    # Since the merge with main, every line after a rejected one is skipped
    # (not run) and listed in the feedback.
    assert "did not run: 'click 300 300'" in feedback


def test_android_turn_waits_for_a_late_element_table():
    import asyncio

    from freefall.brain.loop import ANDROID_TABLE_WAIT_S
    from freefall.elements import parse_table

    t = parse_table(dict(
        table="t1", frame_seq=1, frame=[706, 1568],
        elements=[dict(n=1, role="AXButton", title="One", x=10, y=10, w=40, h=40)],
    ))

    class SlowElements:
        def __init__(self):
            self.timeouts = []

        async def wait_for(self, seq, width, height, timeout=0.3):
            self.timeouts.append(timeout)
            await asyncio.sleep(0.35)  # longer than the old 0.3 s wait
            return t

        def for_frame(self, width, height):
            return t

    elements = SlowElements()
    _, provider, result = _run_portrait(["press #1\n", 'done "ok"\n'], elements=elements)
    # The dry-run executor has no element table of its own, so the press
    # itself fails after the merge with main; the wait is what is tested.
    assert elements.timeouts[0] == ANDROID_TABLE_WAIT_S
    assert result.timings[0].command == "press #1"
    assert '#1 button "One"' in provider.calls[0]["messages"][1].content


def test_grid_rescue_is_only_for_android_clients():
    _, provider, result = _run_portrait(["click 832 605\n", 'done "ok"\n'], client_os="linux")
    assert result.status == "done"
    assert [t.command for t in result.timings] == ['done "ok"']
    assert "rejected 'click 832 605': point 832,605 outside screenshot" in (
        provider.calls[1]["messages"][1].content
    )
