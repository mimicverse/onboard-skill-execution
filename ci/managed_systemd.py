#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Verify managed socket ownership and original-number recovery with systemd."""

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep

from managed import profile, write_config


SYSTEMCTL = ["systemctl", "--user"]


def run(*args, **kwargs):
    return subprocess.run(args, text=True, capture_output=True, timeout=20, **kwargs)


def check(*args):
    result = run(*args)
    assert result.returncode == 0, (args, result.stdout, result.stderr)
    return result.stdout.strip()


def property_value(unit, name):
    return check(*SYSTEMCTL, "show", "--value", f"--property={name}", unit)


def wait_for(condition):
    deadline = monotonic() + 8
    while not condition():
        assert monotonic() < deadline, "Timed out waiting for systemd state"
        sleep(0.02)


def rejected(host, config, state, directory, database_directory, expected):
    notify = state / "duplicate.notify"
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as receiver:
        receiver.bind(str(notify))
        receiver.setblocking(False)
        result = run(
            host, "--managed", config, state, "hold",
            env={**os.environ, "NOTIFY_SOCKET": str(notify), "RUNTIME_DIRECTORY": str(directory),
                 "STATE_DIRECTORY": str(database_directory)},
        )
        assert result.returncode != 0 and expected in result.stderr, result
        try:
            notification = receiver.recv(4096)
        except BlockingIOError:
            print(f"{config.stem} rejected: {result.stderr.strip()}", flush=True)
        else:
            raise AssertionError(f"Second instance sent readiness: {notification!r}")
    notify.unlink()


def exercise(host, client, wasm, library, stage, database_directory):
    name = database_directory.name
    unit = f"{name}.service"
    directory = Path(os.environ["XDG_RUNTIME_DIR"]) / name
    endpoint = directory / "runtime.sock"
    state = stage / "systemd"
    state.mkdir()
    database = database_directory / "state.sqlite3"
    data = profile(state, library, wasm, 2000, database=database)
    data["socket_path"] = str(endpoint)
    config = write_config(state, data)
    launch = (
        "systemd-run", "--user", "--expand-environment=no", "--unit", name,
        "--property=Type=notify", "--property=NotifyAccess=main", "--property=Restart=no",
        f"--property=RuntimeDirectory={name}", "--property=RuntimeDirectoryMode=0700",
        "--property=RuntimeDirectoryPreserve=no",
        f"--property=StateDirectory={name}", "--property=StateDirectoryMode=0700",
        "--property=TimeoutStartSec=15", "--property=TimeoutStopSec=15",
        "--", host, "--managed", config, state, "hold",
    )

    def task(mode):
        print(check(client, endpoint, "42", mode, state), flush=True)

    def readiness(generation):
        assert property_value(unit, "ActiveState") == "active"
        assert property_value(unit, "StatusText") == f"Admission generation {generation} is ready"
        assert endpoint.is_socket()
        return property_value(unit, "MainPID")

    def reject_profile(label, expected, **overrides):
        candidate = state / f"{label}.json"
        candidate.write_text(json.dumps({**data, **overrides}))
        rejected(host, candidate, state, directory, database_directory, expected)

    try:
        assert not database.exists()
        print(check(*launch), flush=True)
        original_pid = readiness(1)
        print(f"{unit} READY=1 PID={original_pid} RuntimeDirectory={directory} StateDirectory={database_directory}", flush=True)
        task("before-restart")
        reject_profile("same-socket", "AddrInUse")
        other_endpoint = directory / "other.sock"
        reject_profile("same-database", "WouldBlock", socket_path=str(other_endpoint))
        assert readiness(1) == original_pid
        assert not other_endpoint.exists()

        alias = state / "volatile-directory"
        alias.symlink_to(directory, target_is_directory=True)
        reject_profile(
            "volatile-parent-alias", "canonical parent in StateDirectory",
            socket_path=str(other_endpoint), database_path=str(alias / "lost.sqlite3"),
        )
        assert not (directory / "lost.sqlite3").exists()
        volatile = directory / "volatile.sqlite3"
        marker = b"original volatile bytes"
        volatile.write_bytes(marker)
        linked = database_directory / "aliased.sqlite3"
        linked.symlink_to(volatile)
        reject_profile(
            "existing-database-alias", "existing SQLite files must be regular files",
            socket_path=str(other_endpoint), database_path=str(linked),
        )
        assert volatile.read_bytes() == marker
        sidecar_database = database_directory / "sidecar.sqlite3"
        sidecar = sidecar_database.with_name("sidecar.sqlite3-wal")
        sidecar.symlink_to(volatile)
        reject_profile(
            "wal-alias", "existing SQLite files must be regular files",
            socket_path=str(other_endpoint), database_path=str(sidecar_database),
        )
        assert volatile.read_bytes() == marker and not sidecar_database.exists()
        assert not other_endpoint.exists()

        check(*SYSTEMCTL, "kill", "--kill-whom=main", "--signal=SIGKILL", unit)
        wait_for(lambda: property_value(unit, "ActiveState") == "failed" and not directory.exists())
        assert property_value(unit, "ExecMainStatus") == "9"
        assert database.is_file()
        assert (state / "start.bin").is_file()
        print("SIGKILL removed RuntimeDirectory and retained the original SQLite store", flush=True)

        check(*SYSTEMCTL, "start", unit)
        restarted_pid = readiness(2)
        assert restarted_pid != original_pid
        print(f"{unit} READY=1 PID={restarted_pid} generation=2", flush=True)
        task("after-restart")
        assert (state / "source.samples").read_text().splitlines() == ["sample"]
        (state / "source.entered").unlink()
        task("before-restart")
        check(*SYSTEMCTL, "--no-block", "stop", unit)
        wait_for(lambda: property_value(unit, "StatusText").startswith("Admission closed"))
        task("managed-draining")
        (state / "source.release").touch()
        wait_for(lambda: property_value(unit, "ActiveState") == "inactive" and not directory.exists())
        assert property_value(unit, "Result") == "success"
        assert property_value(unit, "ExecMainStatus") == "0"
        assert not directory.exists()
        assert database.is_file()
        print("SIGTERM drained the admitted operation and released RuntimeDirectory.", flush=True)
        if property_value(unit, "LoadState") == "not-found":
            check(*launch)
        else:
            check(*SYSTEMCTL, "start", unit)
        assert readiness(3) != restarted_pid
        task("managed-drained")
        assert (state / "source.samples").read_text().splitlines() == ["sample", "sample"]
        check(*SYSTEMCTL, "stop", unit)
    finally:
        for action in ("stop", "reset-failed"):
            run(*SYSTEMCTL, action, unit)


def main():
    host, client, wasm, library, stage = (Path(arg).resolve() for arg in sys.argv[1:])
    environment = dict(line.split("=", 1) for line in check(*SYSTEMCTL, "show-environment").splitlines())
    state_home = Path(environment.get("XDG_STATE_HOME", Path.home() / ".local/state"))
    state_home.mkdir(mode=0o700, parents=True, exist_ok=True)
    with TemporaryDirectory(prefix="skill-check-", dir=state_home) as directory:
        exercise(host, client, wasm, library, stage, Path(directory))


if __name__ == "__main__":
    main()
