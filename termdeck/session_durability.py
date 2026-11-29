"""Private, crash-safe copies of terminal screens and the saved-tab registry.

Screens are observations, not process checkpoints or an unbounded output log.
Keep each process generation separately so a fresh shell cannot erase the last
screen of the application it replaces. Never feed saved output into a live PTY.
"""
from __future__ import annotations

import argparse
from contextlib import closing, contextmanager
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import sqlite3
import stat
import subprocess
import sys
import threading
import time
from uuid import uuid4

MAX_SCREEN_BYTES = 4 * 1024 * 1024
_ID = re.compile(r"[A-Za-z0-9_.-]{1,128}\Z")


def _directory(path: Path) -> Path:
    path = Path(os.path.abspath(path))
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    info = path.lstat()
    if (path.resolve() != path or not stat.S_ISDIR(info.st_mode)
            or info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700):
        raise OSError("unsafe durability directory")
    return path


def _sync(directory: Path) -> None:
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _atomic(path: Path, content: bytes) -> None:
    temporary = path.with_name("." + path.name + "." + uuid4().hex)
    try:
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "wb") as stream:
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        # Replace a directory entry, never follow an existing leaf symlink.
        os.replace(temporary, path)
        _sync(path.parent)
    finally:
        temporary.unlink(missing_ok=True)


@contextmanager
def _lock(root: Path):
    fd = os.open(root / ".lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
                or info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o600):
            raise OSError("unsafe durability lock")
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield
    finally:
        os.close(fd)


def save_screens(store, backend, root: Path) -> dict:
    root = _directory(root)
    saved = failed = 0
    with _lock(root):
        records = [r for r in store.list(include_archived=True) if not r.external]
        if not records:
            return {"saved": 0, "failed": 0}
        start = getattr(backend, "_durability_screen_cursor", 0) % len(records)
        records = records[start:] + records[:start]
        observations = backend.reconciliation_snapshot(records)
        boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
        now_mono = time.monotonic()
        deadline = now_mono + 5
        screen_hashes = getattr(backend, "_durability_screen_hashes", None)
        if not isinstance(screen_hashes, dict):
            screen_hashes = {}
            backend._durability_screen_hashes = screen_hashes
        screen_sigs = getattr(backend, "_durability_screen_sigs", None)
        if not isinstance(screen_sigs, dict):
            screen_sigs = {}
            backend._durability_screen_sigs = screen_sigs
        screen_dirs = getattr(backend, "_durability_screen_dirs", None)
        if not isinstance(screen_dirs, dict):
            screen_dirs = {}
            backend._durability_screen_dirs = screen_dirs
        screens_root = _directory(root / "screens")
        live_sigs = (
            backend.pane_screen_signatures(records, root)
            if hasattr(backend, "pane_screen_signatures")
            else None
        )
        import zlib
        staged = []
        for index, record in enumerate(records):
            if time.monotonic() >= deadline:
                failed += 1  # Keep the observer/shutdown bounded; retain old copies.
                break
            backend._durability_screen_cursor = (start + index + 1) % len(records)
            before = observations.get(record.id, {})
            if before.get("state") != "live":
                continue  # Absence must never replace a previously saved screen.
            try:
                if not _ID.fullmatch(record.id) or not backend.reconciliation_identity_current(before):
                    raise OSError("screen owner changed")
                generation = hashlib.sha256(json.dumps([boot, before], sort_keys=True).encode()).hexdigest()
                directory = screen_dirs.get((screens_root, record.id))
                if directory is None or not directory.is_dir():
                    directory = _directory(screens_root / record.id)
                    screen_dirs[(screens_root, record.id)] = directory
                target = directory / (generation + ".json")
                cache_key = (record.id, generation)
                pane_sig = live_sigs.get(record.id) if live_sigs is not None else None
                if (
                    pane_sig is not None
                    and cache_key in screen_hashes
                    and target.exists()
                ):
                    prev_sig, last_verified = screen_sigs.get(cache_key, (None, 0.0))
                    verify_ttl = 180.0 + (zlib.crc32(record.id.encode()) % 120)
                    if prev_sig == pane_sig and (now_mono - last_verified) < verify_ttl:
                        saved += 1
                        continue
                result = backend._run(["capture-pane", "-p", "-t", backend.pane_target(record),
                                       "-S", "-10000"], check=False)
                if result.returncode or len(result.stdout.encode()) > MAX_SCREEN_BYTES:
                    raise OSError("screen capture unavailable or oversized")
                staged.append((record, before, generation, target, cache_key, result.stdout, pane_sig))
            except (OSError, ValueError, RuntimeError):
                failed += 1

        if staged:
            try:
                after_observations = backend.reconciliation_snapshot([item[0] for item in staged])
            except (OSError, ValueError, RuntimeError):
                failed += len(staged)
                return {"saved": saved, "failed": failed}
            verified_at = time.monotonic()
            for record, before, generation, target, cache_key, stdout_text, pane_sig in staged:
                try:
                    after = after_observations.get(record.id, {})
                    if before != after or not backend.reconciliation_identity_current(after):
                        raise OSError("screen owner changed during capture")
                    text_sha256 = hashlib.sha256(stdout_text.encode()).hexdigest()
                    if screen_hashes.get(cache_key) == text_sha256 and target.exists():
                        if pane_sig is not None:
                            screen_sigs[cache_key] = (pane_sig, verified_at)
                        saved += 1
                        continue
                    payload = {"schema": "termdeck.saved-screen.v1", "session_id": record.id,
                               "generation": generation, "boot_id": boot, "owner": before,
                               "captured_at": datetime.now(timezone.utc).isoformat(),
                               "history_line_limit": 10000, "text": stdout_text,
                               "text_sha256": text_sha256}
                    _atomic(target, (json.dumps(payload) + "\n").encode())
                    screen_hashes[cache_key] = text_sha256
                    if pane_sig is not None:
                        screen_sigs[cache_key] = (pane_sig, verified_at)
                    saved += 1
                except (OSError, ValueError, RuntimeError):
                    failed += 1
    return {"saved": saved, "failed": failed}


def backup_registry(store, root: Path) -> Path:
    """SQLite online backup includes committed WAL state; never copy a live DB."""
    root = _directory(root)
    with _lock(root):
        directory = _directory(root / "registry")
        # Retain every hourly generation, updating only the current hour.
        # No automatic deletion: retention is an explicit owner decision.
        name = datetime.now(timezone.utc).strftime("sessions-%Y%m%dT%H.sqlite3")
        destination = directory / name
        temporary = directory / (".backup-" + uuid4().hex)
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        os.close(fd)
        try:
            deadline = time.monotonic() + 25
            def progress(*_):
                if time.monotonic() >= deadline:
                    raise TimeoutError("registry backup deadline exceeded")
            with closing(sqlite3.connect(temporary)) as target:
                store.conn.backup(target, pages=256, sleep=0.01, progress=progress)
                if target.execute("PRAGMA quick_check").fetchone()[0] != "ok":
                    raise OSError("registry backup integrity failed")
                target.execute("PRAGMA journal_mode=DELETE")
            fd = os.open(temporary, os.O_RDONLY | os.O_NOFOLLOW)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
            os.replace(temporary, destination)
            _sync(directory)
            return destination
        finally:
            temporary.unlink(missing_ok=True)
            temporary.with_name(temporary.name + "-journal").unlink(missing_ok=True)


def _recovery_watch_probe(db_path: Path | None):
    if db_path is None or not db_path.is_file():
        return None
    try:
        from .storage_fabric import tmux_subprocess_environment
        with closing(sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=1.0)) as conn:
            rows = conn.execute(
                "SELECT id, tmux_name, status FROM sessions "
                "WHERE external = 0 AND status IN ('running', 'recovery-pending')"
            ).fetchall()
        result = subprocess.run(
            ["/usr/bin/tmux", "list-sessions", "-F", "#{session_name}"],
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
            timeout=2.0,
            env=tmux_subprocess_environment(materialize=False),
        )
        if result.returncode != 0:
            return None
        live_names = set(result.stdout.splitlines())
        missing_running = frozenset(row[0] for row in rows if row[2] == "running" and row[1] not in live_names)
        pending = frozenset(row[0] for row in rows if row[2] == "recovery-pending" and row[1] not in live_names)
        return (missing_running, pending)
    except Exception:
        return None


def watch_recovery(arguments, *, interval=30.0) -> int:
    """Run serial bounded workers. A failed tab is not automatically retried.

    Each worker exits after its attempt, so an old ready attempt never remains
    owned by the long-lived supervisor when its terminal disappears later.
    """
    if not 1 <= interval <= 300 or "--watch" in arguments:
        raise ValueError("invalid recovery watch arguments")
    stopped = threading.Event()
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lambda *_: stopped.set())
    db_path = None
    args_list = list(arguments)
    if "--db" in args_list:
        idx = args_list.index("--db")
        if idx + 1 < len(args_list):
            db_path = Path(args_list[idx + 1])
    command = [sys.executable, "-I", "-B", str(Path(sys.argv[0]).resolve()), *arguments]
    baseline_probe = None
    last_worker_at = 0.0
    while not stopped.is_set():
        now_mono = time.monotonic()
        current_probe = _recovery_watch_probe(db_path) if baseline_probe is not None else None
        if (
            baseline_probe is not None
            and current_probe is not None
            and current_probe == baseline_probe
            and (now_mono - last_worker_at) < max(300.0, interval * 10.0)
        ):
            if stopped.wait(interval):
                break
            continue
        worker = subprocess.Popen(command)
        try:
            while worker.poll() is None:
                if stopped.wait(0.25):
                    try:
                        worker.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        worker.terminate()  # This exact child; terminals own separate scopes.
                        try:
                            worker.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            worker.kill()
                    break
        finally:
            rc = worker.wait()
        last_worker_at = time.monotonic()
        baseline_probe = _recovery_watch_probe(db_path) if rc == 0 else None
        if stopped.wait(interval):
            break
    return 0


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--session-id", required=True)
    parser.add_argument("--generation", help="saved generation SHA256; default lists all snapshots")
    args = parser.parse_args(argv)
    if not _ID.fullmatch(args.session_id) or (args.generation and not re.fullmatch(r"[0-9a-f]{64}", args.generation)):
        parser.error("invalid session or generation")
    directory = args.root / "screens" / args.session_id
    if args.generation:
        path = directory / (args.generation + ".json")
        if path.resolve() != path.absolute():
            parser.error("saved screen path is not physical")
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(fd) as stream:
            payload = json.load(stream)
        if (payload["session_id"] != args.session_id or payload["generation"] != args.generation
                or hashlib.sha256(payload["text"].encode()).hexdigest() != payload["text_sha256"]):
            parser.error("saved screen integrity mismatch")
        print(payload["text"], end="")
    else:
        print(json.dumps({"session_id": args.session_id,
                          "snapshots": sorted(p.stem for p in directory.glob("*.json"))}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
