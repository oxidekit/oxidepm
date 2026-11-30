import json
import os
from pathlib import Path
import re
import shlex
import socket
import subprocess
import sys
import tempfile
import time
import traceback


def run(*args, input_text=None):
    result = subprocess.run(args, input=input_text, capture_output=True, text=True, timeout=45)
    if result.returncode:
        raise RuntimeError(
            f"{shlex.join(args)} exited {result.returncode}\n{result.stdout}{result.stderr}"
        )
    return result.stdout


def cli(*args):
    return run("oxidepm", *args)


def cli_json(*args):
    return json.loads(cli("--json", *args))


def start_shell(name, script, *options):
    cli("start", "/bin/sh", "--name", name, "--mode", "cmd", "--cwd", str(Path.cwd()),
        "--no-autorestart", *options, "--", script)


def terminal(*args):
    return run("script", "-qec", shlex.join(args), "/dev/null", input_text="approve\n")


def eventually(description, check):
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.1)
    raise RuntimeError(f"timed out waiting for {description}")


def stop_process(process):
    if process is None:
        return
    if process.poll() is None:
        process.terminate()
    try:
        return process.wait(timeout=15)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
        raise


class Scenarios:
    def __init__(self, home, daemon_log):
        self.home = home
        self.daemon_log = daemon_log
        self.daemon = None

    def rpc(self, request, *, agent=False, request_id="container-proof"):
        name = "agent.sock" if agent else "daemon.sock"
        envelope = {"protocol": 2, "request_id": request_id, "request": request}
        if agent:
            envelope["actor"] = "ai:fixture-publisher"
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(5)
            conn.connect(str(self.home / name))
            conn.sendall((json.dumps(envelope) + "\n").encode())
            with conn.makefile("rb") as stream:
                return json.loads(stream.readline())["response"]

    def start_daemon(self):
        with self.daemon_log.open("a") as log:
            self.daemon = subprocess.Popen(["oxidepmd"], stdout=log, stderr=log)

        def ready():
            assert self.daemon.poll() is None, "daemon exited during startup"
            try:
                return all(
                    self.rpc({"type": "ping"}, agent=agent)["type"] == "pong"
                    for agent in (False, True)
                )
            except (FileNotFoundError, ConnectionRefusedError):
                return False

        eventually("both daemon sockets to answer", ready)
        eventually("the daemon to finish loading its state",
                   lambda: self.rpc({"type": "hello", "client": "container-proof"})["phase"]["state"] == "ready")

    def app(self, name):
        snapshot = cli_json("status")
        assert snapshot["schema"] == 1, snapshot
        return next((row for row in snapshot["apps"] if row["name"] == name), {})

    def fresh_install(self):
        cli("--version")
        run("oxidepmd", "--check")
        self.start_daemon()
        snapshot = cli_json("status")
        assert snapshot["schema"] == 1 and snapshot["apps"] == [], snapshot

    def status(self):
        Path("worker.sh").write_text("while :; do echo working; sleep 1; done\n")
        for name in ("worker", "peer"):
            start_shell(name, "./worker.sh", "--protected", "--ai-control")

        def sampled():
            for name in ("worker", "peer"):
                row = self.app(name)
                assert row.get("state") != "errored", row
                if row.get("state") != "running" or row["tree"]["process_count"] < 2:
                    return False
                assert row["pid"] > 1, row
                assert row["tree"]["memory_bytes"] > 0, row
                assert row["tree"]["cpu_percent"] >= 0, row
                assert isinstance(row["seconds_since_output"], int) and row["seconds_since_output"] >= 0, row
            return True

        eventually("both running apps to report output age and tree metrics", sampled)

    def finish_job(self):
        ready = Path("detached.pid")
        release = Path("finish-job")
        ready.unlink(missing_ok=True)
        release.unlink(missing_ok=True)
        if self.app("worker-build"):
            cli("restart", "worker-build")
        else:
            Path("job.sh").write_text(
                "setsid sh -c 'echo $$ > detached.pid; exec sleep 600' &\n"
                "while [ ! -f finish-job ]; do sleep 0.05; done\n"
                "exit 1\n"
            )
            start_shell("worker-build", "./job.sh")

        def observed():
            row = self.app("worker-build")
            if (row.get("state") == "running" and row["tree"]["process_count"] >= 3
                    and ready.exists() and (pid := ready.read_text().strip())):
                return row["pid"], int(pid)
            return None

        leader, detached = eventually("the job and its detached descendant to be sampled", observed)
        assert os.getpgid(leader) == os.getsid(leader) == leader
        assert os.getpgid(detached) == os.getsid(detached) == detached
        assert detached != leader
        release.touch()
        eventually("the job to exit", lambda: self.app("worker-build").get("state") == "errored")
        return leader, detached

    def reaper(self):
        outsider = subprocess.Popen(["sleep", "600"], start_new_session=True)
        try:
            peer = self.app("peer")["pid"]
            leader, detached = self.finish_job()
            listed = cli_json("reap", "--list", "worker-build")
            assert listed["method"] == "pgid/session scan", listed
            assert len(listed["jobs"]) == 1, listed
            job = listed["jobs"][0]
            assert job["name"] == "worker-build", job
            assert job["pgid"] == job["session"] == leader, job
            assert job["pids"] == [detached], job
            assert Path(f"/proc/{detached}").exists(), "listing ended the detached process"
            ended = cli_json("reap", "worker-build")
            assert len(ended["jobs"]) == 1, ended
            assert ended["jobs"][0]["pids"] == [detached], ended
            assert ended["jobs"][0]["remaining"] == [], ended
            eventually("the detached process to be reaped", lambda: not Path(f"/proc/{detached}").exists())
            assert cli_json("reap", "--list", "worker-build")["jobs"] == []
            assert outsider.poll() is None, "reap ended an unrelated process"
            assert self.app("peer")["pid"] == peer, "reap changed the peer app"
        finally:
            stop_process(outsider)

    def hold(self):
        reason = "Container maintenance"
        cli("hold", "worker", "--reason", reason)
        cli("stop", "worker")
        assert stop_process(self.daemon) == 0, "daemon failed to shut down"
        self.start_daemon()
        row = self.app("worker")
        assert row["state"] == "stopped" and row["hold_reason"] == reason, row
        cli("restart", "worker")
        row = self.app("worker")
        assert row["state"] == "waiting" and row["pid"] is None and row["hold_reason"] == reason, row
        cli("release", "worker")
        eventually("the released worker to run", lambda: self.app("worker").get("state") == "running")
        assert self.app("worker")["hold_reason"] is None

    def approval(self):
        def agent(request, request_id="container-proof"):
            return self.rpc(request, agent=True, request_id=request_id)

        worker = self.app("worker")["pid"]
        stop = {"type": "stop", "selector": {"by": "name", "value": "worker"}}
        denied = agent(stop, "protected-stop")
        assert denied.get("code") == "E_PROTECTED", denied

        binding = {"kind": "docs.publish", "subject": "fixture notes"}
        payload = Path("published.txt")

        def publish(approval_id, request_id):
            result = agent({"type": "approval.consume", "id": approval_id, **binding}, request_id)
            if result.get("approval", {}).get("state") == "consumed":
                with payload.open("a") as out:
                    out.write("published\n")
            return result

        denied = publish("apr_" + "0" * 32, "publish-without-approval")
        assert denied.get("code") == "E_APPROVAL_NOT_FOUND", denied
        pending = agent({"type": "approval.request", "purpose": "Publish fixture notes", **binding})
        approval = pending["approval"]
        assert approval["state"] == "pending" and approval["requester_via"] == "agent", pending
        approval_id = approval["id"]
        denied = publish(approval_id, "publish-before-decision")
        assert denied.get("code") == "E_APPROVAL_CONFLICT" and not payload.exists(), denied

        terminal("oxidepm", "approvals", "approve", approval_id)
        approval = cli_json("approvals", "show", approval_id)
        assert approval["state"] == "approved", approval
        consumed = publish(approval_id, "publish-with-approval")
        assert consumed.get("approval", {}).get("state") == "consumed", consumed
        denied = publish(approval_id, "publish-again")
        assert denied.get("code") == "E_APPROVAL_CONFLICT", denied
        assert payload.read_text() == "published\n"
        assert self.app("worker")["pid"] == worker

        def audited(*options):
            rows = [json.loads(line) for line in cli("--json", "audit", *options).splitlines()]
            states = [
                (row["approval"]["state"], row["actor"]["via"], row["actor"]["class"])
                for row in rows if row["phase"] == "approval"
                and row.get("approval", {}).get("id") == approval_id
            ]
            stop_denied = any(
                row.get("client_req") == "protected-stop" and row.get("decision") == "deny"
                and row.get("deny", {}).get("code") == "E_PROTECTED"
                for row in rows
            )
            return stop_denied and states == [
                ("pending", "agent", "ai"), ("approved", "main", "human"), ("consumed", "agent", "ai")
            ]

        eventually("the denial and approval lifecycle in both audit logs",
                   lambda: audited() and audited("--security"))

    def recipe(self):
        _, detached = self.finish_job()
        source = Path(__file__).with_name("core-status-hold-approve.md").read_text()
        blocks = re.findall(r"^```sh[ \t]*\n(.*?)^```[ \t]*$", source, re.MULTILINE | re.DOTALL)
        assert blocks, "the recipe has no shell blocks"
        Path("recipe.sh").write_text("\n".join(blocks))
        terminal("bash", "-euo", "pipefail", "./recipe.sh")
        eventually("the recipe's reap to finish", lambda: not Path(f"/proc/{detached}").exists())
        eventually("the recipe's release to start worker", lambda: self.app("worker").get("state") == "running")
        rows = cli_json("approvals", "list")
        assert any(row["requester"] == "ai:example-agent" and row["kind"] == "docs.publish"
                   and row["state"] == "approved" for row in rows), rows


def main(arch):
    with tempfile.TemporaryDirectory(prefix="core.", dir=Path.home()) as directory:
        work = Path(directory)
        os.chdir(work)
        os.environ["OXIDEPM_HOME"] = str(work / "state")
        os.environ["TMPDIR"] = directory
        scenarios = Scenarios(work / "state", work / "daemon.log")
        try:
            for name, test in (
                ("fresh-install", scenarios.fresh_install), ("status", scenarios.status),
                ("reaper", scenarios.reaper), ("hold", scenarios.hold),
                ("approval", scenarios.approval), ("recipe", scenarios.recipe),
            ):
                try:
                    test()
                except Exception as error:
                    why = str(error).splitlines()
                    print(f"FAIL {arch}/{name}: {why[0] if why else type(error).__name__}", flush=True)
                    traceback.print_exc()
                    if scenarios.daemon_log.exists():
                        print(scenarios.daemon_log.read_text(), file=sys.stderr)
                    return 1
                print(f"PASS {arch}/{name}", flush=True)
            return 0
        finally:
            stop_process(scenarios.daemon)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
