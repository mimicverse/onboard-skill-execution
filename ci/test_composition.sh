#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

# ci/check.sh prepares the locked Runtime inputs before this phase.
cd "$(dirname "$0")/.."
evidence=${1:-}
if [[ -n "$evidence" ]]; then
    mkdir -p "$evidence"
    evidence=$(realpath "$evidence")
fi
stage=$(mktemp -d "${TMPDIR:-/tmp}/skill-execution.XXXXXX")
host=
probe=
s2=
cleanup() {
    if [[ -n "$host" ]]; then
        kill -KILL "$host" 2>/dev/null || true
        wait "$host" 2>/dev/null || true
    fi
    if [[ -n "$probe" ]]; then
        kill "$probe" 2>/dev/null || true
        wait "$probe" 2>/dev/null || true
    fi
    if [[ -n "$s2" ]]; then
        kill "$s2" 2>/dev/null || true
        wait "$s2" 2>/dev/null || true
    fi
    rm -rf -- "$stage"
}
trap cleanup EXIT
profile=release
fixture_target="$stage/target"
CARGO_TARGET_DIR="$stage/package-target" ci/package_sdks.sh --allow-dirty
# shellcheck source=runtime_build_env.sh
source ci/runtime_build_env.sh
build_release --manifest-path runtime/Cargo.toml --bin onboard-skill-execution-runtime
build_release --manifest-path fixtures/read-only-host/Cargo.toml --bin read-only-fixture-host
target=$(cargo metadata --manifest-path runtime/Cargo.toml --offline --locked --format-version 1 --no-deps | python3 -B -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
cargo_cache=$(realpath "${CARGO_HOME:-$HOME/.cargo}")
sdk_version=$(cargo metadata --manifest-path Cargo.toml --offline --locked --format-version 1 --no-deps | python3 -B -c 'import json,sys; pkgs=json.load(sys.stdin)["packages"]; print(next(p["version"] for p in pkgs if p["name"]=="onboard-skill-execution-sdk"))')
sdk_package="$stage/package-target/package/onboard-skill-execution-sdk-$sdk_version.crate"
task_package="$stage/package-target/package/onboard-task-api-$sdk_version.crate"
mkdir -p "$stage/consumer"/{sdk,task-api}
consumers=fixtures/sdk-consumers
cp "$consumers/workspace.Cargo.toml.in" "$stage/consumer/Cargo.toml"
cp -R "$consumers/"{Cargo.lock,client,skill} "$stage/consumer/"
tar -xzf "$sdk_package" --strip-components=1 -C "$stage/consumer/sdk"
tar -xzf "$task_package" --strip-components=1 -C "$stage/consumer/task-api"
cp rust-toolchain.toml "$stage/consumer/"
(
    cd "$stage/consumer"
    export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$cargo_cache=/cargo"
    cargo clippy --offline --locked -p observation-skill-fixture \
        --target wasm32-unknown-unknown --lib --target-dir "$fixture_target" -- -D warnings
    cargo clippy --offline --locked -p skill-execution-client-fixture \
        --all-targets --target-dir "$fixture_target" -- -D warnings
    cargo build --offline --locked --release -p observation-skill-fixture \
        --target wasm32-unknown-unknown --target-dir "$fixture_target"
    cargo tree --offline --locked -p observation-skill-fixture \
        --target wasm32-unknown-unknown > "$stage/wasm-lock-tree.log"
    cargo build --offline --locked --release -p skill-execution-client-fixture \
        --target-dir "$fixture_target"
)
if grep -Eq 'thiserror|rustix' "$stage/wasm-lock-tree.log"; then
    echo "The packaged Wasm skill unexpectedly uses Unix client dependencies" >&2
    exit 1
fi
artifact="$fixture_target/wasm32-unknown-unknown/$profile/observation_skill_fixture.wasm"
client="$fixture_target/$profile/skill-execution-client-fixture"
example="$target/$profile/read-only-fixture-host"
runtime="$target/$profile/onboard-skill-execution-runtime"

mkdir -p "$stage/task-install/task-api"
tar -xzf "$task_package" --strip-components=1 -C "$stage/task-install/task-api"
cp -R "$consumers/task-api-client" "$stage/task-install/client"
mv "$stage/task-install/client/Cargo.toml.in" "$stage/task-install/client/Cargo.toml"
cp rust-toolchain.toml "$stage/task-install/"
task_consumer="$stage/task-install/client/Cargo.toml"
cargo tree --manifest-path "$task_consumer" --offline --locked > "$stage/task-api-lock-tree.log"
if grep -Eq 'onboard-skill-execution-sdk|onboard-skill-execution-runtime' "$stage/task-api-lock-tree.log"; then
    echo "The standalone Task API unexpectedly installs the full SDK or runtime" >&2
    exit 1
fi
tar -tzf "$task_package" > "$stage/task-api-package-files.log"
cargo clippy --manifest-path "$task_consumer" --offline --locked --all-targets --target-dir "$stage/task-target" -- -D warnings
cargo build --manifest-path "$task_consumer" --offline --locked --release --target-dir "$stage/task-target"
task_client="$stage/task-target/release/task-api-client-fixture"

start_host() {
    local label=$1 run_dir=$2 reading=$3 host_mode=${4:-} boundary=${5:-}
    local -a launch=("$example")
    if [[ -n "$boundary" ]]; then
        launch=(env LD_PRELOAD="$stage/transaction_gate.so"
            SKILL_FIXTURE_STOP_BOUNDARY="$boundary"
            SKILL_FIXTURE_STOP_ARM="$run_dir/stop.arm"
            SKILL_FIXTURE_STOP_HIT="$run_dir/stop.hit"
            SKILL_FIXTURE_STOP_WAL="$run_dir/state.sqlite3-wal"
            "$example")
    fi
    "${launch[@]}" "$artifact" "$run_dir" "$reading" "$host_mode" >"$stage/$label.host.log" 2>&1 &
    host=$!
    for ((attempt = 0; attempt < 100; attempt++)); do
        [[ -S "$run_dir/runtime.sock" ]] && return
        if ! kill -0 "$host" 2>/dev/null; then
            break
        fi
        sleep 0.02
    done
    cat "$stage/$label.host.log" >&2
    return 1
}

run_client() {
    local label=$1 run_dir=$2 reading=$3 client_mode=${4:-}
    "$client" "$run_dir/runtime.sock" "$reading" "$client_mode" | tee "$stage/$label.client.log"
}

stop_host() {
    kill "$@" "$host"
    wait "$host" 2>/dev/null || true
    host=
}

run() {
    local label=$1 reading=$2 host_mode=${3:-} client_mode=${4:-}
    local run_dir="$stage/$label"
    mkdir "$run_dir"
    start_host "$label" "$run_dir" "$reading" "$host_mode"
    run_client "$label" "$run_dir" "$reading" "$client_mode"
    stop_host
}

run first 42
python3 -B ci/managed.py "$example" "$client" "$artifact" "$stage/first" "$stage" "$runtime" | tee "$stage/managed.log"
if [[ ${SKILL_SYSTEMD_CHECK:-} == 1 ]]; then
    python3 -B ci/managed_systemd.py "$example" "$client" "$artifact" "$stage/first" "$stage" | tee "$stage/managed-systemd.log"
fi
run alternate 73
run refuted 42 '' refuted
run walk-target 42 walk-target walk-target
run cancellation 42 hold-source cancel-in-flight
for scenario in arrives cancel timeout mismatch expired-sample; do
    run "delayed-evidence-$scenario" 42 delayed-evidence "delayed-evidence-$scenario"
done
run application 42 '' compose-application
run executor 42 hold-source compose-executor
run amend-future-application 42 hold-source amend-future-application
run amend-future-executor 42 hold-source amend-future-executor
run amend-current 42 hold-source amend-current
run prior-application 42 use-prior-result prior-application
run prior-executor 42 use-prior-result prior-executor
run prior-expiry 42 use-prior-result prior-expiry
run withdrawal 42 hold-source withdraw
run choice-delegator 42 choice-delegator choice-delegator
run choice-expired-query 42 choice-delegator choice-expired-query
run choice-advancer 42 choice-hold-after choice-advancer
run choice-executor 42 choice-advancer choice-executor
run choice-after-amendment 42 choice-advancer choice-after-amendment
run local-decision-revision 42 decision-hold local-decision-revision
task_dir="$stage/task-api"
mkdir "$task_dir"
start_host task-api-before "$task_dir" 42 task-api
"$task_client" "$task_dir/runtime.sock" "$task_dir/original.pb" | tee "$stage/task-api-before.client.log"
stop_host
unlink "$task_dir/runtime.sock"
start_host task-api-after "$task_dir" 42 task-api
"$task_client" "$task_dir/runtime.sock" "$task_dir/original.pb" | tee "$stage/task-api-after.client.log"
stop_host
run_s2() {
    local scenario=$1 client_mode=$2 label="s2-$1" run_dir="$stage/s2-$1"
    mkdir "$run_dir"
    start_host "$label" "$run_dir" 42 s2
    node fixtures/s2/runtime-fixture.mjs "$S2_HOST_ARTIFACT" "$run_dir" "$scenario" >"$stage/$label.node.log" 2>&1 &
    s2=$!
    for ((attempt = 0; attempt < 100; attempt++)); do
        if [[ -S "$run_dir/s2.sock" ]]; then break; fi
        if ! kill -0 "$s2" 2>/dev/null; then break; fi
        sleep 0.02
    done
    if [[ ! -S "$run_dir/s2.sock" ]] || ! run_client "$label" "$run_dir" 42 "$client_mode"; then
        cat "$stage/$label.node.log" >&2
        return 1
    fi
    if [[ "$scenario" != unload ]]; then kill "$s2"; fi
    wait "$s2"
    s2=
    stop_host
}
if [[ -n "${S2_HOST_ARTIFACT:-}" ]]; then
    run_s2 complete choice-executor
    run_s2 clarify s2-clarification
    run_s2 withdraw s2-withdraw
    run_s2 unload s2-unload
elif [[ ${CI:-} == true ]]; then
    echo "S2_HOST_ARTIFACT is required when CI=true to verify all 4 S2 scenarios" >&2
    exit 1
else
    echo "WARNING: S2_HOST_ARTIFACT is unset; skipping 4 S2 composition scenarios (complete, clarify, withdraw, unload)" >&2
fi
mkdir "$stage/restart"
start_host before-restart "$stage/restart" 42 hold-source
run_client before-restart "$stage/restart" 42 before-restart
stop_host -KILL
unlink "$stage/restart/runtime.sock"
start_host after-restart "$stage/restart" 42
run_client after-restart "$stage/restart" 42 after-restart
stop_host

cc -Wall -Wextra -Werror -fPIC -shared fixtures/faults/transaction_gate.c -ldl -o "$stage/transaction_gate.so"
stop_at_transaction_boundary() {
    local operation=$1 boundary=$2
    local label="$operation-$boundary"
    local run_dir="$stage/$label"
    mkdir "$run_dir"
    start_host "$label" "$run_dir" 42 choice-hold-after "$boundary"
    "$client" "$run_dir/runtime.sock" 42 "stop-during-$operation" >"$stage/$label.request.log" 2>&1 &
    probe=$!
    local state=
    for ((attempt = 0; attempt < 200; attempt++)); do
        state=$(ps -o stat= -p "$host") || break
        if [[ -f "$run_dir/stop.hit" && "$state" == *T* ]]; then
            break
        fi
        if ! kill -0 "$probe" 2>/dev/null; then
            break
        fi
        sleep 0.02
    done
    if [[ ! -f "$run_dir/stop.hit" || "$state" != *T* ]]; then
        cat "$stage/$label.host.log" "$stage/$label.request.log" >&2
        echo "Fixture did not reach the $boundary stop" >&2
        return 1
    fi
    printf 'Host stopped at %s with state %s\n' "$boundary" "$state" | tee "$stage/$label.boundary.log"
    stop_host -KILL
    wait "$probe"
    probe=
    cat "$stage/$label.request.log"
    unlink "$run_dir/runtime.sock"
    start_host "$label-recovered" "$run_dir" 42 choice-hold-after
    run_client "$label-recovered" "$run_dir" 42 "recover-$label"
    stop_host
}
stop_at_transaction_boundary start before-commit
stop_at_transaction_boundary start after-commit
stop_at_transaction_boundary revision before-commit
stop_at_transaction_boundary revision after-commit

reject() {
    local fault=$1 expected=$2
    if "$example" "$artifact" "$stage/$fault" 42 "$fault" >"$stage/$fault.log" 2>&1; then
        echo "Fixture with $fault unexpectedly started" >&2
        return 1
    fi
    if ! grep -F -- "$expected" "$stage/$fault.log"; then
        cat "$stage/$fault.log" >&2
        return 1
    fi
    [[ ! -e "$stage/$fault/runtime.sock" && ! -e "$stage/$fault/state.sqlite3" ]]
}
reject report-digest 'release input size or digest mismatch'
reject entry-digest 'verification report does not qualify the selected entry'
reject load-abi 'unsupported skill load ABI'
reject target-abi 'unsupported skill load ABI'

(
    cd "$stage/first"
    sha256sum library.pb verification.pb verification-evidence.bin
)
sha256sum "$task_package" "$sdk_package" "$artifact"
if [[ -n "$evidence" ]]; then
    cp "$task_package" "$sdk_package" "$artifact" "$stage/first/"*.pb "$stage/first/verification-evidence.bin" "$stage/"*.log "$evidence/"
    cp "$stage/task-install/client/Cargo.lock" "$evidence/task-api-consumer.Cargo.lock"
    for label in choice-delegator choice-advancer; do
        mkdir -p "$evidence/$label"
        cp "$stage/$label/"*.pb "$stage/$label/verification-evidence.bin" "$evidence/$label/"
    done
    install -m 0755 "$example" "$evidence/read-only-fixture-host"
    install -m 0755 "$runtime" "$evidence/onboard-skill-execution-runtime"
    (
        cd "$evidence"
        sha256sum ./*.crate ./*.wasm ./*.pb ./verification-evidence.bin \
            ./read-only-fixture-host ./onboard-skill-execution-runtime \
            ./choice-delegator/*.pb ./choice-delegator/verification-evidence.bin \
            ./choice-advancer/*.pb ./choice-advancer/verification-evidence.bin > SHA256SUMS
    )
fi
