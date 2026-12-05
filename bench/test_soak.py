"""Offline checks for the soak and crash recovery harness."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import bench
import soak


class Soak(unittest.TestCase):
    def test_series_rotation_keeps_one_previous_segment_and_complete_lines(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "series.jsonl"
            with soak.Series(path, limit=25) as series:
                for i in range(7):
                    series.add({"n": i})
            previous = path.with_name("series.1.jsonl")
            self.assertEqual(sorted(Path(tmp).iterdir()), sorted([path, previous]))
            self.assertLessEqual(max(path.stat().st_size, previous.stat().st_size), 25)
            rows = [json.loads(line)["n"] for p in (previous, path)
                    for line in p.read_text().splitlines()]
            self.assertEqual(rows, [3, 4, 5, 6])

    def test_publishable_rules_apply_before_launching_any_processes(self):
        base = ["--bin-dir", "bin", "--work", "work", "--out", "out", "--publishable"]
        for extra, message in [
            (["--duration-seconds", "180"], "at least 24 hours"),
            (["--time-scale", "600"], "time-scale"),
            (["--time-scale", "1"], "time-scale"),
        ]:
            result = subprocess.run([sys.executable, str(bench.HERE / "soak.py"), *base, *extra],
                                    capture_output=True, text=True, check=False)
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertIn(message, result.stderr)

        with self.assertRaisesRegex(ValueError, "load"):
            soak.check_publishable(4.1)
        with patch("soak.other_daemon_running", return_value=True):
            with self.assertRaisesRegex(ValueError, "oxidepmd"):
                soak.check_publishable(4)

    def test_home_parts_include_rotated_logs_without_following_symlinks(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            for name, size in (("state.db", 2), ("state.db-wal", 3), ("logs/a.1", 5),
                               ("logs/a", 7), ("audit/audit.jsonl", 11), ("saved.json", 13)):
                path = home / name
                path.parent.mkdir(exist_ok=True)
                path.write_bytes(b"x" * size)
            (home / "logs/symlink").symlink_to(home / "saved.json")
            self.assertEqual(soak.home_bytes(home), {
                "db": 2, "wal": 3, "logs": 12, "audit": 11, "other": 13, "total": 41,
            })

    def test_recovery_percentiles_need_forty_valid_events(self):
        rows = [{"scenario": "app_crash", "ok": True, "latency_s": i} for i in range(1, 40)]
        rows.append({"scenario": "app_crash", "ok": False})
        stats = soak.recovery_stats(rows, "app_crash")
        self.assertEqual((stats["n_valid"], stats["n_failed"], stats["p95"]), (39, 1, None))
        rows.append({"scenario": "app_crash", "ok": True, "latency_s": 40})
        self.assertEqual(soak.recovery_stats(rows, "app_crash")["p95"], 38)

    def test_pidfd_refuses_a_previous_process_identity(self):
        pid, started = bench.identity(os.getpid())
        with patch("signal.pidfd_send_signal") as send:
            with self.assertRaises(ProcessLookupError):
                bench.sigkill((pid, started - 1))
            send.assert_not_called()

    def test_three_minute_soak_with_a_real_daemon(self):
        release = Path(os.environ.get("BENCH_BIN_DIR", bench.HERE.parent / "target/release"))
        if not all(os.access(release / name, os.X_OK) for name in ("oxidepm", "oxidepmd")):
            self.skipTest("release oxidepm and oxidepmd unavailable; build them or set BENCH_BIN_DIR")
        parent = Path(os.environ.get("BENCH_TEST_DIR", Path.home() / ".cache"))
        parent.mkdir(parents=True, exist_ok=True)
        root = Path(tempfile.mkdtemp(prefix="s", dir=parent))
        out = Path(os.environ.get("BENCH_TEST_RESULTS", root / "results"))
        result = subprocess.run([
            sys.executable, str(bench.HERE / "bench.py"), "--scenario", "soak",
            "--bin-dir", str(release), "--work", str(root), "--out", str(out),
            "--time-scale", "600", "--duration-seconds", "180", "--seed", "1",
            # The daemon's own startup allocation follows real time. Sample it
            # throughout, and check trends after two physical minutes of load.
            "--trend-warmup-seconds", "72000",
        ], capture_output=True, text=True, timeout=360)
        self.assertEqual(result.returncode, 0, f"Evidence: {out}\n{result.stdout}{result.stderr}")
        trend = json.loads((out / "trend.json").read_text())
        self.assertGreaterEqual(trend["trend_samples"], 30)
        self.assertEqual(trend["alarms"], [])
        summary = json.loads((out / "summary.json").read_text())
        self.assertIsNone(summary["rss_slope_kb_per_s"])
        manifest = json.loads((out / "manifest.json").read_text())
        self.assertIsInstance(manifest["load_1m_start"], float)
        self.assertIsInstance(manifest["load_1m_end"], float)
        trials = [json.loads(line) for line in (out / "trials.jsonl").read_text().splitlines()]
        for kind in ("churn", "app_crash"):
            self.assertTrue(any(row["scenario"] == kind and row["ok"] for row in trials))
        self.assertTrue((out / "summary.txt").is_file())
        if out != root and root not in out.parents:
            shutil.rmtree(root)
        elif out == root / "results" and "BENCH_TEST_RESULTS" not in os.environ:
            shutil.rmtree(root)


if __name__ == "__main__":
    unittest.main()
