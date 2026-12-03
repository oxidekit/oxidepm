from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
from html.parser import HTMLParser
from urllib.error import HTTPError, URLError
from urllib.parse import urljoin, urlsplit
from urllib.request import ProxyHandler, build_opener


SHOP = Path.home() / "shop"
SHOP2 = SHOP.with_name("shop2")
CONFIG = "oxidepm.config.toml"
ENTRIES = ("web", "css", "jobs")
NAMES = tuple(f"shop-{entry}" for entry in ENTRIES)
PORTS = (3000, 3100, 3200)
OPENER = build_opener(ProxyHandler({}))
LOG_MARKERS = {
    "shop-web": re.compile(r"Listening on http"),
    "shop-css": re.compile(r"tailwindcss v[0-9]"),
    "shop-jobs": re.compile(r"SolidQueue-\S+ Started (Supervisor|Worker)"),
}


def run(*args, cwd=SHOP, timeout=45):
    result = subprocess.run(
        args, cwd=cwd, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout,
    )
    if result.returncode:
        raise RuntimeError(
            f"{shlex.join(args)} exited {result.returncode}: {result.stdout}{result.stderr}"
        )
    return result.stdout


def cli(*args, **kwargs):
    return run("oxidepm", *args, **kwargs)


def snapshot(output=None):
    data = json.loads(cli("status", "--json") if output is None else output)
    assert data["schema"] == 1, data
    return {row["name"]: row for row in data["apps"]}


def running(row):
    return row.get("state") == "running" and (row.get("pid") or 0) > 1


def stopped(row):
    return row.get("state") == "stopped" and row.get("pid") is None


def eventually(description, check, deadline):
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.1)
    raise RuntimeError(f"timed out waiting for {description}")


def wait_apps(names, predicate, description, deadline):
    rows = {}

    def check():
        nonlocal rows
        rows = {name: row for name, row in snapshot().items() if name in names}
        if set(rows) == set(names) and all(predicate(row) for row in rows.values()):
            return rows

    try:
        return eventually(description, check, deadline)
    except RuntimeError as error:
        raise RuntimeError(f"{error}. Last status {rows}") from error


def pids(rows, names=NAMES):
    selected = {name: rows[name] for name in names}
    assert all(map(running, selected.values())), selected
    return {name: row["pid"] for name, row in selected.items()}


def log_lines(name, *args):
    return json.loads(cli("logs", name, "--lines", "100", "--json", *args))


class Stylesheets(HTMLParser):
    def __init__(self):
        super().__init__()
        self.links = []

    def handle_starttag(self, tag, attributes):
        attrs = dict(attributes)
        if tag == "link" and "stylesheet" in (attrs.get("rel") or "").split() and attrs.get("href"):
            self.links.append(attrs["href"])


def tasks_response(port):
    url = f"http://127.0.0.1:{port}/tasks"
    try:
        with OPENER.open(url, timeout=2) as response:
            assert response.status == 200 and response.geturl() == url, response.geturl()
            return response.read().decode("utf-8")
    except HTTPError as error:
        raise RuntimeError(f"GET {url} returned HTTP {error.code}") from error
    except (URLError, TimeoutError):
        return False


def check_stylesheet(page):
    parser = Stylesheets()
    parser.feed(page)
    links = [link for link in parser.links if Path(urlsplit(link).path).name.startswith("tailwind")]
    assert links, f"no Tailwind stylesheet link in {parser.links}"
    url = urljoin("http://127.0.0.1:3000/tasks", links[0])
    assert urlsplit(url).netloc == "127.0.0.1:3000", url
    with OPENER.open(url, timeout=2) as response:
        assert response.status == 200 and response.geturl() == url, response.geturl()
        assert response.headers.get_content_type() == "text/css" and response.read(), url
    print(f"HTTP /tasks and {urlsplit(url).path} returned 200")


def processes(*projects):
    project_pids = {}
    daemon_pids = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            fields = (entry / "stat").read_text()
            name, _, details = fields.partition("(")[2].rpartition(") ")
            if name == "oxidepmd":
                daemon_pids.append(int(entry.name))
            cwd = (entry / "cwd").readlink()
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
        if any(cwd.is_relative_to(project) for project in projects):
            state, parent, group, session, *_ = details.split()
            project_pids[int(entry.name)] = {
                "comm": name, "state": state, "cwd": str(cwd),
                "ppid": int(parent), "pgid": int(group), "sid": int(session),
            }
    return project_pids, daemon_pids


def listeners(ports):
    found = set()
    for table in (Path("/proc/net/tcp"), Path("/proc/net/tcp6")):
        if not table.exists():
            continue
        for line in table.read_text().splitlines()[1:]:
            fields = line.split()
            port = int(fields[1].rsplit(":", 1)[1], 16)
            if fields[3] == "0A" and port in ports:
                found.add(port)
    return found


def assert_gone(*projects, ports=PORTS, daemon=False, deadline):
    survivors = {}

    def gone():
        project_pids, daemon_pids = processes(*projects)
        survivors.update(project_pids=project_pids, listening=sorted(listeners(ports)))
        if daemon:
            survivors["daemon_pids"] = daemon_pids
        return not any(survivors.values())

    try:
        eventually("project processes and listeners to go away", gone, deadline)
    except RuntimeError as error:
        raise RuntimeError(f"{error}. Remaining {survivors}") from error


def check_import(source, project, base_port):
    parts = tomllib.loads(source)["apps"]
    assert [app["name"] for app in parts] == [f"{project}-{entry}" for entry in ENTRIES], parts
    for index, app in enumerate(parts):
        port = base_port + index * 100
        assert app["port"] == port and app["env"]["PORT"] == str(port), app
        assert app["tags"] == [project] and app["kill_timeout"] == 10000, app


def start(project=SHOP):
    cli("start", CONFIG, cwd=project, timeout=90)


def watcher_status(started_at):
    time.sleep(max(0, started_at + 30 - time.monotonic()))
    return snapshot()["shop-css"]


def perform_job():
    def performed():
        return [
            line for line in log_lines("shop-jobs", "--grep", "Performed PingJob")
            if line.rstrip().endswith("Performed PingJob")
        ]

    before = len(performed())
    cli_output = run("bin/rails", "runner", "PingJob.perform_later")

    def newly_performed():
        lines = performed()
        return lines[before:]

    try:
        lines = eventually("a new Performed PingJob log line", newly_performed, time.monotonic() + 30)
    except RuntimeError as error:
        raise RuntimeError(f"{error}. Enqueue output {cli_output}") from error
    print(f"Job log: {lines[-1]}")


class Scenarios:
    started_at = None

    def import_preview(self):
        check_import(cli("import", "procfile", "--stdout"), "shop", 3000)
        assert not (SHOP / CONFIG).exists(), f"preview created {CONFIG}"

    def import_and_start(self):
        cli("import", "procfile")
        check_import((SHOP / CONFIG).read_text(), "shop", 3000)
        self.started_at = time.monotonic()
        start()
        deadline = self.started_at + 90
        rows = wait_apps(NAMES, running, "all three apps to run", deadline)
        print(f"Timing start-to-all-running {time.monotonic() - self.started_at:.2f}s {pids(rows)}")
        page = eventually("HTTP 200 from /tasks", lambda: tasks_response(3000), deadline)
        check_stylesheet(page)

    def css_watcher_survives_closed_stdin(self):
        assert self.started_at is not None, "project was never started"
        row = watcher_status(self.started_at)
        if not running(row) and row["last_exit"] == {"code": 0, "signal": None}:
            logs = log_lines("shop-css")
            assert any(LOG_MARKERS["shop-css"].search(line) for line in logs), (row, logs)
            print(f"Generated watcher probe FAIL after 30s: {row}. Logs {logs}")
            procfile = SHOP / "Procfile.dev"
            original = "css: bin/rails tailwindcss:watch\n"
            fixed = "css: bin/rails tailwindcss:watch[always]\n"
            source = procfile.read_text()
            assert original in source, source
            cli("delete", "@shop")
            cli("kill")
            assert_gone(SHOP, daemon=True, deadline=time.monotonic() + 30)
            procfile.write_text(source.replace(original, fixed))
            cli("import", "procfile", "--force")
            began = time.monotonic()
            start()
            rows = wait_apps(NAMES, running, "all apps to run after reimport", began + 90)
            print(f"Retest with {fixed.strip()}")
            print(f"Timing reimport-to-all-running {time.monotonic() - began:.2f}s {pids(rows)}")
            row = watcher_status(began)
        assert running(row) and row["restarts"] == 0, row
        fd = Path(f"/proc/{row['pid']}/fd/0").readlink()
        assert str(fd) == "/dev/null", f"watcher stdin was {fd}"
        print(f"Watcher after 30s: pid={row['pid']} restarts={row['restarts']} stdin={fd}")

    def per_process_logs(self):
        logs = {}

        def all_markers():
            logs.update((name, log_lines(name)) for name in NAMES)
            return all(any(marker.search(line) for line in logs[name])
                       for name, marker in LOG_MARKERS.items())

        try:
            eventually("Puma, Tailwind and Solid Queue startup logs", all_markers, time.monotonic() + 20)
        except RuntimeError as error:
            recent = {name: lines[-8:] for name, lines in logs.items()}
            raise RuntimeError(f"{error}. Recent logs {recent}") from error
        for name, marker in LOG_MARKERS.items():
            own = next(line for line in reversed(logs[name]) if marker.search(line))
            for peer in NAMES:
                if peer != name:
                    assert not any(marker.search(line) for line in logs[peer]), f"{name} log in {peer}"
            print(f"Log {name}: {own}")

    def job_runs(self):
        perform_job()

    def restart_one_part(self):
        before = pids(snapshot())
        cli("restart", "shop-jobs")
        rows = wait_apps(("shop-jobs",), lambda row: running(row) and row["pid"] != before["shop-jobs"],
                         "a new job process after restart", time.monotonic() + 30)
        after = pids(snapshot())
        assert after == {**before, "shop-jobs": rows["shop-jobs"]["pid"]}, (before, after)
        print(f"Restart PIDs: {before} -> {after}")

    def crash_recovery(self):
        before = snapshot()
        old = before["shop-jobs"]
        assert running(old) and old["pid"] in processes(SHOP)[0], old
        os.kill(old["pid"], signal.SIGKILL)
        rows = wait_apps(("shop-jobs",), lambda row: running(row) and row["pid"] != old["pid"],
                         "job process to recover from SIGKILL", time.monotonic() + 30)
        new = rows["shop-jobs"]
        assert new["restarts"] == old["restarts"] + 1, (old, new)
        assert pids(snapshot(), ("shop-web",))["shop-web"] == before["shop-web"]["pid"], before
        assert tasks_response(3000), "web was unavailable after the job process crashed"
        print(f"Crash recovery: pid {old['pid']} -> {new['pid']}, "
              f"restarts {old['restarts']} -> {new['restarts']}")
        perform_job()

    def terminal_close_reopen(self):
        cli("delete", "@shop")
        cli("kill")
        assert_gone(SHOP, daemon=True, deadline=time.monotonic() + 30)
        session = ("setsid", "--fork", "--wait", "sh", "-ec")
        status = shlex.join(("python3", __file__, "--session-status"))
        first = json.loads(run(*session, f"oxidepm start {CONFIG} >&2; {status}", timeout=100))
        second = json.loads(run(*session, f"{status} --check-logs"))
        assert first["sid"] != second["sid"] and first["pids"] == second["pids"], (first, second)
        print(f"Sessions {first['sid']} and {second['sid']} saw the same PIDs {second['pids']}")

    def clean_stop(self):
        pids(snapshot())
        began = time.monotonic()
        with ThreadPoolExecutor(max_workers=1) as executor:
            request = executor.submit(cli, "stop", "@shop", timeout=30)
            web = wait_apps(("shop-web",), stopped, "web to stop within 10s", began + 10)["shop-web"]
            web_elapsed = time.monotonic() - began
            request.result()
        rows = wait_apps(NAMES, stopped, "registered apps to stop", began + 30)
        last_exit = web["last_exit"]
        assert web_elapsed <= 10, f"web stopped in {web_elapsed:.2f}s"
        assert last_exit is not None and last_exit["signal"] != signal.SIGKILL, rows["shop-web"]
        report = json.loads(cli("reap", "--list", "shop-web", "--json"))
        assert report["jobs"] == [], report
        print(f"All apps stopped in {time.monotonic() - began:.2f}s "
              f"(web stopped in {web_elapsed:.2f}s, last_exit={last_exit}, reaper jobs=0)")
        try:
            assert_gone(SHOP, deadline=began + 30)
        except RuntimeError:
            print(f"Timing stop-to-all-gone exceeded {time.monotonic() - began:.2f}s")
            raise
        print(f"Timing stop-to-all-gone {time.monotonic() - began:.2f}s")

    def delete_and_kill_leave_nothing(self):
        start()
        wait_apps(NAMES, running, "apps to start before delete", time.monotonic() + 90)
        cli("delete", "@shop")
        rows = snapshot()
        assert not set(rows).intersection(NAMES), rows
        cli("kill")
        assert_gone(SHOP, daemon=True, deadline=time.monotonic() + 30)
        print("Delete and kill left no registered shop apps, project processes, listeners or daemon")

    def second_project_isolated(self):
        shutil.copytree(SHOP, SHOP2, ignore=shutil.ignore_patterns(
            CONFIG, "*.pid", "*.sqlite3-shm", "*.sqlite3-wal",
        ))
        cli("import", "procfile", "--project", "shop2", "--port", "4000", cwd=SHOP2)
        check_import((SHOP2 / CONFIG).read_text(), "shop2", 4000)
        other = tuple(f"shop2-{entry}" for entry in ENTRIES)
        start()
        first = pids(wait_apps(NAMES, running, "shop to start", time.monotonic() + 90))
        start(SHOP2)
        deadline = time.monotonic() + 90
        wait_apps(NAMES + other, running, "both projects to run", deadline)
        for port in (3000, 4000):
            eventually(f"HTTP 200 on port {port}", lambda: tasks_response(port), deadline)
        cli("stop", "@shop2", cwd=SHOP2)
        deadline = time.monotonic() + 30
        wait_apps(other, stopped, "shop2 to stop", deadline)
        assert_gone(SHOP2, ports=(4000, 4100, 4200), deadline=deadline)
        assert pids(snapshot()) == first, first
        assert tasks_response(3000), "shop was unavailable after stopping shop2"
        print(f"Both web servers returned HTTP 200. Shop PIDs after stopping shop2: {first}")


SCENARIOS = (
    "import_preview", "import_and_start", "css_watcher_survives_closed_stdin",
    "per_process_logs", "job_runs", "restart_one_part", "crash_recovery",
    "terminal_close_reopen", "clean_stop", "delete_and_kill_leave_nothing",
    "second_project_isolated",
)


def main():
    assert os.getuid() == 1000, "run the scenarios as the app user in the demo container"
    print(f"OxidePM source: {Path('/opt/demo/source.txt').read_text().strip()}")
    print(cli("--version").strip())
    print(run("ruby", "--version").strip())
    for line in (SHOP / "Gemfile.lock").read_text().splitlines():
        if re.match(r"^    (json|rails|puma|solid_queue|tailwindcss-rails|tailwindcss-ruby) \([\d.]+\)$", line):
            print(line.strip())
    print("Procfile.dev:\n" + (SHOP / "Procfile.dev").read_text().rstrip())
    rc = 0
    with tempfile.TemporaryDirectory(prefix="oxidepm.", dir=Path.home()) as home:
        assert Path(home).stat().st_mode & 0o777 == 0o700
        os.environ["OXIDEPM_HOME"] = home
        os.environ["TMPDIR"] = str(Path(home) / "tmp")
        Path(os.environ["TMPDIR"]).mkdir(mode=0o700)
        suite = Scenarios()
        for name in SCENARIOS:
            try:
                getattr(suite, name)()
            except Exception as error:
                print(f"FAIL {name}: {' '.join(str(error).splitlines()) or type(error).__name__}")
                rc = 1
            else:
                print(f"PASS {name}")
        cli("kill")
        assert_gone(SHOP, SHOP2, ports=PORTS + (4000, 4100, 4200), daemon=True,
                    deadline=time.monotonic() + 30)
    return rc


if __name__ == "__main__":
    if sys.argv[1:] in (["--session-status"], ["--session-status", "--check-logs"]):
        if sys.argv[-1] == "--check-logs":
            for name, marker in LOG_MARKERS.items():
                eventually(f"{name} logs in the second session",
                           lambda: any(marker.search(line) for line in log_lines(name)),
                           time.monotonic() + 20)
            rows = snapshot()
        else:
            rows = wait_apps(NAMES, running, "apps to run in the first session", time.monotonic() + 90)
        print(json.dumps({"sid": os.getsid(0), "pids": pids(rows)}))
    else:
        sys.exit(main())
