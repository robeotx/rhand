"""Exercise the built CLI against real user scopes and bounded on-disk writers."""
from __future__ import annotations

import json
import os
import shlex
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, BinaryIO

CTL = "/usr/bin/systemctl"
CONTROL = "r44-fixture-control"
WRITER = "for i in $(seq 1 160); do printf 'still writing\n' >> \"$1\"; sleep .05; done; exec sleep 45"


def ctl(*args: str, check: bool = True) -> str:
    return subprocess.run(
        [CTL, "--user", *args], text=True, capture_output=True, check=check, timeout=8
    ).stdout.strip()


def unit_property(unit: str, prop: str) -> str:
    return ctl("show", "--value", "-p", prop, "--", unit, check=False)


def states(*units: str) -> dict[str, str]:
    return {unit: unit_property(unit, "FreezerState") for unit in units}


def wait_for_file(path: Path) -> None:
    for _ in range(100):
        if path.is_file() and path.stat().st_size:
            return
        time.sleep(0.04)
    raise AssertionError(f"writer never wrote {path}")


def wait_for_scope(prefix: str) -> str:
    pattern = prefix if prefix.endswith(".scope") else f"{prefix}*.scope"
    for _ in range(100):
        output = ctl("list-units", "--type=scope", "--state=active", "--no-legend", "--plain", pattern)
        if output:
            lines = output.splitlines()
            assert len(lines) == 1, output
            return lines[0].split()[0]
        time.sleep(0.04)
    raise AssertionError(f"scope never became active: {prefix}")


class Fixture:
    def __init__(self, root: Path, binary: str, logs: BinaryIO) -> None:
        self.root = root
        self.binary = binary
        self.logs = logs
        self.prefix = f"r44-fixture-{os.getpid()}"
        self.env = {key: value for key, value in os.environ.items() if not key.startswith("RHAND_")}
        self.env["RHAND_HOME"] = str(root / "rhand")
        self.env["RHAND_CONFIG"] = str(root / "rhand.toml")
        (root / "rhand.toml").write_text(
            "[harnesses.sleep]\nbin='/usr/bin/sleep'\nprompt='arg'\noutput='text'\nsuccess='exit_code'\n"
        )
        self.units: dict[str, str] = {}
        self.commands: list[subprocess.Popen[bytes]] = []

    def rhand(self, *args: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [self.binary, *args], env=self.env if env is None else env, cwd=self.root,
            capture_output=True, text=True, timeout=15,
        )

    def launch(self) -> str:
        run = self.rhand(
            "run", "-H", "sleep", "--detach", "--own-scope", "--scope-memory-mib", "64",
            "--scope-swap-mib", "0", "--json", "45",
        )
        assert run.returncode == 0, run.stderr
        run_id = json.loads(run.stdout)["run_id"]
        supervisor = f"rhand-{run_id}.scope"
        self.units[supervisor] = unit_property(supervisor, "InvocationID")
        return run_id

    def writer(self, suffix: str, run_id: str | None) -> tuple[str, Path]:
        label = f"{self.prefix}-{suffix}"
        path = self.root / suffix
        env = dict(self.env)
        if run_id:
            env["RHAND_RUN_ID"] = run_id
        args = [str(Path.home() / ".local/bin/safe-run"), "-m", "1", "-s", "0", "-l", label, "--",
                "/bin/sh", "-c", WRITER, "writer", str(path)]
        prefix = f"safe-run-{label}-"
        self.commands.append(subprocess.Popen(args, stdout=self.logs, stderr=self.logs, env=env))
        unit = wait_for_scope(prefix)
        self.units[unit] = unit_property(unit, "InvocationID")
        wait_for_file(path)
        return unit, path

    def tagged_scope(self, suffix: str, run_id: str) -> str:
        name = f"safe-run-{self.prefix}-{suffix}.scope"
        self.commands.append(subprocess.Popen([
            "/usr/bin/systemd-run", "--user", "--scope", "--collect", f"--unit={name}",
            f"--description=safe-run [rhand-run={run_id}]", "/usr/bin/sleep", "45",
        ], stdout=self.logs, stderr=self.logs, env=self.env))
        wait_for_scope(name)
        self.units[name] = unit_property(name, "InvocationID")
        return name

    def manual_release(self, receipt: dict[str, Any]) -> None:
        for candidate in receipt["manual_thaw"]:
            unit = candidate["unit"]
            assert unit in self.units, unit
            assert candidate["invocation_id"] == self.units[unit] == unit_property(unit, "InvocationID")
            command = shlex.split(candidate["command"])
            assert command == ["systemctl", "--user", "thaw", unit]
            subprocess.run(command, check=True, timeout=8)
            assert unit_property(unit, "FreezerState") == "running"

    def close(self) -> None:
        for unit, invocation in reversed(list(self.units.items())):
            if invocation and unit_property(unit, "InvocationID") == invocation:
                print(f"fixture peak {unit} {unit_property(unit, 'MemoryPeak')}")
                ctl("stop", "--", unit, check=False)
        for process in self.commands:
            process.wait(timeout=8)


def verified_pause(fixture: Fixture) -> None:
    run_id = fixture.launch()
    first, first_file = fixture.writer("first", run_id)
    second, second_file = fixture.writer("second", run_id)
    control, control_file = fixture.writer(CONTROL, None)
    marker = f"safe-run [rhand-run={run_id}]"
    for name in (first, second):
        assert unit_property(name, "Description") == marker
    assert unit_property(control, "Description") != marker
    supervisor = f"rhand-{run_id}.scope"
    units = (first, second, control, supervisor)
    before = states(*units)
    assert all(state == "running" for state in before.values()), before

    response = fixture.rhand("freeze", run_id, "--json")
    assert response.returncode == 0, (response.stdout, response.stderr)
    receipt = json.loads(response.stdout)
    assert not receipt["partial"] and "unverified" in receipt["coverage"].lower()
    assert len(receipt["manual_thaw"]) == 3
    assert receipt["manual_thaw"][-1]["unit"] == supervisor
    assert {item["unit"] for item in receipt["frozen"]} == {first, second, supervisor}
    assert json.loads(Path(receipt["record_path"]).read_text()) == receipt
    paused = states(*units)
    assert paused == {first: "frozen", second: "frozen", control: "running", supervisor: "frozen"}, paused
    sizes = [path.stat().st_size for path in (first_file, second_file, control_file)]
    time.sleep(0.20)
    paused_sizes = [path.stat().st_size for path in (first_file, second_file, control_file)]
    assert paused_sizes[:2] == sizes[:2]
    assert paused_sizes[2] > sizes[2] and unit_property(control, "FreezerState") == "running"
    text = fixture.rhand("freeze", run_id)
    assert text.returncode == 0 and "pre-existing freeze" in text.stdout, text
    assert "Host-approved manual thaw only" in text.stdout and "systemctl --user thaw " not in text.stdout
    fixture.manual_release(receipt)
    time.sleep(0.20)
    released_sizes = [path.stat().st_size for path in (first_file, second_file, control_file)]
    assert released_sizes[0] > sizes[0] and released_sizes[1] > sizes[1]
    print("verified pause", json.dumps({
        "invocations": fixture.units, "marker": marker, "control_description": unit_property(control, "Description"),
        "before": before, "paused": paused, "released": states(*units), "manual_thaw": receipt["manual_thaw"],
        "writer_order": [first, second, control], "bytes_at_pause": sizes,
        "bytes_200ms_later": paused_sizes, "bytes_after_release": released_sizes,
    }))


def changed_membership(fixture: Fixture) -> None:
    run_id = fixture.launch()
    pre_existing = fixture.tagged_scope("preexisting", run_id)
    recycled = fixture.tagged_scope("recycled", run_id)
    ctl("freeze", "--", pre_existing)
    old_id = fixture.units[recycled]
    late = f"safe-run-{fixture.prefix}-late.scope"
    supervisor = f"rhand-{run_id}.scope"
    before = states(pre_existing, recycled, supervisor)
    shim = fixture.root / "systemctl"
    # Interpose only to schedule late creation and replacement after actual systemd reads.
    # Freezer responses and both scope instances come from the real user manager.
    shim.write_text("""#!/bin/bash
set -eu
before=$(/usr/bin/systemctl "$@")
case " $* " in
  *" list-units "*)
    if mkdir "$R44_ROOT/late-once" 2>/dev/null; then
      /usr/bin/systemd-run --user --scope --collect --unit="$R44_LATE" \
        --description="$R44_MARKER" /usr/bin/sleep 45 >>"$R44_LOG" 2>&1 &
      for i in {1..60}; do
        [[ $(/usr/bin/systemctl --user is-active "$R44_LATE") == active ]] && break
        sleep .02
      done
    fi
    ;;
  *" show "*" -- $R44_RECYCLED "*)
    if mkdir "$R44_ROOT/recycle-once" 2>/dev/null; then
      /usr/bin/systemctl --user stop -- "$R44_RECYCLED"
      /usr/bin/systemd-run --user --scope --collect --unit="$R44_RECYCLED" \
        --description="$R44_MARKER" /usr/bin/sleep 45 >>"$R44_LOG" 2>&1 &
      for i in {1..60}; do
        [[ $(/usr/bin/systemctl --user is-active "$R44_RECYCLED") == active ]] && break
        sleep .02
      done
    fi
    ;;
esac
printf '%s\n' "$before"
""")
    shim.chmod(0o700)
    env = dict(fixture.env, PATH=f"{fixture.root}:{fixture.env['PATH']}", R44_ROOT=str(fixture.root),
               R44_LATE=late, R44_RECYCLED=recycled, R44_MARKER=f"safe-run [rhand-run={run_id}]",
               R44_LOG=str(fixture.root / "scopes.log"))
    outside = subprocess.Popen(["/usr/bin/sleep", "45"], env=dict(fixture.env, RHAND_RUN_ID=run_id))
    try:
        response = fixture.rhand("freeze", run_id, "--json", env=env)
        fixture.units[late] = unit_property(late, "InvocationID")
        new_id = unit_property(recycled, "InvocationID")
        fixture.units[recycled] = new_id
        assert response.returncode == 1, (response.stdout, response.stderr)
        receipt = json.loads(response.stdout)
        assert receipt["partial"] and "unverified" in receipt["coverage"].lower()
        assert {item["unit"] for item in receipt["pre_existing"]} == {pre_existing}
        assert [item["unit"] for item in receipt["manual_thaw"]] == [late, f"rhand-{run_id}.scope"]
        assert any(item["pid"] == outside.pid for item in receipt["uncovered"])
        assert outside.poll() is None
        assert new_id and new_id != old_id and unit_property(recycled, "FreezerState") == "running"
        assert any(recycled in error and "identity changed" in error for error in receipt["errors"]), receipt
        assert json.loads(Path(receipt["record_path"]).read_text()) == receipt
        units = (late, pre_existing, recycled, supervisor)
        paused = states(*units)
        assert paused == {late: "frozen", pre_existing: "frozen", recycled: "running", supervisor: "frozen"}, paused
        fixture.manual_release(receipt)
        assert unit_property(pre_existing, "FreezerState") == "frozen"
        print("partial pause", json.dumps({
            "invocations": fixture.units, "old_recycled_invocation": old_id,
            "uncovered_pid": outside.pid, "before": before, "paused": paused, "released": states(*units),
            "manual_thaw": receipt["manual_thaw"],
        }))
    finally:
        outside.terminate()
        outside.wait(timeout=5)


def main() -> None:
    current = Path("/proc/self/cgroup").read_text()
    assert "/heavy-" not in current, "live fixture needs standalone safe-run writers"
    for scenario in (verified_pause, changed_membership):
        with tempfile.TemporaryDirectory(prefix="r44-freeze-") as scratch:
            root = Path(scratch)
            log = root / "scopes.log"
            with log.open("wb") as logs:
                fixture = Fixture(root, sys.argv[1], logs)
                try:
                    scenario(fixture)
                except BaseException:
                    print(log.read_text(errors="replace"), file=sys.stderr)
                    raise
                finally:
                    fixture.close()


if __name__ == "__main__":
    main()
