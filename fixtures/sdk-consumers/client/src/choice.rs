// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::error::Error;
use std::fs::File;
use std::path::Path;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use onboard_skill_execution_sdk::client::{Client, ClientError};
use onboard_skill_execution_sdk::execution::{
    CancelTarget, Cancellation, Discover, ExecutionQuery, ExecutionRecord, ExecutionState,
    ExecutionUpdate, Revise, Start,
};
use onboard_skill_execution_sdk::identity::{OperationKind, RequestId};
use onboard_skill_execution_sdk::library::ChoiceAuthority;
use onboard_skill_execution_sdk::skill::{EffectStatus, ProgramDisposition, Scalar, Value};
use onboard_skill_execution_sdk::task::{
    AmendTask, Amendment, AnswerTaskChoice, Guarantee, OrchestrationMode, SubmitTask, TaskChange,
    TaskQuery, TaskReceipt, TaskState,
};
use onboard_skill_execution_sdk::wire::{self, FailureCode};

use crate::composition::{assert_rejected, start_for, submit, submit_method, wait_task};
use crate::{TIMEOUT, wait_for_source};

type FixtureResult<T> = Result<T, Box<dyn Error>>;

pub fn retained_after_amendment(client: &Client) -> FixtureResult<()> {
    let task = submit(
        client,
        "amend-with-choice",
        OrchestrationMode::ApplicationDriven,
    )?;
    let start = start_for(client, &task, "before-amendment")?;
    let execution = client.start(start)?;
    let id = execution.execution_id;
    let pending = wait(client, id, ExecutionState::AwaitingChoice)?;
    let event = pending.choice.as_ref().ok_or("missing original choice")?;
    let owner = client.preflight(0)?.principal;
    let amend = change(
        &pending,
        &owner,
        "amend-future",
        OperationKind::AmendTask,
        true,
    );
    let amended = client.amend_task(AmendTask {
        request_id: amend.request_id,
        expected_revision: task.revision,
        amendment: Some(Amendment::Change(TaskChange {
            goal: task.goal.clone(),
            targets: vec![boolean(true), boolean(false)],
        })),
    })?;
    let revision = amended.task.ok_or("missing amended task")?.revision;
    assert_eq!(
        client.query_task(TaskQuery::TaskId(task.task_id))?.choices,
        std::slice::from_ref(event)
    );
    let old = change(
        &pending,
        &owner,
        "stale-task-revision",
        OperationKind::Revise,
        true,
    );
    assert_rejected(client.revise(old), FailureCode::Conflict);
    let mut current = change(
        &pending,
        &owner,
        "current-task-revision",
        OperationKind::Revise,
        true,
    );
    current
        .update
        .as_mut()
        .ok_or("missing choice update")?
        .task_revision = revision;
    let accepted = client.revise(current)?;
    assert_eq!(accepted.consumed_event_id, Some(event.id));
    assert_eq!(accepted.execution_id, id);
    assert_eq!(
        client.query(ExecutionQuery::ExecutionId(id))?.receipt,
        Some(execution)
    );
    println!(
        "amendment retained event={} execution={id} task_revision={revision}",
        event.id
    );
    Ok(())
}

pub fn local_decision_revision(client: &Client, directory: &Path) -> FixtureResult<()> {
    let task = submit(
        client,
        "local-decision-revision",
        OrchestrationMode::ExecutorDriven,
    )?;
    let stale = directory.join("decision-1");
    wait_for_source(stale.join("entered"));
    let current = client.query_task(TaskQuery::TaskId(task.task_id))?;
    let [event] = current.choices.as_slice() else {
        return Err("expected a fixed pending choice".into());
    };
    let mut window = task.window.clone().ok_or("missing task window")?;
    window.task_id = task.task_id;
    let amendment = client.amend_task(AmendTask {
        request_id: Some(RequestId {
            principal: client.preflight(0)?.principal,
            operation_id: "new-local-decision-scope".into(),
            kind: OperationKind::AmendTask as i32,
            window: Some(window),
        }),
        expected_revision: task.revision,
        amendment: Some(Amendment::Change(TaskChange {
            goal: task.goal,
            targets: vec![boolean(true), boolean(false)],
        })),
    })?;
    assert_eq!(amendment.task.ok_or("missing amended task")?.revision, 2);
    std::fs::write(stale.join("release"), [])?;
    let fresh = directory.join("decision-2");
    wait_for_source(fresh.join("entered"));
    let pending = client.query(ExecutionQuery::ExecutionId(event.execution_id))?;
    assert_eq!(pending.state(), ExecutionState::AwaitingChoice);
    assert_eq!(pending.revision, event.revision);
    assert_eq!(pending.choice.as_ref(), Some(event));
    std::fs::write(fresh.join("release"), [])?;
    let finished = wait_revision(
        client,
        event.execution_id,
        event.revision + 1,
        ExecutionState::Finished,
    )?;
    assert!(finished.choice.is_none());
    println!(
        "local decision rejected prior task revision and resolved event={} execution={}",
        event.id, event.execution_id
    );
    Ok(())
}

pub(crate) fn delegator(client: &Client) -> FixtureResult<()> {
    let (id, owner) = start_one(client, "delegator")?;
    let first = wait(client, id, ExecutionState::AwaitingChoice)?;
    let event = first.choice.as_ref().unwrap();
    assert_eq!(event.responder, owner);
    assert_eq!(
        event.contract.as_ref().unwrap().authority(),
        ChoiceAuthority::Delegator
    );
    assert!(event.observation.as_ref().unwrap().reference.is_some());
    assert!(event.deadline_ms < first.deadline_ms);
    assert_eq!(first.effective_revision, Some(1));
    let task_id = first.receipt.as_ref().unwrap().task_id;
    assert_eq!(
        client.query_task(TaskQuery::TaskId(task_id))?.choices,
        std::slice::from_ref(event)
    );

    let wrong = change(&first, &owner, "wrong-revise", OperationKind::Revise, false);
    assert_rejected(client.revise(wrong), FailureCode::Forbidden);

    let occupied = change(
        &first,
        &owner,
        "shared-task-operation",
        OperationKind::AmendTask,
        false,
    );
    let amendment = AmendTask {
        request_id: occupied.request_id,
        expected_revision: 0,
        amendment: Some(Amendment::Withdraw(true)),
    };
    assert_rejected(client.amend_task(amendment), FailureCode::Conflict);
    let attempt = change(
        &first,
        &owner,
        "shared-task-operation",
        OperationKind::AnswerTaskChoice,
        false,
    );
    assert_rejected(
        client.answer_task_choice(answer(attempt)),
        FailureCode::Conflict,
    );

    let request = answer(change(
        &first,
        &owner,
        "first-answer",
        OperationKind::AnswerTaskChoice,
        false,
    ));
    let barrier = Barrier::new(2);
    let (left, right) = thread::scope(|scope| {
        let left = scope.spawn(|| {
            barrier.wait();
            client.answer_task_choice(request.clone())
        });
        let right = scope.spawn(|| {
            barrier.wait();
            client.answer_task_choice(request.clone())
        });
        (left.join().unwrap(), right.join().unwrap())
    });
    let first_acceptance = left?;
    assert_eq!(right?, first_acceptance);
    assert_eq!(first_acceptance.revision, 2);
    assert_eq!(first_acceptance.consumed_event_id, Some(event.id));
    assert_eq!(
        client.query_choice_answer(request.request_id.clone().unwrap())?,
        first_acceptance,
    );
    let second = wait_revision(client, id, 2, ExecutionState::AwaitingChoice)?;
    let next_event = second.choice.as_ref().unwrap();
    assert_ne!(next_event.id, event.id);
    let mut stale = change(
        &second,
        &owner,
        "stale-event",
        OperationKind::AnswerTaskChoice,
        true,
    );
    stale.update.as_mut().unwrap().event_id = Some(event.id);
    assert_rejected(
        client.answer_task_choice(answer(stale)),
        FailureCode::Conflict,
    );

    let mut changed_payload = request;
    changed_payload.update.as_mut().unwrap().target = Some(boolean(true));
    assert_rejected(
        client.answer_task_choice(changed_payload),
        FailureCode::Conflict,
    );
    let final_update = answer(change(
        &second,
        &owner,
        "final-answer",
        OperationKind::AnswerTaskChoice,
        true,
    ));
    let accepted = client.answer_task_choice(final_update)?;
    assert_eq!(accepted.consumed_event_id, Some(next_event.id));
    let terminal = wait(client, id, ExecutionState::Finished)?;
    assert_eq!(terminal.revision, 3);
    assert_eq!(terminal.effective_revision, Some(3));
    assert!(terminal.choice.is_none());
    assert_eq!(
        client.query_report(id, 1)?.program.unwrap().disposition(),
        ProgramDisposition::AwaitingChoice,
    );
    assert_eq!(
        client.query_report(id, 3)?.effects.unwrap().verdicts[0].status(),
        EffectStatus::Established,
    );
    let task = client.query_task(TaskQuery::TaskId(task_id))?;
    assert_eq!(task.state(), TaskState::Succeeded);
    assert!(task.choices.is_empty());
    assert_eq!(task.executions, [id]);
    println!(
        "delegator execution={id} events={} then {} final_revision=3",
        event.id, next_event.id
    );
    Ok(())
}

pub(crate) fn advancer(client: &Client, directory: &Path) -> FixtureResult<()> {
    let (id, owner) = start_one(client, "cancel-first")?;
    let pending = wait(client, id, ExecutionState::AwaitingChoice)?;
    let wrong = change(
        &pending,
        &owner,
        "wrong-answer",
        OperationKind::AnswerTaskChoice,
        true,
    );
    assert_rejected(
        client.answer_task_choice(answer(wrong)),
        FailureCode::Forbidden,
    );
    let mut implicit = change(&pending, &owner, "implicit", OperationKind::Revise, true);
    implicit.update.as_mut().unwrap().event_id = None;
    assert_rejected(client.revise(implicit), FailureCode::Conflict);
    let revision = change(&pending, &owner, "cancel-won", OperationKind::Revise, true);
    assert_rejected(
        client.cancel(CancelTarget::OriginalStart(
            revision.request_id.clone().unwrap(),
        )),
        FailureCode::InvalidRequest,
    );
    assert_eq!(
        client.cancel(CancelTarget::ExecutionId(id))?.disposition(),
        Cancellation::Settled
    );
    assert_rejected(client.revise(revision), FailureCode::Cancelled);

    let (id, owner) = start_one(client, "revise-first")?;
    let pending = wait(client, id, ExecutionState::AwaitingChoice)?;
    std::fs::write(directory.join("source.pause"), [])?;
    let revision = change(&pending, &owner, "revise-won", OperationKind::Revise, true);
    let applied = client.revise(revision.clone())?;
    wait_for_source(directory.join("source.entered"));
    let in_flight = client.query(ExecutionQuery::ExecutionId(id))?;
    assert_eq!(in_flight.revision, 2);
    assert_eq!(in_flight.effective_revision, Some(1));
    assert_eq!(
        client.cancel(CancelTarget::ExecutionId(id))?.disposition(),
        Cancellation::Requested
    );
    std::fs::write(directory.join("source.release"), [])?;
    let settled = wait(client, id, ExecutionState::Cancelled)?;
    assert_eq!(settled.revision, 2);
    assert_eq!(settled.effective_revision, Some(1));
    assert!(settled.choice.is_none());
    assert_eq!(client.revise(revision.clone())?, applied);
    assert_eq!(
        client.query_revision(revision.request_id.unwrap())?,
        applied
    );
    println!(
        "both cancel orders verified; execution={id} admitted_revision=2 effective_revision=1"
    );
    Ok(())
}

pub(crate) fn executor(client: &Client) -> FixtureResult<()> {
    executor_method(client, "observe-twice").map(|_| ())
}

fn executor_method(client: &Client, contract: &str) -> FixtureResult<u64> {
    let task = submit_method(
        client,
        "executor-choice",
        OrchestrationMode::ExecutorDriven,
        contract,
    )?;
    let finished = wait_task(client, task.task_id, |record| {
        record.state() == TaskState::Succeeded
    })?;
    assert_eq!(finished.executions.len(), 2);
    for id in &finished.executions {
        let record = client.query(ExecutionQuery::ExecutionId(*id))?;
        assert_eq!(record.revision, 2);
        assert_eq!(record.effective_revision, Some(2));
        assert!(record.choice.is_none());
    }
    println!(
        "executor task={} settled both delegated choices",
        task.task_id
    );
    Ok(task.task_id)
}

pub fn s2_clarification(client: &Client) -> FixtureResult<()> {
    let task = submit(
        client,
        "s2-clarification",
        OrchestrationMode::ExecutorDriven,
    )?;
    let pending = wait_task(client, task.task_id, |record| !record.reason.is_empty())?;
    assert_eq!(pending.state(), TaskState::Active);
    assert_eq!(pending.reason, "the S2 host requested clarification");
    let [id] = pending.executions.as_slice() else {
        return Err("expected one waiting execution".into());
    };
    let execution = client.query(ExecutionQuery::ExecutionId(*id))?;
    assert_eq!(execution.state(), ExecutionState::AwaitingChoice);
    assert_eq!(execution.revision, 1);
    println!("S2 clarification is available on the original task with execution={id} unchanged");
    Ok(())
}

pub fn s2_closed(client: &Client, directory: &Path, mode: &str) -> FixtureResult<()> {
    let task = submit(client, "scoped-s2", OrchestrationMode::ExecutorDriven)?;
    let denied = mode == "s2-denied";
    let withdraw = mode == "s2-withdraw";
    if !denied {
        wait_for_source(directory.join("model.entered"));
    }
    let pending = wait_task(client, task.task_id, |record| record.executions.len() == 1)?;
    let [id] = pending.executions.as_slice() else {
        return Err("expected one S2 execution".into());
    };
    let original = client.query(ExecutionQuery::ExecutionId(*id))?.receipt;
    if withdraw {
        withdraw_model_attempt(client, &task)?;
    } else if denied {
        wait_for_source(directory.join("authority.denied"));
        wait(client, *id, ExecutionState::TimedOut)?;
    } else {
        std::fs::write(directory.join("s2.checked"), [])?;
        wait_for_source(directory.join("s2.unloaded"));
    }
    if !denied {
        wait_for_source(directory.join("model.closed"));
    }
    let found = client.query_task(TaskQuery::TaskId(task.task_id))?;
    assert_eq!(found.executions, [*id]);
    let execution = client.query(ExecutionQuery::ExecutionId(*id))?;
    assert_eq!(execution.receipt, original);
    assert_eq!(execution.revision, 1);
    if withdraw {
        assert_eq!(found.state(), TaskState::Interrupted);
        assert_eq!(execution.state(), ExecutionState::Cancelled);
    } else {
        assert_eq!(found.state(), TaskState::Active);
        assert!(matches!(
            execution.state(),
            ExecutionState::AwaitingChoice | ExecutionState::TimedOut
        ));
    }
    println!(
        "{mode}: original task={} and execution={id} retained revision 1",
        task.task_id
    );
    Ok(())
}

fn withdraw_model_attempt(client: &Client, task: &TaskReceipt) -> FixtureResult<()> {
    let mut window = task.window.clone().ok_or("missing task window")?;
    window.task_id = task.task_id;
    let reply = client.amend_task(AmendTask {
        request_id: Some(RequestId {
            principal: client.preflight(0)?.principal,
            operation_id: "withdraw-model-attempt".into(),
            kind: OperationKind::AmendTask as i32,
            window: Some(window),
        }),
        expected_revision: task.revision,
        amendment: Some(Amendment::Withdraw(true)),
    })?;
    assert_eq!(reply.state(), TaskState::Interrupted);
    Ok(())
}

pub fn mixed_decisions(client: &Client, directory: &Path) -> FixtureResult<()> {
    let slow = submit(client, "held-s2", OrchestrationMode::ExecutorDriven)?;
    wait_for_source(directory.join("model.entered"));
    let pending = client.query_task(TaskQuery::TaskId(slow.task_id))?;
    let [id] = pending.executions.as_slice() else {
        return Err("expected one S2 execution".into());
    };
    let original = client.query(ExecutionQuery::ExecutionId(*id))?;
    let choice = original.choice.as_ref().ok_or("S2 choice is absent")?;
    let started = Instant::now();
    let local = executor_method(client, "observe-local")?;
    assert!(!directory.join("model.closed").exists());
    assert!(client.preflight(0)?.now_ms < choice.deadline_ms);
    println!(
        "Local task {local} settled in {} ms while S2 execution {id} still awaited its model",
        started.elapsed().as_millis()
    );
    withdraw_model_attempt(client, &slow)?;
    wait_for_source(directory.join("model.closed"));
    let withdrawn = client.query(ExecutionQuery::ExecutionId(*id))?;
    assert_eq!(withdrawn.receipt, original.receipt);
    assert_eq!(withdrawn.revision, 1);
    assert_eq!(withdrawn.state(), ExecutionState::Cancelled);
    Ok(())
}

pub fn expired_choice_task_query(client: &Client) -> FixtureResult<()> {
    let mut start = prepare_start(client, "expired-choice-query")?;
    let now = client.preflight(0)?.now_ms;
    let task_deadline = start.deadline_ms;
    start.deadline_ms = now + 700;
    assert!(start.deadline_ms < task_deadline);
    let receipt = client.start(start)?;
    let waiting = wait(client, receipt.execution_id, ExecutionState::AwaitingChoice)?;
    let choice = waiting.choice.ok_or("missing open choice")?;
    let task = client.query_task(TaskQuery::TaskId(receipt.task_id))?;
    assert_eq!(task.choices, std::slice::from_ref(&choice));
    let now = client.preflight(0)?.now_ms;
    assert!(now < choice.deadline_ms && choice.deadline_ms < task_deadline);
    thread::sleep(Duration::from_millis(choice.deadline_ms - now + 10));

    let task = client.query_task(TaskQuery::TaskId(receipt.task_id))?;
    assert_eq!(task.state(), TaskState::Active);
    assert!(task.choices.is_empty());
    let expired = client.query(ExecutionQuery::ExecutionId(receipt.execution_id))?;
    assert_eq!(expired.state(), ExecutionState::TimedOut);
    assert!(expired.choice.is_none());
    println!("Task ID query closed the expired choice while the task remained active");
    Ok(())
}

pub fn stop_choice(client: &Client, directory: &Path, restarted: bool) -> FixtureResult<()> {
    let path = directory.join("original-choice-start.pb");
    let record_path = directory.join("original-choice-record.pb");
    if restarted {
        let start: Start = wire::read_frame(File::open(path)?)?;
        let original: ExecutionRecord = wire::read_frame(File::open(record_path)?)?;
        let id = start
            .request_id
            .clone()
            .ok_or("missing original Start identity")?;
        let current = client.query(ExecutionQuery::Request(id))?;
        let receipt = original
            .receipt
            .ok_or("missing original execution receipt")?;
        assert_eq!(client.start(start)?, receipt);
        assert_eq!(current.receipt.as_ref(), Some(&receipt));
        assert_eq!(current.report, original.report);
        assert_eq!(current.revision, original.revision);
        assert_eq!(current.effective_revision, original.effective_revision);
        assert_eq!(current.state(), ExecutionState::Interrupted);
        assert_eq!(
            current.reason,
            "admission closed before a choice was answered"
        );
        assert!(current.choice.is_none());
        let task = client.query_task(TaskQuery::TaskId(receipt.task_id))?;
        assert_eq!(task.state(), TaskState::Interrupted);
        assert_eq!(task.executions, [receipt.execution_id]);
        assert!(task.choices.is_empty());
        println!("original Start replay, execution and report survived drain and restart");
    } else {
        let start = prepare_start(client, "unanswered-at-stop")?;
        let receipt = client.start(start.clone())?;
        let open = wait(client, receipt.execution_id, ExecutionState::AwaitingChoice)?;
        let choice = open.choice.as_ref().ok_or("missing open choice")?;
        let remaining = choice.deadline_ms - client.preflight(0)?.now_ms;
        assert!(remaining > 1000);
        wire::write_frame(File::create(path)?, &start)?;
        wire::write_frame(File::create(record_path)?, &open)?;
        println!(
            "unanswered choice {} had {remaining} ms before expiry",
            choice.id
        );
    }
    Ok(())
}

pub(crate) fn stop_during_revision(client: &Client, directory: &Path) -> FixtureResult<()> {
    let (id, owner) = start_one(client, "commit-boundary")?;
    let open = wait(client, id, ExecutionState::AwaitingChoice)?;
    let revision = change(
        &open,
        &owner,
        "interrupted-revision",
        OperationKind::Revise,
        true,
    );
    wire::write_frame(
        File::create(directory.join("original-revision.pb"))?,
        &revision,
    )?;
    std::fs::write(directory.join("source.pause"), [])?;
    std::fs::write(directory.join("stop.arm"), [])?;
    let result = client.revise(revision);
    assert!(
        matches!(result, Err(ClientError::Transport(_))),
        "{result:?}"
    );
    println!("execution={id} original revision request lost its reply");
    Ok(())
}

pub(crate) fn recover_revision(
    client: &Client,
    directory: &Path,
    committed: bool,
) -> FixtureResult<()> {
    let original: Revise = wire::read_frame(File::open(directory.join("original-revision.pb"))?)?;
    let update = original.update.as_ref().unwrap();
    let id = original.request_id.clone().unwrap();
    let record = client.query(ExecutionQuery::ExecutionId(update.execution_id))?;
    assert_eq!(record.state(), ExecutionState::Interrupted);
    assert_eq!(record.effective_revision, Some(1));
    assert!(record.choice.is_none());
    let task = client.query_task(TaskQuery::TaskId(record.receipt.unwrap().task_id))?;
    assert_eq!(task.state(), TaskState::Interrupted);
    assert_eq!(task.executions, [update.execution_id]);
    assert!(task.choices.is_empty());
    let count = |path: &Path| {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .count()
    };
    let callbacks = count(&directory.join("source.entered"));
    if committed {
        let revised = client.query_revision(id)?;
        assert_eq!(revised.revision, 2);
        assert_eq!(revised.consumed_event_id, update.event_id);
        assert_eq!(record.revision, 2);
        assert_eq!(client.revise(original)?, revised);
        assert!(callbacks <= 1);
        println!(
            "after commit: original revision=2 recovered and interrupted; callbacks={callbacks}"
        );
    } else {
        assert_eq!(record.revision, 1);
        assert_eq!(callbacks, 0);
        assert_rejected(client.query_revision(id), FailureCode::NotAdmitted);
        assert_rejected(client.revise(original), FailureCode::NotAdmitted);
        println!("before commit: unsubmitted revision not admitted; callbacks=0");
    }
    assert_eq!(count(&directory.join("source.entered")), callbacks);
    assert_capacity_released(client, directory)
}

pub(crate) fn stop_during_start(client: &Client, directory: &Path) -> FixtureResult<()> {
    let original = prepare_start(client, "start-boundary")?;
    wire::write_frame(
        File::create(directory.join("original-start.pb"))?,
        &original,
    )?;
    std::fs::write(directory.join("source.pause"), [])?;
    std::fs::write(directory.join("stop.arm"), [])?;
    let result = client.start(original);
    assert!(
        matches!(result, Err(ClientError::Transport(_))),
        "{result:?}"
    );
    println!("original Start lost its reply");
    Ok(())
}

pub(crate) fn recover_start(
    client: &Client,
    directory: &Path,
    committed: bool,
) -> FixtureResult<()> {
    let original: Start = wire::read_frame(File::open(directory.join("original-start.pb"))?)?;
    let id = original.request_id.clone().unwrap();
    let task = client.query_task(TaskQuery::TaskId(original.task_id))?;
    assert_eq!(task.state(), TaskState::Interrupted);
    if committed {
        let execution = client.query(ExecutionQuery::Request(id))?;
        assert_eq!(execution.state(), ExecutionState::Interrupted);
        assert!(execution.effective_revision.is_none());
        assert!(execution.choice.is_none());
        let receipt = execution.receipt.unwrap();
        assert_eq!(task.executions, [receipt.execution_id]);
        assert_eq!(client.start(original)?, receipt);
        println!("after commit: original Start recovered and interrupted");
    } else {
        assert!(task.executions.is_empty());
        assert!(!directory.join("source.entered").exists());
        assert_rejected(
            client.query(ExecutionQuery::Request(id)),
            FailureCode::NotAdmitted,
        );
        assert_rejected(client.start(original), FailureCode::NotAdmitted);
        println!("before commit: no execution admitted; callbacks=0");
    }
    assert_capacity_released(client, directory)
}

fn assert_capacity_released(client: &Client, directory: &Path) -> FixtureResult<()> {
    std::fs::remove_file(directory.join("source.pause"))?;
    let (new_id, _) = start_one(client, "capacity-after-restart")?;
    wait(client, new_id, ExecutionState::AwaitingChoice)?;
    assert_eq!(
        client
            .cancel(CancelTarget::ExecutionId(new_id))?
            .disposition(),
        Cancellation::Settled
    );
    println!("fresh Start admitted on the original binding");
    Ok(())
}

fn start_one(client: &Client, operation: &str) -> FixtureResult<(u64, String)> {
    let request = prepare_start(client, operation)?;
    let principal = request
        .request_id
        .as_ref()
        .ok_or("missing request identity")?
        .principal
        .clone();
    let execution = client.start(request)?;
    Ok((execution.execution_id, principal))
}

fn prepare_start(client: &Client, operation: &str) -> FixtureResult<Start> {
    let admission = client.preflight(0)?;
    let task = client.submit_task(SubmitTask {
        request_id: Some(RequestId {
            principal: admission.principal.clone(),
            operation_id: format!("{operation}:submit"),
            kind: OperationKind::SubmitTask as i32,
            window: admission.window,
        }),
        release: admission.release,
        goal: "Observe and respond to a continuation choice".into(),
        object: "fixture-sensor".into(),
        contract_id: "observe-reading".into(),
        orchestration_mode: OrchestrationMode::ApplicationDriven as i32,
        guarantee: Guarantee::BestEffort as i32,
        method_version: None,
        targets: Vec::new(),
    })?;
    let discovered = client.discover(Discover {
        task_id: task.task_id,
        release: task.release,
    })?;
    let candidate = discovered.entries.first().ok_or("no discoverable skill")?;
    let window = discovered.window.ok_or("missing admission window")?;
    Ok(Start {
        handoff_from_execution_id: None,
        request_id: Some(RequestId {
            principal: admission.principal.clone(),
            operation_id: format!("{operation}:start"),
            kind: OperationKind::Start as i32,
            window: Some(window.clone()),
        }),
        task_id: task.task_id,
        task_revision: task.revision,
        entry_id: candidate
            .entry
            .as_ref()
            .and_then(|entry| entry.entry.as_ref())
            .ok_or("missing entry")?
            .id
            .clone(),
        binding: candidate.binding.clone(),
        target: Some(boolean(true)),
        deadline_ms: window.deadline_ms,
        release: discovered.release,
        step: 0,
    })
}

fn change(
    record: &ExecutionRecord,
    actor: &str,
    operation: &str,
    kind: OperationKind,
    target: bool,
) -> Revise {
    let receipt = record.receipt.as_ref().unwrap();
    Revise {
        request_id: Some(RequestId {
            principal: actor.into(),
            operation_id: operation.into(),
            kind: kind as i32,
            window: record.window.clone(),
        }),
        update: Some(ExecutionUpdate {
            execution_id: receipt.execution_id,
            task_revision: receipt.task_revision,
            expected_revision: record.revision,
            binding: receipt.binding.clone(),
            target: Some(boolean(target)),
            deadline_ms: record.deadline_ms,
            event_id: record.choice.as_ref().map(|event| event.id),
        }),
    }
}

fn answer(revision: Revise) -> AnswerTaskChoice {
    AnswerTaskChoice {
        request_id: revision.request_id,
        update: revision.update,
    }
}

fn wait(client: &Client, id: u64, state: ExecutionState) -> FixtureResult<ExecutionRecord> {
    wait_revision(client, id, 1, state)
}

fn wait_revision(
    client: &Client,
    id: u64,
    minimum: u64,
    state: ExecutionState,
) -> FixtureResult<ExecutionRecord> {
    let stop = Instant::now() + TIMEOUT;
    loop {
        let record = client.query(ExecutionQuery::ExecutionId(id))?;
        if record.revision >= minimum && record.state() == state {
            return Ok(record);
        }
        assert!(
            Instant::now() < stop,
            "execution did not reach {state:?}: {record:?}"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn boolean(value: bool) -> Value {
    Value {
        scalar: Some(Scalar::Boolean(value)),
    }
}
