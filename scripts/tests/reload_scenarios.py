"""Run the rolling reload checks inside an isolated container."""

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import chdir, contextmanager
from dataclasses import dataclass
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import socket
import subprocess
import sys
from threading import Event, Lock
import time
import traceback

from ref_router import fetch, HOST, PORT as ROUTER_PORT

PORTS = (8100, 8101, 8102)
HERE = Path(__file__).resolve().parent
REQUEST_TIMEOUT = 5


def wait_for(description, check, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.02)
    raise AssertionError(f"timed out waiting for {description}")


def sleep_until(when):
    time.sleep(max(0, when - time.monotonic()))


def recipe():
    section = (HERE / "README.md").read_text().split("\n#### Reload\n", 1)[1]
    section = section.split("\n### ", 1)[0]
    config, = re.findall(r"```toml\n(.*?)\n```", section, re.S)
    router, start, reload = re.findall(r"```sh\n(.*?)\n```", section, re.S)
    return config + "\n", router, start, reload


@dataclass
class Request:
    mode: str
    started: float
    ended: float
    outcome: str
    port: int | None = None
    pid: int | None = None
    generation: int | None = None


def counts(requests):
    outcomes = Counter(req.outcome for req in requests)
    return {"attempted": len(requests), "successful": outcomes.pop("ok", 0),
            "failed": sum(outcomes.values()), "failures": dict(outcomes)}


class Scenario:
    def __init__(self, name):
        self.name = name
        self.work = Path("/work", name)
        self.work.mkdir(mode=0o700)
        for directory in ("home", "state", "tmp"):
            (self.work / directory).mkdir(mode=0o700)
        self.env = dict(os.environ, HOME=str(self.work / "home"),
                        OXIDEPM_HOME=str(self.work / "state"), TMPDIR=str(self.work / "tmp"),
                        TOKIO_WORKER_THREADS="4")
        self.daemon = self.router = None
        self.router_runs = []
        self.commands = []
        self.requests = []
        self.request_lock = Lock()
        self.metrics = {}

    def command(self, *args, timeout=25):
        started = time.monotonic()
        result = subprocess.run(args, env=self.env, text=True, capture_output=True, timeout=timeout)
        self.commands.append({"command": shlex.join(args), "exit": result.returncode,
                              "stdout": result.stdout, "stderr": result.stderr,
                              "seconds": round(time.monotonic() - started, 3)})
        return result

    @staticmethod
    def require_success(result):
        assert result.returncode == 0, (result.args, result.returncode, result.stdout, result.stderr)
        return result.stdout

    def launch(self, log, *args):
        with Path(log).open("a") as stream:
            return subprocess.Popen(args, env=self.env, stdout=stream, stderr=subprocess.STDOUT)

    def start_daemon(self):
        self.daemon = self.launch("daemon.log", "oxidepmd")

        def ready():
            assert self.daemon.poll() is None, "daemon exited during startup"
            try:
                with socket.socket(socket.AF_UNIX) as conn:
                    conn.settimeout(2)
                    conn.connect(str(self.work / "state" / "daemon.sock"))
            except (FileNotFoundError, ConnectionRefusedError):
                return False
            return True

        wait_for("daemon socket", ready)
        assert self.status() == {}, "expected an empty registry"

    def status(self):
        result = self.require_success(self.command("oxidepm", "status", "--json"))
        snapshot = json.loads(result)
        assert snapshot["schema"] == 1, snapshot
        return {app["name"]: app for app in snapshot["apps"]}

    def pids(self, names):
        snapshot = self.status()
        return {name: snapshot[name]["pid"] for name in names
                if name in snapshot and snapshot[name]["state"] == "running" and snapshot[name]["pid"]}

    def cluster_pids(self):
        pids = self.pids(f"app-{index}" for index in range(len(PORTS)))
        assert len(pids) == len(PORTS), pids
        return tuple(pids[f"app-{index}"] for index in range(len(PORTS)))

    def start_cluster(self, order=PORTS, *, documented=False):
        config, router, start, _ = recipe()
        Path("reload.toml").write_text(config)
        self.start_router(order, router if documented else None)
        if documented:
            self.require_success(self.command("sh", "-eu", "-c", start))
        else:
            self.require_success(self.command("oxidepm", "start", "reload.toml", "--json"))
        wait_for("all cluster instances running", lambda: len(self.pids(
            f"app-{index}" for index in range(len(PORTS)))) == len(PORTS))
        return self.cluster_pids()

    def start_router(self, order, documented=None):
        if documented is None:
            Path("ports").write_text("\n".join(map(str, order)) + "\n")
            command = ("python3", "ref_router.py", "serve")
        else:
            setup, run = documented.rsplit("\n", 1)
            self.require_success(self.command("sh", "-eu", "-c", setup))
            command = ("sh", "-eu", "-c", "exec " + run)
        self.router = self.launch("router.log", *command)
        assert tuple(map(int, Path("ports").read_text().split())) == order
        wait_for("reference router", self.router_snapshot)

    def router_snapshot(self):
        assert self.router.poll() is None, "router exited unexpectedly"
        conn = HTTPConnection(HOST, ROUTER_PORT, timeout=2)
        try:
            status, body, _ = fetch(conn, "/stats", {"Connection": "close"})
            return json.loads(body) if status == 200 else None
        finally:
            conn.close()

    def stop_router(self):
        if self.router is not None:
            try:
                if snapshot := self.router_snapshot():
                    self.router_runs.append(snapshot)
            finally:
                process = self.router
                self.router = None
                stop(process)

    def events(self, port):
        path = Path(f"events.{port}")
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text().splitlines() if line.endswith("]")]

    def request(self, conn, mode, path="/", key=None):
        headers = {"Connection": "keep-alive" if mode == "keepalive" else "close"}
        if key is not None:
            headers["X-Route-Key"] = str(key)
        previous_socket = conn.sock
        started = time.monotonic()
        status, body, error = fetch(conn, path, headers)
        ended = time.monotonic()
        payload = {}
        if ended - started > REQUEST_TIMEOUT:
            outcome = "timeout"
        elif error is not None:
            outcome = error
        elif status != 200:
            outcome = f"http_{status}"
        elif mode == "keepalive" and (conn.sock is None or previous_socket not in (None, conn.sock)):
            outcome = "keepalive_closed"
        else:
            try:
                payload = json.loads(body)
                assert payload.keys() == {"port", "pid", "generation"}
                assert all(type(value) is int and value > 0 for value in payload.values())
                assert payload["port"] in PORTS
                outcome = "ok"
            except (ValueError, TypeError, AttributeError, AssertionError):
                outcome = "invalid_body"
                payload = {}
        request = Request(mode, started, ended, outcome, **payload)
        with self.request_lock:
            self.requests.append(request)
        return request

    def probe(self, port=ROUTER_PORT, path="/", key=None, mode="probe"):
        conn = HTTPConnection(HOST, port, timeout=REQUEST_TIMEOUT)
        try:
            return self.request(conn, mode, path, key)
        finally:
            conn.close()

    def probe_all(self, pids, generation, order=PORTS):
        for key, port in enumerate(order):
            response = self.probe(key=key)
            assert response.outcome == "ok", response
            assert (response.port, response.pid, response.generation) == (
                port, pids[PORTS.index(port)], generation), response

    @contextmanager
    def traffic(self, duration, rate, port=ROUTER_PORT, *, keepalive=True):
        workers = 32 if keepalive else 8
        start = time.monotonic() + 0.5

        def send(worker):
            conn = HTTPConnection(HOST, port, timeout=REQUEST_TIMEOUT)
            mode = "keepalive" if keepalive and worker % 2 == 0 else "fresh"
            try:
                for index in range(worker, duration * rate, workers):
                    sleep_until(start + index / rate)
                    self.request(conn, mode)
                    if mode == "fresh":
                        conn.close()
            finally:
                conn.close()

        with ThreadPoolExecutor(max_workers=workers) as pool:
            futures = [pool.submit(send, worker) for worker in range(workers)]
            try:
                yield start
            finally:
                for future in futures:
                    future.result()

    def traffic_phases(self, start, finish):
        before = [req for req in self.requests if req.ended < start]
        during = [req for req in self.requests if start <= req.started <= req.ended <= finish]
        after = [req for req in self.requests if req.started > finish]
        boundary = [req for req in self.requests if req.started < start <= req.ended
                    or req.started <= finish < req.ended]
        self.metrics["traffic_phases"] = {name: counts(phase) for name, phase in (
            ("before", before), ("during", during), ("after", after), ("boundary", boundary))}
        assert before and during and after, self.metrics["traffic_phases"]
        return before, during, after

    def require_successful_traffic(self):
        traffic = counts(self.requests)
        assert traffic["attempted"] and traffic["failed"] == 0, traffic

        def idle_router():
            snapshot = self.router_snapshot()
            return snapshot if snapshot and not any(snapshot["in_flight"].values()) else None

        snapshot = wait_for("router to finish serving requests", idle_router, timeout=2)
        assert snapshot["outcomes"] == {"ok": traffic["attempted"]}, snapshot
        assert snapshot["served"] == dict(Counter(str(req.port) for req in self.requests)), snapshot

    def reload(self, name="app"):
        return self.command("oxidepm", "reload", name, "--json")

    def reload_cluster_under_load(self):
        old = self.start_cluster()
        stop_sampling = Event()

        def sample():
            samples = []
            while not stop_sampling.is_set():
                snapshot = self.status()
                samples.append((time.monotonic(), sum(
                    snapshot[f"app-{index}"]["state"] == "running" for index in range(len(PORTS)))))
                stop_sampling.wait(0.25)
            return samples

        with ThreadPoolExecutor(max_workers=2) as pool:
            sampler = pool.submit(sample)
            try:
                with self.traffic(40, 200) as start:
                    sleep_until(start + 20)
                    slow = pool.submit(self.probe, ROUTER_PORT, "/slow", 0, "slow")
                    wait_for("slow request on instance 0",
                             lambda: any(event[0] == "slow-start" for event in self.events(PORTS[0])),
                             timeout=2)
                    assert not slow.done(), "the slow request ended before reload"
                    began = time.monotonic()
                    result = self.reload()
                    finished = time.monotonic()
                    held = slow.result()
            finally:
                stop_sampling.set()
                samples = sampler.result()

        self.require_successful_traffic()
        self.require_success(result)
        new = self.cluster_pids()
        assert all(previous != current for previous, current in zip(old, new)), (old, new)
        before, during, after = self.traffic_phases(began, finished)
        self.metrics["traffic_modes"] = {mode: counts([req for req in self.requests if req.mode == mode])
                                         for mode in ("fresh", "keepalive", "slow")}
        for mode in ("fresh", "keepalive"):
            assert self.metrics["traffic_modes"][mode]["attempted"] == 4000, self.metrics
            assert any(req.mode == mode for req in during), self.metrics
            for phase, pids, generation in ((before, old, 1), (after, new, 2)):
                assert {(req.port, req.pid, req.generation) for req in phase if req.mode == mode} == {
                    (port, pid, generation) for port, pid in zip(PORTS, pids)}, (mode, generation)
        known = {(port, pid, generation) for pids, generation in ((old, 1), (new, 2))
                 for port, pid in zip(PORTS, pids)}
        assert {(req.port, req.pid, req.generation) for req in self.requests} == known
        assert (held.outcome, held.port, held.pid, held.generation) == ("ok", PORTS[0], old[0], 1), held
        assert held.started < began < held.ended < finished, held
        events = {event: when for event, _, generation, when in self.events(PORTS[0]) if generation == 1}
        assert events["slow-start"] < began < events["slow-finish"] <= events["term"] < events["exit"], events
        assert not any(Path(f"drain.{port}").exists() for port in PORTS), "drain marker remained"

        sample_counts = [running for _, running in samples]
        self.metrics.update(old_pids=old, new_pids=new, samples=len(samples),
                            minimum_running=min(sample_counts))
        assert min(sample_counts) == 2, self.metrics
        assert any(when < began for when, _ in samples) and any(when > finished for when, _ in samples)
        assert any(began <= when <= finished and running == 2 for when, running in samples)

        buckets = Counter(int(req.started - start) for req in self.requests if req.mode != "slow")
        self.metrics["requests_per_second"] = [buckets[second] for second in range(40)]
        assert min(self.metrics["requests_per_second"]) >= 180, self.metrics

    def reload_twice_both_orders(self):
        pids = self.start_cluster()
        generation = 1
        self.metrics["port_orders"] = []
        self.metrics["pid_sets"] = [pids]
        for order in (PORTS, PORTS[::-1]):
            if order != PORTS:
                self.stop_router()
                self.start_router(order)
            self.metrics["port_orders"].append(order)
            self.probe_all(pids, generation, order)
            for _ in range(2):
                self.require_success(self.reload())
                new_pids = self.cluster_pids()
                assert all(old != new for old, new in zip(pids, new_pids)), (pids, new_pids)
                pids = new_pids
                generation += 1
                self.metrics["pid_sets"].append(pids)
            self.probe_all(pids, generation, order)
        assert all(req.outcome == "ok" for req in self.requests), counts(self.requests)

    def reload_with_a_failing_ready_check_aborts(self):
        old = self.start_cluster()
        Path(f"fail-ready.{PORTS[0]}").touch()
        with self.traffic(15, 50) as start:
            sleep_until(start + 1)
            began = time.monotonic()
            result = self.reload()
            finished = time.monotonic()
        self.require_successful_traffic()
        assert result.returncode != 0 and "instance 0 did not become ready" in result.stderr, result
        snapshot = self.status()
        failed = snapshot["app-0"]
        assert failed["state"] == "unhealthy" and failed["pid"] not in (None, old[0]), failed
        assert failed["health"]["healthy"] is False, failed
        assert self.pids(("app-1", "app-2")) == dict(zip(("app-1", "app-2"), old[1:])), snapshot
        assert [Path(f"drain.{port}").exists() for port in PORTS] == [True, False, False]
        _, during, after = self.traffic_phases(began, finished)
        started = next(when for event, _, generation, when in self.events(PORTS[0])
                       if event == "listen" and generation == 2)
        surviving = set(zip(PORTS[1:], old[1:]))
        assert {(req.port, req.pid) for req in during if req.started > started} == surviving
        assert {(req.port, req.pid) for req in after} == surviving
        assert all(req.generation == 1 for req in self.requests)

    def single_app_reload_falls_back_and_interrupts(self):
        port = PORTS[0]
        Path("single.toml").write_text(f'''[[apps]]
name = "single"
mode = "cmd"
binary = "python3"
args = ["reload_backend.py"]
port = {port}
restart = "never"
''')
        Path(f"gate-start.{port}").touch()
        self.require_success(self.command("oxidepm", "start", "single.toml", "--json"))
        wait_for("original listener", lambda: any(event[0] == "listen" for event in self.events(port)))
        old = self.pids(("single",))["single"]
        with ThreadPoolExecutor(max_workers=1) as pool, self.traffic(12, 50, port, keepalive=False) as start:
            sleep_until(start + 1)
            began = time.monotonic()
            pending = pool.submit(self.reload, "single")

            def observed_interruption():
                with self.request_lock:
                    return any(req.started >= began and req.outcome != "ok" for req in self.requests)

            try:
                wait_for("replacement to start", lambda: any(event[0] == "start" and event[2] == 2
                                                             for event in self.events(port)), timeout=8)
                wait_for("client to see the interruption", observed_interruption, timeout=3)
            finally:
                Path(f"allow-start.{port}").touch()
            output = self.require_success(pending.result())
        assert ("Graceful reload is unavailable for 'single' because it is not a cluster. "
                "Restarting instead. Service may be interrupted.") in output.splitlines(), output
        new = self.pids(("single",))["single"]
        assert old != new, (old, new)
        events = {(event, generation): when for event, _, generation, when in self.events(port)}
        assert events[("exit", 1)] <= events[("start", 2)], events
        before = [req for req in self.requests if req.ended < began]
        after = [req for req in self.requests if req.started > events[("listen", 2)]]
        assert before and all(req.outcome == "ok" and req.pid == old for req in before), counts(before)
        assert after and all(req.outcome == "ok" and req.pid == new for req in after), counts(after)
        recovery = min(req.ended for req in after) - began
        assert recovery <= 10, recovery
        self.metrics.update(old_pid=old, new_pid=new, recovery_seconds=round(recovery, 3))

    def recipe_commands_run_as_written(self):
        old = self.start_cluster(documented=True)
        self.probe_all(old, 1)
        self.require_success(self.command("sh", "-eu", "-c", recipe()[3]))
        new = self.cluster_pids()
        assert all(previous != current for previous, current in zip(old, new)), (old, new)
        self.probe_all(new, 2)
        self.require_successful_traffic()

    def report(self):
        with Path("commands.json").open("w") as log:
            json.dump(self.commands, log, indent=2)
        reloads = [entry for entry in self.commands if "oxidepm reload " in entry["command"]]
        details = {"scenario": self.name, **counts(self.requests), "reloads": reloads,
                   "router": self.router_runs, **self.metrics}
        print("METRICS " + json.dumps(details, sort_keys=True))

    def cleanup(self):
        try:
            if self.daemon is not None:
                assert stop(self.daemon) == 0, "daemon failed to shut down"
        finally:
            self.stop_router()
        marker = f"TMPDIR={self.work / 'tmp'}".encode()
        pids = {pid for port in PORTS for _, pid, _, _ in self.events(port)}

        def marked():
            found = []
            for path in Path("/proc").glob("[0-9]*"):
                try:
                    env = (path / "environ").read_bytes().split(b"\0")
                    if marker in env or int(path.name) in pids:
                        found.append(path.name)
                except (FileNotFoundError, ProcessLookupError, PermissionError):
                    continue
            return found

        wait_for("fixture processes to exit", lambda: not marked(), timeout=5)


def stop(process):
    if process.poll() is None:
        process.terminate()
    try:
        return process.wait(timeout=15)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
        raise


def main(arch):
    scenarios = ("reload_cluster_under_load", "reload_twice_both_orders",
                 "reload_with_a_failing_ready_check_aborts", "single_app_reload_falls_back_and_interrupts",
                 "recipe_commands_run_as_written")
    cleanup_failures = []
    failed = False
    for name in scenarios:
        test = Scenario(name)
        error = None
        with chdir(test.work):
            for fixture in ("ref_router.py", "reload_backend.py"):
                shutil.copyfile(HERE / fixture, fixture)
            try:
                test.start_daemon()
                getattr(test, name)()
            except Exception as exc:
                traceback.print_exc()
                error = str(exc) or type(exc).__name__
            finally:
                try:
                    test.cleanup()
                except Exception as exc:
                    traceback.print_exc()
                    cleanup_failures.append(name)
                    error = error or str(exc)
                test.report()
        if error is None:
            print(f"PASS {arch}/{name}")
        else:
            print(f"FAIL {arch}/{name}: {error.splitlines()[0]}")
            failed = True
            if name == "reload_cluster_under_load":
                break
    if cleanup_failures:
        print(f"FAIL {arch}/no_leftovers: fixture cleanup failed in {', '.join(cleanup_failures)}")
    else:
        print(f"PASS {arch}/no_leftovers")
    return int(failed or bool(cleanup_failures))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
