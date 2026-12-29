import json
import os
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

from termdeck import resources as resources_module
from termdeck.resources import (
    ResourceSampler,
    _clear_codex_session_caches,
    _managed_codex_observation_argv,
    _primary_claude_session_id,
    _primary_codex_session_id,
    format_bytes,
    observe_recovery_command,
    observe_recovery_metadata,
    process_tree,
    process_tree_contains_codex,
    safe_claude_recovery_command,
    safe_codex_recovery_command,
)


class ResourceTests(unittest.TestCase):
    def test_managed_codex_observation_strips_only_exact_private_state_override(self):
        home = "/private/terminal-auth/auth-one"
        argv = (
            "/usr/bin/codex",
            "-c",
            f'sqlite_home="{home}"',
            "--dangerously-bypass-hook-trust",
            "--yolo",
            "resume",
            "019f71b3-fa32-7251-bac3-c628f34dd154",
        )
        with tempfile.TemporaryDirectory() as tmp:
            proc = Path(tmp) / "proc"
            target = proc / "123"
            target.mkdir(parents=True)
            (target / "environ").write_bytes(
                f"CODEX_HOME={home}\0PATH=/usr/bin\0".encode()
            )
            with mock.patch("termdeck.resources._PROC", str(proc)):
                cleaned = _managed_codex_observation_argv(123, argv)
                mismatch = _managed_codex_observation_argv(
                    123,
                    (*argv[:2], 'sqlite_home="/private/other"', *argv[3:]),
                )

        self.assertEqual(
            cleaned,
            (
                "/usr/bin/codex",
                "--yolo",
                "resume",
                "019f71b3-fa32-7251-bac3-c628f34dd154",
            ),
        )
        self.assertIn('sqlite_home="/private/other"', mismatch)

    def test_claude_recovery_command_accepts_only_one_exact_uuid(self):
        session_id = "d2a7ed1b-d6fd-45de-8342-5f10cfed3c07"
        expected = f"cc-go-ulw --resume {session_id}"
        self.assertEqual(
            safe_claude_recovery_command(["cc-go-ulw", "--resume", session_id]),
            expected,
        )
        rejected = [
            ["cc-go-ulw"],
            ["cc-go-ulw", "--resume"],
            ["cc-go-ulw", "--resume", "latest"],
            ["cc-go-ulw", "--resume", session_id, "extra prompt"],
            ["cc-go-ulw", "-r", session_id],
            ["claude", "--resume", session_id],
            ["bash", "-lc", expected],
            ["cc-go-ulw-real", "--resume", session_id],
            ["/home/example/.local/bin/cc-go-ulw", "--resume", session_id],
            ["cc-go-ulw", "--resume", session_id.upper()],
        ]
        for argv in rejected:
            with self.subTest(argv=argv):
                self.assertIsNone(safe_claude_recovery_command(argv))

    def test_codex_recovery_command_preserves_only_restart_safe_flags(self):
        session_id = "019f71b3-fa32-7251-bac3-c628f34dd154"
        self.assertEqual(
            safe_codex_recovery_command(["/usr/bin/codex", "--yolo", "--search"]),
            "codex --yolo --search",
        )
        self.assertEqual(
            safe_codex_recovery_command(
                ["/usr/bin/codex", "--yolo", "--search"],
                session_id=session_id,
            ),
            f"codex --yolo --search resume {session_id}",
        )
        self.assertEqual(
            safe_codex_recovery_command(
                ["/usr/bin/codex", "--yolo", "resume", session_id]
            ),
            f"codex --yolo resume {session_id}",
        )
        self.assertIsNone(safe_codex_recovery_command(["bash", "-lc", "codex --yolo"]))
        self.assertIsNone(safe_codex_recovery_command(["codex", "fix this private prompt"]))
        self.assertIsNone(safe_codex_recovery_command(["codex", "resume", "latest"]))
        self.assertIsNone(
            safe_codex_recovery_command(["codex", "--config", "api_key=secret"])
        )

    def test_primary_codex_session_id_excludes_subagent_rollouts(self):
        primary_id = "019f71b3-fa32-7251-bac3-c628f34dd154"
        subagent_id = "019f72ee-6244-7322-b922-660fcdcc91e7"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proc = root / "proc"
            fd_dir = proc / "123" / "fd"
            fd_dir.mkdir(parents=True)
            sessions = root / "sessions"
            sessions.mkdir()
            primary = sessions / f"rollout-primary-{primary_id}.jsonl"
            subagent = sessions / f"rollout-subagent-{subagent_id}.jsonl"
            primary.write_text(
                json.dumps(
                    {
                        "payload": {
                            "id": primary_id,
                            "cwd": "/workspace/project",
                            "originator": "codex-tui",
                            "source": "cli",
                        }
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            subagent.write_text(
                json.dumps(
                    {
                        "payload": {
                            "id": subagent_id,
                            "cwd": "/workspace/project",
                            "originator": "codex-tui",
                            "source": {
                                "subagent": {
                                    "thread_spawn": {"parent_thread_id": primary_id}
                                }
                            },
                        }
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            (fd_dir / "5").symlink_to(primary)
            (fd_dir / "6").symlink_to(subagent)

            with mock.patch("termdeck.resources._PROC", str(proc)), mock.patch(
                "termdeck.resources._process_cwd",
                return_value="/workspace/project",
            ):
                observed = _primary_codex_session_id(123)

        self.assertEqual(observed, primary_id)

    def test_primary_claude_session_id_excludes_nested_subagent_jsonl(self):
        primary_id = "d2a7ed1b-d6fd-45de-8342-5f10cfed3c07"
        subagent_id = "019f72ee-6244-7322-b922-660fcdcc91e7"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proc = root / "proc"
            fd_dir = proc / "123" / "fd"
            fd_dir.mkdir(parents=True)
            project = root / ".claude" / "projects" / "-workspace-project"
            project.mkdir(parents=True)
            primary = project / f"{primary_id}.jsonl"
            primary.write_text(
                json.dumps(
                    {
                        "sessionId": primary_id,
                        "cwd": "/workspace/project",
                        "type": "user",
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            subagents = project / primary_id / "subagents"
            subagents.mkdir(parents=True)
            subagent = subagents / f"{subagent_id}.jsonl"
            subagent.write_text(
                json.dumps(
                    {
                        "sessionId": subagent_id,
                        "cwd": "/workspace/project",
                        "type": "user",
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            (fd_dir / "5").symlink_to(primary)
            (fd_dir / "6").symlink_to(subagent)

            with mock.patch("termdeck.resources._PROC", str(proc)), mock.patch(
                "termdeck.resources._process_cwd",
                return_value="/workspace/project",
            ):
                observed = _primary_claude_session_id(123)

        self.assertEqual(observed, primary_id)

    def test_recovery_observation_finds_codex_below_terminal_and_shell_wrappers(self):
        argv_by_pid = {
            100: ("/home/arch/.local/bin/kiro-cli-term",),
            101: ("/usr/bin/bash",),
            102: ("/usr/bin/codex", "--yolo"),
            103: ("/usr/bin/rg", "needle"),
        }
        session_id = "019f71b3-fa32-7251-bac3-c628f34dd154"
        with mock.patch("termdeck.resources.process_tree", return_value=[100, 101, 102, 103]), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=lambda pid: argv_by_pid[pid],
        ), mock.patch(
            "termdeck.resources._parse_stat",
            return_value={"tty_nr": 86, "pgrp": 102, "tpgid": 102},
        ), mock.patch(
            "termdeck.resources._process_cwd",
            return_value="/8tb/projects/example",
        ), mock.patch(
            "termdeck.resources._primary_codex_session_id",
            side_effect=lambda pid: session_id if pid == 102 else None,
        ) as primary:
            observed, command, cwd = observe_recovery_metadata(100)

        primary.assert_called_once_with(102)
        self.assertTrue(observed)
        self.assertEqual(command, f"codex --yolo resume {session_id}")
        self.assertEqual(cwd, "/8tb/projects/example")

    def test_recovery_observation_accepts_exact_contained_codex_without_host_tty(self):
        session_id = "019f71b3-fa32-7251-bac3-c628f34dd154"
        with mock.patch(
            "termdeck.resources.process_tree",
            return_value=[100, 101],
        ), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=[("bash",), ("/usr/bin/codex", "--yolo", "resume", session_id)],
        ), mock.patch(
            "termdeck.resources._parse_stat",
            return_value={"tty_nr": 0, "pgrp": 101, "tpgid": -1},
        ), mock.patch(
            "termdeck.resources._process_cwd",
            return_value="/workspace/project",
        ), mock.patch(
            "termdeck.resources._primary_codex_session_id",
            side_effect=lambda pid: session_id if pid == 101 else None,
        ):
            observed, command, cwd = observe_recovery_metadata(100)

        self.assertTrue(observed)
        self.assertEqual(command, f"codex --yolo resume {session_id}")
        self.assertEqual(cwd, "/workspace/project")

    def test_recovery_observation_canonicalizes_foreground_claude_session(self):
        session_id = "d2a7ed1b-d6fd-45de-8342-5f10cfed3c07"
        argv_by_pid = {
            100: ("/usr/bin/bash",),
            101: ("/home/arch/.local/share/claude/versions/2.1.226", "--settings", "{}"),
        }
        with mock.patch(
            "termdeck.resources.process_tree",
            return_value=[100, 101],
        ), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=lambda pid: argv_by_pid[pid],
        ), mock.patch(
            "termdeck.resources._parse_stat",
            return_value={"tty_nr": 86, "pgrp": 101, "tpgid": 101},
        ), mock.patch(
            "termdeck.resources._process_cwd",
            return_value="/workspace/project",
        ), mock.patch(
            "termdeck.resources._primary_codex_session_id",
            return_value=None,
        ), mock.patch(
            "termdeck.resources._primary_claude_session_id",
            side_effect=lambda pid: session_id if pid == 101 else None,
        ):
            observed, command, cwd = observe_recovery_metadata(100)

        self.assertTrue(observed)
        self.assertEqual(command, f"cc-go-ulw --resume {session_id}")
        self.assertEqual(cwd, "/workspace/project")

    def test_recovery_observation_prefers_native_exact_uuid_over_node_launcher(self):
        session_id = "019f71b3-fa32-7251-bac3-c628f34dd154"
        argv_by_pid = {
            100: ("bash",),
            101: ("/usr/bin/node", "/usr/bin/codex", "--yolo"),
            102: ("/usr/bin/codex", "--yolo"),
        }

        def argv(pid):
            if pid == 101:
                return ("/usr/bin/codex", "--yolo")
            return argv_by_pid[pid]

        with mock.patch(
            "termdeck.resources.process_tree",
            return_value=[100, 101, 102],
        ), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=argv,
        ), mock.patch(
            "termdeck.resources._parse_stat",
            return_value={"tty_nr": 86, "pgrp": 200, "tpgid": 200},
        ), mock.patch(
            "termdeck.resources._process_cwd",
            return_value="/workspace/project",
        ), mock.patch(
            "termdeck.resources._primary_codex_session_id",
            side_effect=lambda pid: session_id if pid == 102 else None,
        ):
            observed, command, cwd = observe_recovery_metadata(100)

        self.assertTrue(observed)
        self.assertEqual(command, f"codex --yolo resume {session_id}")
        self.assertEqual(cwd, "/workspace/project")

    def test_recovery_observation_distinguishes_idle_shell_from_unreadable_tree(self):
        with mock.patch("termdeck.resources.process_tree", return_value=[100, 101]), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=[("kiro-cli-term",), ("bash",)],
        ):
            self.assertEqual(observe_recovery_command(100), (True, None))

        with mock.patch("termdeck.resources.process_tree", return_value=[]):
            self.assertEqual(observe_recovery_command(100), (False, None))

    def test_background_codex_is_not_marked_for_foreground_replay(self):
        with mock.patch("termdeck.resources.process_tree", return_value=[100, 101]), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=[("bash",), ("codex", "--yolo")],
        ), mock.patch(
            "termdeck.resources._parse_stat",
            return_value={"tty_nr": 86, "pgrp": 101, "tpgid": 100},
        ), mock.patch(
            "termdeck.resources._primary_codex_session_id",
            return_value=None,
        ):
            self.assertEqual(observe_recovery_command(100), (True, None))

    def test_current_process_snapshot(self):
        sampler = ResourceSampler()
        first = sampler.snapshot(os.getpid())
        time.sleep(0.02)
        second = sampler.snapshot(os.getpid())
        self.assertTrue(second.exists)
        self.assertEqual(second.pid, os.getpid())
        self.assertGreaterEqual(second.memory_bytes, 1)
        self.assertGreaterEqual(second.process_count, 1)
        self.assertGreaterEqual(second.cpu_percent, 0.0)

    def test_process_tree_contains_self(self):
        self.assertIn(os.getpid(), process_tree(os.getpid()))

    def test_process_tree_includes_direct_children(self):
        children = [subprocess.Popen(["sleep", "2"]) for _ in range(3)]
        try:
            time.sleep(0.05)
            tree = set(process_tree(os.getpid()))
            self.assertIn(os.getpid(), tree)
            for child in children:
                self.assertIn(child.pid, tree)
        finally:
            for child in children:
                child.kill()
                child.wait(timeout=30)

    def test_process_tree_missing_pid_is_empty(self):
        self.assertEqual(process_tree(0), [])
        self.assertEqual(process_tree(999_999_999), [])

    def test_process_tree_is_fast_for_small_trees(self):
        # Guard against regressions that reintroduce full /proc scans per call.
        root = os.getpid()
        process_tree(root)  # warm
        started = time.perf_counter()
        for _ in range(100):
            process_tree(root)
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        # Full /proc scans are typically multi-ms each; fast walk should be << 50ms total.
        self.assertLess(elapsed_ms, 250.0, f"process_tree too slow: {elapsed_ms:.1f}ms for 100 calls")

    def test_process_tree_contains_codex_detects_native_and_node_launcher(self):
        with mock.patch("termdeck.resources.process_tree", return_value=[100, 101]), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=[("/bin/bash",), ("/usr/bin/codex", "--yolo")],
        ):
            self.assertTrue(process_tree_contains_codex(100))

        with mock.patch("termdeck.resources.process_tree", return_value=[100, 101]), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=[("/bin/bash",), ("/usr/bin/node", "/opt/openai/codex")],
        ):
            self.assertTrue(process_tree_contains_codex(100))

    def test_process_tree_contains_codex_proves_absence_only_when_fully_readable(self):
        with mock.patch("termdeck.resources.process_tree", return_value=[100, 101]), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=[("/bin/bash",), ("/usr/bin/python", "worker.py")],
        ):
            self.assertFalse(process_tree_contains_codex(100))

        with mock.patch("termdeck.resources.process_tree", return_value=[100, 101]), mock.patch(
            "termdeck.resources._process_argv",
            side_effect=[("/bin/bash",), None],
        ):
            self.assertIsNone(process_tree_contains_codex(100))

        with mock.patch("termdeck.resources.process_tree", return_value=[]):
            self.assertIsNone(process_tree_contains_codex(100))


    def test_snapshot_uses_short_lived_cache(self):
        sampler = ResourceSampler(snapshot_cache_ttl=60)
        with mock.patch("termdeck.resources.process_tree", return_value=[123]) as tree,              mock.patch("termdeck.resources._parse_stat", return_value={"utime": 1, "stime": 1, "state": "S", "starttime": 1}),              mock.patch("termdeck.resources._rss_bytes", return_value=4096),              mock.patch.object(sampler, "_cached_total_jiffies", return_value=1000):
            first = sampler.snapshot(123)
            second = sampler.snapshot(123)
        self.assertIs(first, second)
        tree.assert_called_once_with(123)

    def test_snapshot_cache_invalidation_forces_resample(self):
        sampler = ResourceSampler(snapshot_cache_ttl=60)
        with mock.patch("termdeck.resources.process_tree", return_value=[123]) as tree,              mock.patch("termdeck.resources._parse_stat", return_value={"utime": 1, "stime": 1, "state": "S", "starttime": 1}),              mock.patch("termdeck.resources._rss_bytes", return_value=4096),              mock.patch.object(sampler, "_cached_total_jiffies", return_value=1000):
            first = sampler.snapshot(123)
            sampler.invalidate_cache(123)
            second = sampler.snapshot(123)
        self.assertIsNot(first, second)
        self.assertEqual(tree.call_count, 2)

    def test_two_thousand_roots_obey_round_robin_refresh_budget(self):
        sampler = ResourceSampler(snapshot_cache_ttl=0)
        roots = list(range(1, 2001))
        stat = {"utime": 1, "stime": 1, "state": "S", "starttime": 1}
        with mock.patch("termdeck.resources.process_tree", side_effect=lambda pid: [pid]) as tree, \
             mock.patch("termdeck.resources._parse_stat", return_value=stat), \
             mock.patch("termdeck.resources._rss_bytes", return_value=4096), \
             mock.patch.object(sampler, "_cached_total_jiffies", return_value=1000):
            first = sampler.snapshots(roots, refresh_limit=128)
            second = sampler.snapshots(roots, refresh_limit=128)

        self.assertEqual(len(first), 2000)
        self.assertEqual(len(second), 2000)
        self.assertEqual(tree.call_count, 256)
        self.assertEqual(sum(snapshot.state == "unknown" for snapshot in first), 1872)
        first_sampled = {snapshot.pid for snapshot in first if snapshot.state != "unknown"}
        second_sampled = {snapshot.pid for snapshot in second if snapshot.state != "unknown"}
        self.assertTrue(first_sampled.isdisjoint(second_sampled))

    def test_pid_churn_caches_are_bounded(self):
        sampler = ResourceSampler(snapshot_cache_ttl=60, max_cache_entries=4)
        stat = {"utime": 1, "stime": 1, "state": "S", "starttime": 1}
        with mock.patch("termdeck.resources.process_tree", side_effect=lambda pid: [pid]), \
             mock.patch("termdeck.resources._parse_stat", return_value=stat), \
             mock.patch("termdeck.resources._rss_bytes", return_value=4096), \
             mock.patch.object(sampler, "_cached_total_jiffies", return_value=1000):
            for pid in range(1, 11):
                sampler.snapshot(pid)

        self.assertLessEqual(len(sampler._snapshot_cache), 4)
        self.assertLessEqual(len(sampler._previous), 4)
        self.assertEqual(set(sampler._snapshot_cache), {7, 8, 9, 10})

    def test_format_bytes(self):
        self.assertEqual(format_bytes(1), "1 B")
        self.assertEqual(format_bytes(1024), "1.0 KiB")


    def test_managed_codex_opencode_observation_canonicalizes_safe_provider_decoration(self):
        session_id = "019f71b3-fa32-7251-bac3-c628f34dd154"
        home = "/private/terminal-auth/auth-one"
        argv = (
            "/opt/openai/codex",
            "-c", 'model_provider="opencode_bridge"',
            "-c", 'model_catalog_json="/home/test/.local/state/codex-opencode/models.catalog.json"',
            "-c", 'model_providers.opencode_bridge.name="OpenCode"',
            "-c", 'model_providers.opencode_bridge.base_url="http://127.0.0.1:4141/v1"',
            "-c", 'model_providers.opencode_bridge.env_key="CODEX_OPENCODE_PROXY_KEY"',
            "-c", 'model_providers.opencode_bridge.wire_api="responses"',
            "-c", 'model_providers.opencode_bridge.requires_openai_auth=false',
            "-m", "opencode-go/ox-alpha-free",
            "--yolo",
        )
        with tempfile.TemporaryDirectory() as tmp:
            proc = Path(tmp) / "proc"
            target = proc / "123"
            target.mkdir(parents=True)
            (target / "environ").write_bytes(
                (
                    f"CODEX_HOME={home}\0HOME=/home/test\0"
                    "CODEX_OPENCODE_PROXY_KEY=local-only\0"
                ).encode()
            )
            malformed_argv = tuple(
                (
                    'model_providers.opencode_bridge.base_url="http://127.0.0.1:not-a-port/v1"'
                    if part.startswith("model_providers.opencode_bridge.base_url=")
                    else part
                )
                for part in argv
            )
            with mock.patch("termdeck.resources._PROC", str(proc)):
                cleaned = _managed_codex_observation_argv(123, argv)
                malformed = _managed_codex_observation_argv(123, malformed_argv)

        self.assertEqual(malformed, malformed_argv)
        self.assertEqual(
            cleaned,
            ("codex-opencode", "-m", "opencode-go/ox-alpha-free", "--yolo"),
        )
        self.assertEqual(
            safe_codex_recovery_command(cleaned, session_id=session_id),
            f"codex-opencode -m opencode-go/ox-alpha-free --yolo resume {session_id}",
        )

    def test_fdless_codex_session_is_recovered_from_unique_start_bound_rollout(self):
        session_id = "019f71b3-fa32-7251-bac3-c628f34dd154"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proc = root / "proc"
            pid_dir = proc / "123"
            (pid_dir / "fd").mkdir(parents=True)
            home = root / "home"
            codex_home = root / "private-codex"
            (home / ".codex" / "sessions" / "1970" / "01" / "01").mkdir(parents=True)
            codex_home.mkdir()
            (pid_dir / "environ").write_bytes(
                f"HOME={home}\0CODEX_HOME={codex_home}\0".encode()
            )
            # starttime=5000 ticks, btime=1000, so process start is epoch 1050.
            (pid_dir / "stat").write_text(
                "123 (codex) S 1 123 123 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5000 0 0 0\n"
            )
            (proc / "stat").write_text("btime 1000\n")
            rollout = home / ".codex" / "sessions" / "1970" / "01" / "01" / f"rollout-{session_id}.jsonl"
            rollout.write_text(
                json.dumps(
                    {
                        "payload": {
                            "id": session_id,
                            "cwd": "/workspace/project",
                            "source": "cli",
                            "timestamp": "1970-01-01T00:17:31Z",
                        }
                    }
                )
                + "\n"
            )

            _clear_codex_session_caches()
            self.addCleanup(_clear_codex_session_caches)
            with mock.patch("termdeck.resources._PROC", str(proc)), mock.patch(
                "termdeck.resources._process_cwd", return_value="/workspace/project"
            ), mock.patch(
                "termdeck.resources._codex_rollout_metadata",
                wraps=resources_module._codex_rollout_metadata,
            ) as metadata_reader:
                first = _primary_codex_session_id(123)
                second = _primary_codex_session_id(123)

        self.assertEqual(first, session_id)
        self.assertEqual(second, session_id)
        self.assertEqual(metadata_reader.call_count, 1)

    def test_fdless_codex_session_rejects_ambiguous_start_bound_rollouts(self):
        session_ids = (
            "019f71b3-fa32-7251-bac3-c628f34dd154",
            "019f71b3-fa32-7251-bac3-c628f34dd155",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proc = root / "proc"
            pid_dir = proc / "123"
            (pid_dir / "fd").mkdir(parents=True)
            home = root / "home"
            codex_home = root / "private-codex"
            sessions = home / ".codex" / "sessions" / "1970" / "01" / "01"
            sessions.mkdir(parents=True)
            codex_home.mkdir()
            (pid_dir / "environ").write_bytes(
                f"HOME={home}\0CODEX_HOME={codex_home}\0".encode()
            )
            (pid_dir / "stat").write_text(
                "123 (codex) S 1 123 123 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5000 0 0 0\n"
            )
            (proc / "stat").write_text("btime 1000\n")
            for second, session_id in enumerate(session_ids, start=31):
                (sessions / f"rollout-{session_id}.jsonl").write_text(
                    json.dumps(
                        {
                            "payload": {
                                "id": session_id,
                                "cwd": "/workspace/project",
                                "source": "cli",
                                "timestamp": f"1970-01-01T00:17:{second:02d}Z",
                            }
                        }
                    )
                    + "\n",
                    encoding="utf-8",
                )

            _clear_codex_session_caches()
            self.addCleanup(_clear_codex_session_caches)
            with mock.patch("termdeck.resources._PROC", str(proc)), mock.patch(
                "termdeck.resources._process_cwd", return_value="/workspace/project"
            ):
                observed = _primary_codex_session_id(123)

        self.assertIsNone(observed)

    def test_codex_rollout_metadata_rejects_symlinked_files(self):
        session_id = "019f71b3-fa32-7251-bac3-c628f34dd154"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / f"target-{session_id}.jsonl"
            link = root / f"rollout-{session_id}.jsonl"
            target.write_text(
                json.dumps(
                    {
                        "payload": {
                            "id": session_id,
                            "cwd": "/workspace/project",
                            "source": "cli",
                            "timestamp": "1970-01-01T00:17:31Z",
                        }
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            link.symlink_to(target)

            direct = resources_module._codex_rollout_metadata(target)
            through_link = resources_module._codex_rollout_metadata(link)

        self.assertIsNotNone(direct)
        self.assertIsNone(through_link)


if __name__ == "__main__":
    unittest.main()


def test_omp_resume_requires_current_foreground_breadcrumb_and_native_identity(tmp_path, monkeypatch):
    import shlex
    executable = str(tmp_path / "bin" / "omp")
    agent = tmp_path / ".omp" / "agent"
    breadcrumbs = agent / "terminal-sessions"
    breadcrumbs.mkdir(parents=True)
    cwd = tmp_path / "work space"
    cwd.mkdir()
    native = agent / "exact session.jsonl"
    native.write_text(json.dumps({"type": "title", "title": "private"}) + "\n" +
        json.dumps({"type": "session", "id": "d2a7ed1b-d6fd-45de-8342-5f10cfed3c07", "cwd": str(cwd)}) + "\n")
    native.chmod(0o600)
    cwdstat = cwd.stat()
    breadcrumb = breadcrumbs / "pts-17"
    breadcrumb.write_text(f"{cwd}\n{native}\ncwdstat {cwdstat.st_dev} {cwdstat.st_ino}\n")
    breadcrumb.chmod(0o600)
    identity = {"tty_nr": 17, "pgrp": 123, "tpgid": 123, "starttime": 100}
    monkeypatch.setattr(resources_module, "_parse_stat", lambda _: dict(identity))
    monkeypatch.setattr(resources_module, "_process_cwd", lambda _: str(cwd))
    monkeypatch.setattr(resources_module, "_process_environment", lambda _: {"HOME": str(tmp_path)})
    monkeypatch.setattr(resources_module, "_boot_time", lambda: int(time.time()) - 30)
    monkeypatch.setattr(resources_module.os, "readlink", lambda _: "/dev/pts/17")
    result = resources_module._omp_recovery_metadata(123, [executable])
    assert result == (shlex.join(["env", "HOME=" + str(tmp_path), "PI_CODING_AGENT_DIR=" + str(agent),
                                 executable, "--resume", str(native)]), str(cwd))
    identity["tpgid"] = 456
    assert resources_module._omp_recovery_metadata(123, [executable]) is None
    identity["tpgid"] = 123
    os.utime(breadcrumb, (1, 1))
    assert resources_module._omp_recovery_metadata(123, [executable]) is None
    os.utime(breadcrumb, None)
    original_header = native.read_bytes()
    read_prefix = resources_module._owned_regular_prefix
    def replace_native_after_read(path, limit):
        value = read_prefix(path, limit)
        if path == native:
            native.write_text(json.dumps({"type": "session", "id": "e3a7ed1b-d6fd-45de-8342-5f10cfed3c07", "cwd": str(cwd)}) + "\n")
        return value
    with mock.patch.object(resources_module, "_owned_regular_prefix", side_effect=replace_native_after_read):
        assert resources_module._omp_recovery_metadata(123, [executable]) is None
    native.write_bytes(original_header)
    assert resources_module._omp_recovery_metadata(123, [executable]) == result
    reads = 0
    def replace_after_final_read(path, limit):
        nonlocal reads
        value = read_prefix(path, limit)
        if path == native:
            reads += 1
            if reads == 2:
                native.write_text(json.dumps({"type": "session", "id": "e3a7ed1b-d6fd-45de-8342-5f10cfed3c07", "cwd": str(cwd)}) + "\n")
        return value
    with mock.patch.object(resources_module, "_owned_regular_prefix", side_effect=replace_after_final_read):
        assert resources_module._omp_recovery_metadata(123, [executable]) is None
    native.write_bytes(original_header)
    native.write_text(json.dumps({"type": "session", "id": "not-an-id", "cwd": str(cwd)}) + "\n")
    assert resources_module._omp_recovery_metadata(123, [executable]) is None
    assert resources_module._omp_recovery_metadata(123, ["sh", "-c", "omp"]) is None



def test_omp_owner_revalidator_rejects_process_generation_change(monkeypatch):
    identity = {"starttime": 100, "tty_nr": 17, "pgrp": 123, "tpgid": 123}
    monkeypatch.setattr(resources_module, "process_tree", lambda _: [123])
    monkeypatch.setattr(resources_module, "_process_argv", lambda _: ["omp"])
    monkeypatch.setattr(resources_module, "_parse_stat", lambda _: dict(identity))
    metadata = ("omp --resume /exact/native.jsonl", "/work")
    monkeypatch.setattr(resources_module, "_omp_recovery_metadata", lambda *_: metadata)
    checks = []
    assert resources_module.observe_recovery_metadata(123, owner_callback=checks.append) == (True, *metadata)
    assert len(checks) == 1 and checks[0]()
    identity["starttime"] += 1
    assert not checks[0]()


def test_omp_bare_argv_resolves_physical_proc_exe(tmp_path, monkeypatch):
    import shlex
    exe_path = tmp_path / "omp"
    exe_path.write_text("#!/bin/sh\n")
    exe_path.chmod(0o700)
    agent = tmp_path / ".omp" / "agent"
    breadcrumbs = agent / "terminal-sessions"
    breadcrumbs.mkdir(parents=True)
    cwd = tmp_path / "proj"
    cwd.mkdir()
    native = agent / "session.jsonl"
    native.write_text(
        json.dumps({"type": "session", "id": "d2a7ed1b-d6fd-45de-8342-5f10cfed3c07", "cwd": str(cwd)}) + "\n"
    )
    native.chmod(0o600)
    cwdstat = cwd.stat()
    breadcrumb = breadcrumbs / "pts-42"
    breadcrumb.write_text(f"{cwd}\n{native}\ncwdstat {cwdstat.st_dev} {cwdstat.st_ino}\n")
    breadcrumb.chmod(0o600)
    identity = {"tty_nr": 42, "pgrp": 123, "tpgid": 123, "starttime": 100}
    monkeypatch.setattr(resources_module, "_parse_stat", lambda _: dict(identity))
    monkeypatch.setattr(resources_module, "_process_cwd", lambda _: str(cwd))
    monkeypatch.setattr(resources_module, "_process_environment", lambda _: {"HOME": str(tmp_path)})
    monkeypatch.setattr(resources_module, "_boot_time", lambda: int(time.time()) - 30)
    monkeypatch.setattr(resources_module.os, "readlink", lambda p: str(exe_path) if p.endswith("/exe") else "/dev/pts/42")

    result = resources_module._omp_recovery_metadata(123, ["omp", "--resume", "d2a7ed1b-d6fd-45de-8342-5f10cfed3c07"])
    assert result == (
        shlex.join(["env", f"HOME={tmp_path}", f"PI_CODING_AGENT_DIR={agent}", str(exe_path), "--resume", str(native)]),
        str(cwd),
    )
    assert resources_module._omp_recovery_metadata(123, ["sh", "-c", "omp"]) is None


def test_codex_and_codex_local_compute_fabric_and_post_resume_flags(tmp_path, monkeypatch):
    import sqlite3

    session_id = "01a2a93d-3087-7bd1-a1a5-2ee13943b57c"
    proc = tmp_path / "proc"
    pid_dir = proc / "200"
    (pid_dir / "fd").mkdir(parents=True)
    cl_home = tmp_path / "cl-home"
    (cl_home / "thread-writer-locks").mkdir(parents=True)
    lock = cl_home / "thread-writer-locks" / f"{session_id}.lock"
    lock.write_text("")
    (pid_dir / "fd" / "49").symlink_to(lock)
    (pid_dir / "environ").write_bytes(
        (
            f"CODEX_HOME={cl_home}\0"
            f"CODEX_LOCAL_ROOT={resources_module._CODEX_LOCAL_ROOT}\0"
            "HOME=/home/arch\0"
        ).encode()
    )
    fake_bin = tmp_path / "codex-local"
    fake_bin.write_text("#!/bin/sh\n")
    fake_bin.chmod(0o700)
    fake_noskill = tmp_path / "codex-local-no-skill"
    fake_noskill.write_text("#!/bin/sh\n")
    fake_noskill.chmod(0o700)

    cl_argv = (
        f"{resources_module._CODEX_LOCAL_ROOT}/native/bin/codex",
        "-C", "/workspace/target",
        "--no-daemon",
        "-c", f'sqlite_home="{cl_home}"',
        "-c", 'history.persistence="save-all"',
        "-c", 'mcp_servers.compute_fabric.required=false',
        "-c", 'shell_environment_policy.set.COMPUTE_FABRIC_NATIVE_WRAPPED="1"',
        "-c", 'model="DeepSeek-V4.1-Flash-1214-DERISKED-FP8"',
        "-c", 'model_context_window=278528',
        "resume",
        "--dangerously-bypass-approvals-and-sandbox",
        session_id,
    )
    monkeypatch.setattr(resources_module, "_PROC", str(proc))
    monkeypatch.setattr(resources_module, "_CODEX_LOCAL_BIN", fake_bin)
    monkeypatch.setattr(resources_module, "_CODEX_LOCAL_NO_SKILL_BIN", fake_noskill)
    monkeypatch.setattr(resources_module, "_process_cwd", lambda _: "/workspace/target")
    monkeypatch.setattr(resources_module, "process_tree", lambda _: [100, 200])
    monkeypatch.setattr(resources_module, "_process_argv", lambda p: ("/bin/bash",) if p == 100 else cl_argv)
    monkeypatch.setattr(resources_module, "_parse_stat", lambda p: {"tty_nr": 5, "pgrp": 200, "tpgid": 200, "starttime": 77})

    # Resumed codex-local with post-resume flag and Compute Fabric decoration.
    checks = []
    assert resources_module.observe_recovery_metadata(100, owner_callback=checks.append) == (
        True,
        f"{fake_bin} --dangerously-bypass-approvals-and-sandbox resume {session_id}",
        "/workspace/target",
    )
    assert len(checks) == 1 and checks[0]()

    # Fresh codex-local --yolo with UNPERSISTED writer lock must NOT emit resume <uuid>.
    fresh_argv = (
        f"{resources_module._CODEX_LOCAL_ROOT}/native/bin/codex",
        "--no-daemon",
        "-c", f'sqlite_home="{cl_home}"',
        "-c", 'model="DeepSeek-V4.1-Flash-1214-DERISKED-FP8"',
        "--yolo",
    )
    monkeypatch.setattr(resources_module, "_process_argv", lambda p: ("/bin/bash",) if p == 100 else fresh_argv)
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{fake_bin} --yolo",
        "/workspace/target",
    )

    # Once the thread row is persisted in state_5.sqlite, writer lock upgrades to exact resume UUID.
    with sqlite3.connect(cl_home / "state_5.sqlite") as db:
        db.execute("CREATE TABLE threads(id TEXT PRIMARY KEY)")
        db.execute("INSERT INTO threads VALUES (?)", (session_id,))
        db.commit()
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{fake_bin} --yolo resume {session_id}",
        "/workspace/target",
    )

    # Unknown -c key (secret) must still be rejected.
    bad_argv = (
        f"{resources_module._CODEX_LOCAL_ROOT}/native/bin/codex",
        "-c", "api_key=secret",
        "--yolo",
    )
    monkeypatch.setattr(resources_module, "_process_argv", lambda p: ("/bin/bash",) if p == 100 else bad_argv)
    assert resources_module.observe_recovery_metadata(100) == (True, None, None)

    # Global codex with Compute Fabric flags and post-resume flag.
    global_argv = (
        "/opt/openai/codex",
        "-c", 'mcp_servers.compute_fabric.required=false',
        "-c", 'shell_environment_policy.set.COMPUTE_FABRIC_NATIVE_WRAPPED="1"',
        "--no-daemon",
        "--cd", "/workspace/target",
        "resume",
        "--dangerously-bypass-approvals-and-sandbox",
        session_id,
    )
    (pid_dir / "environ").write_bytes(b"CODEX_HOME=/warp/codex\0HOME=/home/arch\0")
    monkeypatch.setattr(resources_module, "_process_argv", lambda p: ("/bin/bash",) if p == 100 else global_argv)
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"codex --dangerously-bypass-approvals-and-sandbox resume {session_id}",
        "/workspace/target",
    )

    # codex-caam/automatic.py account-rotation continuation prompt must be stripped so recovery is preserved.
    auto_argv = (*global_argv, "Continue the interrupted task.")
    monkeypatch.setattr(resources_module, "process_tree", lambda _: [100, 150, 200])
    monkeypatch.setattr(
        resources_module,
        "_parse_stat",
        lambda p: {"tty_nr": 5, "pgrp": 200, "tpgid": 200, "starttime": 77, "ppid": 150 if p == 200 else 100},
    )
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",) if p == 100 else (
            ("/usr/bin/python3", "-I", "/home/arch/codex-caam/automatic.py", "run", "--yolo", "resume", session_id)
            if p == 150 else auto_argv
        ),
    )
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"codex --dangerously-bypass-approvals-and-sandbox resume {session_id}",
        "/workspace/target",
    )


def test_agy_opencode2_safe_tui_and_anti_wipe_guard(tmp_path, monkeypatch):
    conv_id = "5ad6ae5f-356d-4aa7-abac-6950b06729e2"
    subagent_id = "53fb86e6-3d8d-4746-99d7-661bcaccd692"
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    for name in ("agy-shayanfromiisc", "agy", "opencode2", "btop"):
        p = bin_dir / name
        p.write_text("#!/bin/sh\n")
        p.chmod(0o700)

    proc = tmp_path / "proc"
    app_data = tmp_path / "antigravity-cli"
    (app_data / "presence").mkdir(parents=True)
    lock = app_data / "presence" / f"{conv_id}.lock"
    lock.write_text("")
    sub_db = tmp_path / f"{subagent_id}.db"
    sub_db.write_text("")

    agy_fd = proc / "300" / "fd"
    agy_fd.mkdir(parents=True)
    (agy_fd / "76").symlink_to(lock)
    (agy_fd / "105").symlink_to(sub_db)
    (proc / "300" / "environ").write_bytes(
        f"AGY_ACCOUNT_SLOT=shayanfromiisc\0ANTIGRAVITY_APP_DATA_DIR={app_data}\0".encode()
    )

    monkeypatch.setattr(resources_module, "_PROC", str(proc))
    monkeypatch.setattr(resources_module, "_LOCAL_BIN_DIR", bin_dir)
    monkeypatch.setattr(resources_module, "_OPENCODE2_BIN", bin_dir / "opencode2")
    monkeypatch.setattr(resources_module, "_process_cwd", lambda _: "/warp/work")
    monkeypatch.setattr(resources_module, "_parse_stat", lambda p: {"tty_nr": 9, "pgrp": p, "tpgid": p, "starttime": 55, "ppid": 100})

    # Bare AGY with presence lock (ignoring subagent .db) and explicit non-default model (never -i prompt).
    monkeypatch.setattr(resources_module, "process_tree", lambda _: [100, 300])
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",) if p == 100 else ("/home/arch/.local/libexec/agy-native-original", "--model", "Gemini 4 Neon (XHigh)", "-i", "secret prompt"),
    )
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{bin_dir / 'agy-shayanfromiisc'} --model 'Gemini 4 Neon (XHigh)' --conversation={conv_id}",
        "/warp/work",
    )

    # OpenCode2 interactive TUI with -s session ID vs non-interactive serve/run.
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",) if p == 100 else ("python3", "/home/arch/.local/libexec/opencode-osc52-relay", "--standalone", "-s", "ses_d59f681bcffeZ351TNmkyA1gn7"),
    )
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{bin_dir / 'opencode2'} -s ses_d59f681bcffeZ351TNmkyA1gn7",
        "/warp/work",
    )
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",) if p == 100 else ("/opt/opencode.exe", "serve", "--stdio", "--port", "0"),
    )
    assert resources_module.observe_recovery_metadata(100) == (True, None, None)

    # Safe interactive TUI (btop bare -> preserved; btop with args -> ignored).
    monkeypatch.setattr(resources_module, "_process_exe", lambda p: str(bin_dir / "btop") if p == 300 else None)
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",) if p == 100 else ("btop",),
    )
    assert resources_module.observe_recovery_metadata(100) == (True, str(bin_dir / "btop"), "/warp/work")
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",) if p == 100 else ("btop", "--bad-flag"),
    )
    assert resources_module.observe_recovery_metadata(100) == (True, None, None)

    # Anti-wipe startup guard: booting launcher wrapper returns (False, None, None).
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",) if p == 100 else ("bash", "/warp/projects/softwares/codex-local/src/helpers/codex-contained-user.sh", "--yolo"),
    )
    assert resources_module.observe_recovery_metadata(100) == (False, None, None)

    # Specificity checks for all app families.
    from termdeck.session_recipe import recovery_command_specificity

    assert recovery_command_specificity("/home/arch/.local/bin/codex-local --yolo resume 01a2a93d-3087-7bd1-a1a5-2ee13943b57c") == 3
    assert recovery_command_specificity("/home/arch/.local/bin/codex-local --yolo") == 1
    assert recovery_command_specificity("/home/arch/.local/bin/opencode2 -s ses_d59f681bcffeZ351TNmkyA1gn7") == 3
    assert recovery_command_specificity("/home/arch/.local/bin/opencode2") == 1
    assert recovery_command_specificity(f"/home/arch/.local/bin/agy-shayanfromiisc --conversation={conv_id}") == 3
    assert recovery_command_specificity("/home/arch/.local/bin/agy-shayanfromiisc") == 1


def test_perplexity_recovery_metadata_live_lock_argv_and_non_interactive(tmp_path, monkeypatch):
    instance_id = "aa80818f-677d-4781-bd9b-74d5554448c5"
    argv_task_id = "70dbd385-6bc9-41ad-84d2-a36544eff6bd"
    switched_task_id = "7d98194c-fd9f-454f-b200-6fb02a9556d2"

    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    pplx_bin = bin_dir / "perplexity"
    pplx_bin.write_text("#!/bin/sh\n")
    pplx_bin.chmod(0o700)

    home = tmp_path / "home"
    live_dir = home / ".perplexity" / "computer" / "runtime" / "prod" / "live"
    live_dir.mkdir(parents=True)
    lock_path = live_dir / f"{instance_id}.lock"
    lock_path.write_text("")
    json_path = live_dir / f"{instance_id}.json"
    json_path.write_text(
        json.dumps(
            {
                "instance_id": instance_id,
                "task": {"id": switched_task_id, "title": "Switched Task"},
                "cwd": "/warp/work",
            }
        )
    )
    json_path.chmod(0o600)

    proc = tmp_path / "proc"
    fd_dir = proc / "400" / "fd"
    fd_dir.mkdir(parents=True)
    (fd_dir / "10").symlink_to(lock_path)
    (proc / "400" / "environ").write_bytes(f"HOME={home}\0".encode())

    monkeypatch.setattr(resources_module, "_PROC", str(proc))
    monkeypatch.setattr(resources_module, "_PERPLEXITY_BIN", pplx_bin)
    monkeypatch.setattr(resources_module, "_process_cwd", lambda _: "/warp/work")
    monkeypatch.setattr(resources_module, "process_tree", lambda _: [100, 400])
    monkeypatch.setattr(
        resources_module,
        "_parse_stat",
        lambda p: {"tty_nr": 12, "pgrp": p, "tpgid": p, "starttime": 88, "ppid": 100},
    )

    # Live lock task.id takes precedence over initial --resume argv (session switch).
    checks = []
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",) if p == 100 else ("perplexity", "computer", "--resume", argv_task_id),
    )
    assert resources_module.observe_recovery_metadata(100, owner_callback=checks.append) == (
        True,
        f"{pplx_bin} computer --resume {switched_task_id}",
        "/warp/work",
    )
    assert len(checks) == 1 and checks[0]()

    # Hydrating live JSON (task: null) falls back to argv --resume UUID.
    json_path.write_text(json.dumps({"instance_id": instance_id, "task": None, "cwd": "/warp/work"}))
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{pplx_bin} computer --resume {argv_task_id}",
        "/warp/work",
    )

    # Brand new interactive `perplexity computer` without task yet emits bare computer (specificity 1).
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",) if p == 100 else ("perplexity", "computer"),
    )
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{pplx_bin} computer",
        "/warp/work",
    )

    # Non-interactive / incognito invocations must NOT be recorded as recovery commands.
    for bad_argv in (
        ("perplexity", "computer", "exec", "hello"),
        ("perplexity", "computer", "-p", "secret prompt"),
        ("perplexity", "computer", "--incognito"),
        ("perplexity", "doctor"),
        ("perplexity", "--json", "computer"),
    ):
        monkeypatch.setattr(
            resources_module,
            "_process_argv",
            lambda p, a=bad_argv: ("/bin/bash",) if p == 100 else a,
        )
        assert resources_module.observe_recovery_metadata(100) == (True, None, None)

    from termdeck.session_recipe import recovery_command_specificity

    assert recovery_command_specificity(f"{pplx_bin} computer --resume {switched_task_id}") == 3
    assert recovery_command_specificity(f"{pplx_bin} computer") == 1


def test_agy_live_model_orchestrator_and_conversation_drift(tmp_path, monkeypatch):
    old_conv = "11111111-1111-4111-8111-111111111111"
    log_conv = "22222222-2222-4222-8222-222222222222"
    pres_conv = "33333333-3333-4333-8333-333333333333"
    db_conv = "44444444-4444-4444-8444-444444444444"
    sub_conv = "55555555-5555-4555-8555-555555555555"

    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    launcher = bin_dir / "agy-vikramstirner"
    launcher.write_text("#!/bin/sh\n")
    launcher.chmod(0o700)

    proc = tmp_path / "proc"
    app_data = tmp_path / "antigravity-cli"
    (app_data / "presence").mkdir(parents=True)
    (app_data / "log").mkdir(parents=True)
    conv_dir = tmp_path / "conversations"
    conv_dir.mkdir()

    log_file = app_data / "log" / "cli-20261229_010049.log"
    log_file.write_text(
        'I1229 01:01:10.483 409 model_config_manager.go:507] Propagating selected model override to backend: label="Gemini Neon (High)"\n'
        f"I1229 01:02:00.000 409 conversation_manager.go:2297] Streaming conversation {log_conv}\n"
        'I1229 01:06:14.551 3883 model_config_manager.go:507] Propagating selected model override to backend: label="Orchestrator (Neon)"\n',
        encoding="utf-8",
    )

    agy_fd = proc / "400" / "fd"
    agy_fd.mkdir(parents=True)
    (agy_fd / "1").symlink_to(log_file)
    (proc / "400" / "environ").write_bytes(
        f"AGY_ACCOUNT_SLOT=vikramstirner\0ANTIGRAVITY_APP_DATA_DIR={app_data}\0".encode()
    )

    monkeypatch.setattr(resources_module, "_PROC", str(proc))
    monkeypatch.setattr(resources_module, "_LOCAL_BIN_DIR", bin_dir)
    monkeypatch.setattr(resources_module, "_process_cwd", lambda _: "/cyber-a/prompts")
    monkeypatch.setattr(
        resources_module,
        "_parse_stat",
        lambda p: {"tty_nr": 9, "pgrp": p, "tpgid": p, "starttime": 77, "ppid": 100},
    )
    monkeypatch.setattr(resources_module, "process_tree", lambda _: [100, 400])

    # 1. Runtime /model switch to Orchestrator (Neon) + switched conv in cli-*.log overrides startup argv.
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",)
        if p == 100
        else (
            "/home/arch/.local/libexec/agy-native-original",
            "--model",
            "Gemini Neon (High)",
            "--mode",
            "auto",
            "--effort",
            "xhigh",
            f"--conversation={old_conv}",
        ),
    )
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{launcher} --model 'Orchestrator (Neon)' --mode auto --effort xhigh --conversation={log_conv}",
        "/cyber-a/prompts",
    )

    # 2. Live presence lock takes precedence over cli-*.log and argv.
    lock = app_data / "presence" / f"{pres_conv}.lock"
    lock.write_text("")
    (agy_fd / "70").symlink_to(lock)
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{launcher} --model 'Orchestrator (Neon)' --mode auto --effort xhigh --conversation={pres_conv}",
        "/cyber-a/prompts",
    )

    # 3. Direct Orchestrator (Neon) in argv is preserved even without cli-*.log.
    (agy_fd / "1").unlink()
    (agy_fd / "70").unlink()
    db_file = conv_dir / f"{db_conv}.db"
    db_file.write_text("")
    (agy_fd / "80").symlink_to(db_file)
    monkeypatch.setattr(
        resources_module,
        "_process_argv",
        lambda p: ("/bin/bash",)
        if p == 100
        else (
            "/home/arch/.local/libexec/agy-native-original",
            "--model",
            "Orchestrator (Neon)",
            f"--conversation={old_conv}",
        ),
    )
    # Single open conversations/<uuid>.db overrides stale startup argv.
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{launcher} --model 'Orchestrator (Neon)' --conversation={db_conv}",
        "/cyber-a/prompts",
    )

    # Multiple open conversations/*.db (e.g. primary + subagent) falls back to argv instead of guessing.
    sub_db = conv_dir / f"{sub_conv}.db"
    sub_db.write_text("")
    (agy_fd / "81").symlink_to(sub_db)
    assert resources_module.observe_recovery_metadata(100) == (
        True,
        f"{launcher} --model 'Orchestrator (Neon)' --conversation={old_conv}",
        "/cyber-a/prompts",
    )

    # 4. File OAuth token detection for AGY_CLI_FORCE_FILE_TOKEN_STORAGE injection.
    from termdeck.tmux_backend import TmuxBackend

    profiles_root = tmp_path / "profiles" / "agy"
    cli_dir = profiles_root / "vikramstirner" / "home" / ".gemini" / "antigravity-cli"
    cli_dir.mkdir(parents=True)
    assert not TmuxBackend._agy_command_has_file_oauth_token(
        f"{launcher} --conversation={old_conv}",
        profiles_root=profiles_root,
    )
    (cli_dir / "antigravity-oauth-token").write_text("token-bytes")
    assert TmuxBackend._agy_command_has_file_oauth_token(
        f"{launcher} --conversation={old_conv}",
        profiles_root=profiles_root,
    )
