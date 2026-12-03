#!/usr/bin/env bash
set -euo pipefail

# Run this only as the disposable app account in the test image.
[[ ${container:-} == docker && $(id -un) == app && $HOME == /home/app ]]
unset OXIDEPM_SOCKET OXIDEPM_ACTOR
export OXIDEPM_HOME="$HOME/.oxidepm"
exec python3 -u - "$@" <<'PY'
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import time
import traceback

UNIT = "oxidepmd.service"
WORK = Path.home() / "desktop-test"
WORK.mkdir(mode=0o700, exist_ok=True)
SERVICE_HOME = Path(os.environ["OXIDEPM_HOME"])
APP = WORK / "worker.py"
APP.write_text("""import os, signal, sys, time
from pathlib import Path

kind = sys.argv[1]
work = Path(sys.argv[2])
def identity():
    stat = Path("/proc/self/stat").read_text().rsplit(") ", 1)[1].split()
    return f"{os.getpid()}-{stat[19]}"

def stop(signum, frame):
    (work / f"term-{identity()}").touch()
    if kind == "slow":
        time.sleep(5)
    (work / f"exit-{identity()}").touch()
    sys.exit(0)

signal.signal(signal.SIGTERM, stop)
leader = identity()
if kind == "polite" and os.fork() == 0:
    os.setsid()
    (work / f"child-{leader}").write_text(str(os.getpid()))
(work / f"ready-{identity()}").touch()
while True:
    signal.pause()
""")


def command(*args, check=True, env=None, timeout=20):
    result = subprocess.run(args, capture_output=True, text=True, timeout=timeout, env=env)
    if check and result.returncode:
        raise RuntimeError(f"{shlex.join(args)} exited {result.returncode}: "
                           f"{result.stdout}{result.stderr}")
    return result


def cli(*args, home=SERVICE_HOME, check=True):
    env = {**os.environ, "OXIDEPM_HOME": str(home)}
    return command("oxidepm", "--json", *args, check=check, env=env, timeout=5)


def system(action, *args, timeout=20):
    return command("sudo", "-n", "systemctl", action, *args, timeout=timeout).stdout.strip()


def property_of(unit, key):
    return command("systemctl", "show", "--value", "-p", key, unit).stdout.strip()


def journal(*args):
    return command("sudo", "-n", "journalctl", "-b", "-u", UNIT, "--no-pager", *args).stdout


def eventually(description, predicate, seconds=20):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if value := predicate():
            return value
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {description}")


def process(pid):
    try:
        stat = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
    except (FileNotFoundError, ProcessLookupError):
        return None
    if stat[0] != "Z":
        return [pid, int(stat[19])]


def cgroup(pid):
    return Path(f"/proc/{pid}/cgroup").read_text().strip().removeprefix("0::")


def gone(processes):
    return all(process(old[0]) != old for old in processes)


def marker(kind, identity):
    return WORK / f"{kind}-{identity[0]}-{identity[1]}"


def status(home=SERVICE_HOME):
    result = cli("status", home=home, check=False)
    if result.returncode:
        return None
    snapshot = json.loads(result.stdout)
    assert snapshot["schema"] == 1, snapshot
    return snapshot["apps"]


def running(home=SERVICE_HOME, names=("polite", "slow")):
    rows = status(home)
    if rows is None:
        return None
    rows = {row["name"]: row for row in rows}
    if rows.keys() != set(names) or any(row["state"] != "running" for row in rows.values()):
        return None
    assert all(row["restarts"] == 0 for row in rows.values()), rows
    identities = {name: process(row["pid"]) for name, row in rows.items()}
    if all(identities.values()):
        return identities


def start_args(name):
    return ("start", "/usr/bin/python3", "--name", name, "--mode", "cmd",
            "--no-autorestart", "--kill-timeout", "3000", "--", str(APP), name, str(WORK))


def daemon_in_service():
    assert property_of(UNIT, "ActiveState") == "active"
    pid = int(property_of(UNIT, "MainPID"))
    identity = process(pid)
    uid_line = next(line for line in Path(f"/proc/{pid}/status").read_text().splitlines()
                    if line.startswith("Uid:"))
    assert int(uid_line.split()[1]) == os.getuid(), uid_line
    assert cgroup(pid) == property_of(UNIT, "ControlGroup")
    assert identity and pid > 1 and cgroup(pid).endswith("/" + UNIT)
    return identity


def startup():
    cli("startup")
    unit = Path("/etc/systemd/system") / UNIT
    fields = set(unit.read_text().splitlines())
    required = {"User=app", "KillMode=mixed", "WantedBy=multi-user.target",
                "Restart=on-failure", "RestartSec=10"}
    assert required <= fields, required - fields
    assert property_of(UNIT, "UnitFileState") == "enabled"
    assert property_of(UNIT, "FragmentPath") == str(unit)
    daemon_in_service()
    eventually("an empty status snapshot", lambda: status() == [])
    unit_dirs = ("/etc/systemd", "/run/systemd/system", "/usr/local/lib/systemd",
                 "/lib/systemd/system", "/lib/systemd/user",
                 "/etc/xdg/systemd/user", "/home/app/.config/systemd/user",
                 "/home/app/.local/share/systemd/user")
    for directory in unit_dirs:
        for path in Path(directory).rglob("*"):
            if path.is_file() and (path.suffix in (".service", ".conf", ".slice", ".scope",
                                                  ".target", ".socket", ".timer", ".path")):
                assert path.resolve() == unit or "oxidepm" not in path.read_text(errors="replace").lower(), path


def seed():
    for name in ("polite", "slow"):
        cli(*start_args(name))
    before = eventually("both boot fixtures", running)
    cli("save")
    (WORK / "before-reboot.json").write_text(json.dumps(before))
    print(f"Saved before reboot: {before}")


def reboot():
    before = json.loads((WORK / "before-reboot.json").read_text())
    daemon = daemon_in_service()
    after = eventually("both saved apps after reboot", running)
    assert gone(before.values()), f"pre-reboot app identities still live: {before}"
    assert all(after[name] != before[name] for name in before), (before, after)
    errors = journal("-p", "err", "-o", "cat")
    assert errors.strip() == "", errors
    logs = journal("-o", "cat")
    assert "stale socket" not in logs.lower(), logs
    print(f"Rebooted daemon: {daemon}; apps: {after}; error journal empty")


def service_members():
    apps = eventually("both service apps", running)
    child_file = marker("child", apps["polite"])
    child = eventually("the detached child", lambda: child_file.exists() and
                       child_file.read_text().isdigit() and process(int(child_file.read_text())))
    members = [*apps.values(), child]
    eventually("the app signal handlers", lambda: all(marker("ready", p).exists() for p in members))
    assert os.getsid(child[0]) == child[0]
    for pid, _ in members:
        assert cgroup(pid).endswith("/" + UNIT), (pid, cgroup(pid))
    return apps, members


def service_stop():
    apps, members = service_members()
    unit = (Path("/etc/systemd/system") / UNIT).read_text().splitlines()
    timeout = int(next(line.split("=")[1] for line in unit if line.startswith("TimeoutStopSec=")))
    started = time.monotonic()
    system("stop", UNIT, timeout=timeout + 5)
    elapsed = time.monotonic() - started
    assert elapsed < timeout, f"stop took {elapsed:.2f}s against {timeout}s"
    assert property_of(UNIT, "ActiveState") == "inactive"
    assert gone(members), f"service stop left app processes: {[p for p in members if not gone([p])]}"
    polite, slow = (apps[name] for name in ("polite", "slow"))
    assert marker("exit", polite).exists(), f"polite app {polite} missed graceful exit"
    assert marker("term", slow).exists() and not marker("exit", slow).exists(), (
        f"slow app {slow} did not receive TERM followed by escalation")
    graceful = marker("exit", members[-1]).exists()
    print(f"Stopped in {elapsed:.2f}s of {timeout}s. App identities: {members}. "
          f"Detached child handled SIGTERM and exited: {graceful}.")


def crash():
    system("start", UNIT)
    old_daemon = daemon_in_service()
    before, members = service_members()
    assert property_of(UNIT, "RestartUSec") == "10s"
    assert property_of(UNIT, "NRestarts") == "0"
    fd = os.pidfd_open(old_daemon[0])
    try:
        assert process(old_daemon[0]) == old_daemon
        started = time.monotonic()
        signal.pidfd_send_signal(fd, signal.SIGKILL)
    finally:
        os.close(fd)

    def restarted():
        return (property_of(UNIT, "NRestarts") == "1"
                and property_of(UNIT, "ActiveState") == "active")

    eventually("systemd to restart the killed daemon", restarted, seconds=30)
    elapsed = time.monotonic() - started
    new_daemon = daemon_in_service()
    assert elapsed >= 10 and new_daemon != old_daemon and gone([old_daemon]), (
        old_daemon, new_daemon, elapsed)
    assert gone(members), f"daemon crash left app processes: {[p for p in members if not gone([p])]}"
    after = eventually("both saved apps after the daemon crash", running)
    assert all(after[name] != before[name] for name in before), (before, after)
    print(f"Restarted in {elapsed:.2f}s. Old daemon: {old_daemon}; new: {new_daemon}. "
          f"Old app identities: {members}; restored: {after}.")
    print(journal("-o", "cat"), end="")


class Unavailable(RuntimeError):
    pass


def login_bus(*args):
    result = command("busctl", "--system", "--json=short", *args)
    return json.loads(result.stdout)["data"]


LOGIN_BUS = ("org.freedesktop.login1", "/org/freedesktop/login1",
             "org.freedesktop.login1.Manager")


def app_sessions():
    rows, = login_bus("call", *LOGIN_BUS, "ListSessions")
    return {row[0] for row in rows if row[2] == "app"}


def session_property(session, key):
    return command("loginctl", "show-session", session, "--value", "-p", key,
                   check=False).stdout.strip()


class Login:
    def __init__(self, name, home):
        self.dir = WORK / name
        self.dir.mkdir()
        self.home = home
        self.log = self.dir / "login.log"
        before = app_sessions()
        # Keep the PAM session open until the controller has sent its commands and checked results.
        script = """
            printf '%s\n' "${XDG_SESSION_ID:-}" > "$1/entered"
            while [ ! -f "$1/go" ]; do sleep .1; done
            /bin/bash "$1/commands" > "$1/output" 2>&1
            printf '%s\n' "$?" > "$1/result.tmp"
            mv "$1/result.tmp" "$1/result"
            while [ ! -f "$1/logout" ]; do sleep .1; done
        """
        shell = shlex.join(["env", f"OXIDEPM_HOME={home}", "/bin/bash", "-c", script,
                            "login-fixture", str(self.dir)])
        with self.log.open("w") as log:
            self.proc = subprocess.Popen(("sudo", "-n", "su", "--login", "app", "-c", shell),
                                         stdin=subprocess.DEVNULL, stdout=log, stderr=log)

        def entered():
            path = self.dir / "entered"
            if path.exists():
                sid = path.read_text().strip()
                if sid in app_sessions() - before and session_property(sid, "Scope"):
                    return sid

        try:
            self.sid = eventually("su to open an app logind session", entered, seconds=8)
        except AssertionError:
            (self.dir / "commands").touch()
            (self.dir / "go").touch()
            (self.dir / "logout").touch()
            self.proc.wait(timeout=10)
            raise Unavailable(f"su did not register a logind session. {self.log.read_text().strip()}") from None

    def run(self, *commands):
        (self.dir / "commands").write_text("set -e\n" +
                                           "\n".join(shlex.join(c) for c in commands) + "\n")
        (self.dir / "go").touch()
        result = self.dir / "result"
        eventually(f"session {self.sid} commands to finish", result.exists)
        output = (self.dir / "output").read_text()
        assert result.read_text().strip() == "0", output
        return output

    def close(self):
        (self.dir / "logout").touch()
        self.proc.wait(timeout=15)
        eventually(f"session {self.sid} to close", lambda:
                   self.sid not in app_sessions() or session_property(self.sid, "State") == "closing")


def user_daemon(home):
    lock = home / "oxidepmd.lock"
    def read_lock():
        if lock.exists():
            pid = lock.read_text().strip()
            if pid.isdigit() and int(pid) > 1:
                return process(int(pid))
    return eventually("the private daemon to write its PID", read_lock)


def end_session_and_resurrect(session, daemon, before, *stop_command):
    home = session.home
    save = home / "saved.json"
    stamp = save.stat().st_mtime_ns
    identities = {"daemon": daemon, **before}
    action = shlex.join(stop_command)
    started = time.monotonic()
    try:
        command("sudo", "-n", *stop_command, timeout=25)
        if not gone(identities.values()):
            eventually(f"the daemon and apps to exit after {action}",
                       lambda: gone(identities.values()), seconds=25 - (time.monotonic() - started))
        elapsed = time.monotonic() - started
        assert elapsed <= 25, f"process cleanup after {action} exceeded 25 seconds"
        print(f"Process cleanup after {action} took {elapsed:.2f}s.")
    finally:
        missing = {name: gone([identity]) for name, identity in identities.items()}
        print(f"After {action} (PID/start ticks): {identities}. Gone: {missing}.")
        print(f"saved.json present: {save.exists()}. Rewritten during {action}: "
              f"{save.exists() and save.stat().st_mtime_ns != stamp}.")
    session.proc.wait(timeout=15)
    assert status(home) is None, f"status should report no daemon after {action}"
    assert save.is_file(), "the saved file was lost"
    recovered = Login(f"{session.dir.name}-recovery", home)
    recovered.run(("oxidepm", "resurrect"))
    after = eventually("the saved app after login and resurrect", lambda: running(home, ("slow",)))
    new_daemon = user_daemon(home)
    print(f"After login {recovered.sid} and resurrect (PID/start ticks): "
          f"daemon={new_daemon}, apps={after}.")
    assert new_daemon != daemon and after != before, (daemon, new_daemon, before, after)
    cli("kill", home=home)
    recovered.close()


def logout():
    home = WORK / "logout-state"
    session = Login("logout", home)
    session.run(("oxidepm", *start_args("slow")), ("oxidepm", "save"))
    before = eventually("the app in the login session", lambda: running(home, ("slow",)))
    daemon = user_daemon(home)
    assert cgroup(daemon[0]).endswith("/" + session_property(session.sid, "Scope"))
    end_session_and_resurrect(session, daemon, before, "loginctl", "terminate-user", "app")


def linger():
    home = WORK / "linger-state"
    command("sudo", "-n", "loginctl", "enable-linger", "app")
    manager = f"user@{os.getuid()}.service"
    runtime = f"/run/user/{os.getuid()}"
    env = {**os.environ, "XDG_RUNTIME_DIR": runtime,
           "DBUS_SESSION_BUS_ADDRESS": f"unix:path={runtime}/bus"}
    unit = "desktop-fixture.service"
    session = None
    started = False
    try:
        try:
            eventually("the lingering user manager", lambda:
                       property_of(manager, "ActiveState") == "active" and
                       command("systemctl", "--user", "show-environment", env=env,
                               check=False).returncode == 0)
        except AssertionError as error:
            raise Unavailable(str(error)) from None
        session = Login("linger", home)
        session.run(("systemd-run", "--user", f"--unit={unit}", f"--setenv=OXIDEPM_HOME={home}",
                     "/usr/local/bin/oxidepmd"),
                    ("timeout", "15s", "sh", "-c",
                     "until oxidepm --json status >/dev/null 2>&1; do sleep .1; done"),
                    ("oxidepm", *start_args("slow")))
        started = True
        daemon = user_daemon(home)
        assert cgroup(daemon[0]).endswith("/" + unit)
        before = eventually("the app in the lingering service", lambda: running(home, ("slow",)))
        session.close()
        assert property_of(manager, "ActiveState") == "active"
        assert user_daemon(home) == daemon and running(home, ("slow",)) == before
        print(f"Lingering daemon and app after logout: {daemon}, {before}.")
    finally:
        if started:
            command("systemctl", "--user", "stop", unit, env=env, timeout=30)
        if session and session.proc.poll() is None:
            session.close()
        command("sudo", "-n", "loginctl", "disable-linger", "app")


def two_sessions():
    home = WORK / "two-sessions-state"
    print(command("systemctl", "--version").stdout.splitlines()[0])
    assert login_bus("get-property", *LOGIN_BUS, "KillUserProcesses") is False
    first = Login("first-session", home)
    first_scope = session_property(first.sid, "Scope")
    first.run(("oxidepm", *start_args("slow")), ("oxidepm", "save"))
    daemon = user_daemon(home)
    assert cgroup(daemon[0]).endswith("/" + first_scope)
    before = eventually("the app from the first session", lambda: running(home, ("slow",)))
    second = Login("second-session", home)
    second_scope = session_property(second.sid, "Scope")
    snapshot = json.loads(second.run(("oxidepm", "--json", "status")))
    assert snapshot["apps"][0]["pid"] == before["slow"][0], snapshot
    print(f"KillUserProcesses=no. Sessions A={first.sid}, B={second.sid}. "
          f"Shared identities (PID/start ticks): daemon={daemon}, apps={before}.")

    def check_running(when):
        current_daemon = process(daemon[0])
        current_apps = running(home, ("slow",))
        print(f"{when} (PID/start ticks): daemon={current_daemon}, apps={current_apps}.")
        assert current_daemon == daemon and current_apps == before, (daemon, before)

    first.close()
    assert second.sid in app_sessions()
    check_running("After session A closed")
    second.close()
    time.sleep(25)
    print("Session scopes and logind sessions 25 seconds after session B closed:")
    scopes = command("systemctl", "show", "-p", "Id,LoadState,ActiveState,SubState",
                     first_scope, second_scope, check=False)
    print(scopes.stdout + scopes.stderr, end="")
    print(command("loginctl", "list-sessions", "--no-pager").stdout, end="")
    check_running("25 seconds after session B closed")
    path = cgroup(daemon[0])
    scope = Path(path).name
    assert scope == first_scope and scope.startswith("session-") and scope.endswith(".scope"), path
    assert property_of(scope, "ControlGroup") == path
    assert property_of(scope, "SubState") == "abandoned"
    assert cgroup(before["slow"][0]) == path
    print(f"Stopping abandoned scope {scope} at {path}.")
    end_session_and_resurrect(second, daemon, before, "systemctl", "stop", scope)
    assert property_of(scope, "ActiveState") == "inactive"
    events = Path("/sys/fs/cgroup") / path.lstrip("/") / "cgroup.events"
    try:
        fields = events.read_text().splitlines()
    except FileNotFoundError:
        print(f"Cgroup for {scope} was removed.")
    else:
        assert "populated 0" in fields, (scope, fields)
        print(f"Cgroup for {scope} has no remaining processes.")


def report(name, function, optional=False):
    try:
        function()
    except Unavailable as error:
        if optional:
            print(f"SKIP {name}: {error}")
            return None
        raise
    except Exception as error:
        traceback.print_exc()
        reason = " ".join(str(error).split()) or type(error).__name__
        print(f"FAIL {name}: {reason}")
        return False
    print(f"PASS {name}")
    return True


def sessions():
    cases = (("user_logout_without_linger", logout),
             ("user_logout_with_linger_started_by_systemd_run", linger),
             ("two_sessions_one_daemon", two_sessions))
    system("stop", UNIT, timeout=170)
    try:
        app_sessions()
    except RuntimeError as error:
        reason = " ".join(str(error).split())
        for name, _ in cases:
            print(f"SKIP {name}: logind is unavailable. {reason}")
        return True
    for i, (name, function) in enumerate(cases):
        result = report(name, function, optional=True)
        if result is False:
            return False
        if i == 0 and result is None:
            for remaining, _ in cases[1:]:
                print(f"SKIP {remaining}: no PAM login session")
            return True
    return True


cases = {
    "startup_unit_is_written_and_nothing_else": startup,
    "boot_starts_daemon_and_resurrects": reboot,
    "apps_live_in_the_service_cgroup": service_stop,
    "service_crash_restarts_and_adopts": crash,
}
name = sys.argv[1]
if name == "seed-boot":
    seed()
elif name == "sessions":
    sys.exit(0 if sessions() else 1)
else:
    sys.exit(0 if report(name, cases[name]) else 1)
PY
