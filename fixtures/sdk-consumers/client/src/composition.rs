// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::error::Error;
use std::path::Path;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use onboard_skill_execution_sdk::client::{Client, ClientError};
use onboard_skill_execution_sdk::execution::{Discover, ExecutionQuery, ExecutionState, Start};
use onboard_skill_execution_sdk::identity::{OperationKind, RequestId};
use onboard_skill_execution_sdk::skill::{Scalar, Value};
use onboard_skill_execution_sdk::task::{
    AmendTask, Amendment, Guarantee, OrchestrationMode, SubmitTask, TaskChange, TaskQuery,
    TaskReceipt, TaskRecord, TaskState,
};
use onboard_skill_execution_sdk::wire::FailureCode;

use crate::{TIMEOUT, wait_for_source};

type FixtureResult<T> = Result<T, Box<dyn Error>>;

pub fn application(client: &Client) -> FixtureResult<()> {
    let task = submit(
        client,
        "compose-application",
        OrchestrationMode::ApplicationDriven,
    )?;
    for (task_id, expected) in [
        (task.task_id, FailureCode::ReleaseMismatch),
        (u64::MAX, FailureCode::Forbidden),
    ] {
        assert_rejected(
            client.discover(Discover {
                task_id,
                release: None,
            }),
            expected,
        );
    }
    let mut old_start = start_for(client, &task, "old-revision")?;
    let first = change(
        &old_start,
        "amend-first",
        "Read twice after the first amendment",
        true,
    );
    let second = change(
        &old_start,
        "amend-second",
        "Read twice after the second amendment",
        true,
    );
    let barrier = Barrier::new(2);
    let (a, b) = thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            client.amend_task(first.clone())
        });
        let second = scope.spawn(|| {
            barrier.wait();
            client.amend_task(second.clone())
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    let (accepted, rejected, amendment) = match (a, b) {
        (Ok(receipt), Err(ClientError::Rejected(error)))
            if error.code() == FailureCode::Conflict =>
        {
            (first, second, receipt)
        }
        (Err(ClientError::Rejected(error)), Ok(receipt))
            if error.code() == FailureCode::Conflict =>
        {
            (second, first, receipt)
        }
        other => panic!("exactly one concurrent amendment should be accepted: {other:?}"),
    };
    assert_eq!(client.amend_task(accepted.clone())?, amendment);
    assert_eq!(
        client.query_task_operation(accepted.request_id.unwrap())?,
        amendment
    );
    assert_rejected(
        client.query_task_operation(rejected.request_id.unwrap()),
        FailureCode::Conflict,
    );
    let revision = amendment.task.ok_or("missing amended task")?;
    assert_eq!(revision.task_id, task.task_id);
    assert_eq!(revision.revision, task.revision + 1);
    assert_eq!(revision.driver, task.driver);
    old_start.release = None;
    assert_rejected(client.start(old_start), FailureCode::Conflict);

    let first = start_for(client, &revision, "step-zero")?;
    let mut missing_release = first.clone();
    missing_release.request_id.as_mut().unwrap().operation_id = "missing-release".into();
    missing_release.release = None;
    missing_release.binding = None;
    assert_rejected(client.start(missing_release), FailureCode::ReleaseMismatch);
    let mut wrong_target = first.clone();
    wrong_target.request_id.as_mut().unwrap().operation_id = "invalid-target".into();
    let Some(Scalar::Boolean(target)) = first.target.as_ref().and_then(|value| value.scalar) else {
        return Err("expected the fixed Boolean step target".into());
    };
    wrong_target.target = Some(boolean(!target));
    assert_rejected(client.start(wrong_target), FailureCode::InvalidRequest);
    let first_execution = client.start(first.clone())?;
    let between = wait_task(client, task.task_id, |record| record.next_step == Some(1))?;
    assert_eq!(between.state(), TaskState::Active);
    assert_eq!(between.executions, [first_execution.execution_id]);
    assert_eq!(client.start(first.clone())?, first_execution);

    let mut wrong_step = first;
    wrong_step.request_id.as_mut().unwrap().operation_id = "old-step".into();
    assert_rejected(client.start(wrong_step), FailureCode::Conflict);
    let final_step = start_for(client, &revision, "step-one")?;
    let last_execution = client.start(final_step.clone())?;
    let mut concurrent = final_step.clone();
    concurrent.request_id.as_mut().unwrap().operation_id = "competing-with-task-completion".into();
    assert_rejected(client.start(concurrent), FailureCode::TaskClosed);
    let finished = wait_task(client, task.task_id, |record| {
        record.state() == TaskState::Succeeded
    })?;
    assert_eq!(
        finished.executions,
        [first_execution.execution_id, last_execution.execution_id]
    );
    assert_eq!(last_execution.step, 1);
    let mut after_terminal = final_step;
    after_terminal.request_id.as_mut().unwrap().operation_id = "after-terminal".into();
    after_terminal.release = None;
    assert_rejected(client.start(after_terminal), FailureCode::TaskClosed);
    assert_rejected(
        client.discover(Discover {
            task_id: task.task_id,
            release: None,
        }),
        FailureCode::TaskClosed,
    );
    println!(
        "application task={} revision={} executions={:?}",
        task.task_id, revision.revision, finished.executions
    );
    Ok(())
}

pub fn executor(client: &Client, directory: &Path) -> FixtureResult<()> {
    let task = submit(
        client,
        "compose-executor",
        OrchestrationMode::ExecutorDriven,
    )?;
    wait_for_source(directory.join("source.entered"));
    let mut unauthorized = start_for(client, &task, "wrong-driver")?;
    unauthorized.release = None;
    assert_rejected(client.start(unauthorized), FailureCode::Forbidden);
    std::fs::write(directory.join("source.release"), [])?;
    let finished = wait_task(client, task.task_id, |record| {
        record.state() == TaskState::Succeeded
    })?;
    assert_eq!(finished.executions.len(), 2);
    for (step, id) in finished.executions.iter().copied().enumerate() {
        let execution = client.query(ExecutionQuery::ExecutionId(id))?;
        assert_eq!(execution.state(), ExecutionState::Finished);
        let receipt = execution.receipt.ok_or("missing execution receipt")?;
        assert_eq!(receipt.step as usize, step);
        assert_eq!(receipt.task_id, task.task_id);
        assert_eq!(receipt.task_revision, task.revision);
    }
    println!(
        "executor task={} executions={:?}",
        task.task_id, finished.executions
    );
    Ok(())
}

pub fn amend_in_flight(
    client: &Client,
    directory: &Path,
    mode: OrchestrationMode,
    affected_step: usize,
) -> FixtureResult<()> {
    let task = submit(client, "amend-in-flight", mode)?;
    let start = start_for(client, &task, "original-step")?;
    if mode == OrchestrationMode::ApplicationDriven {
        client.start(start.clone())?;
    }
    wait_for_source(directory.join("source.entered"));
    let active = client.query_task(TaskQuery::TaskId(task.task_id))?;
    let [original] = active.executions.as_slice() else {
        return Err("expected one in-flight execution".into());
    };
    let original_query = ExecutionQuery::ExecutionId(*original);
    let original_receipt = client.query(original_query.clone())?.receipt;
    let mut targets = vec![boolean(true), boolean(true)];
    targets[affected_step] = boolean(false);
    let request = AmendTask {
        request_id: Some(identity(&start, "amend-scope", OperationKind::AmendTask)),
        expected_revision: task.revision,
        amendment: Some(Amendment::Change(TaskChange {
            goal: task.goal.clone(),
            targets,
        })),
    };
    let amendment = client.amend_task(request.clone())?;
    assert_eq!(client.amend_task(request)?, amendment);
    let revised = amendment.task.ok_or("missing amended receipt")?;
    assert_eq!(revised.revision, task.revision + 1);

    let held = client.query(original_query.clone())?;
    let conflicts = affected_step == 0;
    assert_eq!(
        held.state(),
        if conflicts {
            ExecutionState::Cancelling
        } else {
            ExecutionState::Running
        }
    );
    assert_eq!(held.receipt, original_receipt);
    if mode == OrchestrationMode::ApplicationDriven {
        let duplicate = start_for(client, &revised, "compete-while-held")?;
        assert_rejected(
            client.start(duplicate),
            if conflicts {
                FailureCode::CapacityUnavailable
            } else {
                FailureCode::TaskClosed
            },
        );
    }
    std::fs::write(directory.join("source.release"), [])?;
    let settled = if conflicts {
        ExecutionState::Cancelled
    } else {
        ExecutionState::Finished
    };
    let stop = Instant::now() + TIMEOUT;
    loop {
        let record = client.query(original_query.clone())?;
        if record.state() == settled {
            assert_eq!(record.receipt, original_receipt);
            assert_eq!(record.report.is_none(), conflicts);
            break;
        }
        assert!(
            Instant::now() < stop,
            "the original execution did not settle"
        );
        thread::sleep(Duration::from_millis(2));
    }
    if mode == OrchestrationMode::ApplicationDriven {
        wait_task(client, task.task_id, |record| {
            record.next_step == Some(affected_step as u32)
        })?;
        let next = start_for(client, &revised, "revised-step")?;
        assert_eq!(next.task_revision, revised.revision);
        assert_eq!(next.target, Some(boolean(false)));
        client.start(next)?;
    }
    let record = wait_task(client, task.task_id, |record| record.executions.len() == 2)?;
    let next = client
        .query(ExecutionQuery::ExecutionId(record.executions[1]))?
        .receipt
        .ok_or("missing next execution receipt")?;
    assert_eq!(record.executions[0], *original);
    assert_eq!(next.task_revision, revised.revision);
    assert_eq!(next.step as usize, affected_step);
    println!(
        "amendment original={original} settled={settled:?} next={} step={} task_revision={}",
        next.execution_id, next.step, next.task_revision
    );
    Ok(())
}

pub fn previous_result(
    client: &Client,
    directory: &Path,
    mode: OrchestrationMode,
    expect_expiry: bool,
) -> FixtureResult<()> {
    let task = submit(client, "consume-prior-result", mode)?;
    if mode == OrchestrationMode::ApplicationDriven {
        let first = client.start(start_for(client, &task, "source-step")?)?;
        assert!(first.input_evidence.is_none());
        wait_task(client, task.task_id, |record| record.next_step == Some(1))?;
        let second = start_for(client, &task, "dependent-step")?;
        let found = client.discover(Discover {
            task_id: task.task_id,
            release: task.release.clone(),
        })?;
        let evidence = found.input_evidence.ok_or("missing fixed input evidence")?;
        if expect_expiry {
            let valid_until = evidence
                .sample
                .as_ref()
                .ok_or("missing original sample")?
                .valid_until_ms;
            let stop = Instant::now() + TIMEOUT;
            while client.preflight(0)?.now_ms < valid_until {
                assert!(
                    Instant::now() < stop,
                    "the original evidence did not expire"
                );
                thread::sleep(Duration::from_millis(10));
            }
            assert_rejected(client.start(second.clone()), FailureCode::Unavailable);
            assert_rejected(client.start(second), FailureCode::Unavailable);
            assert_eq!(
                client
                    .query_task(TaskQuery::TaskId(task.task_id))?
                    .executions,
                [first.execution_id]
            );
            assert_eq!(
                std::fs::read_to_string(directory.join("source.samples"))?,
                "sample\n"
            );
            println!(
                "expired result kept original execution={} and rejected dependent start",
                first.execution_id
            );
            return Ok(());
        }
        let mut wrong = second.clone();
        wrong
            .request_id
            .as_mut()
            .ok_or("missing dependent request")?
            .operation_id = "wrong-dependent-binding".into();
        wrong
            .binding
            .as_mut()
            .ok_or("missing dependent binding")?
            .object = "different-object".into();
        assert_rejected(client.start(wrong), FailureCode::BindingMismatch);
        let dependent = client.start(second)?;
        assert_eq!(dependent.input_evidence, Some(evidence));
    }
    let finished = wait_task(client, task.task_id, |record| {
        record.state() == TaskState::Succeeded
    })?;
    let [first, second] = finished.executions.as_slice() else {
        return Err("expected the producer and dependent executions".into());
    };
    let record = client.query(ExecutionQuery::ExecutionId(*second))?;
    let input = record
        .receipt
        .and_then(|receipt| receipt.input_evidence)
        .ok_or("missing dependent receipt")?;
    let prior = input.report.ok_or("missing producer report reference")?;
    assert_eq!(prior.execution_id, *first);
    assert_eq!(prior.revision, 1);
    assert_eq!(input.slot, "reading");
    let producer = client
        .query_report(*first, prior.revision)?
        .observation
        .ok_or("missing sampled evidence")?;
    assert_eq!(input.sample, producer.reference);
    assert_eq!(
        record.report.and_then(|report| report.observation),
        Some(producer)
    );
    assert_eq!(
        std::fs::read_to_string(directory.join("source.samples"))?,
        "sample\n"
    );
    println!(
        "dependent execution={second} used original report execution={first} revision={}",
        prior.revision
    );
    Ok(())
}

pub fn withdrawal(client: &Client, directory: &Path) -> FixtureResult<()> {
    let task = submit(
        client,
        "withdraw-in-flight",
        OrchestrationMode::ApplicationDriven,
    )?;
    let start = start_for(client, &task, "start-before-withdrawal")?;
    let receipt = client.start(start.clone())?;
    wait_for_source(directory.join("source.entered"));
    let withdrawal = AmendTask {
        request_id: Some(identity(&start, "withdraw", OperationKind::AmendTask)),
        expected_revision: task.revision,
        amendment: Some(Amendment::Withdraw(true)),
    };
    let accepted = client.amend_task(withdrawal.clone())?;
    assert_eq!(accepted.state(), TaskState::Interrupted);
    assert_eq!(client.amend_task(withdrawal)?, accepted);
    assert_eq!(client.start(start.clone())?, receipt);
    let status = client.query(ExecutionQuery::ExecutionId(receipt.execution_id))?;
    assert_eq!(status.state(), ExecutionState::Cancelling);
    let mut later = start;
    later.request_id.as_mut().unwrap().operation_id = "start-after-withdrawal".into();
    assert_rejected(client.start(later), FailureCode::TaskClosed);
    std::fs::write(directory.join("source.release"), [])?;
    let stop = Instant::now() + TIMEOUT;
    loop {
        let execution = client.query(ExecutionQuery::ExecutionId(receipt.execution_id))?;
        if execution.state() == ExecutionState::Cancelled {
            assert!(execution.report.is_none());
            break;
        }
        assert!(Instant::now() < stop, "withdrawn execution did not settle");
        thread::sleep(Duration::from_millis(2));
    }
    let task_record = client.query_task(TaskQuery::TaskId(task.task_id))?;
    assert_eq!(task_record.state(), TaskState::Interrupted);
    assert_eq!(task_record.executions, [receipt.execution_id]);
    println!(
        "withdrawn task={} execution={} settled",
        task.task_id, receipt.execution_id
    );
    Ok(())
}

pub(crate) fn submit(
    client: &Client,
    operation: &str,
    mode: OrchestrationMode,
) -> FixtureResult<TaskReceipt> {
    submit_method(client, operation, mode, "observe-twice")
}

pub(crate) fn submit_method(
    client: &Client,
    operation: &str,
    mode: OrchestrationMode,
    contract_id: &str,
) -> FixtureResult<TaskReceipt> {
    let admission = client.preflight(0)?;
    Ok(client.submit_task(SubmitTask {
        request_id: Some(RequestId {
            principal: admission.principal,
            operation_id: operation.into(),
            kind: OperationKind::SubmitTask as i32,
            window: admission.window,
        }),
        release: admission.release,
        goal: "Read the fixture twice".into(),
        object: "fixture-sensor".into(),
        contract_id: contract_id.into(),
        orchestration_mode: mode as i32,
        guarantee: Guarantee::BestEffort as i32,
        method_version: Some("1".into()),
        targets: vec![boolean(true), boolean(true)],
    })?)
}

pub(crate) fn start_for(
    client: &Client,
    task: &TaskReceipt,
    operation: &str,
) -> FixtureResult<Start> {
    let result = client.discover(Discover {
        task_id: task.task_id,
        release: task.release.clone(),
    })?;
    let [entry] = result.entries.as_slice() else {
        return Err("a fixed method step should have exactly one entry".into());
    };
    let entry_id = entry
        .entry
        .as_ref()
        .and_then(|verified| verified.entry.as_ref())
        .ok_or("missing verified entry")?
        .id
        .clone();
    let window = result.window.ok_or("missing scoped admission window")?;
    let caller = client.preflight(0)?.principal;
    Ok(Start {
        handoff_from_execution_id: None,
        request_id: Some(RequestId {
            principal: caller,
            operation_id: operation.into(),
            kind: OperationKind::Start as i32,
            window: Some(window.clone()),
        }),
        task_id: task.task_id,
        task_revision: result.task_revision,
        entry_id,
        binding: entry.binding.clone(),
        target: result.planned_target,
        step: result.next_step.ok_or("missing next method step")?,
        deadline_ms: window.deadline_ms,
        release: result.release,
    })
}

fn change(start: &Start, operation: &str, goal: &str, value: bool) -> AmendTask {
    AmendTask {
        request_id: Some(identity(start, operation, OperationKind::AmendTask)),
        expected_revision: start.task_revision,
        amendment: Some(Amendment::Change(TaskChange {
            goal: goal.into(),
            targets: vec![boolean(value), boolean(true)],
        })),
    }
}

fn identity(start: &Start, operation: &str, kind: OperationKind) -> RequestId {
    let mut identity = start.request_id.clone().unwrap();
    identity.kind = kind as i32;
    identity.operation_id = operation.into();
    identity
}

pub(crate) fn wait_task(
    client: &Client,
    id: u64,
    ready: impl Fn(&TaskRecord) -> bool,
) -> FixtureResult<TaskRecord> {
    let stop = Instant::now() + TIMEOUT;
    loop {
        let record = client.query_task(TaskQuery::TaskId(id))?;
        if ready(&record) {
            return Ok(record);
        }
        assert!(Instant::now() < stop, "task did not advance: {record:?}");
        thread::sleep(Duration::from_millis(2));
    }
}

pub(crate) fn assert_rejected<T: std::fmt::Debug>(
    result: Result<T, ClientError>,
    expected: FailureCode,
) {
    assert!(
        matches!(&result, Err(ClientError::Rejected(error)) if error.code() == expected),
        "{result:?}"
    );
}

fn boolean(value: bool) -> Value {
    Value {
        scalar: Some(Scalar::Boolean(value)),
    }
}
