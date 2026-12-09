// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

mod choice;
mod composition;

use std::error::Error;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use onboard_skill_execution_sdk::client::{Client, ClientError};
use onboard_skill_execution_sdk::execution::{
    CancelTarget, Cancellation, Discover, ExecutionQuery, ExecutionState, Query, ReportQuery, Start,
};
use onboard_skill_execution_sdk::identity::{OperationKind, RequestId};
use onboard_skill_execution_sdk::skill::{EffectStatus, Scalar, Value, WalkTarget};
use onboard_skill_execution_sdk::task::{
    Guarantee, OrchestrationMode, QueryTask, SubmitTask, TaskQuery, TaskState,
};
use onboard_skill_execution_sdk::wire::{
    self, FailureCode, Interface, Operation, Outcome, Reply, Request,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let endpoint = args.next().ok_or("missing socket path")?;
    let expected_value: i64 = args.next().ok_or("missing expected reading")?.parse()?;
    let mode = args.next();
    let expect_refuted = mode.as_deref() == Some("refuted");
    let client = Client::new(&endpoint, TIMEOUT)?;
    let state_directory = args.next().map(PathBuf::from);
    let directory = state_directory
        .as_deref()
        .or_else(|| Path::new(&endpoint).parent())
        .ok_or("fixture endpoint has no parent")?;
    if matches!(
        mode.as_deref(),
        Some("after-restart" | "managed-timeout-restarted")
    ) {
        return check_restart(
            &client,
            directory,
            mode.as_deref() == Some("managed-timeout-restarted"),
        );
    }
    if mode.as_deref() == Some("managed-read") {
        let submission: SubmitTask =
            wire::read_frame(File::open(directory.join("submission.bin"))?)?;
        let original = submission.request_id.ok_or("missing original Task ID")?;
        let record = client.query_task(TaskQuery::Submission(original))?;
        assert_eq!(record.state(), TaskState::Active);
        return Ok(());
    }
    if mode.as_deref() == Some("managed-draining") {
        return check_managed_drain(&client, directory, false);
    }
    if mode.as_deref() == Some("managed-drained") {
        return check_managed_drain(&client, directory, true);
    }
    match mode.as_deref() {
        Some("compose-application") => return composition::application(&client),
        Some("compose-executor") => return composition::executor(&client, directory),
        Some("amend-future-application") => {
            return composition::amend_in_flight(
                &client,
                directory,
                OrchestrationMode::ApplicationDriven,
                1,
            );
        }
        Some("amend-future-executor") => {
            return composition::amend_in_flight(
                &client,
                directory,
                OrchestrationMode::ExecutorDriven,
                1,
            );
        }
        Some("amend-current") => {
            return composition::amend_in_flight(
                &client,
                directory,
                OrchestrationMode::ApplicationDriven,
                0,
            );
        }
        Some("withdraw") => return composition::withdrawal(&client, directory),
        Some("prior-application") => {
            return composition::previous_result(
                &client,
                directory,
                OrchestrationMode::ApplicationDriven,
                false,
            );
        }
        Some("prior-executor") => {
            return composition::previous_result(
                &client,
                directory,
                OrchestrationMode::ExecutorDriven,
                false,
            );
        }
        Some("prior-expiry") => {
            return composition::previous_result(
                &client,
                directory,
                OrchestrationMode::ApplicationDriven,
                true,
            );
        }
        Some("choice-delegator") => return choice::delegator(&client),
        Some("choice-expired-query") => return choice::expired_choice_task_query(&client),
        Some("choice-advancer") => return choice::advancer(&client, directory),
        Some("choice-executor") => return choice::executor(&client),
        Some("mixed-decisions") => return choice::mixed_decisions(&client, directory),
        Some(mode @ ("stop-choice" | "restart-choice")) => {
            return choice::stop_choice(&client, directory, mode == "restart-choice");
        }
        Some("s2-clarification") => return choice::s2_clarification(&client),
        Some(mode @ ("s2-withdraw" | "s2-unload" | "s2-denied")) => {
            return choice::s2_closed(&client, directory, mode);
        }
        Some("choice-after-amendment") => return choice::retained_after_amendment(&client),
        Some("local-decision-revision") => {
            return choice::local_decision_revision(&client, directory);
        }
        Some("stop-during-start") => return choice::stop_during_start(&client, directory),
        Some("recover-start-before-commit") => {
            return choice::recover_start(&client, directory, false);
        }
        Some("recover-start-after-commit") => {
            return choice::recover_start(&client, directory, true);
        }
        Some("stop-during-revision") => return choice::stop_during_revision(&client, directory),
        Some("recover-revision-before-commit") => {
            return choice::recover_revision(&client, directory, false);
        }
        Some("recover-revision-after-commit") => {
            return choice::recover_revision(&client, directory, true);
        }
        _ => {}
    }
    let preflight = client.preflight(0)?;
    let submit = SubmitTask {
        request_id: Some(RequestId {
            principal: preflight.principal.clone(),
            operation_id: "delegate-observation".to_owned(),
            kind: OperationKind::SubmitTask as i32,
            window: preflight.window.clone(),
        }),
        release: preflight.release.clone(),
        object: "fixture-sensor".to_owned(),
        contract_id: "observe-reading".to_owned(),
        goal: "Read the current observation".to_owned(),
        orchestration_mode: OrchestrationMode::ApplicationDriven as i32,
        guarantee: Guarantee::BestEffort as i32,
        method_version: None,
        targets: Vec::new(),
    };
    let reply = raw(
        &endpoint,
        99,
        Operation::SubmitTask(submit.clone()),
        Interface::Task,
    )?;
    assert!(
        matches!(reply, Outcome::Failure(reason) if reason.code() == FailureCode::ProtocolMismatch)
    );
    let task = client.submit_task(submit.clone())?;
    assert_eq!(client.submit_task(submit.clone())?, task);
    let mut changed = submit.clone();
    changed.goal = "Changed observation goal".to_owned();
    assert!(
        matches!(client.submit_task(changed), Err(ClientError::Rejected(reason)) if reason.code() == FailureCode::Conflict)
    );
    let discovery = client.discover(Discover {
        task_id: task.task_id,
        release: task.release.clone(),
    })?;
    let [candidate] = discovery.entries.as_slice() else {
        return Err("expected one read-only candidate".into());
    };
    let verification = candidate.entry.as_ref().ok_or("missing verified entry")?;
    assert_eq!(verification.verification_report_sha256.len(), 32);
    let entry = verification.entry.as_ref().ok_or("missing entry")?;
    let walk_target = mode.as_deref() == Some("walk-target");
    let mut start = Start {
        handoff_from_execution_id: None,
        request_id: Some(RequestId {
            principal: preflight.principal,
            operation_id: "read-observation".to_owned(),
            kind: OperationKind::Start as i32,
            window: discovery.window.clone(),
        }),
        task_id: task.task_id,
        task_revision: discovery.task_revision,
        entry_id: entry.id.clone(),
        binding: candidate.binding.clone(),
        target: Some(Value {
            scalar: Some(if walk_target {
                Scalar::WalkTarget(WalkTarget {
                    forward_mm_per_s: expected_value.try_into()?,
                    lateral_mm_per_s: -4,
                    yaw_mrad_per_s: 2,
                })
            } else {
                Scalar::Boolean(!expect_refuted)
            }),
        }),
        deadline_ms: discovery
            .window
            .ok_or("missing execution window")?
            .deadline_ms,
        release: discovery.release,
        step: 0,
    };
    if walk_target {
        let mut invalid = start.clone();
        if let Some(id) = invalid.request_id.as_mut() {
            id.operation_id = "walk-target-wrong-encoding".to_owned();
        }
        invalid.target = Some(Value {
            scalar: Some(Scalar::SignedInteger(expected_value)),
        });
        assert!(matches!(
            client.start(invalid),
            Err(ClientError::Rejected(reason)) if reason.code() == FailureCode::InvalidRequest
        ));
    }
    if let Some(mode) = mode.as_deref()
        && mode.starts_with("delayed-evidence-")
    {
        if mode == "delayed-evidence-timeout" {
            start.deadline_ms -= 9_600;
        }
        return check_delayed_evidence(&client, directory, start, mode, expected_value);
    }
    let mut early_id = start
        .request_id
        .clone()
        .ok_or("missing original execution request")?;
    early_id.operation_id = "early-cancel".to_owned();
    let mut wrong_kind = early_id.clone();
    wrong_kind.kind = OperationKind::Revise as i32;
    assert!(matches!(
        client.cancel(CancelTarget::OriginalStart(wrong_kind)),
        Err(ClientError::Rejected(reason)) if reason.code() == FailureCode::InvalidRequest
    ));
    let target = CancelTarget::OriginalStart(early_id.clone());
    let cancelled = client.cancel(target.clone())?;
    assert_eq!(
        cancelled.disposition(),
        Cancellation::RecordedBeforeAdmission
    );
    assert_eq!(client.cancel(target)?, cancelled);
    let original_id = start.request_id.replace(early_id.clone());
    assert!(
        matches!(client.start(start.clone()), Err(ClientError::Rejected(reason)) if reason.code() == FailureCode::Cancelled)
    );
    assert!(
        matches!(client.query(ExecutionQuery::Request(early_id)), Err(ClientError::Rejected(reason)) if reason.code() == FailureCode::Cancelled)
    );
    let mut changed = start.clone();
    changed.target = Some(Value {
        scalar: Some(Scalar::Boolean(expect_refuted)),
    });
    assert!(
        matches!(client.start(changed), Err(ClientError::Rejected(reason)) if reason.code() == FailureCode::Conflict)
    );
    start.request_id = original_id;
    let receipt = client.start(start.clone())?;
    assert_eq!(client.start(start.clone())?, receipt);
    let id = start
        .request_id
        .clone()
        .ok_or("missing original execution request")?;
    if matches!(mode.as_deref(), Some("before-restart" | "managed-pending")) {
        let expected = if mode.as_deref() == Some("managed-pending") {
            let deadline = Instant::now() + TIMEOUT;
            while client.query(ExecutionQuery::Request(id.clone()))?.state()
                != ExecutionState::AwaitingEvidence
            {
                assert!(
                    Instant::now() < deadline,
                    "managed observation did not enter synchronization"
                );
                thread::sleep(Duration::from_millis(2));
            }
            ExecutionState::AwaitingEvidence
        } else {
            wait_for_source(directory.join("source.entered"));
            ExecutionState::Running
        };
        wire::write_frame(File::create(directory.join("submission.bin"))?, &submit)?;
        wire::write_frame(File::create(directory.join("start.bin"))?, &start)?;
        let record = client.query(ExecutionQuery::Request(id))?;
        assert_eq!(record.state(), expected);
        assert_eq!(record.receipt, Some(receipt));
        println!(
            "task={} execution={} committed before host exit",
            task.task_id,
            record
                .receipt
                .ok_or("missing execution receipt")?
                .execution_id
        );
        return Ok(());
    }
    if mode.as_deref() == Some("cancel-in-flight") {
        wait_for_source(directory.join("source.entered"));
        let stop = Instant::now() + TIMEOUT;
        let target = CancelTarget::OriginalStart(id.clone());
        let cancelled = client.cancel(target.clone())?;
        assert_eq!(cancelled.disposition(), Cancellation::Requested);
        assert_eq!(cancelled.execution_id, Some(receipt.execution_id));
        assert_eq!(client.cancel(target)?, cancelled);
        let pending = client.query(ExecutionQuery::ExecutionId(receipt.execution_id))?;
        assert_eq!(pending.state(), ExecutionState::Cancelling);
        assert!(pending.report.is_none());
        let mut next_submit = submit.clone();
        next_submit
            .request_id
            .as_mut()
            .ok_or("missing competing submission ID")?
            .operation_id = "competing-task".to_owned();
        let next_task = client.submit_task(next_submit)?;
        let next = client.discover(Discover {
            task_id: next_task.task_id,
            release: next_task.release,
        })?;
        let mut competing = Start {
            handoff_from_execution_id: None,
            request_id: Some(RequestId {
                principal: id.principal.clone(),
                operation_id: "while-cancelling".to_owned(),
                kind: OperationKind::Start as i32,
                window: next.window,
            }),
            task_id: next_task.task_id,
            task_revision: next.task_revision,
            ..start
        };
        assert!(
            matches!(client.start(competing.clone()), Err(ClientError::Rejected(reason)) if reason.code() == FailureCode::CapacityUnavailable)
        );
        std::fs::write(directory.join("source.release"), [])?;
        loop {
            let settled = client.query(ExecutionQuery::Request(id.clone()))?;
            if settled.state() == ExecutionState::Cancelled {
                assert!(settled.report.is_none());
                break;
            }
            assert!(Instant::now() < stop, "cancelled execution did not settle");
            thread::sleep(Duration::from_millis(2));
        }
        let recorded = client.query_task(TaskQuery::TaskId(task.task_id))?;
        assert_eq!(recorded.state(), TaskState::Active);
        let settled = client.cancel(CancelTarget::ExecutionId(receipt.execution_id))?;
        assert_eq!(settled.disposition(), Cancellation::Settled);
        assert!(
            matches!(client.start(competing.clone()), Err(ClientError::Rejected(reason)) if reason.code() == FailureCode::CapacityUnavailable)
        );
        competing
            .request_id
            .as_mut()
            .ok_or("missing competing Start ID")?
            .operation_id = "after-cancellation".to_owned();
        let released = client.start(competing)?;
        assert_eq!(released.task_id, next_task.task_id);
        println!(
            "task={} execution={} cancellation=settled",
            task.task_id, receipt.execution_id
        );
        return Ok(());
    }
    let stop = Instant::now() + TIMEOUT;
    let record = loop {
        let record = client.query(ExecutionQuery::Request(id.clone()))?;
        if !matches!(
            record.state(),
            ExecutionState::Admitted | ExecutionState::Running
        ) {
            break record;
        }
        assert!(Instant::now() < stop, "execution did not settle");
        thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(record.receipt.as_ref(), Some(&receipt));
    assert_eq!(record.state(), ExecutionState::Finished);
    let raw_value = if expect_refuted {
        expected_value.wrapping_add(1)
    } else {
        expected_value
    };
    let effect = if expect_refuted {
        EffectStatus::Refuted
    } else {
        EffectStatus::Established
    };
    let report = record.report.as_ref().ok_or("missing execution report")?;
    let result = report.program.as_ref().ok_or("missing program result")?;
    assert_eq!(
        result.facts[0]
            .value
            .as_ref()
            .and_then(|value| value.scalar),
        Some(Scalar::SignedInteger(raw_value))
    );
    let observation = &result.facts[0].evidence[0];
    let frozen_sample = report
        .observation
        .as_ref()
        .ok_or("missing retained observation")?;
    assert_eq!(frozen_sample.reference.as_ref(), Some(observation));
    assert_eq!(
        frozen_sample.value.as_ref().and_then(|value| value.scalar),
        Some(Scalar::SignedInteger(expected_value)),
    );
    assert!(observation.sampled_at_ms <= report.sealed_at_ms);
    assert!(observation.valid_until_ms >= report.sealed_at_ms);
    assert_eq!(observation.binding.as_ref(), receipt.binding.as_ref());
    let effects = report.effects.as_ref().ok_or("missing effect result")?;
    assert_eq!(effects.verdicts[0].status(), effect);
    assert_eq!(effects.verdicts[0].evidence, result.facts[0].evidence);
    assert_eq!(
        client.query(ExecutionQuery::ExecutionId(receipt.execution_id))?,
        record
    );
    let submission =
        TaskQuery::Submission(submit.request_id.ok_or("missing original task request")?);
    let task_record = client.query_task(submission.clone())?;
    assert_eq!(
        task_record.state(),
        if expect_refuted {
            TaskState::Active
        } else {
            TaskState::Succeeded
        }
    );
    assert_eq!(task_record.executions, [receipt.execution_id]);
    assert_eq!(
        raw(
            &endpoint,
            99,
            Operation::QueryTask(QueryTask {
                query: Some(submission)
            }),
            Interface::Task
        )?,
        Outcome::TaskRecord(task_record),
    );
    assert_eq!(
        raw(
            &endpoint,
            99,
            Operation::Query(Query {
                query: Some(ExecutionQuery::Request(id))
            }),
            Interface::SkillExecution
        )?,
        Outcome::ExecutionRecord(record.clone()),
    );
    for operation in [
        Operation::QueryTask(QueryTask {
            query: Some(TaskQuery::TaskId(task.task_id)),
        }),
        Operation::Query(Query {
            query: Some(ExecutionQuery::ExecutionId(receipt.execution_id)),
        }),
        Operation::Query(Query {
            query: Some(ExecutionQuery::Report(ReportQuery {
                execution_id: receipt.execution_id,
                revision: record.revision,
            })),
        }),
        Operation::Query(Query {
            query: Some(ExecutionQuery::Device(receipt.execution_id)),
        }),
    ] {
        let interface = operation.interface();
        let reply = raw(&endpoint, 99, operation, interface)?;
        assert!(
            matches!(reply, Outcome::Failure(reason) if reason.code() == FailureCode::ProtocolMismatch)
        );
    }
    composition::assert_rejected(
        client.query_device(receipt.execution_id),
        FailureCode::NotAdmitted,
    );
    let cancelled = client.cancel(CancelTarget::ExecutionId(receipt.execution_id))?;
    assert_eq!(cancelled.disposition(), Cancellation::AlreadyTerminal);
    println!(
        "task={} execution={} raw={} observation={} effect={:?}",
        task.task_id, receipt.execution_id, raw_value, expected_value, effect
    );
    Ok(())
}

fn check_delayed_evidence(
    client: &Client,
    directory: &Path,
    start: Start,
    mode: &str,
    reading: i64,
) -> Result<(), Box<dyn Error>> {
    let original = start.request_id.clone().ok_or("missing Start identity")?;
    let receipt = client.start(start.clone())?;
    let query = || client.query(ExecutionQuery::Request(original.clone()));
    let stop = Instant::now() + TIMEOUT;
    let waiting = loop {
        let record = query()?;
        if record.state() == ExecutionState::AwaitingEvidence {
            break record;
        }
        assert!(
            Instant::now() < stop,
            "the sample did not enter synchronization"
        );
        thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(waiting.receipt.as_ref(), Some(&receipt));
    assert!(waiting.effective_revision.is_none());
    let waiting_report = waiting.report.ok_or("pending report is absent")?;
    assert_eq!(waiting_report.sealed_at_ms, 0);
    assert!(waiting_report.program.is_none());
    let original_sample = waiting_report
        .observation
        .ok_or("pending sample is absent")?;
    assert!(original_sample.value.is_none());
    assert_eq!(
        waiting_report
            .effects
            .ok_or("pending verdict is absent")?
            .verdicts[0]
            .status(),
        EffectStatus::AwaitingEvidence
    );
    let expected = match mode {
        "delayed-evidence-arrives" => ExecutionState::Finished,
        "delayed-evidence-cancel" => {
            let cancelled = client.cancel(CancelTarget::OriginalStart(original.clone()))?;
            assert_eq!(cancelled.disposition(), Cancellation::Settled);
            ExecutionState::Cancelled
        }
        "delayed-evidence-timeout" => {
            while query()?.state() != ExecutionState::TimedOut {
                assert!(
                    Instant::now() < stop,
                    "the execution deadline did not settle"
                );
                thread::sleep(Duration::from_millis(2));
            }
            ExecutionState::TimedOut
        }
        "delayed-evidence-mismatch" => ExecutionState::AwaitingEvidence,
        "delayed-evidence-expired-sample" => {
            let expires = original_sample
                .reference
                .as_ref()
                .ok_or("pending sample reference is absent")?
                .valid_until_ms;
            let now = client.preflight(0)?.now_ms;
            thread::sleep(Duration::from_millis(expires.saturating_sub(now) + 1));
            assert_eq!(query()?.state(), ExecutionState::AwaitingEvidence);
            ExecutionState::AwaitingEvidence
        }
        _ => return Err("unexpected delayed evidence fixture mode".into()),
    };
    let established = expected == ExecutionState::Finished;
    let mut gate = UnixStream::connect(directory.join("evidence.sock"))?;
    gate.set_read_timeout(Some(TIMEOUT))?;
    gate.write_all(&[u8::from(mode == "delayed-evidence-mismatch")])?;
    let mut accepted = [0];
    gate.read_exact(&mut accepted)?;
    assert_eq!(accepted, [u8::from(established)]);
    let record = loop {
        let record = query()?;
        if record.state() == expected {
            break record;
        }
        assert!(
            Instant::now() < stop,
            "the original execution did not settle"
        );
        thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(client.start(start)?, receipt);
    assert_eq!(record.receipt.as_ref(), Some(&receipt));
    let report = record.report.ok_or("execution report is absent")?;
    let sample = report.observation.ok_or("retained sample is absent")?;
    assert_eq!(sample.reference, original_sample.reference);
    let task = client.query_task(TaskQuery::TaskId(receipt.task_id))?;
    assert_eq!(task.executions, [receipt.execution_id]);
    if established {
        assert_eq!(record.effective_revision, Some(waiting.revision));
        assert_ne!(report.sealed_at_ms, 0);
        assert_eq!(
            sample.value.and_then(|value| value.scalar),
            Some(Scalar::SignedInteger(reading))
        );
        let effect = &report.effects.ok_or("effect verdict is absent")?.verdicts[0];
        assert_eq!(effect.status(), EffectStatus::Established);
        assert_eq!(effect.evidence.first(), sample.reference.as_ref());
        assert_eq!(task.state(), TaskState::Succeeded);
    } else {
        assert!(sample.value.is_none());
        assert!(record.effective_revision.is_none());
        assert_eq!(report.sealed_at_ms, 0);
        assert_eq!(task.state(), TaskState::Active);
    }
    assert_eq!(
        std::fs::read_to_string(directory.join("source.samples"))?,
        "sample\n"
    );
    println!(
        "execution={} state={expected:?} delivery={established}",
        receipt.execution_id
    );
    Ok(())
}

fn wait_for_source(path: PathBuf) {
    let timeout = Instant::now() + TIMEOUT;
    while !path.exists() {
        assert!(
            Instant::now() < timeout,
            "observation provider did not start"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn check_restart(
    client: &Client,
    directory: &Path,
    was_pending: bool,
) -> Result<(), Box<dyn Error>> {
    let submission: SubmitTask = wire::read_frame(File::open(directory.join("submission.bin"))?)?;
    let start: Start = wire::read_frame(File::open(directory.join("start.bin"))?)?;
    let task = client.submit_task(submission.clone())?;
    let execution = client.start(start.clone())?;
    assert_eq!(task.task_id, start.task_id);
    assert_eq!(execution.task_id, start.task_id);
    let id = start.request_id.ok_or("missing original Start ID")?;
    let record = client.query(ExecutionQuery::Request(id))?;
    let recorded = client.query_task(TaskQuery::Submission(
        submission.request_id.ok_or("missing original task ID")?,
    ))?;
    assert_eq!(record.receipt.as_ref(), Some(&execution));
    assert_eq!(recorded.executions, [execution.execution_id]);
    assert_eq!(recorded.state(), TaskState::Interrupted);
    assert_eq!(record.state(), ExecutionState::Interrupted);
    if was_pending {
        assert!(record.effective_revision.is_none());
        assert_eq!(
            record.report.as_ref().map(|report| report.sealed_at_ms),
            Some(0)
        );
    } else {
        assert!(record.report.is_none());
    }
    println!(
        "task={} execution={} interrupted after restart",
        task.task_id, execution.execution_id
    );
    Ok(())
}

fn check_managed_drain(
    client: &Client,
    directory: &Path,
    restarted: bool,
) -> Result<(), Box<dyn Error>> {
    let submission: SubmitTask = wire::read_frame(File::open(directory.join("submission.bin"))?)?;
    let start: Start = wire::read_frame(File::open(directory.join("start.bin"))?)?;
    let original = start
        .request_id
        .clone()
        .ok_or("missing original Start ID")?;
    let task = client.submit_task(submission.clone())?;
    let receipt = client.start(start.clone())?;
    let record = client.query(ExecutionQuery::Request(original.clone()))?;
    assert_eq!(record.receipt.as_ref(), Some(&receipt));
    if restarted {
        let admission = client.preflight(0)?;
        assert!(admission.window.unwrap().generation > original.window.unwrap().generation);
        assert_eq!(record.state(), ExecutionState::Finished);
        assert!(record.report.is_some());
        let task_record =
            client.query_task(TaskQuery::Submission(submission.request_id.unwrap()))?;
        assert_eq!(task_record.state(), TaskState::Succeeded);
        assert_eq!(task_record.executions, [receipt.execution_id]);
        println!(
            "Retained task {} and execution {} after drained process restart",
            task.task_id, receipt.execution_id
        );
    } else {
        assert_eq!(record.state(), ExecutionState::Running);
        composition::assert_rejected(client.preflight(0), FailureCode::Unavailable);
        let mut new_task = submission;
        new_task.request_id.as_mut().unwrap().operation_id = "new-task-during-drain".into();
        composition::assert_rejected(client.submit_task(new_task), FailureCode::NotAdmitted);
        let mut new_start = start;
        new_start.request_id.as_mut().unwrap().operation_id = "new-start-during-drain".into();
        composition::assert_rejected(client.start(new_start), FailureCode::NotAdmitted);
        println!(
            "Admission closed while original task {} and execution {} remained queryable",
            task.task_id, receipt.execution_id
        );
    }
    Ok(())
}

fn raw(
    endpoint: &str,
    version: u32,
    operation: Operation,
    interface: Interface,
) -> Result<Outcome, Box<dyn Error>> {
    let stream = UnixStream::connect(endpoint)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    wire::write_frame(
        &stream,
        &Request {
            interface: interface as i32,
            version,
            envelope_version: wire::QUERY_ENVELOPE_VERSION,
            operation: Some(operation),
        },
    )?;
    Ok(wire::read_frame::<Reply>(&stream)?
        .outcome
        .ok_or("missing wire outcome")?)
}
