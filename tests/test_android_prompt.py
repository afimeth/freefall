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
