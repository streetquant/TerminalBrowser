"""Transient SQLite lock failures stay retryable during saved-terminal recovery."""

from __future__ import annotations

import json
import sqlite3
import time
from types import SimpleNamespace

import pytest

from termdeck import recovery_coordinator
from termdeck.recovery_coordinator import RecoveryCoordinator, _AdmissionUnavailable
from termdeck.startup_recovery import _TRANSIENT_RETRY_LIMIT
from test_startup_recovery import Backend, record, run, store  # noqa: F401


class _FakeConnection:
    def __init__(self, failures=(), *, in_transaction=False):
        self.failures = list(failures)
        self.calls = 0
        self.in_transaction = in_transaction

    def execute(self, statement):
        assert statement == "BEGIN IMMEDIATE"
        self.calls += 1
        if self.failures:
            failure = self.failures.pop(0)
            if failure is not None:
                raise failure
        return None


@pytest.mark.parametrize("message", [
    "database is locked",
    "database table is locked",
    "SQLITE_BUSY: database is busy",
])
def test_begin_store_write_retries_transient_locks(message):
    connection = _FakeConnection([
        sqlite3.OperationalError(message),
        sqlite3.OperationalError("database is locked"),
        None,
    ])
    result = RecoveryCoordinator._begin_store_write(SimpleNamespace(conn=connection))
    assert result is connection
    assert connection.calls == 3


def test_begin_store_write_does_not_retry_non_lock_errors():
    connection = _FakeConnection([sqlite3.OperationalError("no such table: sessions")])
    started = time.monotonic()
    with pytest.raises(_AdmissionUnavailable, match="admission transaction unavailable"):
        RecoveryCoordinator._begin_store_write(SimpleNamespace(conn=connection))
    assert connection.calls == 1
    assert time.monotonic() - started < 0.5


def test_begin_store_write_never_retries_inside_open_transaction():
    connection = _FakeConnection(
        [sqlite3.OperationalError("database is locked")], in_transaction=True
    )
    with pytest.raises(_AdmissionUnavailable, match="admission transaction unavailable"):
        RecoveryCoordinator._begin_store_write(SimpleNamespace(conn=connection))
    assert connection.calls == 1


def test_begin_store_write_bounds_persistent_lock_wait(monkeypatch):
    connection = _FakeConnection(
        [sqlite3.OperationalError("database is locked") for _ in range(1000)]
    )
    monkeypatch.setattr(recovery_coordinator, "_STORE_WRITE_RETRY_WINDOW", 0.08)
    started = time.monotonic()
    with pytest.raises(_AdmissionUnavailable, match="admission transaction unavailable"):
        RecoveryCoordinator._begin_store_write(SimpleNamespace(conn=connection))
    elapsed = time.monotonic() - started
    assert connection.calls >= 2
    assert elapsed < 1.0


def _retire_attempt_owner(tmp_path, session_id):
    """Simulate the worker process exiting between watcher passes."""
    path = tmp_path / "runtime/startup-recovery-attempts.json"
    payload = json.loads(path.read_text())
    payload["attempts"][session_id].update(owner_pid=999999999, owner_start="1")
    path.write_text(json.dumps(payload))


def test_completed_transient_lock_stays_retryable_until_bounded_exhaustion(
    store, tmp_path, monkeypatch
):
    item = record(store, tmp_path)

    def locked(self, item, target_keys):
        raise RuntimeError(
            "session store admission transaction unavailable: database is locked"
        )

    monkeypatch.setattr(RecoveryCoordinator, "_mark_pending", locked)
    backend = Backend()
    journal_path = tmp_path / "runtime/startup-recovery-attempts.json"
    # Initial attempt plus _TRANSIENT_RETRY_LIMIT automatic retries, reported
    # pending until the final retry's failure exhausts the budget.
    for attempt in range(_TRANSIENT_RETRY_LIMIT):
        result = run(store, backend, tmp_path)
        session = next(entry for entry in result["sessions"] if entry["id"] == item.id)
        assert session["state"] == "pending"
        assert session["reason"] == "recovery-retryable"
        entry = json.loads(journal_path.read_text())["attempts"][item.id]
        assert entry["state"] == "pending"
        assert entry["retryable"] is True
        assert entry["transient_retries"] == attempt
        assert backend.created == []
        _retire_attempt_owner(tmp_path, item.id)
    exhausted = run(store, backend, tmp_path)
    session = next(entry for entry in exhausted["sessions"] if entry["id"] == item.id)
    assert session["state"] == "failed"
    assert session["reason"] == "recovery-failed"
    entry = json.loads(journal_path.read_text())["attempts"][item.id]
    assert entry["state"] == "failed"
    assert entry["retryable"] is False
    assert entry["transient_retries"] == _TRANSIENT_RETRY_LIMIT
    blocked = run(store, backend, tmp_path)
    assert blocked["sessions"][0]["reason"] == "already-attempted-this-boot"
    assert blocked["sessions"][0]["attempt_state"] == "failed"
    assert backend.created == []


def test_transient_lock_retries_automatically_once_cleared(store, tmp_path, monkeypatch):
    item = record(store, tmp_path)
    original = RecoveryCoordinator.submit
    calls = {"count": 0}

    def flaky(self, item, **kwargs):
        calls["count"] += 1
        if calls["count"] == 1:
            raise RuntimeError(
                "recovery state is unavailable: database is locked"
            )
        return original(self, item, **kwargs)

    monkeypatch.setattr(RecoveryCoordinator, "submit", flaky)
    backend = Backend()
    first = run(store, backend, tmp_path)
    assert first["sessions"][0]["state"] == "pending"
    assert first["sessions"][0]["reason"] == "recovery-retryable"
    assert backend.created == []
    _retire_attempt_owner(tmp_path, item.id)
    second = run(store, backend, tmp_path)
    assert second["counts"] == {"ready": 1}
    assert backend.created == [item.id]
    journal = json.loads(
        (tmp_path / "runtime/startup-recovery-attempts.json").read_text()
    )
    assert journal["attempts"][item.id]["state"] == "ready"


def test_non_transient_failure_marking_is_unchanged(store, tmp_path, monkeypatch):
    item = record(store, tmp_path)

    def broken(self, item, target_keys):
        raise RuntimeError("unrelated admission failure")

    monkeypatch.setattr(RecoveryCoordinator, "_mark_pending", broken)
    backend = Backend()
    first = run(store, backend, tmp_path)
    assert first["counts"] == {"failed": 1}
    entry = json.loads(
        (tmp_path / "runtime/startup-recovery-attempts.json").read_text()
    )["attempts"][item.id]
    assert entry["state"] == "failed"
    assert entry.get("retryable", False) is False
    second = run(store, backend, tmp_path)
    assert second["sessions"][0]["reason"] == "already-attempted-this-boot"
    assert second["sessions"][0]["attempt_state"] == "failed"
    assert backend.created == []
