import asyncio
from types import SimpleNamespace
from unittest.mock import AsyncMock

from freefall.config import Config
from freefall.server.session import Session


def test_session_timeout_reports_a_stopped_task_with_a_timeout_reason():
    async def run():
        session = Session(Config(max_seconds=0))
        session.emit = AsyncMock()
        task = session.tasks.add("offline test", activate=True)
        session.current = task.id

        async def wait_for_model(_):
            await asyncio.Event().wait()

        try:
            await session.plan(SimpleNamespace(run=wait_for_model), task)
            session.emit.assert_any_await(
                "error", code="timeout", message="Task exceeded its time limit"
            )
            assert session.describe(session.tasks.get(task.id))["state"] == "stopped"
            assert session.tasks.notes(task.id) == ["Task exceeded its time limit"]
            assert session.current is None
            assert session.status == "Listening"
        finally:
            await session.close()

    asyncio.run(run())


def test_fresh_wait_scales_with_the_frame_interval_and_keeps_its_message():
    from types import SimpleNamespace

    from freefall.types import Frame

    async def run():
        session = Session(Config(max_seconds=10))
        emitted = []

        async def emit(kind, **data):
            emitted.append((kind, data))

        session.emit = emit
        session.ring.push(Frame(b"", 1, 1, 10.0))
        session.ring.push(Frame(b"", 1, 1, 15.3))  # 5.3 s grab interval
        assert abs(session.fresh_timeout() - 13.25) < 1e-9

        session.fresh_after = 15.3
        seen = []

        async def wait_for(predicate, timeout, poll=0.015):
            seen.append(timeout)
            return None

        session.ring.wait_for = wait_for
        task = session.tasks.add("slow frame", activate=True)
        session.current = task.id

        async def run_model(_):
            raise AssertionError("the model must not run without a fresh frame")

        try:
            await session.plan(SimpleNamespace(run=run_model), task)
            assert len(seen) == 1 and abs(seen[0] - 13.25) < 1e-9
            error = [d for k, d in emitted if k == "error"][-1]
            assert error["message"] == "waiting for a fresh frame"
            assert session.tasks.notes(task.id) == ["waiting for a fresh frame"]
            assert session.describe(session.tasks.get(task.id))["state"] == "stopped"
        finally:
            await session.close()

    asyncio.run(run())


def test_fresh_timeout_is_capped_for_frames_from_different_focus_windows():
    from freefall.types import Frame

    async def run():
        session = Session(Config(max_seconds=10))
        try:
            session.ring.push(Frame(b"", 1, 1, 10.0))
            session.ring.push(Frame(b"", 1, 1, 610.0))  # 600 s apart
            assert abs(session.fresh_timeout() - 30.0) < 1e-9
        finally:
            await session.close()

    asyncio.run(run())


def test_fresh_timeout_uses_the_median_of_recent_frame_intervals():
    from freefall.types import Frame

    async def run():
        session = Session(Config(max_seconds=10))
        try:
            # A fast first pair (a refusal-path fresh grab) followed by the
            # real cadence: the median is 5 s, not 0.2 s.
            for t in (10.0, 10.2, 15.2, 20.2):
                session.ring.push(Frame(b"", 1, 1, t))
            assert abs(session.fresh_timeout() - 12.5) < 1e-9
        finally:
            await session.close()

    asyncio.run(run())
