#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Build a protected-main Skill handoff or project its release records."""

from argparse import ArgumentParser
from hashlib import file_digest, sha256
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import tomllib

from prepare import SDK

ROOT = Path(__file__).resolve().parents[1]
REPOSITORY = "mimicverse/onboard-skill-execution"
RUNTIME_TARGETS = {
    "linux-aarch64": ("aarch64-unknown-linux-gnu", "arm64", 183),
    "linux-x86_64": ("", "x86_64", 62),
}
RUNTIME = "onboard-skill-execution-runtime"
TASK = "onboard-task-api"
SKILL = "onboard-skill-execution-sdk"
PUBLIC_SDK_SOURCES = ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "LICENSE", "task-api", "sdk")


def digest(path):
    with path.open("rb") as source:
        return file_digest(source, "sha256").hexdigest()


def checked_path(directory, asset):
    relative = Path(asset["path"])
    if (relative.is_absolute() or relative.as_posix() != asset["path"]
            or not relative.parts or ".." in relative.parts):
        raise ValueError("Package assets require canonical paths relative to the handoff")
    path = directory / relative
    if path.resolve(strict=True) != path:
        raise ValueError(f"Package asset path is an alias: {relative}")
    if digest(path) != asset["sha256"]:
        raise ValueError(f"Digest differs from the handoff: {path}")
    return path


def package_member(package, name):
    root = Path(package.name).name.removesuffix(".crate")
    stream = package.extractfile(f"{root}/{name}")
    if stream is None:
        raise ValueError(f"Missing expected archive member: {root}/{name}")
    with stream:
        return stream.read()


def version_number(text):
    value = int(text)
    if not 0 < value < 2**32 or text.strip() != str(value):
        raise ValueError("Contract versions require a positive decimal integer")
    return value


def public_sdk(directory, path, name, commit, dependency=None):
    with tarfile.open(path, "r:gz") as package:
        source = json.loads(package_member(package, ".cargo_vcs_info.json"))["git"]
        metadata = tomllib.loads(package_member(package, "Cargo.toml").decode())["package"]
        if source != {"sha1": commit} or metadata["name"] != name:
            raise ValueError(f"Wrong source or package identity in {package.name}")
        if name == TASK:
            wire = version_number(package_member(package, "src/protocol-version").decode())
        else:
            lock = tomllib.loads(package_member(package, "Cargo.lock").decode())
            task, = (item for item in lock["package"] if item["name"] == "onboard-task-api")
            if task.get("checksum") != dependency["sha256"] or task["version"] != dependency["version"]:
                raise ValueError("The Skill SDK lock does not identify the selected Task API archive")
            wire = dependency["contract_version"]
    return {
        "path": path.relative_to(directory).as_posix(),
        "source_commit": commit,
        "version": metadata["version"],
        "contract_version": wire,
        "sha256": digest(path),
    }


def git(checkout, *args, raw=False):
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    result = subprocess.check_output(
        ["git", "--no-replace-objects", "-C", checkout, *args], env=env,
    )
    return result if raw else result.decode().strip()


def verify_source(checkout, commit, tree):
    if (git(checkout, "rev-parse", "--verify", "--end-of-options", f"{commit}^{{commit}}") != commit
            or git(checkout, "rev-parse", f"{commit}^{{tree}}") != tree):
        raise ValueError("Git source commit or tree differs from the handoff")


def unchanged_sdk_sources(checkout, sdk_source, runtime_source):
    git(checkout, "merge-base", "--is-ancestor", sdk_source, runtime_source)
    if git(checkout, "diff", "--name-only", sdk_source, runtime_source, "--", *PUBLIC_SDK_SOURCES):
        raise ValueError("Public SDK sources changed since the selected archive pair")


def verify_public_sdk_pair(proof, checkout, directory):
    runtime_source = proof["source_commit"]
    source = proof.get("public_sdk_source", {
        "source_commit": runtime_source, "source_tree": proof["source_tree"],
    })
    commit = source["source_commit"]
    verify_source(checkout, commit, source["source_tree"])
    unchanged_sdk_sources(checkout, commit, runtime_source)
    task = proof["archives"]["task_api"]
    skill = proof["archives"]["skill_sdk"]
    actual_task = public_sdk(directory, checked_path(directory, task), TASK, commit)
    actual_skill = public_sdk(directory, checked_path(directory, skill), SKILL, commit, actual_task)
    if task != actual_task or skill != actual_skill:
        raise ValueError("Public SDK metadata differs from the handoff")
    return source


def records(handoff, checkout=ROOT):
    raw = handoff.read_bytes()
    return release_records(json.loads(raw), sha256(raw).hexdigest(), checkout, handoff.parent.resolve())


def verify_handoff(proof, checkout, directory, *, allow_candidate=False):
    allowed_states = {"protected-main", "candidate"} if allow_candidate else {"protected-main"}
    if proof["state"] not in allowed_states:
        raise ValueError("Release records require a protected-main handoff")
    source = proof["source_commit"]
    verify_source(checkout, source, proof["source_tree"])
    runtime_manifest = tomllib.loads(git(checkout, "show", f"{source}:runtime/Cargo.toml"))
    lock = git(checkout, "show", f"{source}:runtime/Cargo.lock", raw=True)
    if sha256(lock).hexdigest() != proof["runtime_lock_sha256"]:
        raise ValueError("Skill Runtime lock differs from the handoff")
    dependency = runtime_manifest["dependencies"][SDK]
    control = proof["robot_control"]["sdk"]
    control_archive = checked_path(directory, control)
    with tarfile.open(control_archive, "r:gz") as package:
        revision = json.loads(package_member(package, ".cargo_vcs_info.json"))["git"]
    if (Path(dependency["path"]).name != f'{SDK}-{control["sha256"]}'
            or runtime_manifest["package"]["metadata"]["robot-control"]["source-commit"] != control["source_commit"]
            or revision != {"sha1": control["source_commit"]}):
        raise ValueError("Robot Control SDK differs from the Runtime source pin")

    verify_public_sdk_pair(proof, checkout, directory)
    task = proof["archives"]["task_api"]
    wire = version_number(git(checkout, "show", f"{source}:task-api/src/protocol-version"))
    profile = version_number(git(checkout, "show", f"{source}:runtime/src/profile-version"))
    if (proof["task_api_version"] != wire or task["contract_version"] != wire
            or proof["managed_profile_schema_version"] != profile):
        raise ValueError("The wire or managed profile version differs from the handoff")
    runtimes = proof["runtime"]
    if "linux-x86_64" not in runtimes and "linux-aarch64" not in runtimes:
        raise ValueError("A release handoff must contain a Runtime")
    for platform, asset in runtimes.items():
        if platform not in RUNTIME_TARGETS:
            raise ValueError(f"Unsupported Runtime platform: {platform}")
        if "sdk_inputs" in asset and asset["sdk_inputs"] != [control["sha256"]]:
            raise ValueError("Runtime SDK inputs differ from the handoff")
        with checked_path(directory, asset).open("rb") as executable:
            header = executable.read(20)
        # ELF64, little endian; e_machine identifies the target architecture.
        _, _, machine = RUNTIME_TARGETS[platform]
        if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != machine.to_bytes(2, "little"):
            raise ValueError(f"The Runtime for {platform} must be a matching ELF")
    return runtime_manifest


def release_records(proof, attestation, checkout, directory):
    runtime_manifest = verify_handoff(proof, checkout, directory)
    if "linux-aarch64" not in proof["runtime"]:
        raise ValueError("Release records require an AArch64 Runtime")

    def record(asset, commit, version, contract, platform, sdk_inputs):
        return {
            "repository": REPOSITORY,
            "source_commit": commit,
            "version": version,
            "evidence_sha256": attestation,
            "contract_version": contract,
            "sha256": asset["sha256"],
            "platform": platform,
            "sdk_inputs": sdk_inputs,
        }

    task = proof["archives"]["task_api"]
    skill = proof["archives"]["skill_sdk"]
    control = proof["robot_control"]["sdk"]
    runtime = proof["runtime"]["linux-aarch64"]
    task_contract = f'task-api-v{task["contract_version"]}'
    return {
        "schema_version": 2,
        "records": [
            record(task, task["source_commit"], task["version"], task_contract, None, []),
            record(skill, skill["source_commit"], skill["version"],
                   f'skill-execution-api-v{skill["contract_version"]}', None, [task["sha256"]]),
            record(runtime, proof["source_commit"], runtime_manifest["package"]["version"],
                   task_contract, "linux-aarch64", [control["sha256"]]),
        ],
    }


def encoded(data):
    return (json.dumps(data, indent=2) + "\n").encode()


def reuse_sdk_pair(receipt, expected_sha256, checkout, source, packages):
    raw = receipt.read_bytes()
    if sha256(raw).hexdigest() != expected_sha256:
        raise ValueError("The prior SDK record differs from the selected digest")
    prior = json.loads(raw)
    if prior["state"] != "protected-main" or prior.get("repository", REPOSITORY) != REPOSITORY:
        raise ValueError("Reused public SDKs require a protected public Skill source")
    verify_source(checkout, prior["source_commit"], prior["source_tree"])
    sdk_source = verify_public_sdk_pair(prior, checkout, receipt.parent)
    unchanged_sdk_sources(checkout, sdk_source["source_commit"], source)
    archives = {}
    for role in ("task_api", "skill_sdk"):
        record = prior["archives"][role]
        archive = checked_path(receipt.parent, record)
        destination = packages / archive.name
        shutil.copyfile(archive, destination)
        archives[role] = record | {"path": destination.relative_to(packages.parent).as_posix()}
    return archives, sdk_source


def build_release(output, checkout, control_path, *, sdk_record=None, sdk_record_sha256=None,
                  linux_only=False, candidate=False):
    if Path(git(checkout, "rev-parse", "--show-toplevel")).resolve() != checkout.resolve():
        raise ValueError("Build the handoff from the root of its checkout")
    origin = git(checkout, "config", "--local", "--no-includes", "--get-all", "remote.origin.url")
    if origin not in {f"https://github.com/{REPOSITORY}", f"https://github.com/{REPOSITORY}.git",
                      f"git@github.com:{REPOSITORY}.git", f"ssh://git@github.com/{REPOSITORY}.git"}:
        raise ValueError("Build the handoff from the official public Skill repository")
    source = git(checkout, "rev-parse", "HEAD")
    tree = git(checkout, "rev-parse", "HEAD^{tree}")
    if git(checkout, "status", "--porcelain"):
        raise ValueError("Build the handoff from a clean checkout")
    if not candidate:
        git(checkout, "merge-base", "--is-ancestor", source, "refs/remotes/origin/main")
    if output.exists() or output.is_symlink():
        raise ValueError(f"Release output already exists: {output}")
    with tarfile.open(control_path, "r:gz") as control:
        revision = json.loads(package_member(control, ".cargo_vcs_info.json"))["git"]
    control_digest = digest(control_path)
    manifest = tomllib.loads((checkout / "runtime/Cargo.toml").read_text())
    dependency = manifest["dependencies"][SDK]
    pin = manifest["package"]["metadata"]["robot-control"]["source-commit"]
    if (control_path.name != f'{SDK}-{dependency["version"].removeprefix("=")}.crate'
            or Path(dependency["path"]).name != f"{SDK}-{control_digest}"
            or revision != {"sha1": pin}):
        raise ValueError("Robot Control archive differs from the pinned build input")

    targets = ({"linux-x86_64": RUNTIME_TARGETS["linux-x86_64"]}
               if linux_only else RUNTIME_TARGETS)
    with TemporaryDirectory(prefix=".skill-release-", dir=output.parent) as working:
        work = Path(working)
        stage = work / "release"
        packages = stage / "packages"
        inputs = stage / "inputs"
        packages.mkdir(parents=True)
        inputs.mkdir()
        target = work / "target"
        env = os.environ | {"CARGO_TARGET_DIR": str(target), "ONBOARD_SDK_DIR": str(control_path.resolve().parent)}
        sdk_source = None
        if sdk_record is None:
            subprocess.run(["ci/package_sdks.sh"], cwd=checkout, env=env, check=True)

            def package(name):
                archive, = (target / "package").glob(f"{name}-*.crate")
                return Path(shutil.copyfile(archive, packages / archive.name))

            task = public_sdk(stage, package(TASK), TASK, source)
            skill = public_sdk(stage, package(SKILL), SKILL, source, task)
            archives = {"task_api": task, "skill_sdk": skill}
        else:
            archives, sdk_source = reuse_sdk_pair(
                sdk_record, sdk_record_sha256, checkout, source, packages,
            )
        for triple, _, _ in targets.values():
            arguments = ["--target", triple] if triple else []
            subprocess.run(["ci/build_runtime.sh", *arguments], cwd=checkout, env=env, check=True)
        if git(checkout, "status", "--porcelain") or git(checkout, "rev-parse", "HEAD") != source:
            raise ValueError("The Skill source changed during the build")

        runtimes = {}
        for platform, (triple, directory_name, _) in targets.items():
            runtime = stage / directory_name / RUNTIME
            runtime.parent.mkdir()
            shutil.copy2(target / triple / "release" / RUNTIME, runtime)
            runtimes[platform] = {
                "path": runtime.relative_to(stage).as_posix(), "sha256": digest(runtime),
                "sdk_inputs": [control_digest],
            }
        control = inputs / control_path.name
        shutil.copyfile(control_path, control)
        profile = version_number(git(checkout, "show", f"{source}:runtime/src/profile-version"))
        proof = {
            "state": "candidate" if candidate else "protected-main",
            "repository": REPOSITORY,
            "source_commit": source,
            "source_tree": tree,
            "archives": archives,
            "task_api_version": archives["task_api"]["contract_version"],
            "managed_profile_schema_version": profile,
            "runtime": runtimes,
            "runtime_lock_sha256": digest(checkout / "runtime/Cargo.lock"),
            "robot_control": {"sdk": {
                "path": control.relative_to(stage).as_posix(),
                "sha256": control_digest,
                "source_commit": revision["sha1"],
            }},
        }
        if sdk_source is not None:
            proof["public_sdk_source"] = sdk_source
        handoff = stage / "handoff.json"
        handoff.write_bytes(encoded(proof))
        if linux_only or candidate:
            verify_handoff(proof, checkout, stage, allow_candidate=candidate)
        else:
            (stage / "release-records.json").write_bytes(encoded(records(handoff, checkout)))
        files = sorted(path for path in stage.rglob("*") if path.is_file())
        (stage / "SHA256SUMS").write_text("".join(
            f"{digest(path)}  {path.relative_to(stage)}\n" for path in files
        ))
        if output.exists() or output.is_symlink():
            raise ValueError(f"Release output already exists: {output}")
        stage.rename(output)


if __name__ == "__main__":
    parser = ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("handoff", nargs="?", type=Path)
    mode.add_argument("--build-release", metavar="DIRECTORY", type=Path)
    parser.add_argument("--checkout", type=Path, default=ROOT)
    parser.add_argument("--control-sdk", type=Path)
    parser.add_argument("--reuse-sdk-record", type=Path)
    parser.add_argument("--reuse-sdk-record-sha256")
    parser.add_argument("--linux-x86-64-only", action="store_true")
    parser.add_argument("--candidate", action="store_true")
    args = parser.parse_args()
    if (args.reuse_sdk_record is None) != (args.reuse_sdk_record_sha256 is None):
        parser.error("--reuse-sdk-record and --reuse-sdk-record-sha256 must be supplied together")
    if args.build_release is not None:
        if args.control_sdk is None:
            parser.error("--build-release requires --control-sdk")
        build_release(
            args.build_release.resolve(), args.checkout.resolve(), args.control_sdk.resolve(),
            sdk_record=args.reuse_sdk_record.resolve() if args.reuse_sdk_record else None,
            sdk_record_sha256=args.reuse_sdk_record_sha256, linux_only=args.linux_x86_64_only,
            candidate=args.candidate,
        )
    elif args.control_sdk is not None or args.reuse_sdk_record is not None or args.linux_x86_64_only or args.candidate:
        parser.error("Release build options apply only to --build-release")
    else:
        print(json.dumps(records(args.handoff, args.checkout), indent=2))
