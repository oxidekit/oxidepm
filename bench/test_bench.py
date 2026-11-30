"""Offline checks for the benchmark harness. Run from the repository root:

    python3 -I -m unittest discover -s bench -p 'test_*.py'

These tests use no network and no OxidePM binaries. They are not part of
`cargo test`.
"""

import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bench  # noqa: E402


class Stats(unittest.TestCase):
    def test_quartiles_and_extremes(self):
        s = bench.summarize([4, 1, 3, 2, 5])
        self.assertEqual((s["median"], s["min"], s["max"]), (3, 1, 5))
        self.assertEqual((s["q1"], s["q3"]), (2, 4))

    def test_p95_needs_forty_samples(self):
        self.assertIsNone(bench.summarize(list(range(39)))["p95"])
        self.assertEqual(bench.summarize(list(range(1, 41)))["p95"], 38)

    def test_failures_are_counted_and_empty_input_is_safe(self):
        s = bench.summarize([], failures=3)
        self.assertEqual((s["n_valid"], s["n_failed"], s["median"]), (0, 3, None))


class Proc(unittest.TestCase):
    def test_stat_with_awkward_command_name(self):
        fields = ["S", "42"] + ["0"] * 9 + ["7", "5"] + ["0"] * 6 + ["12345"]
        text = "99 (a b) c) " + " ".join(fields) + " 0 0"
        ppid, cpu, start = bench.parse_stat(text)
        self.assertEqual((ppid, cpu, start), (42, 12, 12345))

    def test_identity_of_this_process_and_a_wrong_start(self):
        me = bench.identity(os.getpid())
        self.assertTrue(bench.alive(me))
        self.assertFalse(bench.alive((me[0], me[1] + 1)))
        self.assertFalse(bench.alive(None))


class Probe(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(dir=os.environ.get("BENCH_TEST_DIR"))
        self.dir = Path(self.tmp.name)
        self.servers = []

    def tearDown(self):
        for s in self.servers:
            s.close()
        self.tmp.cleanup()

    def serve(self, path, reply):
        srv = socket.socket(socket.AF_UNIX)
        srv.bind(str(path))
        srv.listen(8)
        self.servers.append(srv)

        def loop():
            while True:
                try:
                    c, _ = srv.accept()
                except OSError:
                    return
                c.sendall(reply)
                c.close()

        threading.Thread(target=loop, daemon=True).start()

    def reply(self, **kw):
        base = {"run": "tok", "app": "a0", "pid": 1, "nonce": "n1"}
        base.update(kw)
        return (json.dumps(base) + "\n").encode()

    def test_valid_reply_is_accepted(self):
        fleet = bench.Fleet(self.dir, 1, "tok", 0.002)
        self.serve(self.dir / "a0.sock", self.reply())
        got, replies, _ = fleet.wait([0], 3)
        self.assertIn(0, got)
        self.assertEqual(replies[0]["nonce"], "n1")

    def test_stale_identity_and_foreign_run_are_rejected(self):
        fleet = bench.Fleet(self.dir, 1, "tok", 0.002)
        self.serve(self.dir / "a0.sock", self.reply())
        got, _, _ = fleet.wait([0], 0.3, exclude={0: {"n1"}})
        self.assertEqual(got, {})
        self.assertGreater(fleet.failed_observations, 0)
        other = bench.Fleet(self.dir, 1, "other-run", 0.002)
        got, _, _ = other.wait([0], 0.3)
        self.assertEqual(got, {})

    def test_missing_socket_times_out_without_error(self):
        fleet = bench.Fleet(self.dir, 1, "tok", 0.002)
        got, _, _ = fleet.wait([0], 0.2)
        self.assertEqual(got, {})
        self.assertGreater(fleet.failed_observations, 0)

    def test_garbage_reply_is_rejected(self):
        fleet = bench.Fleet(self.dir, 1, "tok", 0.002)
        self.serve(self.dir / "a0.sock", b"not json\n")
        self.assertEqual(fleet.wait([0], 0.2)[0], {})


class Fixture(unittest.TestCase):
    def test_fixture_replies_and_survives_a_stale_socket(self):
        with tempfile.TemporaryDirectory(dir=os.environ.get("BENCH_TEST_DIR")) as d:
            d = Path(d)
            exe = d / "fixture"
            subprocess.run(["rustc", "-O", "--edition", "2021", str(Path(bench.HERE) / "fixture.rs"),
                            "-o", str(exe)], check=True, env={**os.environ, "TMPDIR": str(d)})
            sock = d / "s.sock"
            sock.write_text("stale")
            proc = subprocess.Popen([str(exe), str(sock), "a0", "tok"])
            try:
                # The fixture binds the path it was given; probe it directly.
                deadline = bench.time.monotonic() + 5
                data = None
                while bench.time.monotonic() < deadline and data is None:
                    try:
                        with socket.socket(socket.AF_UNIX) as c:
                            c.connect(str(sock))
                            data = json.loads(c.makefile().readline())
                    except (OSError, ValueError):
                        bench.time.sleep(0.01)
                self.assertEqual((data["run"], data["app"], data["pid"]), ("tok", "a0", proc.pid))
            finally:
                proc.kill()
                proc.wait()


class Reports(unittest.TestCase):
    def rows(self):
        out = []
        for i in range(3):
            out.append({"scenario": "start", "apps": 2, "trial": i, "warmup": i == 0, "ok": True,
                        "ready_all_s": 0.1 + i / 100, "cli_done_s": 0.2})
        out.append({"scenario": "start", "apps": 2, "trial": 3, "warmup": False, "ok": False})
        for n, rss in ((0, 1000.0), (2, 1400.0)):
            out.append({"scenario": "idle", "apps": n, "block": 0, "ok": True,
                        "idle": {"daemon_rss_kb_median": rss, "daemon_cpu_percent": 0.1,
                                 "fixture_rss_kb_median": 200.0, "fixture_cpu_percent": 0.0}})
        return out

    def test_warmup_excluded_and_failures_kept(self):
        agg = bench.aggregate(self.rows())
        s = agg["start"]["2"]["ready_all_s"]
        self.assertEqual((s["n_valid"], s["n_failed"]), (2, 1))

    def test_overhead_per_app_uses_the_empty_manager(self):
        agg = bench.aggregate(self.rows())
        self.assertEqual(agg["idle"]["2"]["overhead_per_app_rss_kb"], 200.0)

    def test_table_renders(self):
        manifest = {"oxidepm_version": "x", "kernel": "k", "cpu_count": 1, "fixture_sha256": "0" * 64}
        text = bench.render_table(bench.aggregate(self.rows()), manifest)
        self.assertIn("start 2 apps (ready)", text)


class Arguments(unittest.TestCase):
    def test_work_under_tmp_is_refused(self):
        with self.assertRaises(SystemExit):
            bench.check_workdir("/tmp/bench")

    def test_long_work_path_is_refused(self):
        with self.assertRaises(SystemExit):
            bench.check_workdir("/mnt/" + "x" * 90)

    def test_smoke_flag_shrinks_the_run(self):
        a = bench.parse_args(["--bin-dir", "b", "--work", "w", "--out", "o", "--smoke"])
        self.assertEqual(a.scale_list, [1, 3])
        self.assertEqual(a.trials, 2)

    def test_cpu_list_parsing(self):
        self.assertEqual(bench._parse_cpus("0-2,5"), {0, 1, 2, 5})


if __name__ == "__main__":
    unittest.main()
