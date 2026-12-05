<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# Skill Execution

<a id="m32-skill-execution"></a>

Skill Execution owns tasks and the executions associated with them. A task holds a revisioned goal. Each execution binds that goal to a verified WebAssembly skill and its permitted operations. The program reports what it did. An independent Effect Checker uses observations to judge whether the intended effect occurred. Robot Control owns device grants and handback.

With a Linux runtime installed, open the Web Console to try its skills. For available downloads, see [Onboard releases](https://github.com/mimicverse/onboard/releases/latest).

## Developer guide

<a id="read-only-execution"></a><a id="task-api-component"></a><a id="online-task-composition"></a><a id="execution-revisions-and-choices"></a><a id="local-decision-provider"></a>

### Write an application

Use the [Task API](task-api/) to submit, amend or withdraw a task. The Linux runtime keeps tasks and executions in SQLite. If a reply is lost, use the original request ID to look up the outcome. See [task submission and step execution](docs/runtime.md#online-task-composition).

<a id="consume-the-public-sdk"></a><a id="full-skill-execution-sdk"></a><a id="walk-target"></a>

### Develop a skill

Write the program and its checker with the [Skill Execution SDK](sdk/). The [read-only example](fixtures/sdk-consumers/skill/) shows a program that reports a sensor reading and a checker that verifies it against the original observation. See the [SDK guide](docs/runtime.md#consume-the-public-sdk) for the client interface and Walk target format.

<a id="operator-motion"></a><a id="robot-control-execution"></a><a id="finite-motion"></a><a id="submit-a-posture-transition"></a>

### Integrate motion

Start a walk, set the speed or cancel the run with [operator motion](docs/runtime.md#operator-motion). For control grants, device receipts and handback, see [Robot Control execution](docs/runtime.md#robot-control-execution).

<a id="reproduce-the-first-software-slice"></a><a id="run-the-component-checks"></a><a id="build-the-linux-runtime"></a><a id="two-architecture-assembly-handoff"></a><a id="check-an-installed-profile"></a><a id="s2-host"></a><a id="managed-provider-entry"></a>

### Build and operate the runtime

Start with the [Linux build](docs/runtime.md#build-the-linux-runtime) or [component checks](docs/runtime.md#run-the-component-checks). Use the [runtime reference](docs/runtime.md#managed-provider-entry) for service configuration, observation sources and shutdown. The [S2 Host guide](docs/runtime.md#s2-host) covers optional model-assisted decisions.

## Contributing

Follow the [shared contribution guide](https://github.com/mimicverse/onboard/blob/main/CONTRIBUTING.md). In [Skill Execution issues](https://github.com/mimicverse/onboard-skill-execution/issues), include the command you ran, what you expected and what happened.

Licensed under [GPL-3.0-only](LICENSE).
