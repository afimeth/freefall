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

    from freefall.brain import prompt

    monkeypatch.setattr(prompt, "sys", SimpleNamespace(platform="darwin"))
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


def _run_portrait(script, **cfg):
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
    )
    return brain, provider, asyncio.run(brain.run("tap the key"))


def test_portrait_android_line_on_the_grid_is_rescaled_instead_of_rejected():
    _, _, result = _run_portrait(["click 832 605\n", 'done "ok"\n'])
    assert result.status == "done"
    assert result.timings[0].command == "click 587 948 left"


def test_after_one_grid_line_the_rest_of_the_turn_stays_on_the_grid():
    # 586 608 fits the 706x1568 pixel frame, but it is the same 0-1000 grid
    # coordinate space as 832 605 (x=832 is outside the frame). Once the turn
    # is known to be on the grid, the later in-range line is rescaled too.
    _, _, result = _run_portrait(["click 832 605\nclick 586 608\n", 'done "ok"\n'])
    assert result.status == "done"
    assert [t.command for t in result.timings[:2]] == [
        "click 587 948 left",
        "click 413 953 left",
    ]


def test_grid_rescue_is_only_for_android_clients():
    _, provider, result = _run_portrait(["click 832 605\n", 'done "ok"\n'], client_os="linux")
    assert result.status == "done"
    assert [t.command for t in result.timings] == ['done "ok"']
    assert "rejected 'click 832 605': point 832,605 outside screenshot" in (
        provider.calls[1]["messages"][1].content
    )
