#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Prepare the Runtime workspace inputs for Cargo."""

from fcntl import LOCK_EX, flock
from hashlib import sha256
from io import BytesIO
import json
import os
from pathlib import Path
import shutil
import tarfile
from tempfile import TemporaryDirectory
import tomllib

SDK = "onboard-robot-control-sdk"


def check_source(package, revision):
    identity = json.loads((package / ".cargo_vcs_info.json").read_text())["git"]
    if identity["sha1"] != revision or identity.get("dirty"):
        raise ValueError(f"Wrong source revision in {package.name}")


def package_files(package):
    return {
        file.relative_to(package): None if file.is_symlink() else file.read_bytes()
        for file in package.rglob("*")
        if file.is_file() or file.is_symlink()
    }


def build_input(member, destination):
    # If a cached source directory needs repair, Cargo must see the repair.
    return tarfile.data_filter(member, destination).replace(mtime=None)


def install(prepared, target):
    if not target.is_dir() or target.is_symlink() or package_files(target) != package_files(prepared):
        if target.is_symlink() or target.is_file():
            target.unlink()
        elif target.is_dir():
            shutil.rmtree(target)
        prepared.rename(target)


def prepare_public_sdk(root, stage, target):
    workspace = stage / target.name
    workspace.mkdir()
    shutil.copy(root / "Cargo.toml", workspace)
    for package in ("task-api", "sdk"):
        shutil.copytree(
            root / package, workspace / package,
            ignore=shutil.ignore_patterns("target"), copy_function=shutil.copy,
        )
    install(workspace, target)


def prepare(root):
    manifest = root / "runtime/Cargo.toml"
    config = tomllib.loads(manifest.read_text())
    pin = config["package"]["metadata"]["robot-control"]
    dependency = config["dependencies"][SDK]
    inputs = manifest.parent / "target/inputs"
    target = (manifest.parent / dependency["path"]).resolve()
    sdk_path = (manifest.parent / config["dependencies"]["onboard-skill-execution-sdk"]["path"]).resolve()
    sdk_workspace = sdk_path.parent
    if sdk_path.name != "sdk" or sdk_workspace.parent != inputs:
        raise ValueError("The public SDK workspace must be prepared within the Runtime workspace")
    package = f'{SDK}-{dependency["version"].removeprefix("=")}'
    prefix = f"{SDK}-"
    if target.parent != inputs or not target.name.startswith(prefix):
        raise ValueError("Robot Control SDK must use its digest in the prepared package path")
    location = os.environ.get("ONBOARD_SDK_DIR")
    if not location or not Path(location).is_absolute():
        raise ValueError("Set ONBOARD_SDK_DIR to the absolute path of the release SDK directory")
    path = Path(location) / f"{package}.crate"
    data = path.read_bytes()
    digest = sha256(data).hexdigest()
    if digest != target.name.removeprefix(prefix):
        raise ValueError(f"Robot Control SDK digest mismatch: {digest}")
    revision = pin["source-commit"]
    target.parent.mkdir(parents=True, exist_ok=True)
    with (target.parent / ".prepare.lock").open("a") as lock:
        flock(lock, LOCK_EX)
        with TemporaryDirectory(dir=target.parent) as directory:
            stage = Path(directory)
            with tarfile.open(fileobj=BytesIO(data), mode="r:gz") as archive:
                members = archive.getmembers()
                if any(
                    not (m.isfile() or m.isdir())
                    or Path(m.name).parts[:1] != (package,)
                    or ".." in Path(m.name).parts
                    for m in members
                ):
                    raise ValueError(f"Unexpected archive member in {package}.crate")
                archive.extractall(stage, members=members, filter=build_input)
            unpacked = stage / package
            check_source(unpacked, revision)
            install(unpacked, target)
            # Cargo hashes absolute identities for path packages outside its workspace.
            prepare_public_sdk(root, stage, sdk_workspace)
    print(f"Verified {SDK} {revision} sha256={digest}", flush=True)
    return path, target, revision


if __name__ == "__main__":
    prepare(Path(__file__).resolve().parents[1])
