"""The planner prompt follows the client's OS, not the brain host's."""
import asyncio

from freefall.brain import prompt
from freefall.brain.prompt import client_os, system_prompt


def test_client_os_from_session_create_client():
    assert client_os("freefall-linux/0.1") == "linux"
    assert client_os("freefall-windows/0.1") == "windows"
    assert client_os("Freefall.app/0.2") == "mac"
    assert client_os("something-else") == ""
    assert client_os(None) == ""


def test_linux_prompt_uses_ctrl_and_says_linux():
    text = system_prompt(os="linux")
    assert "operates a Linux computer" in text
    assert "ctrl+l" in text
    assert "cmd+" not in text
    assert "Spotlight" not in text


def test_explicit_os_wins_over_host(monkeypatch):
    from types import SimpleNamespace

    from freefall import platforms

    monkeypatch.setattr(platforms, "sys", SimpleNamespace(platform="darwin"))
    assert "operates a macOS computer" in system_prompt()
    assert "operates a Linux computer" in system_prompt(os="linux")
    assert "operates a Windows computer" in system_prompt(os="windows")
    monkeypatch.setattr(platforms, "sys", SimpleNamespace(platform="win32"))
    assert "operates a Windows computer" in system_prompt()
    assert "operates a macOS computer" in system_prompt(os="mac")


def test_session_create_records_client_os():
    from freefall.config import Config
    from freefall.server.session import Session

    async def run():
        s = Session(Config())
        emitted = []

        async def emit(kind, **kw):
            emitted.append(kind)

        s.emit = emit
        await s.create({"client": "freefall-linux/0.1", "modes": ["dry-run"], "displays": []})
        s.tasks.close()
        return s.client_os, emitted

    os_name, emitted = asyncio.run(run())
    assert os_name == "linux"
    assert "session.created" in emitted
