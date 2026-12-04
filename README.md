<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# Onboard Skill Execution

The Skill Execution SDK exposes the versioned Task and Skill Execution APIs to applications and the Skill SDK to skill authors. The reference Runtime hosts TaskExecutor and Skill Runtime in one Linux process with a shared SQLite store. The Onboard assembly supplies the bound listener, authenticated principal mappings, resolved release selections, observation providers, and resource limits.

## Read-only execution

1. Read the host clock, admission epoch, and query policy with `Client::preflight`.
2. Save the original request and call `Client::submit_task` to delegate one read-only execution.
3. Call `Client::discover` with the accepted task and expected release. Use the returned entry, binding, revision, and window to form `Client::start`.
4. Query by the original request or resulting execution ID. Query the task by its original submission or task ID.

Use unique operation IDs within each scope. A timed-out transport does not change the request ID, content, or deadline. The stable query envelope accepts original request IDs independently of the operation protocol version. Queries by task or execution ID, report queries, and device queries require the current protocol version. Window timestamps are boot-clock milliseconds. A preflight deadline of zero asks for the configured latest deadline.

An original ID from a previous Linux boot is eligible only for reconciliation. The Runtime returns a stored disposition when available and returns `PendingReconciliation` when the original disposition is unknown. An admission window expires only against the clock of its named boot.

A skill author implements `SkillProgram` and `EffectChecker` and exports them with `export_read_only_skill!` for `wasm32-unknown-unknown`. The module receives a fixed observation and a typed target. The effect checker receives the retained result and evidence. A Library Release binds each entry digest to a verification report digest. The Runtime verifies the release, contract, report, artifact, and load ABI before serving requests.

The Runtime admits the read-only execution and its capacity claim together with the original request disposition. A worker reads committed executions from that store. The execution record retains the sealed report and its sampled evidence, and TaskExecutor records task success in the same finalization transaction. Provider evidence and application access are supplied through the typed Runtime configuration.

An observation provider that is still synchronizing an identified sample returns `PendingObservation`. The Runtime publishes its reference with no value or effective revision. Once the wait is committed, the provider receives a one-shot delivery callback for that sample. Valid delivery wakes the existing execution worker and resumes the original revision without a new snapshot. Cancellation, deadline, and evidence validity still govern delivery and settlement. The read-only Wasm callbacks receive synchronized evidence and report the disposition of that input.

Skill authors return `ProgramOutput` and `CheckedVerdict` through the Wasm exports. Synchronization is an execution-owned disposition shown in the versioned query records.

## Consume the public SDK

From a clean Linux checkout with Rustup, build and test both SDK archives with
the toolchain pinned in `rust-toolchain.toml`:

```sh
cargo fetch --locked
cargo test --workspace --offline --locked
ci/package_sdks.sh
```

The archives used below are in `target/package/` (or
`$CARGO_TARGET_DIR/package/` if you set a target directory).

### Task API component

Install `onboard-task-api` for an application that submits, queries, amends, withdraws, or answers choices on tasks. This component contains Task API v1, including shared targets, choices, request identities, the v1 query envelope, failure codes, and the local Unix socket client. TaskExecutor and the full SDK use the same definitions.

`Client::new` gives each exchange one total I/O budget. Use `Client::new_until` to pass an existing local `Instant` deadline through connection, request writing and reply reading. An expired exchange returns a transport timeout. Query any unconfirmed operation by its original request ID.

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

After checking the archive SHA-256 against the candidate manifest, unpack it into a directory in the consuming workspace.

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

## Reproduce the first software slice

On Linux, install Rustup, Python 3.12 and a C compiler. Run the SDK, Wasm and
Runtime checks from the repository root. Only the fetch step needs network
access after the toolchain and Wasm target are installed.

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

The reference fixture host build normalizes the checkout and Cargo registry paths. Use the same locked toolchain and native build tools when comparing host bytes across directories.

## Online task composition

Single-execution delegation uses the selected skill contract. For a multi-step task, the Onboard assembly registers a versioned task method with an ordered list of qualified entries, bindings, and allowed targets for the task object. Submission fixes one target per step and the advancement mode. Discover returns the current step and its selected target. In application-driven mode, the application submits each Start. In executor-driven mode, TaskExecutor submits those Starts and the application follows the same task ID.

Verified Walk and posture-transition entries require a registered task method and its version, including when the method contains one step. The method binds the approved entry, binding, and target to the task revision.

The Library-bound `VerificationReport` carries the motion approval purpose.
Selected motion entries require an explicit purpose. `ColdValidation` allows
inspection and preflight. The assembly verifies that the approved use matches the
selected environment and materials. `QualifiedEffect` permits motion through the
registered method. `BoundedSimulationExecution` also requires a dedicated Linux
x86-64 simulation profile from the launcher. Each selected motion entry must
have this approval and belong to one standalone method with a fixed initial target.
The launcher verifies each target against its Library-bound approval
evidence and sets `bounded_simulation` in the resolved Skill profile. The
Runtime checks the selected motion reports and fixed methods against that
setting before loading providers. The approved Library, reports and resolved
profile remain the qualification inputs throughout the service's lifetime.

For finite work, Task Preflight uses the current CLOCK_BOOTTIME sample and the
configured `task_window_ms` to issue an admission window. Submit checks the
same timing and the selected method. Once admitted, execution and amendments
use the deadline in the original Task record. Retained requests, withdrawals
and device settlement follow their original records.

An amendment preserves the task ID, its advancing principal, and the original deadline and retention policy. The task revision advances atomically with the new goal and targets. For a known Task ID, use `Client::amend_task` with a withdrawal amendment to close ordinary dispatch and record Interrupted. Active work settles before its claim can be reused. Query the amendment by its original operation ID and the task by its original submission or task ID.

If the Submit reply is lost, call `Client::withdraw_submission(original)` with the original submission request ID and reuse that ID on retry. A successfully recorded pre-admission withdrawal returns `SubmissionWithdrawal::PreventedAdmission`. An original submission that resolves to an admitted task returns `SubmissionWithdrawal::Task` with its `TaskRecord`, reflecting the withdrawal if the task was still active. The caller receives any existing rejection or applicable window failure for the original request.

The deadline worker commits the terminal task disposition before reclaiming
expired request records. It rechecks deadlines after each reclaimed request.
Device settlement can wake the same timer to revisit a retained window.
The local listener serves the same Task and Skill APIs with a bounded set of
nonblocking peer streams. Incomplete requests and unread replies retain their
original I/O deadline. They do not hold the Store or suspend progress on other
streams. When `max_api_connections` is reached, excess streams close without
admitting work. An application can retry the query or reconcile a mutation by
its original request ID. Device readbacks handed off to a worker are governed
by the separate readback capacity.

Task ID queries for terminal tasks use one consistent snapshot of the same
SQLite ledger. Active tasks use the shared deadline transaction so that
execution and choice deadlines take effect before the reply. Requests that
need the Store use one execution slot. They keep their local connection seat
until the request is answered or transferred to device readback. Expired
request reclamation stays on the timer.

Onboard qualifies `finalization_bound_ms` for the board's task load, local API
connection capacity, scheduler and storage. If the Runtime detects a commit
beyond the advertised bound, it closes admissions and retains the original task
results.
Device settlement retains its existing deadline and responsibility.

Within the same boot, an unresolved device action keeps the original task submission, Start, and matching Revision queryable past their original query period. Once the device obligation settles, those expired IDs return Expired. A retry of a retained ID resolves the original disposition within its existing authorization and idempotency rules. It cannot admit a new operation.

Changing a future target preserves the current execution, its original admission receipt, and its pending choice. Submit a new answer with the current task revision and the same event and execution references. The preserved execution can complete its step for the amended task. Changing the target for the current or an earlier step withdraws the affected work and resumes the method at the first changed step. Its original execution remains queryable.

A method can configure a step to use a matching result slot from the preceding step on the same binding. Discover and the Start receipt identify the original execution, report revision, slot, and sampled evidence. TaskExecutor checks the report's Established verdict and the sample's original validity window. A dependent step consumes that value without sampling again. The original report remains available after its evidence expires.

### Operator motion

An application-driven method can select one approved motion entry and its
Control binding with `manual_authorization_ms`. The method uses the entry
ID as its contract ID. The validated `check-config` report includes the
authority duration and `manual_motion` (`walk` or `transition`). The
assembly approves the manual use, initial target, and rolling authority
for the selected environment. Robot Control supplies and enforces the
selected Walk mode's velocity limits.

Submit one Task using its registered method version. Discover gives the next
operation window and command step. The first Start uses the approved initial
`WalkTarget` and opens and enables one Control grant. Each later Start
supplies a new original request ID and a typed `WalkTarget` for the same
entry and binding. The Runtime keeps the Task active across bounded commands
and refreshes the authority on the original owning connection. Zero velocity
requests support in the current mode. A later Start can request motion again.
A transition uses one affirmative Start. Its execution finishes when
Control confirms the same-generation terminal transaction. The Task stays
active while Control holds the terminal pose. Discover then offers a
withdrawal window with no additional motion step.

Use `query_device` on the first execution for the current
`locomotion_status` and `walk_control`. The latter provides the inclusive
forward, lateral and yaw limits as endpoint pairs in m/s, m/s and rad/s.
An adoption identifies the provider's original Submit and same-generation
transaction. Its commanded velocity is the adopted actor input. Measured
velocity comes from the observation stream. Use each execution ID for that
command's original receipt. A known rejected update leaves the Task available
for another command. An uncertain dispatch follows the original protection and
settlement path.

Task withdrawal and protection close the original grant. To request an
explicit Cancel, use `Client::cancel_locomotion` on the first execution.
The Runtime closes the Task's dispatch. If acquisition has been staged, it
reconciles that operation and uses one separately numbered Cancel Release for
the original Control grant when it is confirmed. If cancellation precedes
staging, the reply has operation number zero and no device receipts. A
denied acquisition keeps its original receipt and completes cancellation
without a Release. Retry with the same execution
ID if the original session is still settling. The original handback and
Cancel receipts remain individually queryable. Robot Control determines
whether the same physical generation can act on the Cancel. If the first
explicit Release returns a same-generation failed handback, the Runtime
replies with that record and uses its existing device worker for one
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

The execution record keeps the original acquisition, submission, and release receipts separately from the preparation report. The Runtime stages an acquisition after Control acknowledges the execution binding, immediately before making the original Acquire call. A connection or bootstrap failure before this boundary leaves no device operation to reconcile. The execution record retains the failure, and the authorized device query reports `NotAdmitted` for an execution with no recorded device operation. An error after the Acquire call begins leaves an unconfirmed receipt. When a reply is missing or pending, the Runtime resolves the original operation through the authenticated Robot Control endpoint. Before waiting for handback, it records already visible adoption from a point read. Each unresolved wait uses a fresh readback connection bound to the original execution. One execution deadline bounds all settlement handshakes and reads. `Client::query_device` returns settled receipts from the ledger. Unconfirmed receipts and a grant without confirmed handback can use a bounded lookup on an available worker. The handshake and receipt reads share the original request deadline minus the configured local reply reserve. A busy or unavailable provider can fall back to recorded receipts. The client can still reach its own deadline first. A terminal execution can record newly confirmed dispositions without reopening the execution or changing a final Release result. The recognized device revision requires confirmed adoption. Task success also requires confirmed handback. Cancellation and timeout close ordinary dispatch and allow the original operation to settle without advancing the task.

After the first Release records `Closed { handed_back: false, .. }`, query the
original execution with `Client::query_device`. For operator motion, use the
execution that opened the grant. `handback_recovery_status` reports local eligibility.
`WaitingForSettlement` means the original worker still has settlement
authority. `WaitingForControl` means the same-grant Acquire closure has not
been established. `Ready` permits an attempt with `Client::recover_handback`.
The Runtime rechecks the same authority and reads the original Acquire on the
authenticated Control session before it records the separately numbered
Release. If an explicit Cancel recorded a failed same-generation handback,
use `Client::recover_handback_after(execution_id, failed_cancel_release)` with
the Release number just read from the original execution. An authorized call
after a recorded failure can stage one new explicit Cancel. Reuse the same
failed number after a lost reply to reconcile or read that same attempt.
`Client::recover_handback` continues to select ordinary recovery or the
first explicit Cancel retry. The original `cancel_release` keeps its own
receipt. `cancel_recovery_release` reports the selected retry, or the latest
one in a device query. Read one recorded original Cancel or retry by Release
number with `Client::query_cancel_release`. A pending attempt can only be
resolved on its own number. Control confirms the physical generation and stopped feedback before
it can apply the explicit cancellation. The original Submit remains queryable
in the original boot while explicit cancellation needs recovery. Its existing
retention deadline applies again once cancellation and all device obligations
settle.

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

Choose the direction from the installed, approved Library and Onboard Profile.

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

The optional Robot Control integration check requires three external inputs:
the provider executable, its matching build record and the exact HD1910 fixture
pinned in [the fixture manifest](fixtures/control/assembly.Cargo.toml.in).
The current Robot Control source tree contains a different revision of that fixture.
Run this check when you have the pinned inputs. To retain the test Skill Wasm,
pass an output directory to `ci/check.sh`.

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

To build the managed Runtime on Linux with an empty Cargo cache, prepare its
pinned inputs, fetch its own lockfile, then run the offline release build:

```sh
python3 -B ci/prepare.py
cargo fetch --locked --manifest-path runtime/Cargo.toml
ci/build_runtime.sh
```

The local composition check
uses the same production build settings and builds the host under
`fixtures/read-only-host/` in its own Cargo workspace. To build for ARM64,
install the locked Rust toolchain with the `aarch64-unknown-linux-gnu` target
and select the cross compiler and linker:

```sh
CC_aarch64_unknown_linux_gnu=/usr/bin/aarch64-linux-gnu-gcc-15 \
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=/usr/bin/aarch64-linux-gnu-gcc-15 \
  ci/build_runtime.sh --target aarch64-unknown-linux-gnu
```

The build verifies the Robot Control SDK archive and prepares it with copies of the two public SDK source packages under the Runtime workspace. Cargo uses their relative package paths when deriving crate identities. The same build normalizes checkout and Cargo registry paths for both architectures. Set `CARGO_TARGET_DIR` to choose the build output directory.

Package both public SDKs from a clean checkout with `ci/package_sdks.sh` after `cargo fetch --locked`. The root workspace and its lock cover the two public SDKs. The Runtime has its own lock at `runtime/Cargo.lock` and prepares the pinned Robot Control SDK for its build.

For a release, use an x86-64 Linux build host, fetch protected `origin/main`,
and check out the approved commit from it. Set up the ARM64 Rust target and
linker used by `ci/build_runtime.sh`. Pass the original pinned Robot Control
SDK archive and a new output directory:

```sh
python3 -B ci/board_intake.py --build-release "$output" --control-sdk "$control_sdk"
```

The command builds both SDKs and the ARM64 and x86-64 Runtime executables with
their locked build entries. It writes one protected-main `handoff.json`, its
schema 2 `board-records.json` projection, and `SHA256SUMS`. The handoff includes
the original pinned Control SDK and identifies both Runtime executables for
verification reports. Board records select the ARM64 Runtime and both SDKs.
Asset paths are relative to the handoff directory, so the whole directory can
be moved without changing the evidence digest. The SDK versions come from the
actual archives, the Runtime version comes from its own package manifest, and
the wire and managed profile versions use the same data files as the Rust build.
Use `python3 -B ci/board_intake.py "$output/handoff.json"` to verify the handoff
and reproduce the Board records.

From the verified installation root, qualify the resolved profile before starting
the service:

```sh
onboard-skill-execution-runtime check-config --config PATH
```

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

Its `motion_qualification` reports the resolved `library` path and
`library_sha256`, enabled motion `entries`, and registered `task_methods` that
refer to them. An entry contains `id`, its verified `report` path, and
`bindings` with `binding_id`, the Runtime's `evidence_source` name, and the
selected Control `dispatch`. Each binding reports the configured source's
`motion_basis` with its machine, reference frame, reference point, calibration
version, and lowercase calibration SHA-256. The Runtime checks measured windows
against the same basis. Each method contains `contract_id`, `version`,
and every ordered step's `entry_id`, `binding_id`, and validated
`allowed_targets` in the managed Profile JSON shape. Its `decision` is
`true` when a decision provider is configured and `null` otherwise. Asset paths
within the working directory are relative to that directory. Other asset paths
are absolute. Both lists are empty for a profile with no enabled motion. The
installer uses the report with its own locked evidence and the actual Control
policy selection.

Its `s2_bridge_requirements` lists the distinct `socket_path`, `frame_bytes`
and verified Library `release_digest` combinations selected by S2 methods.
A profile without S2 methods reports an empty array.

Onboard uses the motion qualification report when creating or recovering a
policy replacement through `onboard policy deploy`.

## S2 Host

The Node.js host uses the Harness and Cordis sources in `s2-host/harness.lock.json`. Check out that exact commit in a separate directory and use the Node.js version in `s2-host/package.json`.

The bundle names source modules relative to the build's logical roots for Harness, host code, and locked npm dependencies. The build manifest records these module IDs, the source and dependency locks, and the output digests.

```sh
ci/s2_host.sh /absolute/path/to/deepseek-harness /absolute/path/to/s2-artifact
S2_HOST_ARTIFACT=/absolute/path/to/s2-artifact ci/check.sh
```

Import `createS2Host` and `attachS2Service` from the artifact's `lib/host.mjs`. Pair the Runtime with the matching S2 Host for the private v2 decision socket. The bridge constructs the authorization attempt from the prompt and the fixed observation reference. The observation value is disclosed through the authorized read tool. Keep its adjacent package metadata and licenses with the bundle. The assembly supplies the selected release digest, Messages endpoint and model, credentials, clock and budgets. It binds the local socket in a directory restricted to the two service principals and supplies authorization and Recall callbacks. The matching Rust `S2DecisionPort` takes the socket path, pinned Memory asset revisions, and frame limit.

`ci/s2_host.sh` also writes a deterministic archive at `<artifact-directory>.tar.gz`. The Onboard handoff archive contains the directory `onboard-s2-host-0.1.0/` containing `lib/host.mjs`, `package.json`, `build.json`, and `licenses/`. Verify the archive against its pinned digest and keep the directory together when installing it. The Harness uses the package metadata at `../package.json` relative to the executable. The assembly supplies the trusted authority adapter as a separate input with its own identity and settings.

For a managed process, run
`/absolute/path/to/s2-host/lib/host.mjs serve --config config/s2-host.json` with the locked Node.js version on the service's PATH. Set `Type=notify`, `NotifyAccess=all`, and `RuntimeDirectoryPreserve=no`. Give S2 Host its own RuntimeDirectory and restrict socket access to the trusted TaskExecutor and S2 Host identities. Keep the directory writable by its owning service. Readiness `S2 Host is ready` follows profile and credential validation, adapter initialization, and the listening socket. SIGTERM closes the listener and aborts outstanding attempts before the adapter closes. The supervisor owns the outer stop budget.

For a Host installed alongside the Runtime, run
`node /absolute/path/to/s2-host/lib/host.mjs check-config --config PATH`.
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
| `authority_module`, `authority_settings` | Canonical path to a trusted ESM provider adapter and its JSON settings. A relative path is resolved inside the installation root. |

The managed adapter exports `createAuthority(settings)` and returns `authorize(scope, signal)`, `recall(subject, request, signal)` and optionally `close()`. The subject identifies the attempt, task and revision, principal, release, object, capability, and fixed observation and Memory references. The disclosure scope includes that subject as `attempt`, the stage, destination, purpose, recipient, previously delivered Memory references, and the tool name and fixed reference for a tool stage. The Host passes this reference scope to the adapter and retains full data for the approved model and TaskExecutor paths.

TaskExecutor checks the original Choice before the adapter is called and again after it authorizes. Only a literal `true` authorizes a stage. Recall receives `{ reference }` and returns the authorized `{ asset, revision, value }`. The Host verifies the returned asset and revision and both callbacks honor the supplied AbortSignal. Use the Asset service's established read and disclosure bindings in the adapter.

Each attempt has a Cordis scope with its own tool registration and provider session. Before sending the encoded model body, dispatching a tool, returning its result, or handing back a suggestion, the host checks the assembly's current disclosure decisions and the TaskExecutor scope. Observations retain their source, sample time and validity. Recall requests require the asset and revision listed in the attempt. The TaskExecutor verifies the returned binding before using a candidate. Withdrawal, expiry or host unload closes affected model requests.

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

For `kind: "robot_control_joint"`, each source
specifies an absolute `socket_path`, the provider's `run_binding`, the
`axis` and `joint`, and a `field` of `torque_enabled` or `alarm`.
Set `value_type` to the Library's Boolean type using `name`, `version`,
`unit` and `reference_frame`. Set a positive `valid_for_ms` for the sample.
Robot Control must authorize the Skill process UID on the configured feedback
endpoint and reserve a reader for it. Start Robot Control before Skill.
Readiness confirms the stream identity, Library, store and Task API listener.
An idle stream has no sample until Robot Control publishes feedback. A closed
stream returns unavailable evidence. Restart Skill after restoring the endpoint.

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

Readability or hangup of the stop descriptor closes the existing admission
transaction.
`Status::Draining` follows that commit. Retained operation queries and exact
replays continue while admitted executions settle. Closing admission interrupts
unanswered choices and retains the original execution, revision and report.
Managed shutdown cancels queued and active device executions in that same
transaction. Active device work uses its original Release and retains the
confirmed handback or the unsettled original receipt for recovery.
An in-flight callback that reaches a new choice after closure retains its
result and settles as Interrupted. Tasks that still require
new admission after the executions finish become Interrupted. Successful return
reports local drain completion with handback confirmed for the device work
interrupted by shutdown. A timeout or an unconfirmed handback returns an error
with the outstanding original dispositions left for recovery. The process
supervisor owns the outer stop deadline for an adapter that exceeds its
configured I/O bound.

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

Licensed under [GPL-3.0-only](LICENSE).
