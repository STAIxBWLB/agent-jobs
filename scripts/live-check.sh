#!/bin/sh
set -eu
if [ "${GITHUB_ACTIONS:-}" != true ] || [ "${RUNNER_ENVIRONMENT:-}" != github-hosted ] ||
   [ "${GITHUB_EVENT_NAME:-}" != workflow_dispatch ]; then
  echo "Live checks require a manual dispatch on a GitHub-hosted runner." >&2
  exit 1
fi

# Use the same bounded subprocess and JSON checks on both runner images.
exec python3 -I - "${1:?ajob binary required}" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

mac = sys.platform == "darwin"
assert mac or sys.platform == "linux"
backend = "launchd" if mac else "systemd"
home = Path.home()
directory = (home / "Library/LaunchAgents" if mac else
             Path(os.getenv("XDG_CONFIG_HOME") or home / ".config") / "systemd/user")
domain = f"gui/{os.getuid()}"
binary = Path(sys.argv[1]).resolve(strict=True)


def run(*args, check=True):
    try:
        result = subprocess.run(args, capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired) as error:
        if check:
            raise
        # A stuck command must not prevent diagnostics or cleanup of the other label.
        return subprocess.CompletedProcess(args, -1, "", str(error))
    if check and result.returncode:
        raise RuntimeError(f"{args} exited {result.returncode}: {result.stderr}")
    return result


def files(label):
    return [directory / f"{label}.{ext}" for ext in (["plist"] if mac else ["timer", "service"])]


def link(label):
    return directory / "timers.target.wants" / f"{label}.timer"


def check_units(loaded):
    for label in labels.values():
        for path in files(label):
            assert not path.is_symlink() and path.exists() == loaded, path
        if mac:
            rc = run("launchctl", "print", f"{domain}/{label}", check=False).returncode
            assert rc == (0 if loaded else 113), (label, rc)
        else:
            wants = link(label)
            if loaded:
                assert wants.is_symlink() and wants.resolve() == files(label)[0].resolve(), label
            else:
                assert not os.path.lexists(wants), label
            for op, absent in [("is-active", (3, 4)), ("is-enabled", (1, 4))]:
                for ext in (["timer"] if loaded else ["timer", "service"]):
                    rc = run("systemctl", "--user", op, f"{label}.{ext}", check=False).returncode
                    assert rc in ((0,) if loaded else absent), (label, ext, op, rc)


def snapshot():
    return {p: p.read_bytes() if p.is_file() else None for p in root.rglob("*")}


def apply(action, damaged=False):
    before = snapshot()
    plan = json.loads(run(*cli, action).stdout)
    assert not plan["applied"] and before == snapshot(), f"{action} preview wrote files"
    if not damaged:
        check_units(action == "rollback")
    if action == "install":
        assert {u["id"]: u["label"] for u in plan["units"]} == labels
        for unit in plan["units"]:
            for path in files(unit["label"]):
                expected[path] = unit["timer" if path.suffix == ".timer" else "contents"].encode()
    result = json.loads(run(*cli, action, "--confirm", plan["fingerprint"]).stdout)
    assert result["applied"]
    if action == "install":
        check_units(True)
        assert all(p.read_bytes() == data for p, data in expected.items())
        created.update(labels.values())
    else:
        check_units(False)
        assert not (state / "scheduler.json").exists()
        expected.clear()
        created.clear()


def calendar():
    deadline = time.monotonic() + max(0, due - time.time()) + 90
    receipts = state / "receipts.json"
    while time.monotonic() < deadline:
        if receipts.exists():
            rows = json.loads(receipts.read_text()).get("probe", [])
            if rows and rows[-1]["ledgerRecorded"]:
                row, = rows
                assert row["source"] == "calendar" and row["scheduledFireAt"] == due, row
                assert row["processOutcome"] == "exited" and row["exitCode"] == 0, row
                assert (root / "marker").read_text() == "ran\n"
                report = json.loads(run(*cli, "--json", "doctor").stdout)
                assert report["confirmed"]["probe"] == "healthy", report
                return
        time.sleep(2)
    raise TimeoutError("No settled calendar receipt")


def recover(missing):
    label = labels["probe"]
    for suffix in missing:
        (directory / f"{label}.{suffix}").unlink()
    before = snapshot()
    refusal = run(*cli, "rollback", check=False)
    assert refusal.returncode and "preview rollback again" in refusal.stderr, refusal.stderr
    assert snapshot() == before
    command = refusal.stderr.split("Run: ", 1)[1].splitlines()[0]
    if mac:
        assert command == f"launchctl bootout {domain}/{label}"
        result = run(*command.split(), check=False)
        assert result.returncode in (0, 3, 36, 113), result.stderr
        deadline = time.monotonic() + 20
        while run("launchctl", "print", f"{domain}/{label}", check=False).returncode == 0:
            if time.monotonic() >= deadline:
                raise TimeoutError(label)
            time.sleep(1)
    else:
        assert link(label).is_symlink()
        if "timer" in missing:
            assert command == (
                '(dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user" && '
                f'link="$dir/timers.target.wants/{label}.timer" && if [ -L "$link" ]; then '
                f'[ "$(readlink -m "$link")" = "$dir/{label}.timer" ] && unlink "$link"; fi) '
                f'&& systemctl --user stop {label}.timer && systemctl --user daemon-reload'
            ), command
        else:
            assert command == f"systemctl --user disable --now {label}.timer", command
        run("/bin/sh", "-c", command)


def diagnostics():
    for args in [(*cli, "status"), (*cli, "doctor")]:
        result = run(*args, check=False)
        print(args[-1], result.stdout, result.stderr, file=sys.stderr)
    for label in labels.values():
        if mac:
            # Do not dump the environment from launchctl print.
            rc = run("launchctl", "print", f"{domain}/{label}", check=False).returncode
            print(label, "launchctl print exit", rc, file=sys.stderr)
        else:
            result = run("systemctl", "--user", "show", f"{label}.timer", f"{label}.service",
                         "--property=Id,LoadState,ActiveState,UnitFileState,Result", check=False)
            print(label, result.stdout, result.stderr, file=sys.stderr)


def cleanup():
    # Never sweep the user's unit directory. Limit cleanup to the private
    # workspace's labels and files that still match its confirmed plan.
    for label in labels.values():
        paths = files(label)
        if not all(p in expected for p in paths):
            continue
        if label not in created and not any(p.exists() for p in paths):
            continue
        if any(p.is_symlink() or (p.exists() and p.read_bytes() != expected[p]) for p in paths):
            continue
        if mac:
            run("launchctl", "bootout", f"{domain}/{label}", check=False)
        else:
            run("systemctl", "--user", "stop", f"{label}.timer", f"{label}.service", check=False)
            wants = link(label)
            if wants.is_symlink() and wants.resolve() == paths[0].resolve():
                wants.unlink()
        for path in paths:
            path.unlink(missing_ok=True)
    if expected and not mac:
        run("systemctl", "--user", "daemon-reload", check=False)


def interrupted(signum, frame):
    raise SystemExit(128 + signum)


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp).resolve()
    state = root / ".ajob"
    state.mkdir()
    cli = [binary, "--workspace", root, "--live", "--scheduler", backend]
    digest = hashlib.sha256(json.dumps(str(root), ensure_ascii=False).encode()).hexdigest()[:16]
    labels = {job: f"ai.staix.ajob.{job}.{digest}" if mac else f"ajob-{digest}-{job}"
              for job in ("probe", "guard")}
    expected = {}
    created = set()
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    try:
        cases = [("plist",)] if mac else [("timer",), ("service",), ("timer", "service")]
        for missing in [(), *cases]:
            due = (int(time.time()) // 60 + 3) * 60
            local = time.localtime(due)
            (state / "jobs.toml").write_text(f'''schema = 2
[[jobs]]
id = "probe"
title = "Calendar probe"
program = {{command = "/bin/sh", args = ["-c", "echo ran >> marker"]}}
schedule = {{hour = {local.tm_hour}, minute = {local.tm_min}}}
logs = {{dir = "logs"}}
''')
            check_units(False)
            apply("install")
            if missing:
                recover(missing)
            else:
                calendar()
            apply("rollback", damaged=bool(missing))
            print(backend, "passed", missing or "calendar", flush=True)
    except BaseException:
        diagnostics()
        raise
    finally:
        cleanup()
PY
