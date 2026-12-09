#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Exercise the managed Runtime with verified Library Release test assets."""

from array import array
from contextlib import closing, contextmanager
from copy import deepcopy
from fcntl import ioctl
from hashlib import sha256
import json
import os
from pathlib import Path
import selectors
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
from termios import TIOCOUTQ
from time import monotonic, monotonic_ns, sleep

PROFILE_VERSION = int((Path(__file__).resolve().parents[1] / "runtime/src/profile-version").read_text())


def profile(root, library, wasm, timeout, *, database=None):
    if database is None:
        database = root.with_name(f"{root.name}-state") / "state.sqlite3"
        database.parent.mkdir(exist_ok=True)
    return {
        "schema_version": PROFILE_VERSION,
        "socket_path": str(root / "runtime.sock"),
        "database_path": str(database),
        "drain_timeout_ms": timeout,
        "principals": {str(os.getuid()): {
            "principal": "fixture-client",
            "bindings": ["fixture-sensor-input"],
        }},
        "executor_principal": "fixture-task-executor",
        "limits": {
            "task_window_ms": 10000, "retention_policy": "fixture", "retention_ms": 30000,
            "max_settled_previous_boot_requests": 2,
            "finalization_bound_ms": 100, "io_timeout_ms": 1000, "max_api_connections": 32,
            "artifact_bytes": 2097152, "guest_memory_bytes": 4194304,
            "guest_table_elements": 1024, "guest_fuel": 2000000,
            "early_cancel_reserve": 4, "max_active_tasks": 16, "max_task_steps": 4,
        },
        "library": {
            "sha256": sha256((library / "library.pb").read_bytes()).hexdigest(),
            "manifest": str(library / "library.pb"),
            "entries": [{
                "id": "observe-reading-wasm", "artifact": str(wasm),
                "verification": str(library / "verification.pb"),
                "bindings": [{
                    "id": "fixture-sensor-input", "generation": 1,
                    "object": "fixture-sensor", "evidence_source": "fixture-source", "scope_version": 1,
                }],
            }],
        },
    }


def write_config(root, config):
    path = root / "profile.json"
    path.write_text(json.dumps(config, indent=2) + "\n")
    return path


def read_status(process, expected):
    with selectors.DefaultSelector() as watcher:
        watcher.register(process.stdout, selectors.EVENT_READ)
        assert watcher.select(timeout=5), f"Timed out waiting for {expected}"
    status = process.stdout.readline().strip()
    assert status == expected, status
    print(status, flush=True)


@contextmanager
def running(host, root, source, generation, *, cwd=None):
    with subprocess.Popen(
        [host, "--managed", root / "profile.json", root, source],
        cwd=cwd, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as process:
        try:
            read_status(process, f"READY=1 generation={generation}")
            yield process
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=5)


def stop(process):
    process.stdin.close()
    read_status(process, "STOPPING=1")


def stop_with_partial_frame(process, client, root, timeout_ms):
    with closing(socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)) as peer:
        peer.settimeout(2)
        peer.connect(str(root / "runtime.sock"))
        peer.sendall(b"\x00")
        queued = array("i", [0])
        deadline = monotonic() + 2
        while True:
            ioctl(peer, TIOCOUTQ, queued)
            if not queued[0]:
                break
            assert monotonic() < deadline, "The host did not read the partial request"
            sleep(0.005)
        run_client(client, root, "managed-read", timeout=timeout_ms / 1000)
        print("Original task readable with an incomplete connection", flush=True)
        started = monotonic()
        stop(process)
        elapsed_ms = (monotonic() - started) * 1000
        assert elapsed_ms < timeout_ms / 2, elapsed_ms
        assert peer.recv(1) == b""
        print(f"Partial request dropped at STOPPING after {elapsed_ms:.1f} ms", flush=True)


def run_client(client, root, mode, *, timeout=10):
    subprocess.run([client, root / "runtime.sock", "42", mode], check=True, timeout=timeout)


def finish(process, expected):
    assert process.wait(timeout=5) == expected
    output = process.stdout.read().strip()
    error = process.stderr.read().strip()
    if expected == 0:
        assert output == "DRAINED=1", output
        print(output, flush=True)
    else:
        assert not output, output
        assert "DrainTimedOut" in error, error
        print(error, flush=True)


def relative_library(host, client, wasm, library, stage):
    root = stage / "relative-library"
    payload = root / "payload"
    payload.mkdir(parents=True)
    config = profile(root, library, wasm, 2000)
    selection = config["library"]
    entry = selection["entries"][0]
    for asset, field, filename in ((selection, "manifest", "library"), (entry, "artifact", "skill"),
                                   (entry, "verification", "verification")):
        destination = payload / filename
        shutil.copyfile(asset[field], destination)
        asset[field] = str(destination.relative_to(root))
    (payload / "library-link").symlink_to(library / "library.pb")
    (root / "payload-link").symlink_to(payload, target_is_directory=True)
    damaged = bytearray((payload / "skill").read_bytes())
    damaged[-1] ^= 1
    (payload / "tampered").write_bytes(damaged)

    def replaced(field, value):
        selected = deepcopy(selection)
        target = selected if field == "manifest" else selected["entries"][0]
        target[field] = value
        return {"library": selected}

    for label, changes, expected in (
        ("parent-path", replaced("manifest", "../first/library.pb"), "inside the installation root"),
        ("file-alias", replaced("manifest", "payload/library-link"), "canonical path without aliases"),
        ("directory-alias", replaced("verification", "payload-link/verification"), "canonical path without aliases"),
        ("extra-alias", {"spare": "payload/library"}, "unknown field `spare`"),
        ("missing-file", replaced("verification", "payload/missing"), "cannot resolve release asset"),
        ("tampered-file", replaced("artifact", "payload/tampered"), "release input size or digest mismatch"),
        ("old-identity", {"library": {**selection, "version": "2"}}, "unknown field `version`"),
        ("old-permission", replaced("execution_permitted", True), "unknown field `execution_permitted`"),
    ):
        result = subprocess.run(
            [host, "--managed", write_config(root, {**config, **changes}), root, "hold"],
            cwd=root, text=True, capture_output=True, timeout=5,
        )
        assert result.returncode != 0 and "READY=1" not in result.stdout
        assert expected in result.stderr, result.stderr
        assert not (root / "runtime.sock").exists() and not Path(config["database_path"]).exists()
        print(f"{label}: {result.stderr.strip()}", flush=True)

    write_config(root, config)
    (root / "source.release").touch()
    with running(host, root, "hold", 1, cwd=root) as process:
        run_client(client, root, "")
        stop(process)
        finish(process, 0)


def worker_failure(host, client, wasm, library, stage):
    root = stage / "worker-store-failure"
    root.mkdir()
    config = profile(root, library, wasm, 2000)
    write_config(root, config)
    with running(host, root, "hold", 1) as process:
        run_client(client, root, "before-restart")
        with closing(sqlite3.connect(config["database_path"], timeout=0)) as holder:
            holder.execute("BEGIN IMMEDIATE")
            (root / "source.release").touch()
            assert process.wait(timeout=5) == 1
            error = process.stderr.read().strip()
            assert "database is locked" in error, error
            print(f"Worker store failure closed the listener: {error}", flush=True)
        assert not (root / "runtime.sock").exists()
    with running(host, root, "hold", 2) as process:
        run_client(client, root, "after-restart")
        stop(process)
        finish(process, 0)


def reject_foreign_store(host, wasm, library, stage):
    for label, version, wal in (
        ("foreign-v0", 0, False),
        ("unsupported-v4", 4, False),
        ("foreign-v5", 5, False),
        ("unknown-v99", 99, False),
        ("unknown-v99-wal", 99, True),
        ("orphan-wal", None, False),
    ):
        root = stage / label
        root.mkdir()
        data = profile(root, library, wasm, 2000)
        config = write_config(root, data)
        database = Path(data["database_path"])
        # This transaction is visible only through WAL after the writer exits.
        if wal:
            subprocess.run(
                [sys.executable, "-c",
                 "import os, sqlite3, sys;"
                 "c = sqlite3.connect(sys.argv[1]);"
                 "c.execute('PRAGMA journal_mode = WAL');"
                 "c.executescript('CREATE TABLE external (value);"
                 "INSERT INTO external VALUES (42); PRAGMA user_version = 99;');"
                 "os._exit(0)",
                 database], check=True, timeout=5,
            )
            database.with_name("state.sqlite3-shm").unlink()
        elif version is None:
            database.with_name("state.sqlite3-wal").write_bytes(b"orphan")
        else:
            with closing(sqlite3.connect(database)) as connection:
                connection.executescript(
                    f"CREATE TABLE external (value); INSERT INTO external VALUES (42);"
                    f"PRAGMA user_version = {version};"
                )
        before = {file.name: file.read_bytes() for file in database.parent.glob(f"{database.name}*")}
        result = subprocess.run(
            [host, "--managed", config, root, "hold"], text=True, capture_output=True, timeout=5,
        )
        assert result.returncode == 1 and not result.stdout, result
        assert "unsupported runtime database schema" in result.stderr, result.stderr
        assert not (root / "runtime.sock").exists()
        assert before == {file.name: file.read_bytes()
                          for file in database.parent.glob(f"{database.name}*")}, label
        print(f"{label}: rejected before changing the database or its companions", flush=True)


def activate_installed(runtime, config, listener, environment):
    endpoint = Path(environment["RUNTIME_DIRECTORY"]) / "runtime.sock"
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
        notify.bind(environment["NOTIFY_SOCKET"])
        notify.settimeout(5)
        with subprocess.Popen(
            [runtime, "serve", "--config", config, "--prepare"],
            env=environment, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as process:
            try:
                listener.settimeout(5)
                peer, _ = listener.accept()
                with peer:
                    started = b"\x01" + json.dumps({"Started": {
                        "binding": "installed-test",
                        "started_at": {
                            "boot": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
                            "ns": monotonic_ns(),
                        },
                        "next_sequence": 1,
                    }}).encode()
                    peer.sendall(len(started).to_bytes(4, "big") + started)
                    assert notify.recv(4096) == b"READY=1\nSTATUS=Admission generation 1 is prepared"
                    command = [
                        runtime, "check-admission", "--socket", endpoint,
                        "--peer-pid", str(process.pid), "--peer-uid", str(os.getuid()),
                        "--timeout-ms", "1000",
                    ]
                    prepared = json.loads(subprocess.check_output(command, timeout=5))
                    assert prepared["state"] == "prepared" and prepared["generation"] == 1, prepared
                    process.send_signal(signal.SIGUSR1)
                    assert notify.recv(4096) == b"STATUS=Admission generation 1 is ready"
                    opened = {**prepared, "state": "open"}
                    assert json.loads(subprocess.check_output(command, timeout=5)) == opened
                    process.send_signal(signal.SIGUSR1)
                    assert json.loads(subprocess.check_output(command, timeout=5)) == opened
                    process.terminate()
                    assert notify.recv(4096).startswith(b"STOPPING=1\n")
                    _, stderr = process.communicate(timeout=5)
                    assert process.returncode == 0, stderr
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=5)
    assert not endpoint.exists()
    print("Installed Runtime opened its prepared generation on SIGUSR1 and drained on SIGTERM", flush=True)


def check_read_only_catalog(catalog, selection, root):
    assert catalog["schema_version"] == 1 and catalog["library_format_version"] == 2, catalog
    assert catalog["library"] == {
        "publisher": "mimicverse.ai", "library": "skill-execution-test-library", "version": "0.1.0",
        "path": selection["manifest"], "sha256": selection["sha256"],
    }, catalog
    assert catalog["task_methods"] == [], catalog
    selected, = selection["entries"]
    entry, = catalog["entries"]
    assert entry["entry_id"] == selected["id"] and entry["operating_scope"] == "read_only", entry
    assert entry["metadata"] is not None and entry["execution_allowed"] is True, entry
    assert entry["direct_contract"] is True and entry["uses_motion"] is False, entry
    assert entry["uses_robot_control"] is False, entry
    binding, = selected["bindings"]
    assert entry["bindings"] == [{
        "binding_id": binding["id"], "generation": binding["generation"], "role": "sensor",
        "object": binding["object"], "evidence_source": binding["evidence_source"],
        "scope_version": binding["scope_version"], "dispatch": None,
    }], entry
    contract = entry["contract"]
    assert contract["id"] == "observe-reading" and contract["version"] == "1", contract
    assert contract["target_type"] == {
        "name": "sensor.fixture.read", "version": "1", "unit": "1",
        "reference_frame": "fixture-sensor", "encoding": 1,
    }, contract
    for key, field in (("wasm", "artifact"), ("verification", "verification")):
        asset = entry[key]
        assert asset["path"] == selected[field], asset
        assert asset["sha256"] == sha256((root / selected[field]).read_bytes()).hexdigest(), asset
    entry_digest = bytes.fromhex(entry["entry_sha256"])
    contract_digest = bytes.fromhex(contract["sha256"])
    assert len(entry_digest) == 32 and entry_digest in (root / selected["verification"]).read_bytes(), entry
    assert len(contract_digest) == 32 and contract_digest in (root / selection["manifest"]).read_bytes(), contract


def installed_rejections(runtime, library, wasm, stage):
    root, state = stage / "installed-run", stage / "installed-state"
    root.mkdir()
    state.mkdir()
    outside_state = stage / "outside-state"
    outside_state.mkdir()
    database = state / "state.sqlite3"
    notify = root / "notify.sock"
    provider = root / "feedback.sock"
    environment = {**os.environ, "RUNTIME_DIRECTORY": str(root),
                   "STATE_DIRECTORY": str(state), "NOTIFY_SOCKET": str(notify)}
    joint = {
        "kind": "robot_control_joint", "socket_path": str(provider),
        "run_binding": "installed-test", "axis": 17, "joint": "elbow", "field": "torque_enabled",
        "value_type": {"name": "joint.torque_enabled", "version": "1", "unit": "1",
                       "reference_frame": "elbow"},
        "valid_for_ms": 1000,
    }
    with socket.socket(socket.AF_UNIX) as listener, selectors.DefaultSelector() as pending:
        listener.bind(str(provider))
        listener.listen()
        pending.register(listener, selectors.EVENT_READ)
        checked_profile = profile(root, library, wasm, 2000, database=state / "tasks" / database.name)
        checked_profile["observation_sources"] = {"fixture-source": joint}
        control = root / "control.sock"
        for requirements in ([], [{"socket_path": str(control), "connections": 2, "dispatch": []}]):
            if requirements:
                checked_profile["robot_control"] = {
                    "socket_path": str(control),
                    "readback": {"concurrency": 2, "reply_reserve_ms": 50},
                    "bindings": {},
                }
            config = write_config(root, checked_profile)
            checked = subprocess.check_output(
                [runtime, "check-config", "--config", config], cwd=root, text=True, timeout=5,
            )
            report = json.loads(checked)
            check_read_only_catalog(report.pop("skill_catalog"), checked_profile["library"], root)
            assert report == {
                "config_sha256": sha256(config.read_bytes()).hexdigest(),
                "task_api": {"socket_path": str(root / "runtime.sock"), "principal_uids": [os.getuid()]},
                "control_skill_endpoint_offers": [],
                "control_skill_endpoint_requirements": requirements,
                "motion_qualification": {
                    "library": str(library / "library.pb"),
                    "library_sha256": checked_profile["library"]["sha256"],
                    "entries": [],
                    "task_methods": [],
                },
                "s2_bridge_requirements": [],
            }, checked
            assert not pending.select(timeout=0)
            assert not (root / "runtime.sock").exists() and not list(state.iterdir())
        print("Read-only managed profiles report no endpoint or history readback only", flush=True)

        path_case = stage / os.fsdecode(b"non-utf8-\xff")
        path_case.mkdir()
        relative = deepcopy(checked_profile)
        library_config = relative["library"]
        entry, = library_config["entries"]
        for fields, name in ((library_config, "manifest"), (entry, "artifact"), (entry, "verification")):
            source = Path(fields[name])
            shutil.copyfile(source, path_case / source.name)
            fields[name] = source.name
        config = write_config(path_case, relative)
        checked = json.loads(subprocess.check_output(
            [runtime, "check-config", "--config", config], cwd=path_case, timeout=5,
        ))
        assert checked["motion_qualification"] == {
            "library": library_config["manifest"],
            "library_sha256": library_config["sha256"],
            "entries": [],
            "task_methods": [],
        }
        check_read_only_catalog(checked["skill_catalog"], library_config, path_case)
        assert not pending.select(timeout=0)
        assert not (root / "runtime.sock").exists() and not list(state.iterdir())

        for case, sources, expected in (
            ("no-sources", None, "an explicit observation_sources map is required"),
            ("unknown-source", {"kind": "unsupported"}, "unknown variant"),
            ("incomplete-source", {"kind": "robot_control_joint"}, "missing field"),
            ("socket-root", joint, "require absolute paths with file names"),
            ("socket-directory-spelling", joint, "require absolute paths with file names"),
            ("socket-parent-traversal", joint, "no parent traversal"),
            ("database-root", joint, "require absolute paths with file names"),
            ("database-nul", joint, "require absolute paths with file names"),
            ("database-parent-traversal", joint, "no parent traversal"),
            ("same-storage-parent", joint, "require separate directory trees"),
            ("state-under-runtime", joint, "require separate directory trees"),
            ("runtime-under-state", joint, "require separate directory trees"),
            ("state-directory", joint, "database path must use a canonical parent in StateDirectory"),
            ("notify-environment", joint, "a systemd notification socket is required"),
            ("library-asset", joint, "cannot resolve release asset"),
            ("library-budget", joint, "release input size or digest mismatch"),
            ("binding", joint, "permission refers to an unknown binding"),
            ("budget", joint, "database path, retention, timing, and admission limits are required"),
            ("startup-window", joint, "unknown field `bounded_motion_window`"),
            ("simulation-without-motion", joint, "bounded simulation requires"),
            ("duplicate-uid", joint, "duplicate managed map key"),
            ("escaped-uid", joint, "expected key to be a number in quotes"),
            ("duplicate-observation-route", joint, "duplicate managed map key"),
            ("duplicate-control-route", joint, "duplicate managed map key"),
            ("history-slot-overflow", joint, "device readback concurrency is out of range"),
            ("history-layout-overflow", joint, "device readback concurrency is out of range"),
        ):
            data = profile(root, library, wasm, 2000, database=database)
            env = environment.copy()
            if sources is not None:
                data["observation_sources"] = {"fixture-source": sources}
            if case == "socket-root":
                data["socket_path"] = "/"
            elif case == "socket-directory-spelling":
                data["socket_path"] += "/"
            elif case == "socket-parent-traversal":
                data["socket_path"] = str(root / "child" / ".." / "runtime.sock")
            elif case == "database-root":
                data["database_path"] = "/"
            elif case == "database-nul":
                data["database_path"] = str(database) + "\0"
            elif case == "database-parent-traversal":
                data["database_path"] = str(state / "child" / ".." / database.name)
            elif case == "same-storage-parent":
                data["database_path"] = str(root / database.name)
            elif case == "state-under-runtime":
                data["database_path"] = str(root / "child" / database.name)
            elif case == "runtime-under-state":
                data["socket_path"] = str(state / "child" / "runtime.sock")
            elif case == "state-directory":
                data["database_path"] = str(outside_state / database.name)
            elif case == "notify-environment":
                del env["NOTIFY_SOCKET"]
            elif case == "library-asset":
                data["library"]["entries"][0]["verification"] = "absent.pb"
            elif case == "library-budget":
                data["limits"]["artifact_bytes"] = (library / "library.pb").stat().st_size - 1
            elif case == "binding":
                data["principals"][str(os.getuid())]["bindings"] = ["unconfigured"]
            elif case == "budget":
                data["limits"]["task_window_ms"] = 0
            elif case == "startup-window":
                data["bounded_motion_window"] = {}
            elif case == "simulation-without-motion":
                data["bounded_simulation"] = True
            elif case == "duplicate-control-route":
                data["robot_control"] = {
                    "socket_path": str(root / "control.sock"),
                    "readback": {"concurrency": 2, "reply_reserve_ms": 50},
                    "bindings": {"fixture-control": {
                        "run_binding": "installed-test", "mode": "discrete", "resources": ["elbow"],
                    }},
                }
            elif case.startswith("history-"):
                concurrency = sys.maxsize * 2 + 1 if case == "history-slot-overflow" else sys.maxsize
                data["robot_control"] = {
                    "socket_path": str(control), "bindings": {},
                    "readback": {"concurrency": concurrency, "reply_reserve_ms": 50},
                }
            config = write_config(root, data)
            if case.startswith("duplicate-") or case == "escaped-uid":
                if case.endswith("uid"):
                    key = str(os.getuid())
                    value = {"principal": "other-client", "bindings": ["different-binding"]}
                elif case == "duplicate-observation-route":
                    key, value = "fixture-source", {**joint, "axis": 18}
                else:
                    key = "fixture-control"
                    value = {"run_binding": "installed-test", "mode": "discrete", "resources": ["wrist"]}
                encoded = json.dumps(key)
                alias = encoded if case == "duplicate-uid" else f'"\\u{ord(key[0]):04x}{key[1:]}"'
                text = config.read_text()
                assert text.count(f"{encoded}: ") == 1, key
                config.write_text(text.replace(f"{encoded}: ", f"{alias}: {json.dumps(value)}, {encoded}: "))
            served = subprocess.run([runtime, "serve", "--config", config],
                                    cwd=root, env=env, text=True, capture_output=True, timeout=5)
            assert served.returncode == 1 and not served.stdout and expected in served.stderr, served
            assert not pending.select(timeout=0), case
            assert not (root / "runtime.sock").exists() and not list(state.iterdir())
            assert not list(outside_state.iterdir())
            if case not in {"state-directory", "notify-environment"}:
                checked = subprocess.run(
                    [runtime, "check-config", "--config", config],
                    cwd=root, text=True, capture_output=True, timeout=5,
                )
                assert checked.returncode == 1 and not checked.stdout and expected in checked.stderr, checked
            print(f"{case}: {served.stderr.strip()}", flush=True)
        data = profile(root, library, wasm, 2000, database=database)
        data["observation_sources"] = {"fixture-source": joint}
        activate_installed(runtime, write_config(root, data), listener, environment)


def main():
    host, client, wasm, library, stage, runtime = (Path(arg).resolve() for arg in sys.argv[1:])
    version = subprocess.check_output([runtime, "--version"], text=True, timeout=5).strip()
    assert version.startswith("onboard-skill-execution-runtime "), version
    print(version, flush=True)
    joint_library = stage / "managed-joint-library"
    subprocess.run([host, "--prepare-managed-choice-library", wasm, joint_library], check=True, timeout=10)
    installed_rejections(runtime, joint_library, wasm, stage)

    for scenario, expected in (
        ("invalid-version", "unsupported managed profile schema version"),
        ("missing-retention-capacity", "missing field `max_settled_previous_boot_requests`"),
        ("zero-retention-capacity", "nonzero u64"),
        ("missing-api-capacity", "missing field `max_api_connections`"),
        ("zero-api-capacity", "nonzero usize"),
        ("missing-asset", "missing field `verification`"),
        ("wrong-library", "release input size or digest mismatch"),
        ("missing-source", "no observation provider"),
    ):
        root = stage / scenario
        root.mkdir()
        data = profile(root, library, wasm, 2000)
        if scenario == "invalid-version":
            data["schema_version"] = PROFILE_VERSION - 1
        elif scenario == "missing-retention-capacity":
            del data["limits"]["max_settled_previous_boot_requests"]
        elif scenario == "zero-retention-capacity":
            data["limits"]["max_settled_previous_boot_requests"] = 0
        elif scenario == "missing-api-capacity":
            del data["limits"]["max_api_connections"]
        elif scenario == "zero-api-capacity":
            data["limits"]["max_api_connections"] = 0
        elif scenario == "missing-asset":
            del data["library"]["entries"][0]["verification"]
        elif scenario == "wrong-library":
            data["library"]["sha256"] = "00" * 32
        else:
            data["library"]["entries"][0]["bindings"][0]["evidence_source"] = "unconfigured"
        result = subprocess.run(
            [host, "--managed", write_config(root, data), root, "hold"],
            text=True, capture_output=True, timeout=5,
        )
        assert result.returncode != 0 and "READY=1" not in result.stdout
        assert expected in result.stderr, result.stderr
        assert not (root / "runtime.sock").exists() and not Path(data["database_path"]).exists()
        print(f"{scenario}: {result.stderr.strip()}", flush=True)

    reject_foreign_store(host, wasm, library, stage)
    relative_library(host, client, wasm, library, stage)
    worker_failure(host, client, wasm, library, stage)

    root = stage / "drain"
    root.mkdir()
    config = profile(root, library, wasm, 2000)
    write_config(root, config)
    with running(host, root, "hold", 1) as process:
        run_client(client, root, "before-restart")
        stop_with_partial_frame(process, client, root, config["limits"]["io_timeout_ms"])
        run_client(client, root, "managed-draining")
        (root / "source.release").touch()
        finish(process, 0)
    assert not (root / "runtime.sock").exists()
    with running(host, root, "hold", 2) as process:
        run_client(client, root, "managed-drained")
        stop(process)
        finish(process, 0)
    assert (root / "source.samples").read_text().splitlines() == ["sample"]

    root = stage / "drain-timeout"
    root.mkdir()
    write_config(root, profile(root, library, wasm, 25))
    with running(host, root, "pending", 1) as process:
        run_client(client, root, "managed-pending")
        stop(process)
        finish(process, 1)
    assert not (root / "runtime.sock").exists()
    with running(host, root, "hold", 2) as process:
        run_client(client, root, "managed-timeout-restarted")
        stop(process)
        finish(process, 0)
    assert (root / "source.samples").read_text().splitlines() == ["sample"]


if __name__ == "__main__":
    main()
