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
import shutil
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


def apply(action, damaged=False, kept=None):
    # `kept` holds the files that a move replaces and its rollback restores.
    before = snapshot()
    plan = json.loads(run(*cli, action).stdout)
    assert not plan["applied"] and before == snapshot(), f"{action} preview wrote files"
    if not damaged:
        check_units(action == "rollback" or kept is not None)
    if action == "install":
        assert {u["id"]: u["label"] for u in plan["units"]} == labels
        for unit in plan["units"]:
            for path in files(unit["label"]):
                data = unit["timer" if path.suffix == ".timer" else "contents"].encode()
                expected[path] = data
                # A move that fails can leave the files of either plan.
                owned.setdefault(path, set()).add(data)
    result = json.loads(run(*cli, action, "--confirm", plan["fingerprint"]).stdout)
    assert result["applied"]
    if action == "install":
        check_units(True)
        assert all(p.read_bytes() == data for p, data in expected.items())
        created.update(labels.values())
    elif kept is not None:
        check_units(True)
        assert all(p.read_bytes() == data for p, data in kept.items())
        expected.update(kept)
    else:
        check_units(False)
        assert not (state / "scheduler.json").exists()
        expected.clear()
        owned.clear()
        created.clear()


def package(version, receipt):
    """A copy in a Suite home. Without its receipt it registers its own path, as 0.5.0 does."""
    path = root / "suite/pkgs/ajob" / version / "ajob"
    path.parent.mkdir(parents=True)
    shutil.copy2(binary, path)
    if receipt:
        (path.parent / ".suite.json").write_text("{}")
    return path


def names(program):
    units = [p.read_bytes() for p in expected if p.suffix != ".timer"]
    return len(units) == 2 and all(str(program).encode() in data for data in units)


def move():
    old, new = package("0.5.0", False), package("9.9.9", True)
    launcher = root / "suite/bin/ajob"
    launcher.parent.mkdir()
    launcher.symlink_to(new)
    cli[0] = old
    apply("install")
    assert names(old)
    kept = dict(expected)
    cli[0] = new
    apply("install", kept=kept)
    assert names(launcher)
    apply("rollback", kept=kept)
    assert names(old)
    apply("install", kept=kept)
    # systemd says itself that the fire is near.
    time.sleep(max(0, due - 50 - time.time()))
    refusal = run(*cli, "rollback", check=False)
    reason = "fires within 60 seconds" + ("" if mac else " by its timer")
    assert refusal.returncode and reason in refusal.stderr, refusal.stderr
    # The moved timer fires through the launcher.
    calendar()
    # A rollback so soon after a fire is refused. Wait until it is allowed.
    if time.time() < due + 25:
        refusal = run(*cli, "rollback", check=False)
        assert refusal.returncode and "Retry later" in refusal.stderr, refusal.stderr
    time.sleep(max(0, due + 35 - time.time()))
    apply("rollback", kept=kept)
    cli[0] = old
    apply("rollback")
    cli[0] = binary


def calendar():
    deadline = time.monotonic() + max(0, due - time.time()) + 90
    receipts = state / "receipts.json"
    while time.monotonic() < deadline:
        if receipts.exists():
            rows = json.loads(receipts.read_text()).get("probe", [])
            # An earlier case may have left its own run.
            rows = [r for r in rows if r["scheduledFireAt"] == due]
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
    # workspace's labels and files that still match one of its plans.
    for label in labels.values():
        paths = files(label)
        if not all(p in expected for p in paths):
            continue
        if label not in created and not any(p.exists() for p in paths):
            continue
        if any(p.is_symlink() or (p.exists() and p.read_bytes() not in owned[p]) for p in paths):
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
    owned = {}
    created = set()
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    try:
        cases = [("plist",)] if mac else [("timer",), ("service",), ("timer", "service")]
        for missing in [(), "move", *cases]:
            due = (int(time.time()) // 60 + (4 if missing == "move" else 3)) * 60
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
            (root / "marker").unlink(missing_ok=True)
            if missing == "move":
                move()
                print(backend, "passed move", flush=True)
                continue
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
