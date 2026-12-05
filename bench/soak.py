#!/usr/bin/env python3
"""Run a private Linux daemon through a soak or repeated crash recovery."""

import argparse
from collections import Counter, deque
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
from pathlib import Path
import random
import shutil
import stat
import subprocess
import sys
import tempfile
import time

import bench
from trend import DAY, DEFAULT_LIMITS, HOUR, MINUTE, MIN_SAMPLES, Trend, theil_sen

SERIES_LIMIT = 50_000_000
EVALUATE_EVERY = 15 * MINUTE
WARMUP = 15 * MINUTE
RESTART_SETTINGS = {"restart_delay": 500, "max_restart_delay": 500, "crash_window": 1}


class Series:
    """Keep the active JSON Lines file and one previous segment."""

    def __init__(self, path, limit=SERIES_LIMIT):
        self.path = path
        self.previous = path.with_name(f"{path.stem}.1{path.suffix}")
        self.limit = limit
        self.size = 0

    def __enter__(self):
        self.previous.unlink(missing_ok=True)
        self.file = self.path.open("wb")
        self.size = 0
        return self

    def add(self, row):
        line = (json.dumps(row, separators=(",", ":")) + "\n").encode()
        if len(line) > self.limit:
            raise ValueError("one sample is larger than the series segment limit")
        if self.size + len(line) > self.limit:
            self.file.close()
            self.path.replace(self.previous)
            self.file = self.path.open("wb")
            self.size = 0
        self.file.write(line)
        self.file.flush()
        self.size += len(line)

    def __exit__(self, *_):
        self.file.close()


def home_bytes(home):
    """Sum regular files, including retained rotated logs, without following links."""
    parts = dict.fromkeys(("db", "wal", "logs", "audit", "other"), 0)
    root_parts = {"state.db": "db", "state.db-wal": "wal", "logs": "logs", "audit": "audit"}
    pending = [(home, None)]
    while pending:
        directory, inherited = pending.pop()
        try:
            with os.scandir(directory) as entries:
                for entry in entries:
                    bucket = inherited or root_parts.get(entry.name, "other")
                    try:
                        info = entry.stat(follow_symlinks=False)
                    except FileNotFoundError:
                        continue  # The daemon can rotate or checkpoint during the walk.
                    if stat.S_ISDIR(info.st_mode):
                        pending.append((entry.path, bucket))
                    elif stat.S_ISREG(info.st_mode):
                        parts[bucket] += info.st_size
        except FileNotFoundError:
            if inherited is None:
                raise
    parts["total"] = sum(parts.values())
    return parts


def load_one():
    return float(Path("/proc/loadavg").read_text().split()[0])


def other_daemon_running():
    for entry in Path("/proc").iterdir():
        if entry.name.isdecimal():
            try:
                if (entry / "comm").read_text().rstrip("\n") == "oxidepmd":
                    return True
            except (FileNotFoundError, ProcessLookupError, UnicodeError):
                continue
    return False


def check_publishable(load):
    if load > 4:
        raise ValueError(f"--publishable requires 1-minute load at most 4 (got {load:g})")
    if other_daemon_running():
        raise ValueError("--publishable requires that no other oxidepmd is running")


def count_fds(pid):
    with os.scandir(f"/proc/{pid}/fd") as fds:
        return sum(1 for _ in fds)


def snapshot(manager, soft=False):
    response = manager.rpc({"type": "status_snapshot"}, soft=True)
    if isinstance(response, dict) and response.get("type") == "status_snapshot":
        return response["apps"]
    if not soft:
        raise RuntimeError("status_snapshot did not return an app list")
    return None


class FixtureRun:
    """Own the fixtures for one private daemon, including across daemon kills."""

    def __init__(self, manager, fixture, count, token):
        self.manager = manager
        self.fixture = fixture
        self.fleet = bench.Fleet(manager.work, count, token, 0.002 if count == 1 else 0.005)
        self.arguments = {
            tuple(os.fsencode(arg) for arg in (fixture, self.fleet.sock(i), self.fleet.app_id(i), token)): i
            for i in range(count)
        }

    def start(self, app_settings=None):
        self.manager.start_daemon()
        config = self.manager.write_config(self.fixture, self.fleet.count, self.fleet.run,
                                           app_settings=app_settings)
        if self.manager.cli("start", str(config)).returncode:
            raise RuntimeError("could not start the fixture fleet")
        return self.wait_all(deadline=bench.START_DEADLINE)[1]

    def wait_all(self, exclude=None, deadline=bench.EVENT_DEADLINE):
        got, replies, _ = self.fleet.wait(range(self.fleet.count), deadline, exclude=exclude)
        return got, replies

    def process(self, pid):
        proc = Path(f"/proc/{pid}")
        before = bench.read_stat(pid)
        if before is None:
            return None
        try:
            args = tuple((proc / "cmdline").read_bytes().rstrip(b"\0").split(b"\0"))
            app = self.arguments.get(args)
            if app is None or not os.path.samefile(proc / "exe", self.fixture):
                return None
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            return None
        ident = (pid, before[2])
        if bench.alive(ident):
            return app, ident, before[0]
        return None

    def inventory(self):
        found = []
        for entry in Path("/proc").iterdir():
            if not entry.name.isdecimal():
                continue
            try:
                if (entry / "comm").read_bytes().rstrip(b"\n") != os.fsencode(self.fixture.name):
                    continue
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
            process = self.process(int(entry.name))
            if process is not None:
                found.append(process)
        return found

    def inspect(self):
        processes = self.inventory()
        daemon_pid = self.manager.daemon_id[0]
        counts = Counter(i for i, _, _ in processes)
        return {
            "duplicate_processes": sum(n - 1 for n in counts.values()),
            "orphan_processes": sum(parent != daemon_pid for _, _, parent in processes),
            "fixture_processes": [
                {"app": self.fleet.app_id(i), "identity": ident, "parent_pid": parent}
                for i, ident, parent in sorted(processes)
            ],
        }

    def replace(self, kind, i, current):
        """Measure an app restart or kill to the first fresh fixture reply."""
        row = {"scenario": kind, "app": self.fleet.app_id(i), "ok": False}
        probe = bench.Fleet(self.fleet.dir, self.fleet.count, self.fleet.run, self.fleet.interval)
        process = self.process(current["pid"])
        if process is None:
            _, available, _ = probe.wait([i], bench.EVENT_DEADLINE)
            current = available.get(i)
            process = self.process(current["pid"]) if current else None
        if not process or process[0] != i or process[2] != self.manager.daemon_id[0]:
            return {**row, "reason": "could not verify the current fixture identity"}, None
        _, old, _ = process
        excluded = {i: {current["nonce"]}}
        cli = None
        try:
            if kind == "app_crash":
                try:
                    started = bench.sigkill(old)
                except OSError:
                    return {**row, "reason": "could not signal the fixture identity"}, None
            else:
                started = time.monotonic()
                cli = self.manager.spawn_cli("restart", self.fleet.app_id(i))
            got, replies, _ = probe.wait([i], bench.EVENT_DEADLINE, exclude=excluded, watch=cli)
        finally:
            if cli is not None:
                if cli.poll() is None:
                    cli.kill()
                cli.wait()
        reply = replies.get(i)
        cli_ok = cli is None or cli.returncode == 0
        return {
            **row, "ok": reply is not None and cli_ok,
            "latency_s": got[i] - started if reply is not None else None,
            "old_identity": old, "new_identity": bench.identity(reply["pid"]) if reply else None,
            "cli_exit": cli.returncode if cli else None, "probe_interval_s": probe.interval,
            "probe_overruns": probe.overruns, "probe_failed_observations": probe.failed_observations,
        }, reply


def ensure_clean(check):
    if check["duplicate_processes"] or check["orphan_processes"]:
        raise RuntimeError("duplicate or orphan fixture processes after recovery")


def registry(apps):
    return sorted((app["id"], app["name"]) for app in apps)


def verify_ready(run, replies, expected):
    check = run.inspect()
    actual = registry(snapshot(run.manager))
    same_processes = {tuple(p["identity"]) for p in check["fixture_processes"]} == {
        bench.identity(reply["pid"]) for reply in replies.values()
    }
    names = {run.fleet.app_id(i) for i in range(run.fleet.count)}
    check.update(state_intact=actual == expected and len(actual) == len(names)
                 and {name for _, name in actual} == names, registry=actual,
                 all_ready=len(replies) == run.fleet.count and same_processes)
    return check


def ensure_ready(check):
    ensure_clean(check)
    if not check["state_intact"]:
        raise RuntimeError("fixture app IDs or names changed")
    if not check["all_ready"]:
        raise RuntimeError("some fixtures did not reply with their current identity")


def collect_sample(run, replies, at, previous_cpu):
    pid, started = run.manager.daemon_id
    current = bench.read_stat(pid)
    if current is None or current[2] != started or run.manager.daemon.poll() is not None:
        raise RuntimeError("daemon exited during the soak")
    now = time.monotonic()
    cpu = 100 * (current[1] - previous_cpu[1]) / bench.CLK_TCK / (now - previous_cpu[0])
    rss = bench.read_status_kb(pid, "VmRSS")
    pss = bench.read_pss_kb(pid)
    fds = count_fds(pid)
    threads = bench.read_status_kb(pid, "Threads")
    fixture_rss = {run.fleet.app_id(i): bench.read_status_kb(r["pid"], "VmRSS")
                   for i, r in sorted(replies.items())}
    disk = home_bytes(run.manager.home)
    fs = os.statvfs(run.manager.root)
    began = time.monotonic()
    status = snapshot(run.manager, soft=True)
    latency = time.monotonic() - began if status is not None else None
    return {
        "elapsed_s": at, "rss_kb": rss, "pss_kb": pss, "fds": fds, "threads": threads,
        "fixture_rss_kb": fixture_rss, "cpu_percent": cpu, "disk_bytes": disk,
        "fs_free_bytes": fs.f_bavail * fs.f_frsize, "status_s": latency,
    }, (now, current[1])


def next_tick(at, period, now):
    return at + max(1, math.floor((now - at) / period) + 1) * period


def run_soak(args, run, rec, series, result, trend):
    churn, crasher = args.apps, args.apps + 1
    replies = run.start({crasher: RESTART_SETTINGS})
    expected = registry(snapshot(run.manager))
    result["initial"] = verify_ready(run, replies, expected)
    ensure_ready(result["initial"])

    scale = args.time_scale
    begin = time.monotonic()
    deadline = begin + args.duration_seconds
    cpu = (begin, bench.read_stat(run.manager.daemon_id[0])[1])
    periods = {"churn": args.churn_seconds / scale, "app_crash": args.crash_seconds / scale}
    due = {kind: begin + period for kind, period in periods.items()}
    sample_period = args.sample_seconds / scale
    sample_at = begin
    evaluate_at = EVALUATE_EVERY
    evaluated = None
    jobs = {}
    first, last = None, None
    first_hour, last_hour = [], deque()

    def finish(kind):
        row, reply = jobs.pop(kind).result()
        row["elapsed_s"] = time.monotonic() - begin
        if reply is not None:
            replies[churn if kind == "churn" else crasher] = reply
        row.update(run.inspect())
        rec.add(row)
        ensure_clean(row)

    try:
        with ThreadPoolExecutor(max_workers=2) as workers:
            while (now := time.monotonic()) < deadline:
                for kind in periods:
                    if kind in jobs and jobs[kind].done():
                        finish(kind)
                    if now >= due[kind]:
                        due[kind] = next_tick(due[kind], periods[kind], now)
                        i = churn if kind == "churn" else crasher
                        if kind not in jobs:
                            jobs[kind] = workers.submit(run.replace, kind, i, replies[i])
                if now >= sample_at:
                    elapsed = time.monotonic() - begin
                    row, cpu = collect_sample(run, replies, elapsed, cpu)
                    series.add(row)
                    result["samples"] += 1
                    first = row if first is None else first
                    last = row
                    at = elapsed * scale
                    result["trend_samples"] += int(at >= trend.warmup)
                    trend.add(at, {
                        "rss": row["rss_kb"], "fds": row["fds"], "threads": row["threads"],
                        "disk": row["disk_bytes"]["total"], "latency": row["status_s"],
                    })
                    if row["status_s"] is None:
                        result["missing_status_samples"] += 1
                    else:
                        if at < HOUR:
                            first_hour.append(row["status_s"])
                        last_hour.append((at, row["status_s"]))
                    while last_hour and last_hour[0][0] < at - HOUR:
                        last_hour.popleft()
                    if at >= evaluate_at:
                        result["alarms"].extend(trend.evaluate(at))
                        evaluated = at
                        evaluate_at = next_tick(evaluate_at, EVALUATE_EVERY, at)
                    sample_at = next_tick(sample_at, sample_period, time.monotonic())
                wake = min(sample_at, *due.values(), deadline)
                time.sleep(max(0, wake - time.monotonic()))
            result["duration_s"] = time.monotonic() - begin
            for kind in list(jobs):
                finish(kind)
        _, replies = run.wait_all()
        result["final"] = verify_ready(run, replies, expected)
        ensure_ready(result["final"])
    finally:
        if result["duration_s"] is None:
            result["duration_s"] = time.monotonic() - begin
        if last is not None:
            end = last["elapsed_s"] * scale
            if end != evaluated:
                result["alarms"].extend(trend.evaluate(end))
            points = trend.points("rss", end)
            result["rss_slope_kb_per_s"] = (
                theil_sen(points) if trend.has_enough_observations(points) else None
            )
        result.update(first=first, last=last, status_first_hour=bench.summarize(first_hour),
                      status_last_hour=bench.summarize([value for _, value in last_hour]))


def run_recovery(args, app, fleet, rec, result):
    manager = app.manager
    replies = app.start({0: RESTART_SETTINGS})
    expected = registry(snapshot(manager))
    result["initial"] = verify_ready(app, replies, expected)
    ensure_ready(result["initial"])
    time.sleep(2)  # Let the daemon settle before taking a same-state FD baseline.
    baseline = count_fds(manager.daemon_id[0])
    old_apps = []
    for trial in range(1, args.app_kills + 1):
        row, reply = app.replace("app_crash", 0, replies[0])
        row["trial"] = trial
        if row.get("old_identity") is not None:
            old_apps.append(row["old_identity"])
        if reply is not None:
            replies[0] = reply
        else:
            _, replies = app.wait_all()
        row.update(app.inspect())
        rec.add(row)
        ensure_clean(row)
        if not replies:
            raise RuntimeError("the app was unavailable for the next trial")

    result["app_final"] = verify_ready(app, replies, expected)
    ensure_ready(result["app_final"])
    time.sleep(2)
    final = count_fds(manager.daemon_id[0])
    unreaped = [ident for ident in old_apps if bench.alive(ident)]
    result["app_final"].update(fds_start=baseline, fds_end=final, leaked_fds=max(0, final - baseline),
                               unreaped_app_identities=unreaped, leaked_processes=len(unreaped))
    if unreaped:
        raise RuntimeError("old fixture identities remained after the app kills")
    if final > baseline:
        raise RuntimeError("daemon retained extra file descriptors after the app kills")
    manager.stop_daemon()
    result["app_final"]["leaked_processes"] = len(app.inventory())
    if result["app_final"]["leaked_processes"]:
        raise RuntimeError("fixture processes survived shutdown after the app kills")

    replies = fleet.start()
    expected = registry(snapshot(fleet.manager))
    result["daemon_initial"] = verify_ready(fleet, replies, expected)
    ensure_ready(result["daemon_initial"])
    manager = fleet.manager
    for trial in range(1, args.daemon_kills + 1):
        old = manager.daemon_id
        excluded = {i: {reply["nonce"]} for i, reply in replies.items()}
        began = bench.sigkill(old)
        manager.daemon.wait(timeout=bench.EVENT_DEADLINE)
        manager.spawn_daemon()
        got, replies = fleet.wait_all(excluded)
        manager.wait_daemon()
        within_deadline = len(got) == fleet.fleet.count
        if not within_deadline:
            # Keep the timed-out sample and recover the workload for the next trial.
            _, late_replies = fleet.wait_all(excluded, deadline=bench.START_DEADLINE)
            replies.update(late_replies)
        check = verify_ready(fleet, replies, expected)
        row = {
            "scenario": "daemon_crash", "trial": trial, **check,
            "ok": within_deadline and check["all_ready"] and check["state_intact"]
            and not check["duplicate_processes"] and not check["orphan_processes"],
            "latency_s": max(got.values()) - began if within_deadline else None,
            "old_identity": old, "new_identity": manager.daemon_id,
            "first_reply_s": {fleet.fleet.app_id(i): at - began for i, at in sorted(got.items())},
        }
        rec.add(row)
        ensure_ready(check)
    result["final"] = check


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def recovery_stats(rows, kind):
    events = [r for r in rows if r["scenario"] == kind]
    times = [r["latency_s"] for r in events if r["ok"]]
    stats = bench.summarize(times, len(events) - len(times))
    if len(times) < 40:
        for key in ("median", "q1", "q3", "p95"):
            stats[key] = None
    return stats


def render_summary(result):
    fmt = bench.fmt
    lines = [f"{'Metric':<32} Value", "-" * 65]
    lines.append(f"{'Duration':<32} {fmt(result['duration_s'])} s")
    first, last = result.get("first"), result.get("last")
    if result["scenario"] == "soak":
        lines.append(f"{'Samples':<32} {result['samples']} ({result['missing_status_samples']} failed status probes)")
    if first is not None:
        for name, key in (("RSS (KiB)", "rss_kb"), ("PSS (KiB)", "pss_kb"),
                          ("Open file descriptors", "fds"), ("Threads", "threads")):
            lines.append(f"{name:<32} {fmt(first[key], 0)} -> {fmt(last[key], 0)}")
        lines.append(f"{'RSS slope (KiB/hour)':<32} {fmt(result['rss_slope_kb_per_s'], scale=HOUR)}")
        for key, size in last["disk_bytes"].items():
            lines.append(f"{'Disk growth ' + key + ' (bytes)':<32} {size - first['disk_bytes'][key]:+d}")
        for hour in ("first", "last"):
            stats = result[f"status_{hour}_hour"]
            lines.append(f"{'Status ' + hour + ' hour (ms)':<32} p50 {fmt(stats['median'], scale=1000)}, "
                         f"p95 {fmt(stats['p95'], scale=1000)} (n={stats['n_valid']})")
    for name, stats in result["recovery"].items():
        if stats["n_valid"] or stats["n_failed"]:
            lines.append(f"{name:<32} {stats['n_valid']} ready, {stats['n_failed']} failed, "
                         f"p50 {fmt(stats['median'], scale=1000)} ms, "
                         f"p95 {fmt(stats['p95'], scale=1000)} ms, "
                         f"range {fmt(stats['min'], scale=1000)}–{fmt(stats['max'], scale=1000)} ms")
    if "app_final" in result:
        check = result["app_final"]
        lines.append(f"{'Leaked processes / FDs':<32} "
                     f"{check.get('leaked_processes', '-')} / {check.get('leaked_fds', '-')}")
    if "daemon_recovery" in result:
        check = result["daemon_recovery"]
        lines.append(f"{'Daemon crash duplicate/orphan':<32} "
                     f"{check['duplicate_processes']} / {check['orphan_processes']}")
        lines.append(f"{'Daemon crash state intact':<32} {check['state_intact']}")
    if result["scenario"] == "soak":
        if result["alarms"]:
            lines.extend(f"{a['alarm']:<32} +{fmt(a['growth_per_24h'])}/24 h, p={a['p_value']:.3g}"
                         for a in result["alarms"])
        else:
            lines.append(f"No trend alarms over {result['samples']} samples.")
    if "error" in result:
        lines.append(result["error"])
    return "\n".join(lines) + "\n"


def positive_number(value):
    number = float(value)
    if not math.isfinite(number) or number <= 0:
        raise argparse.ArgumentTypeError("expected a finite positive number")
    return number


def positive_count(value):
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("expected a positive count")
    return number


def parse_args(argv, scenario):
    parser = argparse.ArgumentParser(description=f"OxidePM {scenario} benchmark (offline, Linux only).")
    bench.add_run_args(parser)
    if scenario == "soak":
        parser.add_argument("--apps", type=positive_count, default=10,
                            help="number of steady fixtures, in addition to churn and crash fixtures")
        parser.add_argument("--duration-seconds", type=positive_number, help="actual time to sample")
        parser.add_argument("--sample-seconds", type=positive_number, default=10)
        parser.add_argument("--churn-seconds", type=positive_number, default=60)
        parser.add_argument("--crash-seconds", type=positive_number, default=300)
        parser.add_argument("--time-scale", type=positive_count,
                            help="divide the workload and sampling periods by this factor (testing)")
        parser.add_argument("--publishable", action="store_true")
        parser.add_argument("--trend-warmup-seconds", type=positive_number, default=WARMUP,
                            help="warm-up excluded from trend analysis, before time scaling (default 900)")
        for name, default in DEFAULT_LIMITS.items():
            parser.add_argument("--trend-" + name.replace("_", "-"), type=positive_number,
                                default=default, help=f"alarm threshold per 24 h (default {default:g})")
    else:
        parser.add_argument("--app-kills", type=positive_count, default=200)
        parser.add_argument("--daemon-kills", type=positive_count, default=20)
    args = parser.parse_args(argv)
    if args.seed is None:
        args.seed = random.SystemRandom().getrandbits(32)
    if scenario == "soak":
        if args.publishable and args.time_scale is not None:
            parser.error("--time-scale cannot be combined with --publishable")
        args.time_scale = args.time_scale or 1
        if args.duration_seconds is None:
            args.duration_seconds = DAY / args.time_scale
        args.limits = {name: vars(args).pop("trend_" + name) for name in DEFAULT_LIMITS}
        if args.publishable and args.duration_seconds < DAY:
            parser.error("--publishable requires at least 24 hours of sampling")
    return args


def main(argv=None, scenario="soak"):
    args = parse_args(argv, scenario)
    bindir = Path(args.bin_dir).resolve()
    for name in ("oxidepm", "oxidepmd"):
        if not os.access(bindir / name, os.X_OK):
            raise SystemExit(f"missing {bindir / name}")
    work = bench.check_workdir(args.work)
    work.mkdir(parents=True, exist_ok=True)
    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    rng = random.Random(args.seed)
    settings = {k: v for k, v in vars(args).items() if k not in
                ("bin_dir", "work", "out", "manager_cpus", "probe_cpus")}
    settings["fixture_restart_policy"] = RESTART_SETTINGS
    if scenario == "soak":
        trend = Trend(warmup=args.trend_warmup_seconds, limits=args.limits, time_scale=args.time_scale)
        settings.update(trend_window_s=trend.window, trend_min_span_s=trend.min_span,
                        trend_evaluate_every_s=EVALUATE_EVERY,
                        trend_min_samples=MIN_SAMPLES, series_segment_bytes=SERIES_LIMIT)
    else:
        settings["daemon_recovery_apps"] = 10

    with tempfile.TemporaryDirectory(dir=work, prefix="r") as tmp:
        root = Path(tmp)
        fixture = root / "fixture"
        subprocess.run(["rustc", "-O", "--edition", "2021", str(bench.HERE / "fixture.rs"),
                        "-o", str(fixture)], check=True, env={**os.environ, "TMPDIR": tmp})
        if args.probe_cpus:
            os.sched_setaffinity(0, bench._parse_cpus(args.probe_cpus))
        manifest = bench.build_manifest(args, bindir, fixture, settings)
        manifest.update(scenario=scenario, load_1m_start=load_one())
        if getattr(args, "publishable", False):
            try:
                check_publishable(manifest["load_1m_start"])
            except (OSError, ValueError) as exc:
                raise SystemExit(str(exc)) from exc
        write_json(out / "manifest.json", manifest)
        result = {"schema": bench.SCHEMA, "scenario": scenario, "duration_s": None,
                  "alarms": [], "samples": 0, "trend_samples": 0, "missing_status_samples": 0}
        counts = (args.apps + 2,) if scenario == "soak" else (1, 10)
        runs = []
        for count in counts:
            manager = bench.Manager(bindir, root / f"n{count}", args.manager_cpus)
            manager.prepare()
            runs.append(FixtureRun(manager, fixture, count, bench.fresh_token(rng)))
        rec = bench.Recorder(out)
        began = time.monotonic()
        try:
            if scenario == "soak":
                with Series(out / "series.jsonl") as series:
                    run_soak(args, runs[0], rec, series, result, trend)
            else:
                run_recovery(args, *runs, rec, result)
        except (KeyboardInterrupt, OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
            result["error"] = str(exc) or "interrupted"
        finally:
            rec.close()
            result["leaked_processes_after_shutdown"] = 0
            for run in runs:
                run.manager.stop_daemon()
                remaining = run.inventory()
                result["leaked_processes_after_shutdown"] += len(remaining)
                if remaining:
                    result.setdefault("error", "fixture processes survived shutdown")
                for _, ident, _ in remaining:
                    try:
                        bench.sigkill(ident)
                    except ProcessLookupError:
                        pass
                if "error" in result:
                    log = run.manager.root / "daemon.out"
                    if log.exists():
                        shutil.copyfile(log, out / f"daemon-{run.fleet.count}.log")
            manifest["load_1m_end"] = load_one()
            write_json(out / "manifest.json", manifest)

        if result["duration_s"] is None:
            result["duration_s"] = time.monotonic() - began
        result["recovery"] = {kind: recovery_stats(rec.rows, kind)
                              for kind in ("churn", "app_crash", "daemon_crash")}
        daemon_trials = [r for r in rec.rows if r["scenario"] == "daemon_crash"]
        if daemon_trials:
            result["daemon_recovery"] = {
                "duplicate_processes": sum(r["duplicate_processes"] for r in daemon_trials),
                "orphan_processes": sum(r["orphan_processes"] for r in daemon_trials),
                "state_intact": all(r["state_intact"] for r in daemon_trials),
            }
        if scenario == "soak":
            write_json(out / "trend.json", {k: result[k] for k in ("schema", "samples", "trend_samples", "alarms")})
        write_json(out / "summary.json", result)
        table = render_summary(result)
        (out / "summary.txt").write_text(table)
        print(table, end="")
        return int("error" in result or bool(result["alarms"])
                   or any(r["n_failed"] for r in result["recovery"].values()))


if __name__ == "__main__":
    sys.exit(main())
