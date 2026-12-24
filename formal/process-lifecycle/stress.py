#!/usr/bin/env python3
"""Repeatable real-process stress check for harness-switch process ownership on Linux.

Uses only synthetic scratch folders and dummy stub CLIs (no real CLI homes or network).
"""

import argparse
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path

INIT_LINE = '{"type":"control_request","request_id":"r1","request":{"subtype":"initialize"}}\n'
USER_LINE = '{"type":"user","message":{"role":"user","content":"hi"},"session_id":""}\n'


def process_alive(pid: int) -> bool:
    try:
        data = Path(f"/proc/{pid}/stat").read_text()
    except OSError:
        return False
    _, _, right = data.rpartition(")")
    fields = right.split()
    return bool(fields) and fields[0] not in ("Z", "X")


def wait_gone(pid: int, timeout: float = 1.5) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not process_alive(pid):
            return True
        time.sleep(0.01)
    return not process_alive(pid)


def wait_pid_file(path: Path, timeout: float = 3.0) -> int | None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            text = path.read_text().strip()
            if text:
                return int(text)
        except (OSError, ValueError):
            pass
        time.sleep(0.01)
    return None


def wait_direct_child(parent_pid: int, comm: str, timeout: float = 3.0) -> int | None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for entry in os.listdir("/proc"):
            if not entry.isdigit():
                continue
            try:
                data = Path(f"/proc/{entry}/stat").read_text()
            except OSError:
                continue
            left, _, right = data.rpartition(")")
            _, _, name = left.partition("(")
            fields = right.split()
            if name == comm and len(fields) >= 2 and int(fields[1]) == parent_pid:
                return int(entry)
        time.sleep(0.01)
    return None


def make_env(root: Path) -> dict[str, str]:
    for sub in ("home", "state", "data", "fake", "homes/acctA", "homes/acctB"):
        (root / sub).mkdir(parents=True, exist_ok=True)
    return {
        "PATH": "/usr/bin:/bin",
        "HOME": str(root / "home"),
        "FAKE_DIR": str(root / "fake"),
        "HARNESS_SWITCH_CONFIG": str(root / "config.toml"),
        "HARNESS_SWITCH_STATE_DIR": str(root / "state"),
        "HARNESS_SWITCH_DATA_DIR": str(root / "data"),
    }


def write_config(root: Path, cli: str, binary: Path, accounts: list[str]) -> None:
    homes = ", ".join(f'"{root / "homes" / a}"' for a in accounts)
    (root / "config.toml").write_text(
        f'[{cli}]\nbinary = "{binary}"\nhomes = [{homes}]\n'
        'strategy = "fill-first"\nprime_idle_windows = false\n'
    )


def write_stub(path: Path, body: str) -> Path:
    script = (
        "#!/bin/sh\n"
        'if [ "$1" = "--version" ]; then echo "2.1.144 (Claude Code)"; exit 0; fi\n'
        'for arg in "$@"; do if [ "$arg" = "status" ]; then echo \'{"loggedIn":true}\'; exit 0; fi; done\n'
        f"{body}\n"
    )
    path.write_text(script)
    path.chmod(0o755)
    return path


def cleanup_pid(pid: int | None) -> None:
    if pid is not None and process_alive(pid):
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass


def case_switched_sigkill(wrapper: Path, runs: int) -> dict:
    orphans = 0
    errors = 0
    with tempfile.TemporaryDirectory(prefix="hs-stress-sw-") as td:
        root = Path(td)
        env = make_env(root)
        pid_file = root / "cli.pid"
        stub = write_stub(
            root / "busy.sh",
            f'echo $$ > "{pid_file}"\n'
            "read -r _init\n"
            'printf \'%s\\n\' \'{"type":"control_response","response":{"subtype":"success","request_id":"r1"}}\'\n'
            "exec sleep 60",
        )
        write_config(root, "claude", stub, ["acctA", "acctB"])
        for i in range(runs):
            pid_file.unlink(missing_ok=True)
            p = subprocess.Popen(
                [
                    str(wrapper),
                    "claude",
                    "-p",
                    "--verbose",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env=env,
                text=True,
            )
            cli_pid = None
            try:
                assert p.stdin and p.stdout
                p.stdin.write(INIT_LINE)
                p.stdin.flush()
                line = p.stdout.readline()
                if "control_response" not in line:
                    errors += 1
                    continue
                cli_pid = wait_pid_file(pid_file)
                if cli_pid is None:
                    errors += 1
                    continue
                time.sleep((i % 4) * 0.015)
                os.kill(p.pid, signal.SIGKILL)
                p.wait(timeout=3)
                if not wait_gone(cli_pid, timeout=1.0):
                    orphans += 1
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait()
                cleanup_pid(cli_pid)
    return {"runs": runs, "orphans": orphans, "errors": errors}


def case_check_week_sigkill(wrapper: Path, runs: int) -> dict:
    orphans = 0
    errors = 0
    with tempfile.TemporaryDirectory(prefix="hs-stress-wk-") as td:
        root = Path(td)
        env = make_env(root)
        pid_file = root / "week.pid"
        stub = write_stub(
            root / "week.sh",
            f'echo $$ > "{pid_file}"\nexec sleep 60',
        )
        write_config(root, "claude", stub, ["acctA"])
        state_dir = root / "state" / "claude"
        state_dir.mkdir(parents=True, exist_ok=True)
        now = int(time.time())
        (state_dir / "acctA.json").write_text(
            json.dumps(
                {
                    "windows": {"seven_day": {"used": 1.0, "resets_at": now + 86400}},
                    "blocked_until": now + 86400,
                    "updated_at": now - 60,
                }
            )
        )
        for _ in range(runs):
            pid_file.unlink(missing_ok=True)
            p = subprocess.Popen(
                [str(wrapper), "check-week", "claude"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                env=env,
            )
            cli_pid = None
            try:
                cli_pid = wait_pid_file(pid_file, timeout=4.0)
                if cli_pid is None:
                    errors += 1
                    continue
                os.kill(p.pid, signal.SIGKILL)
                p.wait(timeout=3)
                if not wait_gone(cli_pid, timeout=1.0):
                    orphans += 1
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait()
                cleanup_pid(cli_pid)
    return {"runs": runs, "orphans": orphans, "errors": errors}


def case_foreground_sigkill(wrapper: Path, runs: int) -> dict:
    orphans = 0
    errors = 0
    with tempfile.TemporaryDirectory(prefix="hs-stress-fgk-") as td:
        root = Path(td)
        env = make_env(root)
        settings = root / "settings.json"
        settings.write_text('{"fastMode":true}')
        pid_file = root / "fg.pid"
        stub = write_stub(
            root / "fg.sh",
            f'echo $$ > "{pid_file}"\nexec sleep 60',
        )
        write_config(root, "claude", stub, ["acctA"])
        for _ in range(runs):
            pid_file.unlink(missing_ok=True)
            p = subprocess.Popen(
                [str(wrapper), "claude", "-p", "hi", "--settings", str(settings)],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                env=env,
            )
            cli_pid = None
            try:
                cli_pid = wait_pid_file(pid_file, timeout=3.0)
                if cli_pid is None:
                    errors += 1
                    continue
                os.kill(p.pid, signal.SIGKILL)
                p.wait(timeout=3)
                if not wait_gone(cli_pid, timeout=1.0):
                    orphans += 1
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait()
                cleanup_pid(cli_pid)
    return {"runs": runs, "orphans": orphans, "errors": errors}


def case_foreground_sigchld_ign(wrapper: Path, runs: int) -> dict:
    lost_status = 0
    with tempfile.TemporaryDirectory(prefix="hs-stress-fgc-") as td:
        root = Path(td)
        env = make_env(root)
        settings = root / "settings.json"
        settings.write_text('{"fastMode":true}')
        stub = write_stub(root / "exit3.sh", "exit 3")
        write_config(root, "claude", stub, ["acctA"])
        for _ in range(runs):
            r = subprocess.run(
                [
                    "/usr/bin/env",
                    "--ignore-signal=CHLD",
                    str(wrapper),
                    "claude",
                    "-p",
                    "hi",
                    "--settings",
                    str(settings),
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                env=env,
                timeout=10,
            )
            if r.returncode != 3:
                lost_status += 1
    return {"runs": runs, "lost_exit_code": lost_status}


def case_observed_sigchld_ign(wrapper: Path, runs: int) -> dict:
    orphans = 0
    errors = 0
    with tempfile.TemporaryDirectory(prefix="hs-stress-obs-") as td:
        root = Path(td)
        env = make_env(root)
        pid_file = root / "obs.pid"
        stub = write_stub(
            root / "obs.sh",
            f'echo $$ > "{pid_file}"\nexec sleep 60',
        )
        write_config(root, "claude", stub, ["acctA"])
        for i in range(runs):
            pid_file.unlink(missing_ok=True)
            p = subprocess.Popen(
                [
                    "/usr/bin/env",
                    "--ignore-signal=CHLD",
                    str(wrapper),
                    "claude",
                    "-p",
                    "hi",
                    "--output-format",
                    "stream-json",
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env=env,
            )
            cli_pid = None
            try:
                cli_pid = wait_pid_file(pid_file, timeout=3.0)
                if cli_pid is None:
                    errors += 1
                    continue
                sig = signal.SIGTERM if i % 2 == 0 else signal.SIGKILL
                os.kill(p.pid, sig)
                p.wait(timeout=3)
                if not wait_gone(cli_pid, timeout=1.0):
                    orphans += 1
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait()
                cleanup_pid(cli_pid)
    return {"runs": runs, "orphans": orphans, "errors": errors}


def case_strace_syscalls(wrapper: Path, fake_cli: Path, runs: int) -> dict:
    if shutil.which("strace") is None:
        return {"skipped": "strace not installed"}
    totals = {
        "runs": runs,
        "pidfd_open": 0,
        "pidfd_send_signal": 0,
        "pdeathsig": 0,
        "raw_kill": 0,
        "errors": 0,
    }
    for _ in range(runs):
        with tempfile.TemporaryDirectory(prefix="hs-stress-strace-") as td:
            root = Path(td)
            env = make_env(root)
            write_config(root, "claude", fake_cli, ["acctA", "acctB"])
            (root / "fake" / "acctA.behavior").write_text("limited")
            (root / "fake" / "acctB.behavior").write_text("ok")
            trace = root / "trace.txt"
            p = subprocess.Popen(
                [
                    "/usr/bin/strace",
                    "-f",
                    "-qq",
                    "-e",
                    "trace=pidfd_open,pidfd_send_signal,kill,prctl",
                    "-o",
                    str(trace),
                    str(wrapper),
                    "claude",
                    "-p",
                    "--verbose",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env=env,
                text=True,
            )
            try:
                assert p.stdin and p.stdout
                p.stdin.write(INIT_LINE)
                p.stdin.write(USER_LINE)
                p.stdin.flush()
                saw_switch = False
                for _ in range(20):
                    line = p.stdout.readline()
                    if not line:
                        break
                    if "ok from acctB" in line:
                        saw_switch = True
                        break
                if not saw_switch:
                    totals["errors"] += 1
                wpid = wait_direct_child(p.pid, "harness-switch", timeout=3.0)
                if wpid is not None:
                    os.kill(wpid, signal.SIGTERM)
                p.wait(timeout=5)
                p.stdin.close()
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait()
            log = trace.read_text() if trace.exists() else ""
            for line in log.splitlines():
                if "pidfd_open(" in line:
                    totals["pidfd_open"] += 1
                if "pidfd_send_signal(" in line:
                    totals["pidfd_send_signal"] += 1
                if "PR_SET_PDEATHSIG" in line:
                    totals["pdeathsig"] += 1
                if " kill(" in line:
                    totals["raw_kill"] += 1
    return totals


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--wrapper", required=True, type=Path)
    ap.add_argument("--fake-cli", required=True, type=Path)
    ap.add_argument("--runs", type=int, default=10)
    args = ap.parse_args()

    results = {
        "wrapper": str(args.wrapper),
        "switched_sigkill": case_switched_sigkill(args.wrapper, args.runs * 2),
        "check_week_sigkill": case_check_week_sigkill(args.wrapper, args.runs),
        "foreground_sigkill": case_foreground_sigkill(args.wrapper, args.runs),
        "foreground_sigchld_ign": case_foreground_sigchld_ign(args.wrapper, args.runs),
        "observed_sigchld_ign": case_observed_sigchld_ign(args.wrapper, args.runs * 2),
        "strace_syscalls": case_strace_syscalls(args.wrapper, args.fake_cli, max(3, args.runs // 2)),
    }
    print(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
