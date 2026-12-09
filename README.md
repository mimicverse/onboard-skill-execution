<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# Skill Execution

<a id="onboard-skill-execution"></a>

Skill Execution binds each task to verified skills and checks their effects against observations. The Task API records the goal and its revisions, and the runtime executes the verified WebAssembly skill within the selected binding. The execution report carries both the program result and the independent Effect Checker’s verdict. The verdict can remain unknown after the program finishes. Robot Control owns device grants and confirms handback.

## Run skills in Onboard

Onboard supports MuJoCo simulation on Linux x86-64. Use the Linux runtime and startup instructions from the same [Onboard Release](https://github.com/mimicverse/onboard/releases).

In the Web Console, select a skill from **Skill library** and click **Start**. For an active walk, **Stop** sets the commanded speed to zero and keeps the skill active. **Cancel** requests cancellation. Open **Run details** to check the result and confirm that Robot Control released the device.

## Developer guide

<a id="read-only-execution"></a><a id="task-api-component"></a><a id="online-task-composition"></a><a id="execution-revisions-and-choices"></a><a id="local-decision-provider"></a>

### Write an application

Use the [Task API](task-api/) to submit, amend or withdraw a task and read its outcome. If a reply is lost, use the original request ID. See [task submission and step execution](docs/runtime.md#online-task-composition).

<a id="consume-the-public-sdk"></a><a id="full-skill-execution-sdk"></a><a id="walk-target"></a>

### Develop a skill

Define the contract, then write the program and the independent checker with the [Skill Execution SDK](sdk/). The [example skill and checker](fixtures/sdk-consumers/skill/) report a sensor reading and test the effect against the original observation. See the [SDK guide](docs/runtime.md#consume-the-public-sdk) for archive setup and the Walk target format.

<a id="operator-motion"></a><a id="robot-control-execution"></a><a id="finite-motion"></a><a id="submit-a-posture-transition"></a>

### Integrate motion

Use [operator motion](docs/runtime.md#operator-motion) to start a walk, update its speed, or request cancellation through the SDK. See [Robot Control execution](docs/runtime.md#robot-control-execution) for grants, original receipts and handback.

<a id="reproduce-the-first-software-slice"></a><a id="run-the-component-checks"></a><a id="build-the-linux-runtime"></a><a id="two-architecture-assembly-handoff"></a><a id="check-an-installed-profile"></a><a id="s2-host"></a><a id="managed-provider-entry"></a>

### Build and operate the runtime

Start with the [Linux build](docs/runtime.md#build-the-linux-runtime) for release SDK inputs, then run the [component checks](docs/runtime.md#run-the-component-checks). For an existing installation, see [profile validation](docs/runtime.md#check-an-installed-profile) and the [Managed Runtime reference](docs/runtime.md#managed-provider-entry). Install the [S2 Host](docs/runtime.md#s2-host) when the profile uses S2 for task decisions.

## Contributing

Follow the [shared contribution guide](https://github.com/mimicverse/onboard/blob/main/CONTRIBUTING.md) to submit a change. Report defects in [Skill Execution issues](https://github.com/mimicverse/onboard-skill-execution/issues). Include the release or source revision, the command you ran, what you expected and what happened.

Licensed under [GPL-3.0-only](LICENSE).
