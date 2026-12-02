#!/usr/bin/env python3
"""OxidePM benchmark harness.

Measures the idle cost of the daemon, the cost per managed app, the latency of
starting a fleet, of the status command, of a manual restart and of recovery
after a killed app. Everything runs on one Linux host against a private home.
Only Unix sockets and /proc are used; nothing touches the network.

Run `python3 bench/bench.py --help`, or see docs/BENCHMARKS.md.
Python 3.9 or newer, standard library only. Not part of `cargo test`.
"""

import argparse
import hashlib
import json
import os
import platform
import random
import selectors
import shutil
import signal
import socket
import subprocess
import sys
import time
from pathlib import Path

SCHEMA = 1
CLK_TCK = os.sysconf("SC_CLK_TCK")
HERE = Path(__file__).resolve().parent
START_DEADLINE = 90.0
EVENT_DEADLINE = 30.0
SOCKET_PATH_LIMIT = 100


# ---------------------------------------------------------------- statistics


def quantile(sorted_values, q):
    """Linear interpolation between closest ranks (q in 0..1)."""
    if not sorted_values:
        return None
    pos = (len(sorted_values) - 1) * q
    lo = int(pos)
    hi = min(lo + 1, len(sorted_values) - 1)
    return sorted_values[lo] + (sorted_values[hi] - sorted_values[lo]) * (pos - lo)


def nearest_rank(sorted_values, q):
    if not sorted_values:
        return None
    rank = max(1, -(-int(q * 100) * len(sorted_values) // 100))
    return sorted_values[rank - 1]


def summarize(values, failures=0):
    """Median, IQR, min and max. The p95 is only reported from 40 samples."""
    ordered = sorted(values)
    n = len(ordered)
    out = {
        "n_valid": n,
        "n_failed": failures,
        "median": quantile(ordered, 0.5),
        "q1": quantile(ordered, 0.25),
        "q3": quantile(ordered, 0.75),
        "min": ordered[0] if n else None,
        "max": ordered[-1] if n else None,
        "p95": nearest_rank(ordered, 0.95) if n >= 40 else None,
    }
    return out


# ------------------------------------------------------------------- /proc


def read_stat(pid):
    """Return (ppid, utime+stime ticks, start ticks) or None."""
    try:
        text = Path(f"/proc/{pid}/stat").read_text()
    except OSError:
        return None
    return parse_stat(text)


def parse_stat(text):
    # The command name sits in parentheses and may contain spaces or ')'.
    rest = text[text.rfind(")") + 2 :].split()
    # rest[0] is field 3 (state); utime is field 14, stime 15, starttime 22.
    ppid = int(rest[1])
    cpu = int(rest[11]) + int(rest[12])
    start = int(rest[19])
    return ppid, cpu, start


def read_status_kb(pid, key):
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith(key + ":"):
                return int(line.split()[1])
    except (OSError, ValueError):
        pass
    return None


def read_pss_kb(pid):
    try:
        for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if line.startswith("Pss:"):
                return int(line.split()[1])
    except (OSError, ValueError):
        pass
    return None


def identity(pid):
    """A process is its pid plus its start ticks; a recycled pid differs."""
    st = read_stat(pid)
    return (pid, st[2]) if st else None


def children_of(pid):
    kids = []
    for entry in os.listdir("/proc"):
        if entry.isdigit():
            st = read_stat(int(entry))
            if st and st[0] == pid:
                kids.append(int(entry))
    return kids


def alive(ident):
    return ident is not None and identity(ident[0]) == ident


def sigkill(ident):
    """Kill an observed process through a pidfd and return the signal time."""
    if ident is None:
        raise ProcessLookupError("process identity is missing")
    fd = os.pidfd_open(ident[0])
    try:
        if not alive(ident):
            raise ProcessLookupError("process identity changed before the kill")
        started = time.monotonic()
        signal.pidfd_send_signal(fd, signal.SIGKILL)
        return started
    finally:
        os.close(fd)


# ------------------------------------------------------------------- probe


class Fleet:
    """Probes the fixture sockets and keeps the identities they report."""

    def __init__(self, workdir, count, run_token, interval):
        self.dir = workdir
        self.count = count
        self.run = run_token
        self.interval = interval
        self.overruns = 0
        self.failed_observations = 0
        self.ticks = 0

    def sock(self, i):
        return str(self.dir / f"a{i}.sock")

    def app_id(self, i):
        return f"a{i}"

    def valid(self, i, reply, exclude):
        try:
            data = json.loads(reply)
        except ValueError:
            return None
        if not isinstance(data, dict) or data.get("run") != self.run or data.get("app") != self.app_id(i):
            return None
        pid, nonce = data.get("pid"), data.get("nonce")
        if type(pid) is not int or pid <= 0 or not isinstance(nonce, str) or not nonce:
            return None
        if nonce in exclude.get(i, ()):
            return None
        return data

    def wait(self, wanted, deadline_s, exclude=None, watch=None):
        """Probe until each app in `wanted` gives a valid reply.

        Returns (first_reply_times, replies, watch_done_time). Times are
        CLOCK_MONOTONIC seconds. `watch` is a Popen whose exit is timed.
        Ticks follow an absolute schedule; late ticks count as overruns.
        """
        exclude = exclude or {}
        pending = set(wanted)
        got, replies = {}, {}
        inflight = {}
        watch_done = None
        sel = selectors.DefaultSelector()
        start = time.monotonic()
        deadline = start + deadline_s
        nxt = start
        while True:
            now = time.monotonic()
            if watch is not None and watch_done is None and watch.poll() is not None:
                watch_done = now
            if not pending and (watch is None or watch_done is not None):
                break
            if now > deadline:
                break
            if now >= nxt:
                if now - nxt > self.interval:
                    self.overruns += 1
                nxt += self.interval
                self.ticks += 1
                for i in sorted(pending):
                    if i in inflight:
                        continue
                    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    s.setblocking(False)
                    try:
                        s.connect(self.sock(i))
                    except BlockingIOError:
                        pass
                    except OSError:
                        self.failed_observations += 1
                        s.close()
                        continue
                    sel.register(s, selectors.EVENT_READ, i)
                    inflight[i] = (s, b"")
            timeout = max(0.0, min(nxt, deadline) - time.monotonic())
            for key, _ in sel.select(timeout):
                i = key.data
                s, buf = inflight[i]
                try:
                    chunk = s.recv(512)
                except OSError:
                    chunk = b""
                got_time = time.monotonic()
                buf += chunk
                if b"\n" in buf or not chunk:
                    sel.unregister(s)
                    s.close()
                    del inflight[i]
                    data = self.valid(i, buf.decode("utf-8", "replace"), exclude)
                    if data is None:
                        self.failed_observations += 1
                    elif i in pending:
                        pending.discard(i)
                        got[i] = got_time
                        replies[i] = data
                else:
                    inflight[i] = (s, buf)
        for s, _ in inflight.values():
            s.close()
        sel.close()
        return got, replies, watch_done


# ----------------------------------------------------------------- manager


class Manager:
    """One oxidepmd with a private home, driven through the oxidepm CLI."""

    def __init__(self, bindir, root, cpus):
        self.bin = Path(bindir)
        self.root = root
        self.cpus = cpus
        self.home = root / "h"
        self.work = root / "w"
        self.daemon = None
        self.daemon_id = None
        self.env = {
            "PATH": "/usr/bin:/bin",
            "HOME": str(root / "home"),
            "OXIDEPM_HOME": str(self.home),
            "XDG_CONFIG_HOME": str(root / "xdg-config"),
            "XDG_STATE_HOME": str(root / "xdg-state"),
            "XDG_DATA_HOME": str(root / "xdg-data"),
            "XDG_CACHE_HOME": str(root / "xdg-cache"),
            "TMPDIR": str(root / "tmp"),
        }

    def prepare(self):
        for p in (self.root, self.home, self.work, Path(self.env["HOME"]), Path(self.env["TMPDIR"])):
            p.mkdir(parents=True, exist_ok=True)
        os.chmod(self.root, 0o700)
        os.chmod(self.home, 0o700)

    def cli(self, *args, timeout=60):
        return subprocess.run(
            [str(self.bin / "oxidepm"), *args],
            env=self.env, capture_output=True, text=True, timeout=timeout, cwd=self.work,
        )

    def spawn_cli(self, *args):
        return subprocess.Popen(
            [str(self.bin / "oxidepm"), *args],
            env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, cwd=self.work,
        )

    def start_daemon(self):
        self.spawn_daemon()
        self.wait_daemon()

    def spawn_daemon(self):
        cmd = [str(self.bin / "oxidepmd")]
        if self.cpus:
            cmd = ["taskset", "-c", self.cpus] + cmd
        with (self.root / "daemon.out").open("ab") as log:
            self.daemon = subprocess.Popen(cmd, env=self.env, stdout=log, stderr=log, cwd=self.work)
        self.daemon_id = identity(self.daemon.pid)

    def wait_daemon(self):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if self.daemon.poll() is not None:
                raise RuntimeError("daemon exited during startup")
            if self.rpc({"type": "hello", "client": "bench"}, soft=True) is not None:
                break
            time.sleep(0.05)
        else:
            raise RuntimeError("daemon not ready")
        # With `taskset` as the launcher the daemon is the same pid (exec).
        self.daemon_id = identity(self.daemon.pid)
        for _ in range(100):
            snap = self.rpc({"type": "hello", "client": "bench"}, soft=True)
            if snap and snap.get("phase", {}).get("state") == "ready":
                return
            time.sleep(0.05)
        raise RuntimeError("daemon did not reach the ready phase")

    def rpc(self, request, soft=False):
        env = {"protocol": 2, "request_id": "bench", "request": request}
        try:
            with socket.socket(socket.AF_UNIX) as s:
                s.settimeout(5)
                s.connect(str(self.home / "daemon.sock"))
                s.sendall((json.dumps(env) + "\n").encode())
                with s.makefile("rb") as f:
                    return json.loads(f.readline())["response"]
        except (OSError, ValueError, KeyError):
            if soft:
                return None
            raise

    def stop_daemon(self):
        if self.daemon is None:
            return
        if self.daemon.poll() is None:
            self.daemon.send_signal(signal.SIGTERM)
            try:
                self.daemon.wait(timeout=20)
            except subprocess.TimeoutExpired:
                self.daemon.kill()
                self.daemon.wait()
        self.daemon = None

    def status(self):
        r = self.cli("status", "--json")
        if r.returncode:
            raise RuntimeError("status failed: " + r.stderr.strip())
        return json.loads(r.stdout)

    def write_config(self, fixture, count, run_token, name="fleet.toml", app_settings=None):
        lines = []
        for i in range(count):
            lines += [
                "[[apps]]",
                f'name = "a{i}"',
                'mode = "cmd"',
                f'script = "{fixture}"',
                f'args = ["{self.work}/a{i}.sock", "a{i}", "{run_token}"]',
                f'cwd = "{self.work}"',
            ]
            for key, value in (app_settings or {}).get(i, {}).items():
                lines.append(f"{key} = {value}")
            lines.append("")
        path = self.work / name
        path.write_text("\n".join(lines))
        return path

    def clear_apps(self, fleet_pids):
        """Delete every app and make sure the fixtures are gone."""
        self.cli("delete", "all")
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if not any(alive(p) for p in fleet_pids):
                break
            time.sleep(0.05)
        for sock in self.work.glob("a*.sock"):
            sock.unlink(missing_ok=True)

    def reap_seen(self, idents):
        """Kill only fixtures we saw ourselves, after re-checking identity."""
        for ident in idents:
            if alive(ident):
                try:
                    os.kill(ident[0], signal.SIGKILL)
                except OSError:
                    pass


# ---------------------------------------------------------------- sampling


def sample_group(pids):
    rss = cpu = 0
    for pid in pids:
        kb = read_status_kb(pid, "VmRSS")
        st = read_stat(pid)
        if kb is not None:
            rss += kb
        if st:
            cpu += st[1]
    return rss, cpu


def idle_sample(mgr, fixture_ids, seconds, warm):
    """Sample daemon RSS and CPU at 1 Hz after a warm-up."""
    time.sleep(warm)
    daemon = mgr.daemon_id
    fixtures = [i[0] for i in fixture_ids]
    samples, unreadable = [], 0
    pss_first = pss_last = None
    t0 = time.monotonic()
    for k in range(int(seconds) + 1):
        target = t0 + k
        delay = target - time.monotonic()
        if delay > 0:
            time.sleep(delay)
        if not alive(daemon):
            raise RuntimeError("daemon exited during the idle sample")
        t = time.monotonic()
        rss = read_status_kb(daemon[0], "VmRSS")
        st = read_stat(daemon[0])
        if rss is None or st is None:
            unreadable += 1
            continue
        frss, fcpu = sample_group(fixtures)
        samples.append((t, rss, st[1], frss, fcpu))
        if k == 0:
            pss_first = read_pss_kb(daemon[0])
    pss_last = read_pss_kb(daemon[0])
    helpers = [c for c in children_of(daemon[0]) if c not in fixtures]
    hrss, hcpu = sample_group(helpers)
    return samples, unreadable, pss_first, pss_last, len(helpers), hrss


def idle_summary(samples):
    if len(samples) < 2:
        return None
    t0, t1 = samples[0][0], samples[-1][0]
    span = t1 - t0
    rss = sorted(s[1] for s in samples)
    return {
        "samples": len(samples),
        "elapsed_s": span,
        "daemon_rss_kb_median": quantile(rss, 0.5),
        "daemon_rss_kb_max": rss[-1],
        "daemon_cpu_percent": 100.0 * (samples[-1][2] - samples[0][2]) / CLK_TCK / span if span else None,
        "fixture_rss_kb_median": quantile(sorted(s[3] for s in samples), 0.5),
        "fixture_cpu_percent": 100.0 * (samples[-1][4] - samples[0][4]) / CLK_TCK / span if span else None,
    }


# --------------------------------------------------------------- scenarios


class Recorder:
    def __init__(self, out):
        self.file = open(out / "trials.jsonl", "w", buffering=1)
        self.rows = []

    def add(self, row):
        row["schema"] = SCHEMA
        self.rows.append(row)
        self.file.write(json.dumps(row, sort_keys=True) + "\n")

    def close(self):
        self.file.close()


def fresh_token(rng):
    return "%016x" % rng.getrandbits(64)


def start_trial(mgr, fixture, n, rng, interval, warmup, rec, idx):
    token = fresh_token(rng)
    fleet = Fleet(mgr.work, n, token, interval)
    cfg = mgr.write_config(fixture, n, token)
    t0 = time.monotonic()
    cli = mgr.spawn_cli("start", str(cfg))
    got, replies, cli_done = fleet.wait(range(n), START_DEADLINE, watch=cli)
    if cli.poll() is None:
        cli.kill()
        cli.wait()
    ok = len(got) == n
    row = {
        "scenario": "start", "apps": n, "trial": idx, "warmup": warmup, "ok": ok,
        "cli_exit": cli.returncode,
        "cli_done_s": (cli_done - t0) if cli_done else None,
        "ready_all_s": (max(got.values()) - t0) if ok else None,
        "first_reply_s": sorted(v - t0 for v in got.values()) if ok and n <= 10 else None,
        "replied": len(got), "probe_interval_s": interval,
        "probe_overruns": fleet.overruns, "probe_failed_observations": fleet.failed_observations,
    }
    rec.add(row)
    return fleet, replies, ok


def fixture_identities(replies):
    out = []
    for r in replies.values():
        ident = identity(r["pid"])
        if ident:
            out.append(ident)
    return out


def scenario_fleet(args, mgr, fixture, n, rng, rec, interval):
    """Fresh daemon; repeated fleet start; status latency at N apps."""
    mgr.start_daemon()
    seen = []
    try:
        prev_pids = []
        for idx in range(args.trials + 1):
            if idx:
                mgr.clear_apps(prev_pids)
            fleet, replies, ok = start_trial(mgr, fixture, n, rng, interval, idx == 0, rec, idx)
            idents = fixture_identities(replies)
            seen += idents
            prev_pids = idents
            if not ok:
                break
        # Status latency with the last fleet running.
        for k in range(args.status_samples + 1):
            t = time.monotonic()
            r = mgr.cli("status", "--json")
            d_cli = time.monotonic() - t
            t = time.monotonic()
            resp = mgr.rpc({"type": "status_snapshot"}, soft=True)
            d_rpc = time.monotonic() - t
            good = r.returncode == 0 and resp is not None
            rec.add({
                "scenario": "status", "apps": n, "trial": k, "warmup": k == 0, "ok": good,
                "cli_s": d_cli if good else None, "rpc_s": d_rpc if good else None,
            })
        if n == 1:
            scenario_single(args, mgr, fixture, rng, rec, fleet, replies)
    finally:
        mgr.stop_daemon()
        mgr.reap_seen(seen)


def settle(fleet, replies, seconds=2.0):
    time.sleep(seconds)


def scenario_single(args, mgr, fixture, rng, rec, fleet, replies):
    """Manual restart and crash recovery at one app."""
    settle(fleet, replies)
    interval = fleet.interval
    for kind, count in (("restart", args.restarts), ("crash", args.crashes)):
        for k in range(count + 1):
            if kind == "crash":
                # One first crash per fresh registration, so no earlier
                # backoff changes the sample.
                stale = fleet.wait([0], 1.0)[1].get(0)
                mgr.clear_apps([identity(stale["pid"])] if stale else [])
                fleet = Fleet(mgr.work, 1, fresh_token(rng), interval)
                mgr.cli("start", str(mgr.write_config(fixture, 1, fleet.run)))
            current = fleet.wait([0], EVENT_DEADLINE)[1].get(0)
            if current is None:
                rec.add({"scenario": kind, "apps": 1, "trial": k, "warmup": k == 0, "ok": False,
                         "reason": "app not healthy before the trial"})
                continue
            old = identity(current["pid"])
            time.sleep(2.0 if kind == "crash" else 0.5)
            exclude = {0: {current["nonce"]}}
            row = {"scenario": kind, "apps": 1, "trial": k, "warmup": k == 0}
            if kind == "restart":
                t0 = time.monotonic()
                cli = mgr.spawn_cli("restart", "a0")
                got, rep, done = fleet.wait([0], EVENT_DEADLINE, exclude, watch=cli)
                if cli.poll() is None:
                    cli.kill()
                    cli.wait()
                row.update(cli_exit=cli.returncode, cli_done_s=(done - t0) if done else None)
            else:
                try:
                    t0 = sigkill(old)
                except OSError:
                    rec.add({**row, "ok": False, "reason": "could not signal the app identity"})
                    continue
                got, rep, _ = fleet.wait([0], EVENT_DEADLINE, exclude)
            ok = 0 in got
            gone = not alive(old)
            row.update(
                ok=ok and gone,
                latency_s=(got[0] - t0) if ok else None,
                old_identity_exited=gone,
                new_pid=rep[0]["pid"] if ok else None,
                probe_interval_s=interval,
                probe_overruns=fleet.overruns,
            )
            rec.add(row)
            # Let the app stay healthy before the next trial.
            time.sleep(1.0)


def scenario_idle(args, mgr, fixture, n, block, rng, rec, interval):
    mgr.start_daemon()
    idents = []
    try:
        token = fresh_token(rng)
        fleet = Fleet(mgr.work, n, token, interval)
        if n:
            cfg = mgr.write_config(fixture, n, token)
            cli = mgr.spawn_cli("start", str(cfg))
            got, replies, _ = fleet.wait(range(n), START_DEADLINE, watch=cli)
            if cli.poll() is None:
                cli.kill()
                cli.wait()
            idents = fixture_identities(replies)
            if len(got) != n:
                rec.add({"scenario": "idle", "apps": n, "block": block, "ok": False,
                         "reason": f"only {len(got)} apps answered"})
                return
        samples, unreadable, pss_a, pss_b, helpers, hrss = idle_sample(
            mgr, idents, args.idle_seconds, args.idle_warm)
        summ = idle_summary(samples)
        rec.add({
            "scenario": "idle", "apps": n, "block": block, "ok": summ is not None,
            "unreadable_samples": unreadable, "daemon_pss_kb_first": pss_a,
            "daemon_pss_kb_last": pss_b, "helper_processes": helpers, "helper_rss_kb": hrss,
            "idle": summ,
        })
    finally:
        mgr.stop_daemon()
        mgr.reap_seen(idents)


# ----------------------------------------------------------------- reports


def aggregate(rows):
    out = {"schema": SCHEMA, "start": {}, "status": {}, "restart": None, "crash": None, "idle": {}}

    def lat(sc, key, apps=None):
        sel = [r for r in rows if r["scenario"] == sc and not r.get("warmup")
               and (apps is None or r["apps"] == apps)]
        vals = [r[key] for r in sel if r.get("ok") and r.get(key) is not None]
        return summarize(vals, failures=len(sel) - len(vals))

    for n in sorted({r["apps"] for r in rows if r["scenario"] == "start"}):
        out["start"][str(n)] = {"ready_all_s": lat("start", "ready_all_s", n),
                                "cli_done_s": lat("start", "cli_done_s", n)}
    for n in sorted({r["apps"] for r in rows if r["scenario"] == "status"}):
        out["status"][str(n)] = {"cli_s": lat("status", "cli_s", n), "rpc_s": lat("status", "rpc_s", n)}
    for sc in ("restart", "crash"):
        if any(r["scenario"] == sc for r in rows):
            out[sc] = lat(sc, "latency_s")
    base = None
    for n in sorted({r["apps"] for r in rows if r["scenario"] == "idle"}):
        sel = [r for r in rows if r["scenario"] == "idle" and r["apps"] == n and r.get("ok")]
        if not sel:
            continue
        rss = sorted(r["idle"]["daemon_rss_kb_median"] for r in sel)
        cpu = sorted(r["idle"]["daemon_cpu_percent"] for r in sel)
        frss = sorted(r["idle"]["fixture_rss_kb_median"] for r in sel)
        entry = {
            "blocks": len(sel),
            "daemon_rss_kb": {"median": quantile(rss, 0.5), "min": rss[0], "max": rss[-1]},
            "daemon_cpu_percent": {"median": quantile(cpu, 0.5), "min": cpu[0], "max": cpu[-1]},
            "fixture_rss_kb_total_median": quantile(frss, 0.5),
        }
        out["idle"][str(n)] = entry
        if n == 0:
            base = entry
    if base:
        for n, entry in out["idle"].items():
            if n != "0" and int(n):
                k = int(n)
                entry["overhead_per_app_rss_kb"] = (
                    entry["daemon_rss_kb"]["median"] - base["daemon_rss_kb"]["median"]) / k
                entry["overhead_per_app_cpu_percent"] = (
                    entry["daemon_cpu_percent"]["median"] - base["daemon_cpu_percent"]["median"]) / k
    return out


def fmt(v, digits=2, scale=1.0):
    return "-" if v is None else f"{v * scale:.{digits}f}"


def render_table(agg, manifest):
    L = ["OxidePM benchmark summary", "=========================", ""]
    L.append(f"oxidepm {manifest['oxidepm_version']}  host {manifest['kernel']}  cpus {manifest['cpu_count']}")
    L.append(f"fixture sha256 {manifest['fixture_sha256'][:16]}  harness schema {SCHEMA}")
    L.append("Latencies in milliseconds. n = valid/failed samples (warm-up excluded).")
    L.append("")

    def row(name, s):
        return (f"{name:<28}{s['n_valid']:>3}/{s['n_failed']:<3}"
                f"{fmt(s['median'], 1, 1e3):>10}{fmt(s['q1'], 1, 1e3):>10}{fmt(s['q3'], 1, 1e3):>10}"
                f"{fmt(s['min'], 1, 1e3):>10}{fmt(s['max'], 1, 1e3):>10}{fmt(s['p95'], 1, 1e3):>10}")

    L.append(f"{'metric':<28}{'n':>7}{'median':>10}{'q1':>10}{'q3':>10}{'min':>10}{'max':>10}{'p95':>10}")
    for n, v in agg["start"].items():
        L.append(row(f"start {n} apps (ready)", v["ready_all_s"]))
        L.append(row(f"start {n} apps (cli done)", v["cli_done_s"]))
    for n, v in agg["status"].items():
        L.append(row(f"status {n} apps (cli)", v["cli_s"]))
        L.append(row(f"status {n} apps (rpc)", v["rpc_s"]))
    if agg["restart"]:
        L.append(row("manual restart", agg["restart"]))
    if agg["crash"]:
        L.append(row("crash recovery", agg["crash"]))
    if agg["idle"]:
        L.append("")
        L.append(f"{'idle, apps':<12}{'blocks':>7}{'daemon RSS MiB':>16}{'daemon CPU %':>14}"
                 f"{'RSS/app KiB':>13}{'CPU/app %':>11}")
        for n, v in agg["idle"].items():
            L.append(f"{n:<12}{v['blocks']:>7}{fmt(v['daemon_rss_kb']['median'], 2, 1 / 1024):>16}"
                     f"{fmt(v['daemon_cpu_percent']['median'], 3):>14}"
                     f"{fmt(v.get('overhead_per_app_rss_kb'), 1):>13}"
                     f"{fmt(v.get('overhead_per_app_cpu_percent'), 4):>11}")
    L.append("")
    return "\n".join(L)


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def build_manifest(args, bindir, fixture, settings=None):
    def first(path, key):
        try:
            for line in Path(path).read_text().splitlines():
                if line.startswith(key):
                    return line.split(":", 1)[1].strip()
        except OSError:
            pass
        return None

    def read(path):
        try:
            return Path(path).read_text().strip()
        except OSError:
            return None

    ver = subprocess.run([str(bindir / "oxidepm"), "--version"], capture_output=True, text=True).stdout.strip()
    return {
        "schema": SCHEMA,
        "created_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "oxidepm_version": ver.replace("oxidepm ", ""),
        "oxidepm_sha256": sha256(bindir / "oxidepm"),
        "oxidepmd_sha256": sha256(bindir / "oxidepmd"),
        "fixture_sha256": sha256(fixture),
        "kernel": platform.release(),
        "machine": platform.machine(),
        "cpu_model": first("/proc/cpuinfo", "model name"),
        "cpu_count": os.cpu_count(),
        "mem_total_kb": first("/proc/meminfo", "MemTotal"),
        "swap_total_kb": first("/proc/meminfo", "SwapTotal"),
        "governor": read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "python": platform.python_version(),
        "clk_tck": CLK_TCK,
        "manager_cpus": args.manager_cpus,
        "probe_cpus": args.probe_cpus,
        "settings": settings if settings is not None else {k: getattr(args, k) for k in (
            "scales", "trials", "restarts", "crashes", "status_samples", "idle_blocks",
            "idle_warm", "idle_seconds", "seed")},
    }


# -------------------------------------------------------------------- main


def add_run_args(p):
    p.add_argument("--bin-dir", required=True, help="directory holding the oxidepm and oxidepmd binaries")
    p.add_argument("--work", required=True,
                   help="short private scratch directory on disk (not /tmp); sockets live here")
    p.add_argument("--out", required=True, help="directory for results (created)")
    p.add_argument("--seed", type=int, default=None, help="seed for run tokens and scenario order")
    p.add_argument("--manager-cpus", default=None, help="taskset list for the daemon, e.g. 0-3")
    p.add_argument("--probe-cpus", default=None, help="taskset list for the harness, e.g. 4")


def parse_args(argv):
    p = argparse.ArgumentParser(description="OxidePM benchmark harness (offline, Linux only).")
    add_run_args(p)
    p.add_argument("--scenario", choices=("standard", "soak", "crash-recovery"), default="standard",
                   help="benchmark to run (default standard); pass --scenario NAME --help for its options")
    p.add_argument("--scales", default="1,10", help="comma list of app counts (default 1,10)")
    p.add_argument("--trials", type=int, default=10, help="fleet starts per scale after one warm-up")
    p.add_argument("--restarts", type=int, default=10, help="manual restarts after one warm-up")
    p.add_argument("--crashes", type=int, default=10, help="first-crash trials after one warm-up")
    p.add_argument("--status-samples", type=int, default=20)
    p.add_argument("--idle-blocks", type=int, default=3)
    p.add_argument("--idle-warm", type=float, default=60.0, help="seconds of warm-up before idle sampling")
    p.add_argument("--idle-seconds", type=float, default=120.0, help="seconds of 1 Hz idle sampling")
    p.add_argument("--smoke", action="store_true", help="tiny run: scales 1,3, two trials, 2 s idle")
    args = p.parse_args(argv)
    if args.smoke:
        args.scales, args.trials, args.restarts, args.crashes = "1,3", 2, 2, 2
        args.status_samples, args.idle_blocks, args.idle_warm, args.idle_seconds = 3, 1, 1.0, 3.0
    if args.seed is None:
        args.seed = random.SystemRandom().getrandbits(32)
    args.scale_list = sorted({int(x) for x in args.scales.split(",") if x.strip()})
    if not args.scale_list or min(args.scale_list) < 1:
        p.error("--scales needs positive counts")
    return args


def check_workdir(work):
    work = Path(work).resolve()
    if work == Path("/tmp") or str(work).startswith("/tmp/") or str(work).startswith("/dev/shm"):
        raise SystemExit("--work must be on disk, not under /tmp or /dev/shm")
    if len(str(work)) + 40 > SOCKET_PATH_LIMIT:
        raise SystemExit(f"--work is too long for Unix socket paths (limit about {SOCKET_PATH_LIMIT - 40})")
    return work


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    selector = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    selector.add_argument("--scenario", choices=("standard", "soak", "crash-recovery"), default="standard")
    selection, remaining = selector.parse_known_args(argv)
    if selection.scenario != "standard":
        import soak

        return soak.main(remaining, selection.scenario)
    args = parse_args(argv)
    bindir = Path(args.bin_dir).resolve()
    for name in ("oxidepm", "oxidepmd"):
        if not os.access(bindir / name, os.X_OK):
            raise SystemExit(f"missing {bindir / name}")
    work = check_workdir(args.work)
    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    work.mkdir(parents=True, exist_ok=True)
    os.chmod(work, 0o700)
    run_dir = work / f"r{os.getpid()}"
    run_dir.mkdir(mode=0o700)
    rng = random.Random(args.seed)

    fixture = run_dir / "fixture"
    subprocess.run(["rustc", "-O", "--edition", "2021", str(HERE / "fixture.rs"), "-o", str(fixture)],
                   check=True, env={**os.environ, "TMPDIR": str(run_dir)})
    if args.probe_cpus:
        os.sched_setaffinity(0, _parse_cpus(args.probe_cpus))
    manifest = build_manifest(args, bindir, fixture)
    (out / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")

    rec = Recorder(out)
    try:
        jobs = [("fleet", n, 0) for n in args.scale_list]
        jobs += [("idle", n, b) for b in range(args.idle_blocks) for n in [0] + args.scale_list]
        # Order the runs with the recorded seed, in whole blocks.
        order = sorted(jobs, key=lambda j: (j[0] != "fleet", j[2], rng.random()))
        for kind, n, block in order:
            mgr = Manager(bindir, run_dir / f"{kind}-{n}-{block}", args.manager_cpus)
            mgr.prepare()
            interval = 0.002 if n == 1 else 0.005
            print(f"== {kind} apps={n} block={block}", flush=True)
            if kind == "fleet":
                scenario_fleet(args, mgr, fixture, n, rng, rec, interval)
            else:
                scenario_idle(args, mgr, fixture, n, block, rng, rec, interval)
            shutil.rmtree(mgr.root, ignore_errors=True)
    finally:
        rec.close()
        shutil.rmtree(run_dir, ignore_errors=True)
    agg = aggregate(rec.rows)
    (out / "summary.json").write_text(json.dumps(agg, indent=2, sort_keys=True) + "\n")
    table = render_table(agg, manifest)
    (out / "summary.txt").write_text(table)
    print(table)
    failed = sum(1 for r in rec.rows if not r.get("ok") and not r.get("warmup"))
    return 1 if failed else 0


def _parse_cpus(spec):
    cpus = set()
    for part in spec.split(","):
        if "-" in part:
            a, b = part.split("-")
            cpus.update(range(int(a), int(b) + 1))
        else:
            cpus.add(int(part))
    return cpus


if __name__ == "__main__":
    sys.exit(main())
