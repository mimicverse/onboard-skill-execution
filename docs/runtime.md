<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# Skill Execution developer reference

The Task API identifies a goal and its revisions. The Skill Execution SDK identifies each execution, its target and its report. The runtime records task admission and execution state locally. Robot Control retains the authoritative device receipt, which the runtime can query by the original request ID. Run the examples from the repository root.

## Read-only execution

1. Call `Client::preflight` for the host clock, admission window and query policy. Window timestamps are milliseconds on the named boot clock.
2. Save the request and call `Client::submit_task`. After acceptance, call `Client::discover` with the task and expected library release.
3. Pass the returned entry, binding, revision and window to `Client::start`. Query the execution by its ID or original request. Query the task by its task ID or original submission.

Give each operation a unique ID within its scope. If the connection times out, keep the original ID, request bytes and deadline. The stable query envelope accepts that ID across operation protocol versions. Other queries require the current version. After a reboot, Skill Runtime checks the ledger and returns `PendingReconciliation` if the outcome is still unknown.

A read-only guest exports `SkillProgram` and `EffectChecker` with `export_read_only_skill!` for `wasm32-unknown-unknown`. The program reads a fixed observation and typed target, then returns `ProgramOutput`. The checker compares the retained result with the evidence and returns `CheckedVerdict`. Before accepting requests, the runtime verifies the library, contract, report, artifact and guest ABI.

Admission records the request, execution and capacity claim together. A worker takes committed work from the ledger. The final transaction records the report, sampled evidence and task outcome. If a provider returns `PendingObservation`, its one-shot delivery callback can wake the original revision when the named sample arrives. Cancellation, deadline and evidence validity still apply.

## Consume the public SDK

From a clean Linux checkout with Rustup, Bash, and a native linker, build and
test both SDK archives with the toolchain pinned in `rust-toolchain.toml`:

```sh
cargo fetch --locked
cargo test --workspace --offline --locked
ci/package_sdks.sh
```

The archives used below are in `target/package/` (or
`$CARGO_TARGET_DIR/package/` if you set a target directory).

### Task API component

Use `onboard-task-api` to submit, amend or withdraw a task, answer a choice or read the outcome. It includes the Unix socket client, request and query types, identities, deadlines and failure codes.

`Client::new` gives each exchange a total I/O budget. Use `Client::new_until` to share an existing `Instant` deadline across connect, write and read. After a timeout, look up the original request.

After verifying the archive SHA-256, unpack it into the consuming workspace.

```sh
mkdir -p vendor/onboard-task-api
tar -xzf /path/to/onboard-task-api-0.1.0.crate \
  --strip-components=1 -C vendor/onboard-task-api
```

```toml
[dependencies]
onboard-task-api = { version = "=0.1.0", path = "vendor/onboard-task-api" }
```

Use `onboard_task_api::client::Client::new` with the assembly-provided socket and timeout. Commit the consumer's Cargo lockfile. The formal check builds a client in a separate workspace from this archive and exercises the compatible protocol, an executor-driven task, and original operation dispositions after restart.

### Full Skill Execution SDK

Install `onboard-skill-execution-sdk` and its matching `onboard-task-api` package to drive individual executions, consume reports, or author a skill. The full SDK exposes the shared Task bindings and extends the same local client with Skill Execution calls.

Use the Skill SDK and Task API archives from the same build. If you received
them as artifacts, verify their SHA-256 checksums against the accompanying
build record or checksum list. Unpack the Task API as shown above, then unpack
the Skill SDK into the same consuming workspace.

```sh
mkdir -p vendor/onboard-skill-execution-sdk
tar -xzf /path/to/onboard-skill-execution-sdk-0.1.0.crate \
  --strip-components=1 -C vendor/onboard-skill-execution-sdk
```

Reference that directory in the consuming crate and commit its own Cargo lockfile.

```toml
[dependencies]
onboard-skill-execution-sdk = { version = "=0.1.0", path = "vendor/onboard-skill-execution-sdk" }

[patch.crates-io]
onboard-task-api = { path = "vendor/onboard-task-api" }
```

Use `Client::new` with the assembly-provided socket and timeout. The current Task API exposes preflight, submission, amendment (including withdrawal), answers to retained skill choices, task query, and original task-operation query. It supports application-driven single-execution delegation and both advancement modes for configured methods. Reports carry the original skill result and the independent effect verdict. Only an Established verdict qualifies a result slot as evidence of the corresponding effect.

### Walk target

Use `Value { scalar: Some(Scalar::WalkTarget(target)) }` for a planar velocity
with signed 32-bit forward and lateral values in mm/s and yaw in mrad/s.
Chassis axes are forward, left, and right-hand yaw about the up axis. Declare
`WalkTarget::type_ref()` in the Skill Contract. The same value crosses the
Task API, Discover, Start, revision, and Wasm boundaries. Managed method
configuration uses an object with `forward_mm_per_s`, `lateral_mm_per_s`, and
`yaw_mrad_per_s`. Each field is required. Install the matching Task API and full
SDK for methods using this target.

The read-only verification slice sends this target through the public SDK
to a qualified Wasm fixture and checks the original execution and report.
Device dispatch still requires a qualified device scope and the Robot Control
plan contract.

## Run the component checks

On Linux, install Rustup, Bash, Python 3.12 or later, a C compiler, and a native
linker. Run the SDK, Wasm, and Runtime checks from the repository root. Once
the toolchain and Wasm target are installed, `--fetch` can download the locked
Cargo dependencies. The remaining checks build from the local cache.

```sh
rustup target add wasm32-unknown-unknown
ci/check.sh --fetch
```

With the locked packages already available, run `ci/check.sh` without `--fetch`.
The check prepares the Runtime inputs once and packages the public SDKs
separately for their out-of-tree consumers. CI also builds the [S2 Host](#s2-host)
and sets `S2_HOST_ARTIFACT` to run its four decision scenarios.

`ci/test_composition.sh` uses `ci/package_sdks.sh` to package both public SDKs. It stages the manifests and consumers from `fixtures/sdk-consumers/` in separate workspaces for the full SDK and the standalone Task API. An out-of-tree client and skill use the full SDK. The fixture verifier tests the compiled Wasm callbacks and binds the resulting evidence to its test Library Release. The SDK client exercises the same Unix socket API used by applications. It checks the report and original-number queries, request replay and conflicts, protocol version handling, two injected sensor readings, early and in-flight cancellation, restart before and after Start and Revise commits, concurrent or repeated choice answers, and startup rejection for incompatible ABI or mismatching verification evidence.

Pass a directory to `ci/check.sh` to retain the SDK archives, compiled skill, verified test releases, matching native reference-runtime fixture host, checksums, and logs. The Linux fault fixture stops the host before its armed WAL write or before its committed reply is sent. The SDK caller exercises recovery with the retained original request.

The fixture host remaps checkout and registry paths. To compare builds, use the same locked toolchain and native tools in both directories.

## Online task composition

The assembly registers each multi-step method with an ordered list of verified entries, bindings and permitted targets. Submission fixes the targets, method version and who advances the task. In application-driven mode, the client starts each eligible step. In executor-driven mode, TaskExecutor starts it and the client follows the task ID. Walks and posture transitions need a registered, versioned method even when they have only one step.

| Verification purpose | Permitted use |
| --- | --- |
| `ColdValidation` | Inspect the entry and run preflight. |
| `QualifiedEffect` | Execute through the approved method and binding. |
| `BoundedSimulationExecution` | Execute the approved standalone method with its fixed initial target in a dedicated Linux x86-64 simulation profile. The launcher verifies the evidence and enables `bounded_simulation`; the runtime checks the method and report before loading providers. |

**Admission and deadlines.** Preflight uses `CLOCK_BOOTTIME` and `task_window_ms`. Once a task starts, its original deadline applies to execution and amendments. The runtime closes admissions if a commit exceeds the qualified `finalization_bound_ms`. It retains the original results and device settlement. Incomplete connections keep their I/O deadlines. When `max_api_connections` is reached, an excess connection closes before admission.

**Amend or withdraw.** An amendment advances the task revision while preserving its ID, principal, deadline and retention policy. Changing a future step keeps the active execution and its pending choice. Changing the current or an earlier step withdraws affected work and resumes at the first changed step. An active claim becomes reusable only after settlement.

If the Submit reply is lost, call `client.query_task(TaskQuery::Submission(original))` with the saved request ID to look up the task. To request withdrawal, call `client.withdraw_submission(original)`. A withdrawal recorded before admission returns `SubmissionWithdrawal::PreventedAdmission`. If admission has already occurred, the call returns `SubmissionWithdrawal::Task` with the stored record.

**Read results.** Terminal task queries use a consistent SQLite snapshot. Active queries apply pending deadlines before replying. An unresolved device action in the same boot keeps the original submission, Start and matching Revision queryable. Once settled, expired IDs return `Expired`. A dependent step may use a previous result only on the configured binding, with an `Established` verdict and valid evidence. The original report remains readable after its sample expires.

### Operator motion

1. Select the verified motion entry, Control binding and `manual_authorization_ms`. The method contract ID matches the entry ID. `check-config` reports `manual_motion` as `walk` or `transition`.
2. Submit the registered method and use Discover to obtain the step and operation window. For walking, the first Start opens one grant with the approved `WalkTarget`. Subsequent Starts have new request IDs and use the same binding. A zero-velocity command keeps the walk active on the same grant. Read body feedback to establish whether the robot is standing still. For a transition, one affirmative Start runs to the terminal transaction and the task remains active while it holds the resulting pose.
3. Use `query_device` on the first execution to read `locomotion_status` and `walk_control`. The latter gives inclusive forward and lateral limits in m/s and yaw in rad/s. An adopted velocity is the command the actor received. Read observations for the measured velocity. Query each update by its execution ID.
4. Call `Client::cancel_locomotion` on the first execution to cancel. If acquisition has started, the runtime reconciles it and records an explicit Cancel Release against the original grant. A cancellation before staging has operation number zero. A denied acquisition keeps its original receipt. In an eligible MuJoCo simulation, Control fences the original generation and verifies the reset before confirming return to the stand.
5. Query `query_cancel_release` with the original release number. `cancel_dispatched_by_owner` records dispatch. A Control `Pending` receipt confirms arrival. A reserved number alone may yield `PendingReconciliation`. Read the explicit cancellation and ordinary protection outcomes separately.

The original handback and Cancel receipts remain individually queryable.
When a first Cancel sent after owner settlement returns a same-generation
failed handback, the Runtime uses its existing device worker for one
continuation. The continuation starts within the original reply deadline
and receives its own bounded I/O exchange. It can stage only the first
explicit recovery Release. Query the execution to read its disposition.
A failed or unavailable continuation still requires an explicit recovery
request. A Runtime restart preserves the existing receipts. Starting
another Run requires a new submission.

### Execution revisions and choices

A skill contract can fix the choice authority, typed options, and minimum decision time. A skill that returns AwaitingChoice exposes a pending event with its fixed observation, designated responder, response deadline, and execution revision. The delegating principal uses `AnswerTaskChoice` for retained choices. The advancing principal uses `Revise` for delegated choices. The task and execution queries read the same event. Answer admission, target revision, and event consumption commit together.

Query an operation by its original request ID. The acceptance receipt identifies the admitted revision and consumed event. The execution query separately reports the effective revision and current state. A historical report can be queried by execution ID and revision. Cancelling or withdrawing the execution closes pending choices and preserves original operation dispositions.

## Local decision provider

An executor-driven method with a choice delegated to its advancer requires a decision provider. The assembly binds a local `LocalDecisionPort` or an `S2DecisionPort` to the method. The included `SelectPreferred` local provider chooses the method's preferred target from the authorized options in the frozen snapshot.

The provider runs outside the task and execution transaction. A selection refers to the chosen candidate and the sampled observation. TaskExecutor rechecks the task and execution revisions, choice, release, evidence freshness, and authorization before consuming the choice through the existing revision transaction.

## Robot Control execution

A verified library entry can declare `device_hold_and_enable` and a Boolean target. Onboard supplies the matching `ControlBinding`, mode, resources, and authenticated connection factory. An affirmative Start with established preparation evidence can request the bound `HoldAndEnable` operation. Robot Control decides whether to grant or adopt the request and whether the resources have been handed back.

The runtime records Acquire, Submit and Release separately from the preparation report. If Control never acknowledged the execution binding, an authorized query returns `NotAdmitted`. There is no device operation to reconcile. If the runtime staged and sent Acquire but lost the reply, the recorded request remains unconfirmed.

Use `Client::query_device` to retrieve the original receipts. Settled results come from the ledger. An unresolved operation or a grant awaiting handback can trigger a bounded lookup on an available worker. Each wait uses a fresh authenticated connection for the original execution. A single deadline bounds settlement. The handshake and reads leave time for the local reply. If the provider is busy or unavailable, the client may receive the last recorded receipts or reach its own deadline.

The runtime records observed adoption before waiting for handback. A later lookup can confirm an outstanding receipt even after execution ends. The final Release outcome stays fixed. A device revision requires confirmed adoption, and task success also requires confirmed handback. Cancellation or timeout closes ordinary dispatch while the original operation settles.

If the first Release returns `Closed { handed_back: false, .. }`, query the original execution with `Client::query_device`. For operator motion, use the execution that opened the grant. Read `handback_recovery_status` to decide what to do next.

| Status | Meaning |
| --- | --- |
| `WaitingForSettlement` | The original worker still has authority to settle the request. |
| `WaitingForControl` | Control has yet to establish closure of the original Acquire for this grant. |
| `Ready` | You can attempt recovery with `Client::recover_handback`. |

Before recording a separately numbered Release, Skill Runtime rechecks authority and reads the original Acquire on the authenticated Control session. For a failed explicit Cancel in the same generation, pass its recorded Release number to `Client::recover_handback_after(execution_id, failed_cancel_release)`. An authorized call can stage one new explicit Cancel after a recorded failure. If you lose the reply, reuse that failed number to look up or reconcile the same attempt. `Client::recover_handback` selects ordinary recovery or the first explicit Cancel retry.

The original `cancel_release` retains its own receipt. `cancel_recovery_release` identifies the selected retry, or the latest retry in a device query. Use `Client::query_cancel_release` with the Release number to read either one. A pending attempt settles only under its own number. Robot Control checks the original grant and generation and reports the outcome.

The original Submit remains queryable on the original boot while explicit cancellation needs recovery. Its existing retention deadline applies again once cancellation and all device obligations settle.

`Client::query_device(execution_id)` reads the first Release in `release` and
the follow-up number and receipt in `recovery_release`, including after a
Runtime restart. A missing follow-up receipt requires reconciliation. If the
original Acquire already confirms handback before a follow-up is registered,
the Runtime returns that confirmation directly. The execution result, plan
adoption and first Release remain separately queryable. A same-generation
success records Control's disposition. To attribute a physical stop to the
follow-up, use the provider's corresponding protection and device feedback.

For a fresh provider read, call `Client::query_control_receipts(execution_id)`
on the same authenticated Skill Execution socket. The caller needs the same
principal and binding permission as for `query_device`. Skill reads each
registered Acquire, Submit and Release by its original number under the
recorded execution binding. The result includes Control's actual replies,
including `NotFound`. A missing connection or incomplete read returns
`Unavailable`; a busy worker returns `CapacityUnavailable`. This read leaves
the saved receipts and device state unchanged. The ordinary history lookup
continues to work while Control is offline.


### Finite motion

A verified `device_walk_plan` entry uses a contract with one qualified
`WalkTarget`, a board period and the hold, motion and stop slot counts.
A verified `device_posture_transition` entry uses an affirmative Boolean
target. Both use the selected Control binding and a trusted motion provider.
The Runtime uses one grant, a distinct `HoldAndEnable` Submit and one finite
plan Submit. The regular execution worker remains available during the plan.
Both workers claim and settle work through the same execution store.

When the original Submit confirms normal completion with every slot adopted,
the Runtime sends the original Release on the authenticated Control connection.
It reads the original motion window and runs the skill and effect checker
before waiting for the Release reply, while the motion sample is still eligible.
If capture has yet to run, the Runtime can capture after receipt settlement
confirms the completed grid and same-generation handback, within the remaining
evidence and execution deadlines.

The Runtime publishes a measured effect report only after it confirms both
the completed grid and handback for the same grant and device generation.
Missing, unqualified or late evidence yields `Unknown`. Cancellation or expiry
closes ordinary callbacks and prevents late evidence from advancing the task.
Original Submit and Release receipts remain queryable.

### Submit a posture transition

Select the transition that matches the starting pose in the approved Skill Library and the installed Onboard profile.

| Direction | Task contract, verified entry and Control mode |
| --- | --- |
| Bipedal to Quadrupedal Transition | `bipedal_to_quadrupedal` |
| Quadrupedal to Bipedal Transition | `quadrupedal_to_bipedal` |

1. Select the matching `device_posture_transition` entry and verification
   report. Its contract declares a Boolean target and leaves `walk_plan`,
   `observation_type` and `choice` absent. The approved effect checker evaluates
   the measured `ProgramInput.terminal_posture` for that direction.
2. In the resolved Onboard Profile, select a direct one-step `task_methods`
   entry for the contract. The step names the verified `entry_id` and its
   `binding_id`, with `allowed_targets: [true]`. That binding selects the
   authenticated Control mode and resources and names the motion evidence
   source. Onboard qualifies the directional mode and its actual policy assets.
3. Run the installed Runtime's `check-config --config PATH` from the installation
   root. Start the configured Control and motion services, then start Skill with
   `serve --config PATH` using the same resolved profile.
4. Call `Client::preflight` and submit the configured contract and method
   version with `OrchestrationMode::ExecutorDriven`, `Guarantee::BestEffort`
   and one `Value { scalar: Some(Scalar::Boolean(true)) }`. Use the release and
   admission window from preflight and the object selected by the binding.
   Control determines the finite grid and drives the policy inputs for the
   selected mode.
5. Retain the original submission. Use `TaskQuery::Submission` to resolve an
   unconfirmed reply. After acceptance, use the Task ID or the same original
   submission to find the Execution ID. Use the full SDK's
   `Client::query_device` to check the original device receipts independently
   of the effect verdict.

The optional Robot Control integration check uses a separately supplied Linux
provider executable, its matching build record, and the exact HD1910 fixture
pinned in [the fixture manifest](../fixtures/control/assembly.Cargo.toml.in). The
runner checks the pinned fixture digest. Pass an output directory to
`ci/check.sh` to retain the Skill Wasm used by this check.

```sh
python3 -B ci/control.py /absolute/path/to/robot-control \
  /absolute/path/to/robot-control.build.json /absolute/path/to/hd1910_device.py \
  /absolute/path/to/observation_skill_fixture.wasm /absolute/path/to/new/evidence
```

Use the provider's Linux Robot Control executable and its build record. The
runner verifies the executable digest and the record's Robot Control SDK
against the same archive prepared for the Skill Runtime. The pinned HD1910
device fixture supplies the register model for an isolated PTY. Skill exercises
the public authenticated Control socket and records the original requests,
replies and device writes.

Set `CONTROL_TARGET` and the Cargo target linker to cross-build the Skill test
driver. Set `CONTROL_RUNNER` for the driver and `CONTROL_SERVICE_RUNNER` for the
provider executable when either requires an emulator.

## Build the Linux Runtime

Install Rustup, Bash, Python 3.12 or later, a C compiler, and a native linker.
Rustup selects the toolchain pinned in `rust-toolchain.toml`. From the source
root, prepare the bundled Robot Control SDK and fetch the dependencies locked
in `runtime/Cargo.lock` before running the offline build.

```sh
python3 -B ci/prepare.py
cargo fetch --locked --manifest-path runtime/Cargo.toml
ci/build_runtime.sh
./target/release/onboard-skill-execution-runtime --version
```

The native x86-64 build writes the Runtime to `target/release/`. Use
`CARGO_TARGET_DIR` to choose another output directory. The [S2 Host](#s2-host)
has its own build. To cross-build the Runtime for ARM64, add the Rust target
and replace the compiler path below with the installed ARM64 Linux toolchain.
The same compiler builds bundled SQLite and links the Runtime.

```sh
rustup target add aarch64-unknown-linux-gnu
aarch64_cc=/path/to/aarch64-linux-gnu-gcc
CC_aarch64_unknown_linux_gnu="$aarch64_cc" \
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$aarch64_cc" \
  ci/build_runtime.sh --target aarch64-unknown-linux-gnu
```

The build verifies the SDK archive under `inputs/` and prepares it alongside
the two public SDK source packages. Cargo uses their relative package paths
when deriving crate identities. The build normalizes checkout and Cargo
registry paths for both architectures.

### Two-architecture assembly handoff

Use an x86-64 Linux build host and a clean checkout of the approved commit
from protected `origin/main`. Set up the ARM64 Rust target and cross compiler
as shown above, and ensure the root and Runtime Cargo caches are populated.
Set `output` to a new directory under an existing parent. Pass the pinned
Robot Control SDK archive from the checkout.

```sh
CC_aarch64_unknown_linux_gnu="$aarch64_cc" \
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$aarch64_cc" \
  python3 -B ci/board_intake.py --build-release "$output" \
    --control-sdk inputs/onboard-robot-control-sdk-0.1.0.crate
```

Keep the output directory together. `handoff.json` identifies the two SDK archives and both runtime executables, `board-records.json` selects the ARM64 artifacts for assembly, and `SHA256SUMS` covers the outputs. Paths are relative to the handoff directory. Verify and reproduce the board records with `python3 -B ci/board_intake.py "$output/handoff.json"`.

## Check an installed profile

From the verified installation root, qualify the resolved profile before starting
the service:

```sh
onboard-skill-execution-runtime check-config --config PATH
```

### Interpreting the report

The JSON report binds the configuration bytes with `config_sha256`. Its
`control_skill_endpoint_requirements` is empty for a profile without device control.
Otherwise it reports the dedicated `socket_path` and the required `connections`
for the configured readback workers. Enabled device bindings also reserve an
execution and a settlement connection. Its `dispatch` array contains the
selected `run_binding`, `mode`, and `resources` for each enabled device
binding. A history-only endpoint reports an empty `dispatch` array. The
installer passes the selected dispatch and the service identity to Control
for authorization.
`control_skill_endpoint_offers` is empty. The check reads the installed assets
without opening providers, binding a listener, or opening the database.
The installation check and service startup verify the Library, reports and
artifacts for the enabled entries and compile each guest to check its executable
ABI.

Read `motion_qualification` to see which motions the installation admits. It gives the resolved `library` path and `library_sha256`. The two lists, `entries` and `task_methods`, are empty when no motion is enabled.

- Each entry names its `id`, verified `report` path and `bindings`. A binding gives the `binding_id`, runtime `evidence_source` and selected Control `dispatch`. Its `motion_basis` identifies the machine, reference frame, reference point, calibration version and lowercase calibration SHA-256. Skill Runtime checks measured windows against this basis.
- Each method identifies its `contract_id`, `version` and ordered steps. Each step gives its `entry_id`, `entry_sha256`, `binding_id` and validated `allowed_targets` in the managed profile’s JSON format. The method’s `decision` is `true` when a decision provider is configured and `null` otherwise.
- Each step’s `contract` gives the verified contract `id`, `version` and `sha256`, plus `role`, `applicable_scenario`, `predispatch_information` and `exit_condition`. The `target_type` has a `name`, `version`, `unit`, `reference_frame` and numeric Task API `ValueEncoding` (1 for Boolean, 2 for signed integer, 3 for Walk target).

Descriptions come from the checked Skill Library. Robot Control checks live entry conditions when the step runs. Paths inside the working directory are relative to it. Other paths are absolute. The installer uses the report alongside its locked evidence and the actual Control policy selection.

Its `s2_bridge_requirements` lists the distinct `socket_path`, `frame_bytes`
and verified Library `release_digest` combinations selected by S2 methods.
A profile without S2 methods reports an empty array.

Onboard uses the motion qualification report when creating or recovering a
policy replacement through `onboard policy deploy`.

## S2 Host

The Node.js host uses the Harness and Cordis sources pinned in
[harness.lock.json](../s2-host/harness.lock.json). Check out that exact commit in a
separate directory and use the Node.js version in
[package.json](../s2-host/package.json).

The bundle names source modules relative to the build's logical roots for Harness, host code, and locked npm dependencies. The build manifest records these module IDs, the source and dependency locks, and the output digests.

Install the Wasm target listed in [Run the component checks](#run-the-component-checks) before running the composition check.

```sh
ci/s2_host.sh /absolute/path/to/deepseek-harness /absolute/path/to/s2-artifact
S2_HOST_ARTIFACT=/absolute/path/to/s2-artifact ci/check.sh --fetch
```

Import `createS2Host` and `attachS2Service` from the artifact's `lib/host.mjs`. Pair the Runtime with the matching S2 Host for the private v2 decision socket. The bridge constructs the authorization attempt from the prompt and the fixed observation reference. The observation value is disclosed through the authorized read tool. Keep its adjacent package metadata and licenses with the bundle. The assembly supplies the selected release digest, Messages endpoint and model, credentials, clock and budgets. It binds the local socket in a directory restricted to the two service principals and supplies authorization and Recall callbacks. The matching Rust `S2DecisionPort` takes the socket path, pinned Memory asset revisions, and frame limit.

`ci/s2_host.sh` also writes a deterministic archive at `<artifact-directory>.tar.gz`. The Onboard handoff archive contains the directory `onboard-s2-host-0.1.0/` containing `lib/host.mjs`, `package.json`, `build.json`, and `licenses/`. Verify the archive against its pinned digest and keep the directory together when installing it. The Harness uses the package metadata at `../package.json` relative to the executable. The assembly supplies the trusted authority adapter as a separate input with its own identity and settings.

### Run the S2 Host as a service

For a managed process, set the service's `WorkingDirectory` to the installation
root and run `/absolute/path/to/s2-host/lib/host.mjs serve --config config/s2-host.json`
with the locked Node.js version on the service's PATH. Relative configuration
and module paths use the Host process's working directory. Set `Type=notify`,
`NotifyAccess=all`, and `RuntimeDirectoryPreserve=no`. Give S2 Host its own
RuntimeDirectory and restrict socket access to the trusted TaskExecutor and S2
Host identities. Keep the directory writable by its owning service. Readiness
`S2 Host is ready` follows profile and credential validation, adapter
initialization, and the listening socket. SIGTERM closes the listener and
aborts outstanding attempts before the adapter closes. The supervisor owns
the outer stop budget.

For a Host installed alongside the Runtime, run
`node /absolute/path/to/s2-host/lib/host.mjs check-config --config PATH` from
the service's working directory.
The report binds the exact profile bytes with `config_sha256` and returns the
configured bridge as `s2_bridge_offer` with `socket_path`, `frame_bytes` and
`release_digest`. It uses the same profile schema as `serve`. The offline check
does not access credentials, initialize the authority adapter, or bind a socket.
Onboard compares the local offer with the Runtime requirements and chooses the
common release digest from the approved Library asset.

| S2 profile key | Value |
| --- | --- |
| `schema_version` | `1` |
| `socket_path` | Absolute canonical path directly inside the service's RuntimeDirectory. |
| `release_digest` | Lowercase hexadecimal SHA-256 of the selected Skill Library Release. |
| `messages_endpoint`, `model`, `provider_user_id` | DeepSeek Messages URL ending in `/v1/messages`, model ID and authorized provider user ID. |
| `credential_file` | Absolute path to the authorized provider credential. |
| `max_tokens`, `context_window`, `idle_timeout_ms`, `max_attempts`, `max_requests`, `max_tool_calls`, `frame_bytes` | Positive limits selected by the assembly. The same bridge frame limit, including its newline, applies at the Runtime and Host, up to the private bridge contract maximum. |
| `authority_module` | Canonical path to a trusted ESM provider adapter. Relative paths resolve from the Host process's working directory and must remain within it. |
| `authority_settings` | Inline JSON value passed to the adapter's `createAuthority` function. |

The managed adapter exports `createAuthority(settings)` and returns `authorize(scope, signal)`, `recall(subject, request, signal)` and optionally `close()`. The subject identifies the attempt, task and revision, principal, release, object, capability, and fixed observation and Memory references. The disclosure scope includes that subject as `attempt`, the stage, destination, purpose, recipient, previously delivered Memory references, and the tool name and fixed reference for a tool stage. The Host passes this reference scope to the adapter and retains full data for the approved model and TaskExecutor paths.

TaskExecutor checks the original Choice before the adapter is called and again after it authorizes. Only a literal `true` authorizes a stage. Recall receives `{ reference }` and returns the authorized `{ asset, revision, value }`. The Host verifies the returned asset and revision and both callbacks honor the supplied AbortSignal. Use the Asset service's established read and disclosure bindings in the adapter.

Each attempt has its own Cordis scope, tools and provider session. The Host checks the current disclosure decision and TaskExecutor scope before sending a model request, invoking a tool, returning a tool result or handing back a suggestion. Observations carry their source, sample time and validity. Recall uses the asset and revision pinned in the attempt. TaskExecutor verifies that binding before it uses the candidate. Withdrawal, expiry or Host shutdown closes the affected requests.

The composition check starts the packaged Node host and reference Rust runtime, drives them through the public SDK, and verifies a model turn, a clarification, withdrawal and host unload against a deterministic Messages endpoint. A clarification leaves the execution choice open and sets a generic clarification status on the original task.

## Managed provider entry

Install the `onboard-skill-execution-runtime` executable as Onboard artifact
`skill-runtime`. Run it from the installation root with
`serve --config config/skill-runtime.json`. It loads the resolved profile and
uses `managed::Profile::serve_systemd` to own the Task API listener, subscribe
to SIGTERM, and report readiness. Set `Type=notify`,
`NotifyAccess=main`, one private `RuntimeDirectory`,
`RuntimeDirectoryPreserve=no`, and one persistent `StateDirectory`. Put the
configured socket directly inside RuntimeDirectory and use the canonical path
under StateDirectory for the database. The entry checks the database parent
and any existing SQLite files before opening the store. The service manager
releases the socket directory after an abnormal process exit.

The resolved provider file has `schema_version` 5 and the following settings.

| Key | Value |
| --- | --- |
| `socket_path`, `database_path` | Absolute Unix socket and SQLite paths. |
| `drain_timeout_ms` | Positive budget for waiting for admitted executions to settle. |
| `principals` | Map from Linux peer UID to `{ "principal": "...", "bindings": ["..."] }`. |
| `executor_principal` | Identity for the local task executor. |
| `limits` | Explicit Runtime limits, including `task_window_ms`, `retention_policy`, `retention_ms`, `max_settled_previous_boot_requests`, `finalization_bound_ms`, `io_timeout_ms`, `max_api_connections`, `artifact_bytes`, `guest_memory_bytes`, `guest_table_elements`, `guest_fuel`, `early_cancel_reserve`, `max_active_tasks` and `max_task_steps`. |
| `library` | Hexadecimal `sha256`, direct `manifest` path and the release-approved `entries`. Each entry has `id`, direct `artifact` and `verification` paths, and `bindings`. A binding supplies `id`, `generation`, `object`, `evidence_source` and `scope_version`. |
| `observation_sources` | Map keyed by the Library bindings' `evidence_source` IDs. The installed process requires an explicit map and checks the selected Library against it. |
| `task_methods` | Optional list of versioned methods selected for the active release. Each has `contract_id`, `version` and ordered `steps`, with an optional `decision`. |
| `robot_control.readback` | For device-enabled profiles, Onboard supplies positive `concurrency` and `reply_reserve_ms` alongside the Control socket and bindings. |

`artifact_bytes` bounds each local Library manifest, verification report, and Wasm artifact.
The verified Library defines the release identity. Each verified Skill Contract
defines the role projected into its public bindings. Only the approved entries in
the resolved profile are eligible for execution and Walk protection.

The selected Control Skill endpoint must support the explicit readback
concurrency plus two connections for the device execution and its settlement.
The Runtime dispatches an explicit lookup only to a waiting worker.
When the lookup needs a worker and all workers are occupied, the Runtime
returns `CapacityUnavailable`. Retry with the same execution ID. The local reply
reserve covers the ledger merge and response. The provider uses the same
request deadline with the reserve deducted. The reserve must be smaller than
`limits.io_timeout_ms`.

`max_settled_previous_boot_requests` is a positive count supplied by Onboard. It limits settled request dispositions from earlier Linux boots. The Runtime keeps the newest by durable generation and then original query deadline within that generation. While device reconciliation remains open, the original receipts needed to recover its task or execution are retained outside that count. A reclaimed original returns `PendingReconciliation`. Tasks, executions and device receipts remain in the existing ledger.

Each method step supplies `entry_id`, `binding_id`, a nonempty `allowed_targets` list of JSON booleans, signed 64-bit integers, or Walk Target objects, and optionally the preceding step's `previous_result` slot ID. Use `{"kind":"local"}` for deterministic preferred-candidate selection on the fixed snapshot. An S2 decision has `kind: "s2"`, an absolute `socket_path`, `memories` containing fixed `{ "asset": "...", "revision": "..." }` pairs, and `frame_bytes`. Start the configured S2 Host before task submission. Skill Runtime readiness covers local method validation and its own listener. Both decision ports use the existing Revision admission against the original choice.

Local and S2 decisions have separate workers when configured. Each worker considers choices in deadline order and runs one decision at a time. A waiting S2 request leaves the Local worker available.

### Connect observation sources

For `kind: "robot_control_joint"`, each source
specifies an absolute `socket_path`, the provider's `run_binding`, the
`axis` and `joint`, and a `field` of `torque_enabled` or `alarm`.
Set `value_type` to the Library's Boolean type using `name`, `version`,
`unit` and `reference_frame`. Set a positive `valid_for_ms` for the sample.
Robot Control must authorize the Skill process UID on the configured feedback
endpoint and reserve a reader for it. Start Robot Control before Skill.
Readiness confirms the stream identity, Library, store and Task API listener.
An idle stream has no sample until Robot Control publishes feedback. On a clean
disconnect, the Runtime invalidates the cached sample and tries to reconnect to
the configured endpoint within `limits.io_timeout_ms`. A replacement stream
must confirm its binding and clock, then provide fresh feedback. If recovery
fails or the stream is invalid, restore the endpoint and restart Skill to
establish a new subscription.

For a verified Walk or posture transition entry, use `kind: "walk_motion"` under its
`observation_sources` key. Supply the absolute `socket_path`, Linux
`provider_uid`, `machine`, `reference_frame`, `reference_point`,
`calibration_version`, and hexadecimal `calibration_sha256` of the installed
motion provider. The endpoint serves one `motion::MotionRequest` and
`motion::MotionReply` per Unix stream using the SDK's length-prefixed frames.
Authorize the installed Skill Runtime UID on that endpoint. Report the motion
basis of the capture and its original Run Binding, Skill binding, execution,
revision, grant, device generation and board-clock grid. An empty evidence
field declares that window unavailable.

For Walk, return `MotionEvidence::Walk` with the two forward-phase boundary
samples and the controlled stop samples after the declared settling interval.
Positions are signed millimeters along the activation's initial heading.
Speeds are planar magnitudes in millimeters per second at the selected
reference point.

For a posture transition, return `MotionEvidence::TerminalPosture` from the
last adopted slot of the original grid. Its board-clock sample time must fall
after the final slot starts and at or before its end. Include the corresponding
physical step, measured body height in meters relative to the configured ground
reference, and the body-frame unit gravity vector from that same step.

Skill checks the kernel peer UID and configured basis before validating
sample identity, coverage and freshness. Readiness validates the source
settings and local listener. The Runtime contacts the provider for an eligible
completed grid as described in [Finite motion](#finite-motion).

Use Onboard profile `config.assets` to resolve the Library manifest, Wasm and
verification reports to top-level path fields. The names used by the Library
selection refer to those fields. Relative asset paths must name canonical files
inside the installation root, which is the working directory set by Onboard.
The Runtime checks the Library and the selected files against the original
release and verification digests.

The adapter publishes readiness after recovering the Store and binding the
listener. Ordinary startup reports an open generation. An authorized Task API
preflight exposes the same generation.

### Prepare, activate and drain

During a release switch, the approved Onboard launcher uses
`serve --config PATH --prepare` while the activation is pending, including after
a restart. The process reports `READY=1` with admission still prepared.
Authorized clients can query retained operations. Task preflight returns
`Unavailable` and new work cannot be admitted. After committing the deployment's
activation, the supervisor sends `SIGUSR1` to the exact verified process and
confirms the generation through Task preflight. Use the process's pidfd to
avoid targeting a replacement process. Run this service under its own approved
Unix identity so Task clients cannot signal it. The signal opens a prepared
generation once. It has no effect after activation or closure.

A supervisor can read the committed gate from the existing authenticated Task
socket through the installed provider binary. Run the command under an approved
Task principal UID.

```sh
onboard-skill-execution-runtime check-admission --socket PATH \
  --peer-pid PID --peer-uid UID --timeout-ms MS
```

The command compares the connected kernel peer PID and UID with the approved
live service instance before sending the query. It emits a JSON object with
`state` (`prepared`, `open`, or `closed`), `generation`, `clock_epoch`,
`release_sha256`, `peer_pid`, and `peer_uid`. Each response reads the gate and
generation from the same Store row. The command issues no task window or
activation. The supervisor keeps its existing invocation and pidfd check,
matches the prepared generation and release, and confirms the same open
generation after signaling. Ordinary Task Preflight continues to require an
open gate and a valid deadline. The cold `check-config` report provides the
validated `task_api.socket_path` and sorted `task_api.principal_uids` for
assembly.

When the stop descriptor becomes readable or hangs up, the existing transaction closes admission. After it commits, the runtime reports `Status::Draining`. Clients can still query retained operations and replay original requests while admitted work settles.

Closing admission interrupts unanswered choices and retains their original execution, revision and report. The same transaction cancels queued and active device executions. Active work uses its original Release. It keeps either the confirmed handback or the unsettled receipt for recovery. If an in-flight callback reaches a new choice, it retains its result and settles as Interrupted. Any task that still needs new admission after its executions finish also becomes Interrupted.

A successful return confirms local drain and handback for the device work shutdown interrupted. On timeout or unconfirmed handback, the runtime returns an error and keeps the outstanding dispositions for recovery. The supervisor enforces the outer stop deadline if an adapter exceeds its I/O budget.

Robot Control runs in its own process. A managed profile with device entries
sets `robot_control.socket_path` to the absolute dedicated Skill socket and
supplies `robot_control.bindings`. The keys are the selected Skill binding
IDs. Each value supplies `run_binding`, `mode` and `resources`. The Runtime
sets its configured local I/O budget before connecting and calls the fixed
Robot Control SDK's execution bind once for that connection.

The installed process accepts Application-driven and executor-driven execution
through the public API. A Rust host can supply its authorized observation sources
and task methods through `managed::Providers`. `ci/check.sh` builds the installed
executable and checks profile rejection. The fixture host exercises controlled
faults with an injected source and a qualified read-only Library. Run
`SKILL_SYSTEMD_CHECK=1 ci/check.sh` with a running systemd user manager to
exercise SIGKILL, restart and a competing instance.

The managed provider composition runs the installed Skill Runtime alongside the
installed Robot Control Runtime. With the fixed Control PTY scripts, assembled
client and Control SDK test client, use:

```sh
python3 -B ci/managed_pair.py "$control_fixtures" "$control_runtime" \
  "$check_evidence/read_only_fixture_host" "$assembly_client" \
  "$check_evidence/observation_skill_fixture.wasm" "$pair_evidence" \
  "$check_evidence/onboard-skill-execution-runtime" "$control_client"
```

Set `S2_HOST_ARTIFACT`, `SKILL_CONTROL_FIXTURES`, `SKILL_CONTROL_RUNTIME` and `SKILL_CONTROL_CLIENT` when running `ci/check.sh` with a systemd user manager to also test the managed Local and S2 choices. The last three variables identify the fixed Robot Control PTY fixture directory, runtime executable and SDK test client. Only the test starts the deterministic Messages and disclosure services. It runs the packaged decision host and Skill Runtime executables and verifies original execution queries after withdrawal and S2 Host stop.
