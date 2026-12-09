// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::error::Error;
use std::fs::File;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use onboard_task_api::client::{Client, ClientError, SubmissionWithdrawal};
use onboard_task_api::identity::{OperationKind, RequestId};
use onboard_task_api::task::{
    Guarantee, OrchestrationMode, SubmitTask, TaskPreflight, TaskQuery, TaskState,
};
use onboard_task_api::value::{Scalar, Value};
use onboard_task_api::wire::{self, FailureCode, Interface, Operation, Outcome, Reply, Request};

const TIMEOUT: Duration = Duration::from_secs(5);

fn main() -> Result<(), Box<dyn Error>> {
    let mut arguments = std::env::args_os().skip(1);
    let endpoint = arguments.next().ok_or("missing runtime socket")?;
    let original = arguments.next().ok_or("missing original operation path")?;
    let client = Client::new(&endpoint, TIMEOUT)?;
    let withdrawn = Path::new(&original).with_extension("withdrawn.pb");
    if Path::new(&original).exists() {
        let fenced: RequestId = wire::read_frame(File::open(withdrawn)?)?;
        assert!(matches!(
            client.withdraw_submission(fenced.clone())?,
            SubmissionWithdrawal::PreventedAdmission
        ));
        assert_eq!(
            disposition(&client, TaskQuery::Submission(fenced))?,
            FailureCode::Cancelled
        );
        let id: RequestId = wire::read_frame(File::open(&original)?)?;
        let query = TaskQuery::Submission(id);
        assert_eq!(
            disposition(&client, query.clone())?,
            FailureCode::NotAdmitted
        );
        let stop = Instant::now() + TIMEOUT;
        loop {
            match disposition(&client, query.clone())? {
                FailureCode::Expired => break,
                FailureCode::NotAdmitted if Instant::now() < stop => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                unexpected => {
                    return Err(format!("unexpected original disposition: {unexpected:?}").into());
                }
            }
        }
        println!("Task-only client recovered NotAdmitted and then Expired");
        return Ok(());
    }

    let socket = UnixStream::connect(&endpoint)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    wire::write_frame(
        &socket,
        &Request {
            interface: Interface::Task as i32,
            version: wire::PROTOCOL_VERSION + 1,
            envelope_version: wire::QUERY_ENVELOPE_VERSION,
            operation: Some(Operation::TaskPreflight(TaskPreflight { deadline_ms: 0 })),
        },
    )?;
    assert!(matches!(wire::read_frame::<Reply>(&socket)?.outcome,
        Some(Outcome::Failure(failure)) if failure.code() == FailureCode::ProtocolMismatch));

    let admission = client.preflight(0)?;
    let submitted = RequestId {
        principal: admission.principal,
        operation_id: "standalone-task-contract".into(),
        kind: OperationKind::SubmitTask as i32,
        window: admission.window,
    };
    let submission = SubmitTask {
        request_id: Some(submitted.clone()),
        release: admission.release,
        goal: "Read the fixture twice".into(),
        object: "fixture-sensor".into(),
        contract_id: "observe-twice".into(),
        orchestration_mode: OrchestrationMode::ExecutorDriven as i32,
        guarantee: Guarantee::BestEffort as i32,
        method_version: Some("1".into()),
        targets: vec![
            Value {
                scalar: Some(Scalar::Boolean(true))
            };
            2
        ],
    };
    let receipt = client.submit_task(submission.clone())?;
    let stop = Instant::now() + TIMEOUT;
    loop {
        let record = client.query_task(TaskQuery::Submission(submitted.clone()))?;
        assert_eq!(record.receipt.as_ref(), Some(&receipt));
        if record.state() == TaskState::Succeeded {
            assert_eq!(record.executions.len(), 2);
            break;
        }
        assert_eq!(record.state(), TaskState::Active);
        assert!(
            Instant::now() < stop,
            "the executor-driven task did not finish"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let SubmissionWithdrawal::Task(terminal) = client.withdraw_submission(submitted.clone())?
    else {
        return Err("the finished submission lost its task".into());
    };
    assert_eq!(terminal.state(), TaskState::Succeeded);
    assert_eq!(terminal.receipt.as_ref(), Some(&receipt));

    let mut fenced = submitted.clone();
    fenced.operation_id = "withdraw-before-submission".into();
    assert_eq!(
        disposition(&client, TaskQuery::Submission(fenced.clone()))?,
        FailureCode::PendingReconciliation
    );
    let mut foreign = fenced.clone();
    foreign.principal.push_str("-foreign");
    assert!(matches!(client.withdraw_submission(foreign),
        Err(ClientError::Rejected(failure)) if failure.code() == FailureCode::Forbidden));
    assert!(matches!(
        client.withdraw_submission(fenced.clone())?,
        SubmissionWithdrawal::PreventedAdmission
    ));
    let mut late = submission.clone();
    late.request_id = Some(fenced.clone());
    for _ in 0..2 {
        assert!(matches!(client.submit_task(late.clone()),
            Err(ClientError::Rejected(failure)) if failure.code() == FailureCode::Cancelled));
    }
    late.goal.push_str(" again");
    assert!(matches!(client.submit_task(late),
        Err(ClientError::Rejected(failure)) if failure.code() == FailureCode::Conflict));
    wire::write_frame(File::create(withdrawn)?, &fenced)?;

    let mut ready = submitted;
    ready.operation_id = "withdraw-after-submission".into();
    let receipt = client.submit_task(SubmitTask {
        request_id: Some(ready.clone()),
        orchestration_mode: OrchestrationMode::ApplicationDriven as i32,
        ..submission
    })?;
    for _ in 0..2 {
        let SubmissionWithdrawal::Task(record) = client.withdraw_submission(ready.clone())? else {
            return Err("withdrawal did not return the accepted task".into());
        };
        assert_eq!(record.state(), TaskState::Interrupted);
        assert_eq!(record.receipt.as_ref(), Some(&receipt));
        assert!(record.executions.is_empty());
        assert_eq!(
            *record,
            client.query_task(TaskQuery::Submission(ready.clone()))?
        );
    }
    println!(
        "Task-only client verified withdrawal before and after submission, replay and principal isolation"
    );
    let next = client.preflight(client.preflight(0)?.now_ms + 1500)?;
    let retained = RequestId {
        principal: next.principal,
        operation_id: "untouched-original-task-operation".into(),
        kind: OperationKind::SubmitTask as i32,
        window: next.window,
    };
    wire::write_frame(File::create(original)?, &retained)?;
    assert_eq!(
        disposition(&client, TaskQuery::Submission(retained.clone()))?,
        FailureCode::PendingReconciliation
    );
    let mut prior_boot = retained;
    prior_boot
        .window
        .as_mut()
        .ok_or("missing admission window")?
        .clock_epoch
        .push_str("-prior");
    assert_eq!(
        disposition(&client, TaskQuery::Submission(prior_boot))?,
        FailureCode::PendingReconciliation
    );
    println!(
        "Task-only client verified protocol mismatch, two steps and reconciliation across boots"
    );
    Ok(())
}

fn disposition(client: &Client, query: TaskQuery) -> Result<FailureCode, Box<dyn Error>> {
    match client.query_task(query) {
        Err(ClientError::Rejected(failure)) => Ok(failure.code()),
        result => Err(format!("expected an original-operation disposition: {result:?}").into()),
    }
}
