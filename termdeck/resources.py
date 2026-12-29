from __future__ import annotations

import json
import os
import re
import shlex
import sqlite3
import stat
import threading
import time
import uuid
from collections import defaultdict, deque
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Sequence
from urllib.parse import urlsplit

from .models import ResourceSnapshot

_PROC = "/proc"
_CLK_TCK = os.sysconf(os.sysconf_names.get("SC_CLK_TCK", "SC_CLK_TCK")) if hasattr(os, "sysconf") else 100
_PAGE_SIZE = os.sysconf("SC_PAGE_SIZE") if hasattr(os, "sysconf") else 4096

# Prefer the fast /proc/<pid>/task/<tid>/children walk. Full /proc scans are only
# a fallback for kernels without that interface and are cached briefly.
_CHILDREN_CACHE_TTL = 0.75
_children_cache: tuple[float, dict[int, list[int]]] | None = None
_children_file_supported: bool | None = None

# Exact Codex recovery discovery is called from UI account switching.  Most
# pane trees contain many wrappers and helper processes but only one Codex
# process.  Cache the bounded rollout metadata by directory identity and the
# final process result by kernel start identity so repeated selector polls stay
# interactive without trusting a reused PID.
_CODEX_SESSION_CACHE_TTL = 2.0
_CODEX_ROLLOUT_DIRECTORY_CACHE_LIMIT = 32
_codex_session_cache_lock = threading.Lock()
_codex_session_cache: dict[tuple[str, int, int, str], tuple[float, str | None]] = {}
_codex_rollout_directory_cache: dict[
    str,
    tuple[int, int, float, tuple[tuple[str, str | None, float | None], ...]],
] = {}


def _clear_codex_session_caches() -> None:
    """Clear bounded recovery-discovery caches (primarily for deterministic tests)."""

    with _codex_session_cache_lock:
        _codex_session_cache.clear()
        _codex_rollout_directory_cache.clear()

# Automatic crash replay must stay narrower than ordinary user-entered shell
# commands. These flags do not carry prompts, paths, config values, tokens, or
# other user data. Value-bearing options and positional arguments are rejected
# as a whole rather than partially replayed with changed semantics.
_CODEX_RESTART_FLAGS = frozenset(
    {
        "--dangerously-bypass-approvals-and-sandbox",
        "--dangerously-bypass-hook-trust",
        "--full-auto",
        "--no-alt-screen",
        "--oss",
        "--search",
        "--strict-config",
        "--yolo",
    }
)
_OPEN_CODE_MODEL_RE = re.compile(r"^(?:opencode|opencode-go)/[A-Za-z0-9._:+-]+$")
_OPENCODE2_SESSION_RE = re.compile(r"^ses_[A-Za-z0-9]{8,64}$")
_AGY_SLOT_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,47}$")
_AGY_MODEL_RE = re.compile(r"^[A-Za-z0-9 .()_:/-]{1,80}$")
_AGY_ALLOWED_MODES = frozenset({"accept-edits", "auto", "plan"})
_AGY_ALLOWED_EFFORTS = frozenset({"none", "low", "medium", "high", "xhigh", "max"})
_AGY_LOG_TAIL_BYTES = 262144
_AGY_LOG_MODEL_RE = re.compile(
    r'Propagating selected model override to backend:\s*label="([^"\r\n]{1,80})"'
)
_AGY_LOG_CONV_RE = re.compile(
    r"(?:Streaming conversation|Resuming conversation|Forwarding user message to conversation|Starting conversation update stream for)\s+([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})"
)
_CODEX_LOCAL_ROOT = "/warp/projects/softwares/codex-local"
_LOCAL_BIN_DIR = Path("/home/arch/.local/bin")
_OPENCODE2_BIN = _LOCAL_BIN_DIR / "opencode2"
_PERPLEXITY_BIN = _LOCAL_BIN_DIR / "perplexity"
_CODEX_LOCAL_BIN = _LOCAL_BIN_DIR / "codex-local"
_CODEX_LOCAL_NO_SKILL_BIN = Path(_CODEX_LOCAL_ROOT) / "bin" / "codex-local-no-skill"
_OPENCODE2_NONINTERACTIVE = frozenset(
    {
        "acp", "api", "auth", "completion", "completions", "debug", "help",
        "mcp", "mini", "models", "pair", "plugin", "reload", "run", "serve",
        "service", "session", "stats", "uninstall", "update", "upgrade", "version",
    }
)
_SAFE_INTERACTIVE_TUIS = frozenset(
    {
        "btop", "glances", "htop", "k9s", "lazygit", "lf", "mc",
        "ncdu", "nvitop", "nvtop", "ranger", "tig", "yazi",
    }
)
_LAUNCHER_WRAPPER_NAMES = frozenset(
    {
        "agy-tab", "br-workspace-exec", "caam", "codex-contained-user.sh",
        "codex-local", "codex-local-no-skill", "codex-runtime-scope-prepare.py",
        "opencode-workspace-launch.py",
    }
)
_CODEX_LOCAL_CONFIG_KEYS = frozenset(
    {
        "agents.default_subagent_model",
        "agents.default_subagent_reasoning_effort",
        "model",
        "model_auto_compact_token_limit",
        "model_catalog_json",
        "model_context_window",
        "model_providers.local_router.base_url",
        "model_reasoning_effort",
    }
)
_COMPUTE_FABRIC_SHELL_ENV_KEYS = frozenset(
    {
        "shell_environment_policy.set.BASH_ENV",
        "shell_environment_policy.set.COMPUTE_FABRIC_NATIVE_WRAPPED",
        "shell_environment_policy.set.COMPUTE_FABRIC_PRIOR_BASH_ENV",
        "shell_environment_policy.set.LD_PRELOAD",
    }
)
_OPEN_CODE_CONFIG_KEYS = frozenset(
    {
        "model_provider",
        "model_catalog_json",
        "model_providers.opencode_bridge.name",
        "model_providers.opencode_bridge.base_url",
        "model_providers.opencode_bridge.env_key",
        "model_providers.opencode_bridge.wire_api",
        "model_providers.opencode_bridge.requires_openai_auth",
    }
)


def _read_text(path: str) -> str | None:
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as handle:
            return handle.read()
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None


def _process_argv(pid: int) -> tuple[str, ...] | None:
    """Read one bounded argv vector from proc without consulting shell text."""

    try:
        with open(f"{_PROC}/{pid}/cmdline", "rb") as handle:
            data = handle.read(65537)
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None
    if not data or len(data) > 65536:
        return None
    return tuple(
        part.decode("utf-8", errors="replace")
        for part in data.rstrip(b"\0").split(b"\0")
        if part
    )


def _process_environment(pid: int) -> dict[str, str] | None:
    """Read one bounded process environment without exposing secret values."""

    try:
        with open(f"{_PROC}/{pid}/environ", "rb") as handle:
            raw = handle.read(1024 * 1024 + 1)
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None
    if len(raw) > 1024 * 1024:
        return None
    environment: dict[str, str] = {}
    for entry in raw.split(b"\0"):
        if not entry or b"=" not in entry:
            continue
        key, value = entry.split(b"=", 1)
        decoded_key = os.fsdecode(key)
        if decoded_key and decoded_key not in environment:
            environment[decoded_key] = os.fsdecode(value)
    return environment


def _unquote_config_value(value: str) -> str:
    clean = str(value)
    if len(clean) >= 2 and clean[0] == clean[-1] and clean[0] in {"'", '"'}:
        return clean[1:-1]
    return clean


def _canonical_opencode_observation(
    argv: tuple[str, ...],
    environment: dict[str, str],
) -> tuple[str, ...] | None:
    """Recognize only the exact local codex-opencode provider decoration."""

    if not argv or Path(argv[0]).name.casefold() != "codex":
        return None
    if not environment.get("CODEX_OPENCODE_PROXY_KEY"):
        return None
    home = environment.get("HOME", "")
    if not home or not Path(home).is_absolute():
        return None
    state_home = environment.get("XDG_STATE_HOME") or str(Path(home) / ".local" / "state")
    expected_catalog = os.path.normpath(
        str(Path(state_home) / "codex-opencode" / "models.catalog.json")
    )

    configs: dict[str, str] = {}
    model: str | None = None
    launch_args: list[str] = []
    index = 1
    while index < len(argv):
        token = str(argv[index])
        if token in {"-c", "--config"}:
            if index + 1 >= len(argv):
                return None
            raw = str(argv[index + 1])
            if "=" not in raw:
                return None
            key, value = raw.split("=", 1)
            value = _unquote_config_value(value)
            if key == "sqlite_home":
                codex_home = environment.get("CODEX_HOME", "")
                if not codex_home or os.path.normpath(value) != os.path.normpath(codex_home):
                    return None
            elif key in _OPEN_CODE_CONFIG_KEYS and key not in configs:
                configs[key] = value
            else:
                return None
            index += 2
            continue
        if token in {"-m", "--model"}:
            if index + 1 >= len(argv) or model is not None:
                return None
            model = str(argv[index + 1])
            index += 2
            continue
        if token.startswith("--model="):
            if model is not None:
                return None
            model = token.partition("=")[2]
            index += 1
            continue
        if token == "--sandbox":
            if index + 1 >= len(argv) or argv[index + 1] != "workspace-write":
                return None
            launch_args.extend((token, "workspace-write"))
            index += 2
            continue
        if token == "--dangerously-bypass-hook-trust":
            index += 1
            continue
        if token in _CODEX_RESTART_FLAGS:
            launch_args.append(token)
            index += 1
            continue
        if token == "resume":
            if index + 1 >= len(argv) or index + 2 != len(argv):
                return None
            session_id = _canonical_codex_session_id(argv[index + 1])
            if session_id is None:
                return None
            launch_args.extend(("resume", session_id))
            index += 2
            continue
        return None

    if model is None or not _OPEN_CODE_MODEL_RE.fullmatch(model):
        return None
    if set(configs) != _OPEN_CODE_CONFIG_KEYS:
        return None
    if configs["model_provider"] != "opencode_bridge":
        return None
    if os.path.normpath(configs["model_catalog_json"]) != expected_catalog:
        return None
    if configs["model_providers.opencode_bridge.name"] != "OpenCode":
        return None
    if configs["model_providers.opencode_bridge.env_key"] != "CODEX_OPENCODE_PROXY_KEY":
        return None
    if configs["model_providers.opencode_bridge.wire_api"] != "responses":
        return None
    if configs["model_providers.opencode_bridge.requires_openai_auth"].casefold() != "false":
        return None
    try:
        endpoint = urlsplit(configs["model_providers.opencode_bridge.base_url"])
        endpoint_port = endpoint.port
    except ValueError:
        return None
    if (
        endpoint.scheme != "http"
        or endpoint.hostname != "127.0.0.1"
        or endpoint.username is not None
        or endpoint.password is not None
        or endpoint_port is None
        or not 1 <= endpoint_port <= 65535
        or endpoint.path.rstrip("/") != "/v1"
        or endpoint.query
        or endpoint.fragment
    ):
        return None
    return ("codex-opencode", "-m", model, *launch_args)


def _is_codex_local_process(
    argv: Sequence[str],
    environment: dict[str, str] | None,
) -> tuple[bool, bool]:
    is_local = False
    if environment and environment.get("CODEX_LOCAL_ROOT"):
        if os.path.normpath(environment["CODEX_LOCAL_ROOT"]) == _CODEX_LOCAL_ROOT:
            is_local = True
    if not is_local and argv:
        if os.path.normpath(str(argv[0])) == f"{_CODEX_LOCAL_ROOT}/native/bin/codex":
            is_local = True
    is_no_skill = bool(is_local and environment and environment.get("CODEX_LOCAL_NO_SKILL") == "1")
    return is_local, is_no_skill


def _is_safe_codex_wrapper_config(
    raw: str,
    environment: dict[str, str],
    *,
    is_codex_local: bool,
    is_no_skill: bool,
) -> bool:
    if "=" not in raw:
        return False
    raw_key, raw_value = raw.split("=", 1)
    key = raw_key.strip().strip("\"'")
    value = _unquote_config_value(raw_value.strip())
    if key == "sqlite_home":
        codex_home = environment.get("CODEX_HOME", "")
        return bool(
            codex_home
            and Path(codex_home).is_absolute()
            and os.path.normpath(value) == os.path.normpath(codex_home)
        )
    if key == "history.persistence":
        return value == "save-all"
    if key.startswith("mcp_servers.compute_fabric."):
        return True
    if key in _COMPUTE_FABRIC_SHELL_ENV_KEYS:
        return True
    if is_codex_local:
        if key in _CODEX_LOCAL_CONFIG_KEYS:
            return True
        if is_no_skill and (
            key in {"skills.include_instructions", "skills.bundled.enabled"}
            or key.startswith("skills.")
        ):
            return True
    return False


def _managed_codex_observation_argv(
    pid: int,
    argv: tuple[str, ...],
) -> tuple[str, ...]:
    """Remove only verified TermDeck, Compute Fabric, or codex-local decoration."""

    environment = _process_environment(pid)
    if environment is None:
        return argv
    opencode = _canonical_opencode_observation(argv, environment)
    if opencode is not None:
        return opencode
    if not argv or Path(argv[0]).name.casefold() != "codex":
        return argv

    is_codex_local, is_no_skill = _is_codex_local_process(argv, environment)
    proc_cwd = _process_cwd(pid)
    cleaned: list[str] = [argv[0]]
    index = 1
    while index < len(argv):
        token = str(argv[index])
        if token in {"--no-daemon", "--dangerously-bypass-hook-trust"}:
            index += 1
            continue
        if token in {"-C", "--cd"} and index + 1 < len(argv):
            if proc_cwd and os.path.normpath(str(argv[index + 1])) == os.path.normpath(proc_cwd):
                index += 2
                continue
            return argv
        if token.startswith("--cd="):
            if proc_cwd and os.path.normpath(token.partition("=")[2]) == os.path.normpath(proc_cwd):
                index += 1
                continue
            return argv
        if token in {"-c", "--config"}:
            if index + 1 >= len(argv):
                return argv
            if _is_safe_codex_wrapper_config(
                str(argv[index + 1]),
                environment,
                is_codex_local=is_codex_local,
                is_no_skill=is_no_skill,
            ):
                index += 2
                continue
            return argv
        if token.startswith("--config="):
            if _is_safe_codex_wrapper_config(
                token.partition("=")[2],
                environment,
                is_codex_local=is_codex_local,
                is_no_skill=is_no_skill,
            ):
                index += 1
                continue
            return argv
        if is_no_skill and token == "--disable" and index + 1 < len(argv):
            if str(argv[index + 1]) in {"skill_search", "skill_mcp_dependency_install", "plugins"}:
                index += 2
                continue
        if is_no_skill and token == "--sandbox" and index + 1 < len(argv):
            if str(argv[index + 1]) == "danger-full-access":
                index += 2
                continue
        cleaned.append(token)
        index += 1
    if (
        len(cleaned) >= 3
        and cleaned[-1] == "Continue the interrupted task."
        and _canonical_codex_session_id(cleaned[-2]) is not None
    ):
        stat_info = _parse_stat(pid)
        ppid = int(stat_info.get("ppid", -1)) if stat_info else -1
        pargv = _process_argv(ppid) if ppid > 1 else None
        if pargv and any(str(tok).endswith("/codex-caam/automatic.py") for tok in pargv):
            cleaned.pop()
    return tuple(cleaned)


def _process_exe(pid: int) -> str | None:
    """Resolve one physical, non-deleted, owner-safe executable from /proc."""

    try:
        raw = os.readlink(f"{_PROC}/{pid}/exe")
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None
    if not raw or "\x00" in raw or raw.endswith(" (deleted)"):
        return None
    path = Path(raw)
    if not path.is_absolute():
        return None
    try:
        if path.resolve(strict=True) != path:
            return None
        info = path.lstat()
    except OSError:
        return None
    if (
        not stat.S_ISREG(info.st_mode)
        or info.st_uid not in {0, os.geteuid()}
        or info.st_mode & 0o022
        or not os.access(path, os.X_OK)
    ):
        return None
    return str(path)


def _is_foreground_tty(stat_info: dict[str, int | str] | None) -> bool:
    if not stat_info:
        return False
    try:
        return (
            int(stat_info.get("tty_nr", 0)) != 0
            and int(stat_info.get("pgrp", -1)) == int(stat_info.get("tpgid", -2))
        )
    except (TypeError, ValueError):
        return False


def _process_cwd(pid: int) -> str | None:
    """Read one process cwd while it is still live and resolvable."""

    try:
        directory = Path(os.readlink(f"{_PROC}/{pid}/cwd"))
        if not directory.is_absolute() or not directory.is_dir():
            return None
        return str(directory.resolve())
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None


def _canonical_codex_session_id(value: object) -> str | None:
    """Return one canonical UUID, rejecting names and malformed identifiers."""

    try:
        return str(uuid.UUID(str(value)))
    except (ValueError, TypeError, AttributeError):
        return None


def _codex_rollout_metadata(path: Path) -> tuple[str, str | None, float | None] | None:
    """Read one bounded metadata record from an owner-only regular rollout."""

    descriptor = -1
    flags = os.O_RDONLY | getattr(os, "O_CLOEXEC", 0) | getattr(os, "O_NOFOLLOW", 0)
    try:
        descriptor = os.open(path, flags)
        metadata = os.fstat(descriptor)
        if (
            not stat.S_ISREG(metadata.st_mode)
            or metadata.st_uid != os.geteuid()
            or metadata.st_nlink != 1
        ):
            return None
        with os.fdopen(
            descriptor,
            "r",
            encoding="utf-8",
            errors="replace",
            closefd=True,
        ) as handle:
            descriptor = -1
            first_line = handle.readline(65537)
        if not first_line or len(first_line) > 65536:
            return None
        record = json.loads(first_line)
        payload = record.get("payload", {}) if isinstance(record, dict) else {}
        if not isinstance(payload, dict) or payload.get("source") != "cli":
            return None
        session_id = _canonical_codex_session_id(payload.get("id"))
        if session_id is None or not path.name.endswith(f"{session_id}.jsonl"):
            return None
        timestamp = payload.get("timestamp") or record.get("timestamp")
        observed_at: float | None = None
        if isinstance(timestamp, str) and timestamp.strip():
            clean = timestamp.strip().replace("Z", "+00:00")
            parsed = datetime.fromisoformat(clean)
            if parsed.tzinfo is None:
                parsed = parsed.replace(tzinfo=timezone.utc)
            observed_at = parsed.timestamp()
        cwd = payload.get("cwd")
        return session_id, str(cwd) if isinstance(cwd, str) else None, observed_at
    except (OSError, ValueError, TypeError, json.JSONDecodeError):
        return None
    finally:
        if descriptor >= 0:
            try:
                os.close(descriptor)
            except OSError:
                pass


def _process_start_epoch(pid: int) -> float | None:
    stat = _parse_stat(pid)
    if not stat:
        return None
    boot = _read_text(f"{_PROC}/stat")
    if boot is None:
        return None
    boot_time: int | None = None
    for line in boot.splitlines():
        if line.startswith("btime "):
            try:
                boot_time = int(line.split()[1])
            except (IndexError, ValueError):
                return None
            break
    if boot_time is None:
        return None
    try:
        return float(boot_time) + (int(stat["starttime"]) / float(_CLK_TCK))
    except (KeyError, TypeError, ValueError, ZeroDivisionError):
        return None


def _cached_codex_rollout_metadata(
    directory: Path,
) -> tuple[tuple[str, str | None, float | None], ...]:
    """Return one bounded, short-lived regular-directory rollout index."""

    try:
        directory_metadata = directory.lstat()
    except OSError:
        return ()
    if (
        not stat.S_ISDIR(directory_metadata.st_mode)
        or directory_metadata.st_uid != os.geteuid()
    ):
        return ()
    key = str(directory)
    now = time.monotonic()
    with _codex_session_cache_lock:
        cached = _codex_rollout_directory_cache.get(key)
        if (
            cached is not None
            and cached[:2]
            == (directory_metadata.st_mtime_ns, directory_metadata.st_ino)
            and now - cached[2] <= _CODEX_SESSION_CACHE_TTL
        ):
            return cached[3]
    try:
        paths = sorted(directory.glob("*.jsonl"))
    except OSError:
        return ()
    if len(paths) > 4096:
        return ()
    rows = tuple(
        metadata
        for path in paths
        if (metadata := _codex_rollout_metadata(path)) is not None
    )
    with _codex_session_cache_lock:
        if len(_codex_rollout_directory_cache) >= _CODEX_ROLLOUT_DIRECTORY_CACHE_LIMIT:
            # Insertion order is deterministic on supported Python versions.
            _codex_rollout_directory_cache.pop(next(iter(_codex_rollout_directory_cache)), None)
        _codex_rollout_directory_cache[key] = (
            directory_metadata.st_mtime_ns,
            directory_metadata.st_ino,
            now,
            rows,
        )
    return rows


def _codex_thread_persisted(codex_home: Path, session_id: str) -> bool:
    """Return whether a Codex thread UUID already exists on disk for resume."""

    state_db = codex_home / "state_5.sqlite"
    if state_db.is_file() and not state_db.is_symlink():
        try:
            conn = sqlite3.connect(f"file:{state_db}?mode=ro", uri=True, timeout=0.5)
            try:
                conn.execute("PRAGMA query_only=ON")
                row = conn.execute(
                    "SELECT 1 FROM threads WHERE id = ? LIMIT 1", (session_id,)
                ).fetchone()
                return row is not None
            finally:
                conn.close()
        except sqlite3.Error:
            return False
    sessions_dir = codex_home / "sessions"
    if sessions_dir.is_dir():
        try:
            for candidate in sessions_dir.rglob(f"*{session_id}.jsonl"):
                if candidate.is_file():
                    return True
        except OSError:
            return False
    return False


def _primary_codex_session_id(pid: int) -> str | None:
    """Find one process-bound primary Codex TUI session UUID.

    Open rollout descriptors are authoritative. Open persisted thread writer
    locks (``<CODEX_HOME>/thread-writer-locks/<uuid>.lock``) are checked next,
    requiring proof that the thread row/rollout is persisted on disk so a fresh
    0-turn session is never turned into an unresumable UUID. Some Codex builds
    close descriptors after startup, so a bounded fallback uses a directory
    metadata index shared by every pane poll and requires a unique CLI rollout
    with the same cwd and a creation timestamp within five minutes of the kernel
    process start. Final results are cached only by PID *and* kernel start
    identity.
    """

    proc_cwd = _process_cwd(pid)
    candidates: list[tuple[int, int, str]] = []
    writer_lock_candidates: list[tuple[Path, str]] = []
    try:
        fd_names = os.listdir(f"{_PROC}/{pid}/fd")
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        fd_names = []

    for fd_name in fd_names:
        try:
            target = Path(os.readlink(f"{_PROC}/{pid}/fd/{fd_name}"))
        except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
            continue
        if target.parent.name == "thread-writer-locks" and target.suffix == ".lock":
            lock_id = _canonical_codex_session_id(target.stem)
            if lock_id is not None and target.stem == lock_id:
                writer_lock_candidates.append((target.parent.parent, lock_id))
            continue
        if "/sessions/" not in str(target) or target.suffix != ".jsonl":
            continue
        metadata = _codex_rollout_metadata(target)
        if metadata is None:
            continue
        session_id, metadata_cwd, _created_at = metadata
        rank = 0 if proc_cwd and metadata_cwd == proc_cwd else 1
        try:
            modified_ns = target.stat().st_mtime_ns
        except OSError:
            modified_ns = 0
        candidates.append((rank, -modified_ns, session_id))

    if candidates:
        candidates.sort()
        return candidates[0][2]

    if writer_lock_candidates:
        persisted = {
            lock_id
            for home_dir, lock_id in writer_lock_candidates
            if _codex_thread_persisted(home_dir, lock_id)
        }
        if len(persisted) == 1:
            return next(iter(persisted))
        # A live thread-writer-lock proves this process already has an assigned
        # thread; if it is not yet persisted on disk (0-turn fresh session), do
        # not fall back to guessing an unrelated recent rollout in the same cwd.
        return None

    stat = _parse_stat(pid)
    try:
        start_ticks = int(stat["starttime"]) if stat else 0
    except (KeyError, TypeError, ValueError):
        start_ticks = 0
    if start_ticks <= 0 or not proc_cwd:
        return None
    cache_key = (str(_PROC), int(pid), start_ticks, proc_cwd)
    now = time.monotonic()
    with _codex_session_cache_lock:
        cached = _codex_session_cache.get(cache_key)
        if cached is not None and now - cached[0] <= _CODEX_SESSION_CACHE_TTL:
            return cached[1]

    environment = _process_environment(pid)
    started_at = _process_start_epoch(pid)
    result: str | None = None
    if environment is not None and started_at is not None:
        roots: list[Path] = []
        for raw_root in (
            environment.get("CODEX_HOME"),
            str(Path(environment.get("HOME", "")) / ".codex")
            if environment.get("HOME")
            else None,
        ):
            if not raw_root:
                continue
            root = Path(raw_root).expanduser()
            if not root.is_absolute():
                continue
            sessions = root / "sessions"
            try:
                identity = sessions.resolve(strict=False)
            except OSError:
                identity = sessions
            if identity not in roots:
                roots.append(identity)

        start_day = datetime.fromtimestamp(started_at, tz=timezone.utc)
        disk_candidates: list[tuple[float, str]] = []
        for root in roots:
            for day_offset in (-1, 0, 1):
                day = start_day + timedelta(days=day_offset)
                directory = root / day.strftime("%Y") / day.strftime("%m") / day.strftime("%d")
                for session_id, metadata_cwd, created_at in _cached_codex_rollout_metadata(directory):
                    if metadata_cwd != proc_cwd or created_at is None:
                        continue
                    delta = abs(created_at - started_at)
                    if delta <= 300.0:
                        disk_candidates.append((delta, session_id))
        if disk_candidates:
            # Cwd and a five-minute start window are evidence, not identity.
            # Multiple distinct conversations inside that boundary are
            # underdetermined, so never guess by choosing the nearest timestamp.
            candidates = {session_id for _delta, session_id in disk_candidates}
            result = next(iter(candidates)) if len(candidates) == 1 else None

    with _codex_session_cache_lock:
        if len(_codex_session_cache) > 2048:
            cutoff = now - _CODEX_SESSION_CACHE_TTL
            for key, value in tuple(_codex_session_cache.items()):
                if value[0] < cutoff:
                    _codex_session_cache.pop(key, None)
        _codex_session_cache[cache_key] = (now, result)
    return result


def safe_codex_recovery_command(
    argv: Sequence[str],
    *,
    session_id: str | None = None,
    codex_local_launcher: str | None = None,
) -> str | None:
    """Return one canonical restart-safe Codex/codex-opencode/codex-local command."""

    if not argv:
        return None
    executable = Path(str(argv[0])).name.casefold()
    if codex_local_launcher is not None:
        if executable not in {"codex", "codex-local", "codex-local-no-skill"}:
            return None
        command: list[str] = [codex_local_launcher]
    else:
        if executable not in {"codex", "codex-opencode"}:
            return None
        command = [executable]
    args = [str(part) for part in argv[1:]]
    if codex_local_launcher is None and executable == "codex-opencode":
        if len(args) < 2 or args[0] not in {"-m", "--model"}:
            return None
        model = args[1]
        if not _OPEN_CODE_MODEL_RE.fullmatch(model):
            return None
        command.extend(("-m", model))
        args = args[2:]

    resume_id: str | None = None
    if "resume" in args:
        resume_index = args.index("resume")
        launch_flags = list(args[:resume_index])
        resume_tail = args[resume_index + 1 :]
        positional: list[str] = []
        tail_index = 0
        while tail_index < len(resume_tail):
            tok = resume_tail[tail_index]
            if tok == "--sandbox":
                if tail_index + 1 >= len(resume_tail) or resume_tail[tail_index + 1] != "workspace-write":
                    return None
                launch_flags.extend((tok, "workspace-write"))
                tail_index += 2
                continue
            if tok in _CODEX_RESTART_FLAGS:
                launch_flags.append(tok)
                tail_index += 1
                continue
            if tok.startswith("-"):
                return None
            positional.append(tok)
            tail_index += 1
        if len(positional) != 1:
            return None
        resume_id = _canonical_codex_session_id(positional[0])
        if resume_id is None:
            return None
    else:
        launch_flags = args

    normalized_flags: list[str] = []
    seen_flags: set[str] = set()
    index = 0
    while index < len(launch_flags):
        flag = launch_flags[index]
        if flag == "--sandbox":
            if index + 1 >= len(launch_flags) or launch_flags[index + 1] != "workspace-write":
                return None
            if "--sandbox" not in seen_flags:
                normalized_flags.extend((flag, "workspace-write"))
                seen_flags.add("--sandbox")
            index += 2
            continue
        if flag not in _CODEX_RESTART_FLAGS:
            return None
        if flag not in seen_flags:
            normalized_flags.append(flag)
            seen_flags.add(flag)
        index += 1

    observed_id = _canonical_codex_session_id(session_id) if session_id else None
    if resume_id and observed_id and resume_id != observed_id:
        return None
    exact_id = resume_id or observed_id
    command.extend(normalized_flags)
    if exact_id:
        command.extend(("resume", exact_id))
    return shlex.join(command)


def safe_claude_recovery_command(argv: Sequence[str]) -> str | None:
    """Return one canonical exact Claude recovery command, or reject it.

    ``cc-go-ulw`` supplies credentials, model routing, and settings before it
    execs Claude Code.  Recovery must therefore retain that launcher while
    discarding path aliases and every option other than one exact session UUID.
    A bare launcher is a new conversation, not recovery state.
    """

    if not argv or str(argv[0]) != "cc-go-ulw":
        return None
    args = [str(part) for part in argv[1:]]
    if len(args) != 2 or args[0] != "--resume":
        return None
    raw_session_id = args[1]
    session_id = _canonical_codex_session_id(raw_session_id)
    if session_id is None or raw_session_id != session_id:
        return None
    return shlex.join(["cc-go-ulw", "--resume", session_id])


def _claude_process(argv: Sequence[str]) -> bool:
    """Recognize the configured wrapper or Claude's exec-replaced binary."""

    if not argv:
        return False
    executable = Path(str(argv[0]))
    if executable.name in {"cc-go-ulw", "claude", "claude-code"}:
        return True
    parts = executable.parts
    return len(parts) >= 3 and parts[-2] == "versions" and parts[-3] == "claude"


def _primary_claude_session_id(pid: int) -> str | None:
    """Read the primary Claude project JSONL held open by one live process.

    Primary conversations are root ``projects/<encoded-cwd>/<uuid>.jsonl``
    files.  Nested subagent/tool-result JSONLs are deliberately excluded.  The
    first bounded record must identify the same UUID as the filename; no prompt
    or transcript content is inspected.
    """

    proc_cwd = _process_cwd(pid)
    candidates: list[tuple[int, int, str]] = []
    try:
        fd_names = os.listdir(f"{_PROC}/{pid}/fd")
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None

    for fd_name in fd_names:
        try:
            target = os.readlink(f"{_PROC}/{pid}/fd/{fd_name}")
        except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
            continue
        path = Path(target)
        if (
            path.suffix != ".jsonl"
            or path.parent.parent.name != "projects"
        ):
            continue
        session_id = _canonical_codex_session_id(path.stem)
        if session_id is None or path.stem != session_id:
            continue
        try:
            with open(path, "r", encoding="utf-8", errors="replace") as handle:
                first_line = handle.readline(65537)
            if not first_line or len(first_line) > 65536:
                continue
            payload = json.loads(first_line)
            if not isinstance(payload, dict):
                continue
            observed_id = _canonical_codex_session_id(payload.get("sessionId"))
            if observed_id != session_id:
                continue
            metadata_cwd = payload.get("cwd")
            rank = 0 if proc_cwd and metadata_cwd == proc_cwd else 1
            try:
                modified_ns = os.stat(path).st_mtime_ns
            except OSError:
                modified_ns = 0
            candidates.append((rank, -modified_ns, session_id))
        except (OSError, ValueError, TypeError, json.JSONDecodeError):
            continue

    if not candidates:
        return None
    candidates.sort()
    return candidates[0][2]


def _owned_regular_prefix(path: Path, limit: int) -> tuple[bytes, os.stat_result]:
    if not path.is_absolute() or path.resolve() != path:
        raise OSError("native session path is not physical")
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
                or info.st_nlink != 1 or info.st_mode & 0o022):
            raise OSError("unsafe native session identity")
        content = os.read(fd, limit)
        after = os.fstat(fd)
        named = path.lstat()
        keys = ("st_dev", "st_ino", "st_uid", "st_mode", "st_nlink", "st_size", "st_mtime_ns", "st_ctime_ns")
        if any(getattr(info, key) != getattr(after, key) or getattr(after, key) != getattr(named, key) for key in keys):
            raise OSError("native session changed while reading")
        return content, info
    finally:
        os.close(fd)


def _omp_recovery_metadata(pid: int, argv: Sequence[str]) -> tuple[str, str] | None:
    """Bind OMP's native terminal breadcrumb to a foreground process generation.

    Never choose a recent session by cwd. Unknown profile layouts and stale
    breadcrumbs fail closed. --resume opens the saved conversation; --restore
    (which may execute an unfinished turn) is deliberately never emitted.
    """
    if not argv or not (Path(argv[0]).name == "omp" or any(
            value.endswith("/@oh-my-pi/pi-coding-agent/dist/cli.js") for value in argv[:3])):
        return None
    if Path(argv[0]).is_absolute():
        launch = [argv[0]]
    elif Path(argv[0]).name == "omp":
        exe = _process_exe(pid)
        if exe is None or Path(exe).name != "omp":
            return None  # A future PATH lookup could select a different program.
        launch = [exe]
    else:
        return None
    if Path(argv[0]).name != "omp":
        index = next(i for i, value in enumerate(argv[:3])
                     if value.endswith("/@oh-my-pi/pi-coding-agent/dist/cli.js"))
        if not Path(argv[index]).is_absolute():
            return None
        launch = list(argv[:index + 1])
    before = _parse_stat(pid)
    if (not before or not before["tty_nr"] or before["pgrp"] != before["tpgid"]
            or int(before["pgrp"]) != pid):
        return None
    try:
        tty = os.readlink(f"{_PROC}/{pid}/fd/0")
        if not re.fullmatch(r"/dev/pts/[0-9]+", tty):
            return None
        env = _process_environment(pid)
        # Profile/XDG resolution is version-specific. Do not silently resume
        # using another profile's models, tools, credentials or session tree.
        if env is None or any(env.get(key) for key in (
                "OMP_PROFILE", "PI_PROFILE", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME")):
            return None
        home = Path(env.get("HOME", ""))
        agent = Path(env.get("PI_CODING_AGENT_DIR") or home / ".omp" / "agent")
        breadcrumb = agent / "terminal-sessions" / tty.removeprefix("/dev/").replace("/", "-")
        data, info = _owned_regular_prefix(breadcrumb, 8193)
        if len(data) > 8192:
            return None
        lines = data.decode("utf-8").splitlines()
        if len(lines) < 2:
            return None
        cwd = _process_cwd(pid)
        if cwd is None or Path(lines[0]).resolve() != Path(cwd).resolve():
            return None
        cwd_info = Path(cwd).stat()
        if f"cwdstat {cwd_info.st_dev} {cwd_info.st_ino}" not in lines[2:]:
            return None
        started = _boot_time() + int(before["starttime"]) / _CLK_TCK
        if info.st_mtime < started:
            return None
        native = Path(lines[1])
        content, native_info = _owned_regular_prefix(native, 128 * 1024)
        headers = content.splitlines()[:2]
        parsed = [json.loads(line) for line in headers]
        header = next((entry for entry in parsed if isinstance(entry, dict) and entry.get("type") == "session"), None)
        if not header or not isinstance(header.get("id"), str):
            return None
        session_id = str(uuid.UUID(header["id"]))
        if header["id"] != session_id or Path(str(header.get("cwd", ""))).resolve() != Path(cwd).resolve():
            return None
        after = _parse_stat(pid)
        reread, current_info = _owned_regular_prefix(breadcrumb, 8193)
        native_again, current_native = _owned_regular_prefix(native, 128 * 1024)
        if native_again.splitlines()[:2] != headers or (current_native.st_dev, current_native.st_ino) != (native_info.st_dev, native_info.st_ino):
            return None
        if (after is None or any(after[key] != before[key] for key in ("starttime", "tty_nr", "pgrp", "tpgid")) or os.readlink(f"{_PROC}/{pid}/fd/0") != tty or reread != data
                or current_info.st_ino != info.st_ino):
            return None
        keys = ("st_dev", "st_ino", "st_uid", "st_mode", "st_nlink", "st_size", "st_mtime_ns", "st_ctime_ns")
        for path, captured in ((breadcrumb, current_info), (native, current_native)):
            final = path.lstat()
            if any(getattr(final, key) != getattr(captured, key) for key in keys):
                return None
        if not home.is_absolute() or not agent.is_absolute():
            return None
        prefix = ["env", "HOME=" + str(home), "PI_CODING_AGENT_DIR=" + str(agent)]
        return shlex.join([*prefix, *launch, "--resume", str(native)]), cwd
    except (OSError, ValueError, KeyError, TypeError, RuntimeError):
        return None


def _extract_opencode2_session_arg(args: Sequence[str]) -> str | None:
    index = 0
    while index < len(args):
        tok = str(args[index])
        if tok == "--":
            break
        if tok in {"-s", "--session"} and index + 1 < len(args):
            cand = str(args[index + 1]).strip()
            return cand if _OPENCODE2_SESSION_RE.fullmatch(cand) else None
        if tok.startswith("--session="):
            cand = tok.partition("=")[2].strip()
            return cand if _OPENCODE2_SESSION_RE.fullmatch(cand) else None
        index += 1
    return None


def _opencode2_has_noninteractive_subcommand(args: Sequence[str]) -> bool:
    value_opts = {
        "--server", "--session", "-s", "--prompt", "-p", "--log-level",
        "--completions", "--model", "-m", "--agent", "--file", "-f",
        "--title", "--format", "--hostname", "--port", "--cors",
        "--data", "-d", "--header", "-H", "--param", "--replay-limit", "--variant",
    }
    index = 0
    while index < len(args):
        tok = str(args[index])
        if tok == "--":
            break
        if tok in value_opts:
            index += 2
            continue
        if tok.startswith("-"):
            index += 1
            continue
        if tok in _OPENCODE2_NONINTERACTIVE:
            return True
        index += 1
    return False


def _opencode2_unique_session_from_db(pid: int, cwd: str, environment: dict[str, str]) -> str | None:
    db_raw = environment.get("OPENCODE_DB")
    if not db_raw:
        data_home = environment.get("XDG_DATA_HOME")
        if data_home:
            db_raw = str(Path(data_home) / "opencode" / "opencode2.db")
    if not db_raw:
        return None
    db_path = Path(db_raw)
    if not db_path.is_file() or db_path.is_symlink():
        return None
    started_at = _process_start_epoch(pid)
    if started_at is None:
        return None
    min_ms = int((started_at - 5.0) * 1000)
    try:
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=0.5)
        try:
            conn.execute("PRAGMA query_only=ON")
            rows = conn.execute(
                "SELECT id FROM session_v2 "
                "WHERE parent_id IS NULL AND time_updated >= ? AND time_created >= ? AND directory = ? "
                "ORDER BY time_updated DESC LIMIT 2",
                (min_ms, min_ms, cwd),
            ).fetchall()
        finally:
            conn.close()
    except sqlite3.Error:
        return None
    if len(rows) == 1 and isinstance(rows[0][0], str) and _OPENCODE2_SESSION_RE.fullmatch(rows[0][0]):
        return rows[0][0]
    return None


def _opencode2_recovery_metadata(
    pid: int,
    argv: Sequence[str],
    tree_pids: Sequence[int],
) -> tuple[str, str] | None:
    if not argv:
        return None
    first_name = Path(str(argv[0])).name
    is_relay = first_name == "opencode-osc52-relay" or (
        len(argv) >= 2 and Path(str(argv[1])).name == "opencode-osc52-relay"
    )
    is_exe = first_name == "opencode.exe"
    if not is_relay and not is_exe:
        return None
    tail = argv[2:] if (is_relay and first_name != "opencode-osc52-relay") else argv[1:]
    if _opencode2_has_noninteractive_subcommand(tail):
        return None
    if not (_OPENCODE2_BIN.is_file() and os.access(_OPENCODE2_BIN, os.X_OK)):
        return None
    stat_info = _parse_stat(pid)
    if not _is_foreground_tty(stat_info):
        if not is_exe or not stat_info:
            return None
        ppid = int(stat_info.get("ppid", -1))
        if ppid not in tree_pids or not _is_foreground_tty(_parse_stat(ppid)):
            return None
    cwd = _process_cwd(pid)
    if not cwd:
        return None
    session_id = _extract_opencode2_session_arg(tail)
    if session_id is None:
        env = _process_environment(pid) or {}
        session_id = _opencode2_unique_session_from_db(pid, cwd, env)
    if session_id is not None:
        return shlex.join([str(_OPENCODE2_BIN), "-s", session_id]), cwd
    return shlex.join([str(_OPENCODE2_BIN)]), cwd


def _extract_agy_flags(args: Sequence[str]) -> tuple[str | None, str | None]:
    conv_id: str | None = None
    model: str | None = None
    index = 0
    while index < len(args):
        tok = str(args[index])
        if tok == "--":
            break
        for prefix in ("--conversation=", "--resume=", "-r="):
            if tok.startswith(prefix):
                cand = _canonical_codex_session_id(tok[len(prefix):].strip())
                if cand is not None:
                    conv_id = cand
                break
        else:
            if tok in {"--conversation", "--resume", "-r"} and index + 1 < len(args):
                cand = _canonical_codex_session_id(str(args[index + 1]).strip())
                if cand is not None:
                    conv_id = cand
                index += 2
                continue
            if tok == "--model" and index + 1 < len(args):
                cand_m = str(args[index + 1]).strip()
                if _AGY_MODEL_RE.fullmatch(cand_m):
                    model = cand_m
                index += 2
                continue
            if tok.startswith("--model="):
                cand_m = tok.partition("=")[2].strip()
                if _AGY_MODEL_RE.fullmatch(cand_m):
                    model = cand_m
        index += 1
    return conv_id, model


def _extract_agy_extra_flags(args: Sequence[str]) -> tuple[str | None, str | None]:
    mode: str | None = None
    effort: str | None = None
    index = 0
    while index < len(args):
        tok = str(args[index])
        if tok == "--":
            break
        if tok == "--mode" and index + 1 < len(args):
            cand = str(args[index + 1]).strip()
            if cand in _AGY_ALLOWED_MODES:
                mode = cand
            index += 2
            continue
        if tok.startswith("--mode="):
            cand = tok.partition("=")[2].strip()
            if cand in _AGY_ALLOWED_MODES:
                mode = cand
        elif tok == "--effort" and index + 1 < len(args):
            cand = str(args[index + 1]).strip()
            if cand in _AGY_ALLOWED_EFFORTS:
                effort = cand
            index += 2
            continue
        elif tok.startswith("--effort="):
            cand = tok.partition("=")[2].strip()
            if cand in _AGY_ALLOWED_EFFORTS:
                effort = cand
        index += 1
    return mode, effort


def _agy_presence_conversation_id(pid: int, app_data_dir: str | None) -> str | None:
    try:
        fd_names = os.listdir(f"{_PROC}/{pid}/fd")
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None
    expected_dir = (
        os.path.normpath(str(Path(app_data_dir) / "presence"))
        if app_data_dir and Path(app_data_dir).is_absolute()
        else None
    )
    found: set[str] = set()
    for fd_name in fd_names:
        try:
            target = Path(os.readlink(f"{_PROC}/{pid}/fd/{fd_name}"))
        except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
            continue
        if target.suffix != ".lock" or target.parent.name != "presence":
            continue
        if expected_dir is not None and os.path.normpath(str(target.parent)) != expected_dir:
            continue
        cid = _canonical_codex_session_id(target.stem)
        if cid is not None and target.stem == cid:
            found.add(cid)
    return next(iter(found)) if len(found) == 1 else None


def _agy_open_conversation_db_id(pid: int) -> str | None:
    try:
        fd_names = os.listdir(f"{_PROC}/{pid}/fd")
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None
    found: set[str] = set()
    for fd_name in fd_names:
        try:
            target = Path(os.readlink(f"{_PROC}/{pid}/fd/{fd_name}"))
        except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
            continue
        if target.suffix != ".db" or target.parent.name != "conversations":
            continue
        cid = _canonical_codex_session_id(target.stem)
        if cid is not None and target.stem == cid:
            found.add(cid)
    return next(iter(found)) if len(found) == 1 else None


def _agy_log_runtime_state(
    pid: int,
    app_data_dir: str | None,
) -> tuple[str | None, str | None]:
    expected_dir = (
        os.path.normpath(str(Path(app_data_dir) / "log"))
        if app_data_dir and Path(app_data_dir).is_absolute()
        else None
    )
    log_path: Path | None = None
    for fd_name in ("1", "2"):
        try:
            target = Path(os.readlink(f"{_PROC}/{pid}/fd/{fd_name}"))
        except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
            continue
        if (
            target.parent.name != "log"
            or not target.name.startswith("cli-")
            or target.suffix != ".log"
        ):
            continue
        if expected_dir is not None and os.path.normpath(str(target.parent)) != expected_dir:
            continue
        log_path = target
        break
    if log_path is None:
        return None, None
    try:
        st = log_path.stat()
        if not stat.S_ISREG(st.st_mode) or st.st_size <= 0:
            return None, None
        start_offset = max(0, st.st_size - _AGY_LOG_TAIL_BYTES)
        with log_path.open("rb") as handle:
            if start_offset > 0:
                handle.seek(start_offset)
            chunk = handle.read(_AGY_LOG_TAIL_BYTES)
    except OSError:
        return None, None
    text = chunk.decode("utf-8", errors="replace")
    log_model: str | None = None
    for match in _AGY_LOG_MODEL_RE.finditer(text):
        cand_m = match.group(1).strip()
        if _AGY_MODEL_RE.fullmatch(cand_m):
            log_model = cand_m
    log_conv: str | None = None
    for match in _AGY_LOG_CONV_RE.finditer(text):
        cand_c = _canonical_codex_session_id(match.group(1).strip())
        if cand_c is not None:
            log_conv = cand_c
    return log_conv, log_model


def _agy_recovery_metadata(
    pid: int,
    argv: Sequence[str],
    tree_pids: Sequence[int],
) -> tuple[str, str] | None:
    if not argv:
        return None
    name = Path(str(argv[0])).name
    if name != "agy-native-original":
        exe = _process_exe(pid)
        if exe is None or Path(exe).name != "agy-native-original":
            return None
    stat_info = _parse_stat(pid)
    if not _is_foreground_tty(stat_info):
        return None
    cwd = _process_cwd(pid)
    if not cwd:
        return None
    env = _process_environment(pid) or {}
    app_data_dir = env.get("ANTIGRAVITY_APP_DATA_DIR")
    argv_conv_id, argv_model = _extract_agy_flags(argv[1:])
    mode, effort = _extract_agy_extra_flags(argv[1:])
    log_conv_id, log_model = _agy_log_runtime_state(pid, app_data_dir)
    # Prefer authoritative live conversation identity over startup argv so
    # /resume and /new switches inside an AGY tab are never lost on recovery.
    conv_id = (
        _agy_presence_conversation_id(pid, app_data_dir)
        or log_conv_id
        or _agy_open_conversation_db_id(pid)
        or argv_conv_id
    )
    slot = (env.get("AGY_ACCOUNT_SLOT") or "").strip()
    launcher: Path | None = None
    if slot and _AGY_SLOT_RE.fullmatch(slot):
        cand = _LOCAL_BIN_DIR / f"agy-{slot}"
        if cand.exists() and os.access(cand, os.X_OK):
            launcher = cand
    if launcher is None:
        cand = _LOCAL_BIN_DIR / "agy"
        if cand.exists() and os.access(cand, os.X_OK):
            launcher = cand
    if launcher is None:
        return None
    # Prefer the latest runtime model selected via /model in cli-*.log,
    # falling back to startup argv without stripping Orchestrator (Neon).
    active_model = log_model or argv_model
    parts = [str(launcher)]
    if active_model:
        parts.extend(["--model", active_model])
    if mode:
        parts.extend(["--mode", mode])
    if effort:
        parts.extend(["--effort", effort])
    if conv_id:
        parts.append(f"--conversation={conv_id}")
    return shlex.join(parts), cwd


def _extract_perplexity_resume_arg(args: Sequence[str]) -> tuple[bool, str | None]:
    """Return (is_interactive_computer, resume_uuid) for perplexity CLI argv."""

    index = 0
    while index < len(args):
        tok = str(args[index])
        if tok in {"-h", "--help", "-V", "--version", "--json", "--non-interactive"}:
            return False, None
        if tok == "--debug":
            index += 1
            continue
        if tok.startswith("-"):
            return False, None
        if tok != "computer":
            return False, None
        index += 1
        break
    else:
        return False, None

    value_opts = {
        "--attach", "--device", "-m", "--model", "--effort", "--skill",
        "--project", "--fork", "--side", "-C", "--cwd", "--add-dir",
    }
    resume_id: str | None = None
    while index < len(args):
        tok = str(args[index])
        if tok == "--":
            break
        if tok in {
            "-h", "--help", "-V", "--version", "--json", "--non-interactive",
            "--incognito", "-p", "--prompt",
        } or tok.startswith("--prompt="):
            return False, None
        if tok in value_opts:
            index += 2
            continue
        if tok == "--resume":
            if index + 1 < len(args) and not str(args[index + 1]).startswith("-"):
                cand = _canonical_codex_session_id(str(args[index + 1]).strip())
                if cand is not None:
                    resume_id = cand
                index += 2
                continue
            index += 1
            continue
        if tok.startswith("--resume="):
            cand = _canonical_codex_session_id(tok.partition("=")[2].strip())
            if cand is not None:
                resume_id = cand
            index += 1
            continue
        if tok.startswith("-"):
            index += 1
            continue
        # Any subcommand after `computer` (exec, session, status, ...) is non-interactive.
        return False, None
    return True, resume_id


def _perplexity_live_session_id(pid: int, home: str | None) -> str | None:
    """Resolve the active task UUID from Perplexity's process-bound live lock."""

    try:
        fd_names = os.listdir(f"{_PROC}/{pid}/fd")
    except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
        return None
    expected_dir = (
        os.path.normpath(str(Path(home) / ".perplexity" / "computer" / "runtime" / "prod" / "live"))
        if home and Path(home).is_absolute()
        else None
    )
    locks: set[Path] = set()
    for fd_name in fd_names:
        try:
            target = Path(os.readlink(f"{_PROC}/{pid}/fd/{fd_name}"))
        except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
            continue
        if target.suffix != ".lock" or target.parent.name != "live":
            continue
        if expected_dir is not None and os.path.normpath(str(target.parent)) != expected_dir:
            continue
        instance_id = _canonical_codex_session_id(target.stem)
        if instance_id is None or target.stem != instance_id:
            continue
        locks.add(target)
    if len(locks) != 1:
        return None
    lock_path = next(iter(locks))
    instance_id = lock_path.stem
    json_path = lock_path.with_suffix(".json")
    try:
        raw, _info = _owned_regular_prefix(json_path, 65536)
        payload = json.loads(raw.decode("utf-8"))
    except (OSError, ValueError, TypeError, json.JSONDecodeError):
        return None
    if not isinstance(payload, dict) or payload.get("instance_id") != instance_id:
        return None
    task = payload.get("task")
    if not isinstance(task, dict):
        return None
    return _canonical_codex_session_id(task.get("id"))


def _perplexity_recovery_metadata(
    pid: int,
    argv: Sequence[str],
) -> tuple[str, str] | None:
    if not argv:
        return None
    name = Path(str(argv[0])).name
    if name != "perplexity":
        exe = _process_exe(pid)
        if exe is None or Path(exe).name != "perplexity":
            return None
    is_interactive, argv_resume_id = _extract_perplexity_resume_arg(argv[1:])
    if not is_interactive:
        return None
    if not (_PERPLEXITY_BIN.exists() and os.access(_PERPLEXITY_BIN, os.X_OK)):
        return None
    if not _is_foreground_tty(_parse_stat(pid)):
        return None
    cwd = _process_cwd(pid)
    if not cwd:
        return None
    env = _process_environment(pid) or {}
    session_id = _perplexity_live_session_id(pid, env.get("HOME")) or argv_resume_id
    if session_id is not None:
        return shlex.join([str(_PERPLEXITY_BIN), "computer", "--resume", session_id]), cwd
    return shlex.join([str(_PERPLEXITY_BIN), "computer"]), cwd


def _safe_interactive_tui_recovery_metadata(
    pid: int,
    argv: Sequence[str],
) -> tuple[str, str] | None:
    if len(argv) != 1:
        return None
    name = Path(str(argv[0])).name
    if name not in _SAFE_INTERACTIVE_TUIS:
        return None
    if not _is_foreground_tty(_parse_stat(pid)):
        return None
    exe = _process_exe(pid)
    if exe is None or Path(exe).name not in _SAFE_INTERACTIVE_TUIS:
        return None
    cwd = _process_cwd(pid)
    if not cwd:
        return None
    return shlex.join([exe]), cwd


def _is_booting_launcher_wrapper(pid: int, argv: Sequence[str]) -> bool:
    if not argv:
        return False
    first = Path(str(argv[0])).name
    if first in _LAUNCHER_WRAPPER_NAMES:
        return _is_foreground_tty(_parse_stat(pid))
    if len(argv) >= 2 and Path(str(argv[1])).name in _LAUNCHER_WRAPPER_NAMES:
        return _is_foreground_tty(_parse_stat(pid))
    if len(argv) >= 3 and first in {"sh", "bash"} and argv[1] == "-c" and "__termdeck_status" in str(argv[2]):
        return True
    return False


def _make_owner_revalidator(pid: int, identity: dict | None, argv: Sequence[str], recompute, expected):
    arguments = tuple(argv)

    def current() -> bool:
        after = _parse_stat(pid)
        return bool(
            identity
            and after
            and all(after.get(key) == identity.get(key) for key in ("starttime", "tty_nr", "pgrp", "tpgid"))
            and tuple(_process_argv(pid) or ()) == arguments
            and recompute() == expected
        )

    return current


def observe_recovery_metadata(
    root_pid: int,
    *,
    authority_callback=None,
    owner_callback=None,
) -> tuple[bool, str | None, str | None]:
    """Observe a safe resumable command and its cwd below a managed pane.

    The boolean distinguishes an idle, readable process tree from a vanished,
    unreadable, or in-flight launcher one. Callers may clear a stale snapshot
    only for the former. Walking descendants handles terminal wrappers whose
    tmux pane process is not the shell or foreground TUI itself.
    """

    pids = process_tree(root_pid)
    if not pids:
        return False, None, None
    observed = False
    booting_launcher = False
    weaker_codex: tuple[str, str | None, object] | None = None
    fallback_tui: tuple[str, str, object] | None = None
    for pid in pids:
        argv = _process_argv(pid)
        if argv is None:
            continue
        observed = True
        if _is_booting_launcher_wrapper(pid, argv):
            booting_launcher = True
        proc_identity = _parse_stat(pid)
        omp = _omp_recovery_metadata(pid, argv)
        if omp is not None:
            if owner_callback is not None:
                # Carry the observed generation to the SQLite write boundary;
                # a row CAS alone cannot detect an application exit/exec race.
                owner_callback(
                    _make_owner_revalidator(
                        pid,
                        proc_identity,
                        argv,
                        lambda p=pid, a=tuple(argv): _omp_recovery_metadata(p, a),
                        omp,
                    )
                )
            return True, *omp

        env = _process_environment(pid)
        is_codex_local, is_no_skill = _is_codex_local_process(argv, env)
        managed_argv = _managed_codex_observation_argv(pid, argv)
        managed_name = Path(managed_argv[0]).name.casefold() if managed_argv else ""
        codex_local_launcher: str | None = None
        if is_codex_local:
            cand_bin = _CODEX_LOCAL_NO_SKILL_BIN if is_no_skill else _CODEX_LOCAL_BIN
            if cand_bin.exists() and os.access(cand_bin, os.X_OK):
                codex_local_launcher = str(cand_bin)
        session_id = (
            _primary_codex_session_id(pid)
            if managed_name in {"codex", "codex-opencode"}
            else None
        )
        command = safe_codex_recovery_command(
            managed_argv,
            session_id=session_id,
            codex_local_launcher=codex_local_launcher,
        )
        if command is not None:
            cwd = _process_cwd(pid)
            if is_codex_local and codex_local_launcher is not None:
                if session_id is not None or _is_foreground_tty(proc_identity):
                    if owner_callback is not None and cwd is not None:
                        expected = (command, cwd)

                        def recompute_local(p=pid, a=tuple(argv), lch=codex_local_launcher):
                            m_argv = _managed_codex_observation_argv(p, a)
                            sid = _primary_codex_session_id(p)
                            cmd = safe_codex_recovery_command(
                                m_argv, session_id=sid, codex_local_launcher=lch
                            )
                            return (cmd, _process_cwd(p)) if cmd is not None else None

                        owner_callback(
                            _make_owner_revalidator(pid, proc_identity, argv, recompute_local, expected)
                        )
                    return True, command, cwd
                continue
            if session_id is not None:
                # Contained Codex deliberately enters a fresh session with
                # bubblewrap, so the native process has no host-side controlling
                # TTY. Its open primary rollout (source="cli") is stronger
                # identity evidence than host TTY ownership and already excludes
                # structured subagent rollouts.
                if authority_callback is not None and cwd is not None:
                    authority_callback(pid, command, cwd)
                return True, command, cwd
            if not _is_foreground_tty(proc_identity):
                continue
            if weaker_codex is None:
                weaker_codex = (command, cwd, None)
            continue

        agy = _agy_recovery_metadata(pid, argv, pids)
        if agy is not None:
            if owner_callback is not None:
                owner_callback(
                    _make_owner_revalidator(
                        pid,
                        proc_identity,
                        argv,
                        lambda p=pid, a=tuple(argv), tp=tuple(pids): _agy_recovery_metadata(p, a, tp),
                        agy,
                    )
                )
            return True, *agy

        oc2 = _opencode2_recovery_metadata(pid, argv, pids)
        if oc2 is not None:
            if owner_callback is not None:
                owner_callback(
                    _make_owner_revalidator(
                        pid,
                        proc_identity,
                        argv,
                        lambda p=pid, a=tuple(argv), tp=tuple(pids): _opencode2_recovery_metadata(p, a, tp),
                        oc2,
                    )
                )
            return True, *oc2

        pplx = _perplexity_recovery_metadata(pid, argv)
        if pplx is not None:
            if owner_callback is not None:
                owner_callback(
                    _make_owner_revalidator(
                        pid,
                        proc_identity,
                        argv,
                        lambda p=pid, a=tuple(argv): _perplexity_recovery_metadata(p, a),
                        pplx,
                    )
                )
            return True, *pplx

        claude_session_id = _primary_claude_session_id(pid) if _claude_process(argv) else None
        if claude_session_id is not None:
            command = safe_claude_recovery_command(
                ("cc-go-ulw", "--resume", claude_session_id)
            )
        else:
            command = safe_claude_recovery_command(argv)
        if command is not None:
            if not _is_foreground_tty(proc_identity):
                continue
            return True, command, _process_cwd(pid)

        if fallback_tui is None:
            tui = _safe_interactive_tui_recovery_metadata(pid, argv)
            if tui is not None:
                check = _make_owner_revalidator(
                    pid,
                    proc_identity,
                    argv,
                    lambda p=pid, a=tuple(argv): _safe_interactive_tui_recovery_metadata(p, a),
                    tui,
                )
                fallback_tui = (tui[0], tui[1], check)
    if weaker_codex is not None:
        return True, weaker_codex[0], weaker_codex[1]
    if fallback_tui is not None:
        if owner_callback is not None:
            owner_callback(fallback_tui[2])
        return True, fallback_tui[0], fallback_tui[1]
    if booting_launcher:
        return False, None, None
    return observed, None, None


def observe_recovery_metadata_with_context(record, root_pid: int, *, native_observer=None, owner_callback=None):
    """Observe context at the same primary-native boundary; keep tuple callers."""
    from .recovery_authority_context import RecoveryAuthorityError, capture_codex_context
    context = None

    def capture(pid, command, cwd):
        nonlocal context
        context = capture_codex_context(record, pid, command, cwd, proc=_PROC, native_observer=native_observer)

    try:
        observed, command, cwd = observe_recovery_metadata(root_pid, authority_callback=capture,
                                                         owner_callback=owner_callback)
    except RecoveryAuthorityError as exc:
        if str(exc) in {"native process generation changed during observation", "foreign process owner"}:
            # Positive reused/foreign owner evidence invalidates its transient
            # context while leaving the exact saved recipe untouched.
            return True, record.recovery_command, record.recovery_cwd, (None, None)
        return False, None, None, None
    except (OSError, ValueError, TypeError):
        # A raced process or source snapshot cannot strengthen its command.
        return False, None, None, None
    return observed, command, cwd, context


def observe_recovery_command(root_pid: int) -> tuple[bool, str | None]:
    """Compatibility wrapper returning only the observed recovery command."""

    observed, command, _cwd = observe_recovery_metadata(root_pid)
    return observed, command


def _parse_stat(pid: int) -> dict[str, int | str] | None:
    text = _read_text(f"{_PROC}/{pid}/stat")
    if not text or ")" not in text:
        return None
    try:
        before, rest_text = text.rsplit(")", 1)
        rest = rest_text.strip().split()
        if len(rest) < 20:
            return None
        return {
            "pid": int(before.split("(", 1)[0].strip()),
            "comm": before.split("(", 1)[1],
            "state": rest[0],
            "ppid": int(rest[1]),
            "pgrp": int(rest[2]),
            "tty_nr": int(rest[4]),
            "tpgid": int(rest[5]),
            "utime": int(rest[11]),
            "stime": int(rest[12]),
            "starttime": int(rest[19]),
        }
    except (IndexError, ValueError):
        return None


def _rss_bytes(pid: int) -> int:
    text = _read_text(f"{_PROC}/{pid}/statm")
    if not text:
        return 0
    try:
        resident_pages = int(text.split()[1])
        return resident_pages * _PAGE_SIZE
    except (IndexError, ValueError):
        return 0


def _total_jiffies() -> int:
    text = _read_text(f"{_PROC}/stat")
    if not text:
        return 0
    for line in text.splitlines():
        if line.startswith("cpu "):
            return sum(int(part) for part in line.split()[1:] if part.isdigit())
    return 0


def _boot_time() -> int:
    text = _read_text(f"{_PROC}/stat")
    if not text:
        return int(time.time())
    for line in text.splitlines():
        if line.startswith("btime "):
            try:
                return int(line.split()[1])
            except (IndexError, ValueError):
                break
    return int(time.time())


def _pid_alive(pid: int) -> bool:
    return os.path.exists(f"{_PROC}/{pid}")


def _direct_children_via_proc(pid: int) -> list[int] | None:
    """Return direct child PIDs using /proc task children files, or None if unsupported."""

    global _children_file_supported
    task_dir = f"{_PROC}/{pid}/task"
    try:
        tids = os.listdir(task_dir)
    except OSError:
        return [] if _children_file_supported else None

    children: list[int] = []
    saw_children_file = False
    for tid in tids:
        path = f"{task_dir}/{tid}/children"
        try:
            with open(path, "r", encoding="utf-8", errors="replace") as handle:
                data = handle.read().strip()
            saw_children_file = True
        except FileNotFoundError:
            continue
        except OSError:
            continue
        if not data:
            continue
        for part in data.split():
            try:
                children.append(int(part))
            except ValueError:
                continue
    if saw_children_file:
        _children_file_supported = True
        return children
    if _children_file_supported is False:
        return None
    # First miss may mean the kernel lacks the interface.
    _children_file_supported = False
    return None


def _children_map_full_scan() -> dict[int, list[int]]:
    """Scan /proc once. Expensive — only used as fallback and cached briefly."""

    global _children_cache
    now = time.monotonic()
    if _children_cache is not None and (now - _children_cache[0]) < _CHILDREN_CACHE_TTL:
        return _children_cache[1]

    children: dict[int, list[int]] = defaultdict(list)
    try:
        with os.scandir(_PROC) as entries:
            for entry in entries:
                name = entry.name
                if not name.isdigit():
                    continue
                stat = _parse_stat(int(name))
                if stat:
                    children[int(stat["ppid"])].append(int(stat["pid"]))
    except OSError:
        pass
    mapping = dict(children)
    _children_cache = (now, mapping)
    return mapping


def process_tree(root_pid: int) -> list[int]:
    """Return root_pid and live descendants.

    Fast path walks /proc/<pid>/task/<tid>/children (O(descendants)).
    Fallback builds a full ppid map once and reuses it for ~750ms.

    Behaviour matches the original full-scan walker: missing/invalid roots
    yield ``[]``, and the root is included when it has a readable ``stat``.
    """

    if not root_pid or _parse_stat(root_pid) is None:
        return []

    # Fast path: walk only the descendant cone.
    first = _direct_children_via_proc(root_pid)
    if first is not None:
        seen: set[int] = set()
        order: list[int] = []
        queue: deque[int] = deque([root_pid])
        while queue:
            pid = queue.popleft()
            if pid in seen:
                continue
            # Keep the same liveness rule as the full scan: only include PIDs
            # that still have a readable /proc/<pid>/stat (except we already
            # validated the root above).
            if pid != root_pid and _parse_stat(pid) is None:
                continue
            seen.add(pid)
            order.append(pid)
            kids = _direct_children_via_proc(pid)
            if kids:
                queue.extend(kids)
        return order

    # Slow fallback for ancient kernels: one cached full scan.
    children = _children_map_full_scan()
    seen = set()
    order = []
    queue = deque([root_pid])
    while queue:
        pid = queue.popleft()
        if pid in seen:
            continue
        seen.add(pid)
        order.append(pid)
        queue.extend(children.get(pid, []))
    return order


def process_tree_contains_codex(root_pid: int) -> bool | None:
    """Return whether a readable process tree contains a Codex CLI process.

    ``None`` means the tree could not be inspected completely enough to prove
    absence. Callers that might destroy or recreate a session should treat
    that state as unknown and fail closed rather than assuming an idle shell.
    """

    pids = process_tree(root_pid)
    if not pids:
        return None
    unreadable = False
    for pid in pids:
        argv = _process_argv(pid)
        if argv is None:
            unreadable = True
            continue
        if not argv:
            continue
        executable = Path(str(argv[0])).name.casefold()
        if executable == "codex" or executable.startswith("codex-"):
            return True
        if executable in {"node", "nodejs"} and len(argv) > 1:
            if Path(str(argv[1])).name.casefold() == "codex":
                return True
    return None if unreadable else False


class ResourceSampler:
    """Linux /proc sampler with no third-party dependency.

    CPU percentage is calculated like top: 100% roughly means one full CPU core.
    """

    def __init__(
        self,
        *,
        snapshot_cache_ttl: float = 0.75,
        max_cache_entries: int = 4096,
    ) -> None:
        self._previous: dict[int, tuple[int, int]] = {}
        self._boot_time = _boot_time()
        self._cpu_count = max(1, os.cpu_count() or 1)
        self._jiffies_cache: tuple[float, int] | None = None
        self.snapshot_cache_ttl = max(0.0, float(snapshot_cache_ttl))
        self.max_cache_entries = max(1, int(max_cache_entries))
        self._snapshot_cache: dict[int, tuple[float, ResourceSnapshot]] = {}
        self._bulk_refresh_cursor = 0

    def invalidate_cache(self, root_pid: int | None = None) -> None:
        """Drop cached resource snapshots after process-state changes."""
        if root_pid is None:
            self._snapshot_cache.clear()
            return
        self._snapshot_cache.pop(int(root_pid), None)

    def _cached_total_jiffies(self) -> int:
        now = time.monotonic()
        if self._jiffies_cache is not None and (now - self._jiffies_cache[0]) < 0.05:
            return self._jiffies_cache[1]
        value = _total_jiffies()
        self._jiffies_cache = (now, value)
        return value

    def _prune_caches(self) -> None:
        """Bound PID churn without evicting the whole working set at once."""

        while len(self._snapshot_cache) > self.max_cache_entries:
            oldest = next(iter(self._snapshot_cache))
            self._snapshot_cache.pop(oldest, None)
            self._previous.pop(oldest, None)
        while len(self._previous) > self.max_cache_entries:
            oldest = next(iter(self._previous))
            self._previous.pop(oldest, None)
            self._snapshot_cache.pop(oldest, None)

    def snapshot(self, root_pid: int | None) -> ResourceSnapshot:
        if not root_pid:
            return ResourceSnapshot(pid=None, exists=False)

        now = time.monotonic()
        if self.snapshot_cache_ttl:
            cached = self._snapshot_cache.get(int(root_pid))
            if cached is not None and now < cached[0]:
                self._snapshot_cache.pop(int(root_pid), None)
                self._snapshot_cache[int(root_pid)] = cached
                return cached[1]

        pids = process_tree(root_pid)
        if not pids:
            snap = ResourceSnapshot(pid=root_pid, exists=False)
            self._previous.pop(int(root_pid), None)
            if self.snapshot_cache_ttl:
                self._snapshot_cache.pop(int(root_pid), None)
                self._snapshot_cache[int(root_pid)] = (now + self.snapshot_cache_ttl, snap)
            self._prune_caches()
            return snap

        total_proc_jiffies = 0
        memory = 0
        state = "unknown"
        root_start = None

        for pid in pids:
            stat = _parse_stat(pid)
            if not stat:
                continue
            total_proc_jiffies += int(stat["utime"]) + int(stat["stime"])
            memory += _rss_bytes(pid)
            if pid == root_pid:
                state = str(stat["state"])
                root_start = int(stat["starttime"])

        total_jiffies = self._cached_total_jiffies()
        cpu_percent = 0.0
        # Reinsert to keep dict order as a tiny LRU for the bounded churn cache.
        previous = self._previous.pop(root_pid, None)
        if previous and total_jiffies > previous[1]:
            proc_delta = max(0, total_proc_jiffies - previous[0])
            total_delta = max(1, total_jiffies - previous[1])
            cpu_percent = (proc_delta / total_delta) * 100.0 * self._cpu_count
        self._previous[root_pid] = (total_proc_jiffies, total_jiffies)

        runtime = 0.0
        if root_start is not None:
            start_epoch = self._boot_time + (root_start / _CLK_TCK)
            runtime = max(0.0, time.time() - start_epoch)

        snap = ResourceSnapshot(
            pid=root_pid,
            exists=True,
            state=state,
            cpu_percent=cpu_percent,
            memory_bytes=memory,
            runtime_seconds=runtime,
            process_count=len(pids),
        )
        if self.snapshot_cache_ttl:
            self._snapshot_cache.pop(int(root_pid), None)
            self._snapshot_cache[int(root_pid)] = (now + self.snapshot_cache_ttl, snap)
        self._prune_caches()
        return snap

    def snapshots(
        self,
        root_pids: list[int | None],
        *,
        refresh_limit: int | None = None,
    ) -> list[ResourceSnapshot]:
        """Sample many roots with an optional round-robin refresh budget.

        A GTK refresh over thousands of agents must not synchronously walk every
        process tree. Fresh cache entries are always reused. At most
        ``refresh_limit`` stale/missing entries are sampled; the rest retain a
        stale snapshot or a lightweight "known by the mux, sample pending"
        placeholder until a later round.
        """

        if refresh_limit is None:
            return [self.snapshot(pid) for pid in root_pids]

        clean_limit = max(0, int(refresh_limit))
        now = time.monotonic()
        unique_pids = list(dict.fromkeys(int(pid) for pid in root_pids if pid))
        chosen: set[int] = set()
        if unique_pids and clean_limit:
            index = self._bulk_refresh_cursor % len(unique_pids)
            inspected = 0
            while inspected < len(unique_pids) and len(chosen) < clean_limit:
                pid = unique_pids[index]
                cached = self._snapshot_cache.get(pid)
                if cached is None or now >= cached[0]:
                    chosen.add(pid)
                index = (index + 1) % len(unique_pids)
                inspected += 1
            self._bulk_refresh_cursor = index

        refreshed = {pid: self.snapshot(pid) for pid in chosen}
        results: list[ResourceSnapshot] = []
        for root_pid in root_pids:
            if not root_pid:
                results.append(ResourceSnapshot(pid=None, exists=False))
                continue
            pid = int(root_pid)
            if pid in refreshed:
                results.append(refreshed[pid])
                continue
            cached = self._snapshot_cache.get(pid)
            if cached is not None:
                results.append(cached[1])
                continue
            # pane_pids supplied this PID, so represent it as live-but-pending
            # instead of falsely marking the remembered session missing.
            results.append(ResourceSnapshot(pid=pid, exists=True, state="unknown"))
        return results


def format_bytes(value: int) -> str:
    units = ["B", "KiB", "MiB", "GiB", "TiB"]
    amount = float(value)
    for unit in units:
        if amount < 1024.0 or unit == units[-1]:
            if unit == "B":
                return f"{int(amount)} {unit}"
            return f"{amount:.1f} {unit}"
        amount /= 1024.0
    return f"{amount:.1f} TiB"
