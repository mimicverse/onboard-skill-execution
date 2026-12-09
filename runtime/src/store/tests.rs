// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use super::*;
use onboard_robot_control_sdk::Outcome as ControlOutcome;
use onboard_skill_execution_sdk::execution::DeviceReceipt;
use onboard_skill_execution_sdk::identity::Binding;
use onboard_skill_execution_sdk::skill::Scalar;
use onboard_skill_execution_sdk::wire::FailureCode;
use std::io::{self, Write};
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn live_manual_task_and_original_request_survive_finite_deadlines() -> Result<()> {
    let mut connection = Connection::open_in_memory()?;
    let tx = connection.transaction()?;
    store_schema::create(&tx)?;
    let finite = insert_task(
        &tx,
        &SubmitTask::default(),
        NonZeroU64::new(20),
        "owner",
        "owner",
    )?;
    let window = AdmissionWindow {
        generation: 1,
        clock_epoch: "fixture".into(),
        deadline_ms: 30,
        query_until_ms: 40,
        ..AdmissionWindow::default()
    };
    let original = RequestId {
        operation_id: "manual".into(),
        window: Some(window.clone()),
        ..RequestId::default()
    };
    let submitted = SubmitTask {
        request_id: Some(original.clone()),
        ..SubmitTask::default()
    };
    let manual = insert_task(&tx, &submitted, None, "owner", "owner")?;
    assert_eq!(next_deadline(&tx)?, Some(20));
    assert!(task(&tx, manual, "owner")?.unwrap().deadline.is_none());
    let execution = insert_execution(
        &tx,
        ExecutionReceipt {
            handoff_from_execution_id: None,
            supported_handoff: false,
            task_id: manual,
            deadline_ms: window.deadline_ms,
            binding: Some(Binding::default()),
            ..ExecutionReceipt::default()
        },
        &Value::default(),
    )?;
    let live = DeviceAction {
        execution_id: execution.execution_id,
        revision: 1,
        acquisition: Some(DeviceReceipt {
            outcome: serde_json::to_vec(&ControlOutcome::Granted {
                grant: 11,
                device_generation: 12,
                binding: "fixture".into(),
                resources: Vec::new(),
                mode: "fixture".into(),
                until: onboard_robot_control_sdk::BootTime {
                    boot: "fixture".into(),
                    ns: 30_000_000,
                },
            })
            .unwrap(),
            reason: String::new(),
        }),
        ..DeviceAction::default()
    };
    assert!(record_device(&tx, &live, None)?);
    complete_step(&tx, &execution)?;
    let task_after_adoption = task(&tx, manual, "owner")?.unwrap();
    assert_eq!(task_after_adoption.state, TaskState::Active);
    assert_eq!(task_after_adoption.next_step, 1);
    assert!(task_after_adoption.current_execution.is_none());
    remember(
        &tx,
        &original,
        Some(b"original"),
        &Outcome::TaskReceipt(task_receipt(manual, 1, &submitted, "owner")),
    )?;
    assert_eq!(expire(&tx, 100)?, Some(20));
    assert_eq!(next_deadline(&tx)?, None);
    assert_eq!(
        task(&tx, finite, "owner")?.unwrap().state,
        TaskState::TimedOut
    );
    assert_eq!(
        task(&tx, manual, "owner")?.unwrap().state,
        TaskState::Active
    );
    let mut cursor = RequestExpiry::default();
    prune_next_request(&tx, "fixture", &mut cursor, 100)?;
    assert_eq!(
        prior(&tx, &original)?.unwrap().digest.as_deref(),
        Some(b"original".as_slice())
    );

    interrupt_task(&tx, manual, "operator stopped the run")?;
    assert_eq!(
        task(&tx, manual, "owner")?.unwrap().state,
        TaskState::Interrupted
    );
    cursor.rewind_to(window.query_until_ms)?;
    prune_next_request(&tx, "fixture", &mut cursor, 100)?;
    assert!(prior(&tx, &original)?.is_some());
    let stopped = DeviceAction {
        release: Some(DeviceReceipt {
            outcome: serde_json::to_vec(&ControlOutcome::Closed {
                grant: 11,
                device_generation: Some(12),
                handed_back: true,
                world_reset_verified: false,
                evidence: "confirmed fixture handback".into(),
            })
            .unwrap(),
            reason: String::new(),
        }),
        ..live
    };
    assert!(record_device(&tx, &stopped, None)?);
    cursor.rewind_to(window.query_until_ms)?;
    prune_next_request(&tx, "fixture", &mut cursor, 100)?;
    assert!(prior(&tx, &original)?.is_none());
    assert_eq!(device_readback(&tx, execution.execution_id)?.0, stopped);
    Ok(())
}

#[test]
fn prepared_admission_opens_once_and_stays_closed_after_drain() -> Result<()> {
    let path = std::env::temp_dir().join(format!(
        "skill-prepared-admission-{}-{}.sqlite",
        std::process::id(),
        crate::now_ms()
    ));
    let slots = device_lookup_slots(0)?;
    let mut store = Store::open(&path, "fixture", 2, slots, AdmissionState::Prepared)?;
    assert_eq!(store.generation, 1);
    assert!(!admissions_open(&store.connection)?);
    let tx = store.transaction()?;
    begin_managed_drain(&tx, None)?;
    assert!(!activate_admissions(&tx)?);
    tx.commit()?;
    drop(store);

    let mut store = Store::open(&path, "fixture", 2, slots, AdmissionState::Prepared)?;
    assert_eq!(store.generation, 2);
    let tx = store.transaction()?;
    assert!(!admissions_open(&tx)?);
    assert!(activate_admissions(&tx)?);
    assert!(admissions_open(&tx)?);
    assert!(!activate_admissions(&tx)?);
    close_admissions(&tx)?;
    assert!(!activate_admissions(&tx)?);
    tx.commit()?;
    drop(store);

    let store = Store::open(&path, "fixture", 2, slots, AdmissionState::Open)?;
    assert_eq!(store.generation, 3);
    assert!(admissions_open(&store.connection)?);
    drop(store);
    std::fs::remove_file(path)?;
    Ok(())
}

#[test]
fn managed_drain_keeps_late_handback_without_reporting_success() -> Result<()> {
    let path = std::env::temp_dir().join(format!(
        "skill-drain-handback-{}-{}.sqlite",
        std::process::id(),
        crate::now_ms()
    ));
    let mut store = Store::open(
        &path,
        "fixture",
        2,
        device_lookup_slots(0)?,
        AdmissionState::Open,
    )?;
    let tx = store.transaction()?;
    let task_id = insert_task(
        &tx,
        &SubmitTask::default(),
        NonZeroU64::new(10),
        "owner",
        "owner",
    )?;
    let execution = insert_execution(
        &tx,
        ExecutionReceipt {
            handoff_from_execution_id: None,
            supported_handoff: false,
            task_id,
            deadline_ms: 10,
            binding: Some(Binding::default()),
            ..ExecutionReceipt::default()
        },
        &Value::default(),
    )?;
    let id = execution.execution_id;
    cancel_execution(&tx, id, ExecutionState::Admitted, "fixture cancellation")?;
    let action = DeviceAction {
        execution_id: id,
        revision: 1,
        acquisition: Some(DeviceReceipt {
            outcome: serde_json::to_vec(&ControlOutcome::Closed {
                grant: 1,
                device_generation: Some(7),
                handed_back: true,
                world_reset_verified: false,
                evidence: "fixture confirmation".into(),
            })
            .unwrap(),
            reason: String::new(),
        }),
        ..Default::default()
    };
    assert!(record_device(&tx, &action, None)?);
    tx.commit()?;

    store.limit_settlement(500);
    store.record_drain_handback_time(499);
    let in_time = Instant::now() + Duration::from_secs(2);
    assert!(store.finish_managed_drain(in_time, Some(id))?);
    assert!(matches!(
        store.finish_managed_drain(Instant::now(), Some(id)),
        Err(Error::DrainTimedOut)
    ));
    store.record_drain_handback_time(500);
    assert!(matches!(
        store.finish_managed_drain(in_time, Some(id)),
        Err(Error::DrainTimedOut)
    ));
    assert_eq!(device_readback(&store.connection, id)?.0, action);
    drop(store);
    std::fs::remove_file(path)?;
    Ok(())
}

#[test]
fn managed_drain_cancels_running_and_queued_device_work() -> Result<()> {
    let mut database = Connection::open_in_memory()?;
    let tx = database.transaction()?;
    store_schema::create(&tx)?;
    tx.execute("INSERT INTO host VALUES (1, 1, 1)", [])?;
    let insert = |entry: &str| {
        let id = insert_task(
            &tx,
            &SubmitTask::default(),
            NonZeroU64::new(10),
            "owner",
            "owner",
        )?;
        insert_execution(
            &tx,
            ExecutionReceipt {
                handoff_from_execution_id: None,
                supported_handoff: false,
                task_id: id,
                entry_id: entry.into(),
                deadline_ms: 10,
                binding: Some(Binding::default()),
                ..ExecutionReceipt::default()
            },
            &Value::default(),
        )
    };
    let active = insert("device")?;
    let queued = insert("device")?;
    let read_only = insert("read-only")?;
    let entries = Some(r#"["device"]"#);
    let (work, _) = claim_work(&tx, 1, entries, true, None, None)?.expect("the first device job");
    assert_eq!(work.receipt, active);
    assert_eq!(
        begin_managed_drain(&tx, entries)?,
        Some(active.execution_id)
    );
    assert!(!admissions_open(&tx)?);
    assert!(claim_work(&tx, 1, entries, true, None, None)?.is_none());
    assert_eq!(
        execution_status(&tx, queued.execution_id, "owner")?
            .unwrap()
            .0,
        ExecutionState::Cancelled
    );
    assert_eq!(
        execution_status(&tx, active.execution_id, "owner")?
            .unwrap()
            .0,
        ExecutionState::Cancelling
    );
    for id in [active.task_id, queued.task_id] {
        assert_eq!(
            task(&tx, id, "owner")?.unwrap().state,
            TaskState::Interrupted
        );
    }
    let (work, _) =
        claim_work(&tx, 1, entries, false, None, None)?.expect("the admitted read-only job");
    assert_eq!(work.receipt, read_only);
    Ok(())
}

#[test]
fn expired_device_requests_remain_readable_without_rescheduling_their_deadline() -> Result<()> {
    let mut database = Connection::open_in_memory()?;
    let tx = database.transaction()?;
    store_schema::create(&tx)?;
    let window = AdmissionWindow {
        generation: 1,
        deadline_ms: 10,
        query_until_ms: 20,
        clock_epoch: "current".into(),
        ..AdmissionWindow::default()
    };
    let task_request = RequestId {
        operation_id: "task".into(),
        window: Some(window.clone()),
        ..RequestId::default()
    };
    let submitted = SubmitTask {
        request_id: Some(task_request.clone()),
        ..SubmitTask::default()
    };
    let task_id = insert_task(&tx, &submitted, NonZeroU64::new(10), "owner", "owner")?;
    let receipt = insert_execution(
        &tx,
        ExecutionReceipt {
            handoff_from_execution_id: None,
            supported_handoff: false,
            task_id,
            deadline_ms: 10,
            binding: Some(Binding::default()),
            ..ExecutionReceipt::default()
        },
        &Value::default(),
    )?;
    let execution_id = receipt.execution_id;
    let pending = DeviceAction {
        execution_id,
        revision: 1,
        release: Some(DeviceReceipt::default()),
        ..DeviceAction::default()
    };
    assert!(record_device(&tx, &pending, None)?);
    remember(
        &tx,
        &task_request,
        Some(b"task-content"),
        &Outcome::TaskReceipt(task_receipt(task_id, 1, &submitted, "owner")),
    )?;
    let mut tracked = vec![task_request];
    let outcomes = [
        ("start", Outcome::ExecutionReceipt(receipt), true),
        (
            "current-revision",
            Outcome::RevisionReceipt(onboard_skill_execution_sdk::execution::RevisionReceipt {
                execution_id,
                revision: 1,
                consumed_event_id: None,
            }),
            true,
        ),
        (
            "different-revision",
            Outcome::RevisionReceipt(onboard_skill_execution_sdk::execution::RevisionReceipt {
                execution_id,
                revision: 2,
                consumed_event_id: None,
            }),
            false,
        ),
        (
            "cancelled-before-admission",
            crate::admission::failure(FailureCode::Cancelled, "fixture disposition"),
            false,
        ),
    ];
    let mut settled = Vec::new();
    for (operation, outcome, retain) in outcomes {
        let id = RequestId {
            operation_id: operation.into(),
            window: Some(window.clone()),
            ..RequestId::default()
        };
        let digest = (operation != "cancelled-before-admission").then_some(b"content".as_slice());
        remember(&tx, &id, digest, &outcome)?;
        if retain {
            tracked.push(id);
        } else {
            settled.push(id);
        }
    }
    assert_eq!(expire(&tx, 20)?, Some(10));
    assert_eq!(expire(&tx, 20)?, None);
    assert_eq!(open_cancellations(&tx, 1, 19)?, 1);
    assert_eq!(open_cancellations(&tx, 1, 20)?, 0);
    let mut cursor = RequestExpiry::default();
    assert_eq!(next_request_expiration(&tx, "current", &cursor)?, Some(20));
    for _ in 0..tracked.len() + settled.len() {
        assert_eq!(next_request_expiration(&tx, "current", &cursor)?, Some(20));
        prune_next_request(&tx, "current", &mut cursor, 20)?;
    }
    assert_eq!(next_request_expiration(&tx, "current", &cursor)?, None);
    for id in &settled {
        assert!(prior(&tx, id)?.is_none());
    }
    for id in &tracked {
        assert!(prior(&tx, id)?.is_some());
    }
    let closed = DeviceAction {
        release: Some(DeviceReceipt {
            outcome: serde_json::to_vec(&ControlOutcome::Closed {
                grant: 1,
                device_generation: Some(1),
                handed_back: true,
                world_reset_verified: false,
                evidence: "confirmed fixture handback".into(),
            })
            .unwrap(),
            reason: String::new(),
        }),
        ..pending
    };
    assert!(record_device(&tx, &closed, None)?);
    cursor.rewind_to(window.query_until_ms)?;
    for _ in &tracked {
        prune_next_request(&tx, "current", &mut cursor, 21)?;
    }
    assert_eq!(next_request_expiration(&tx, "current", &cursor)?, None);
    for id in &tracked {
        assert!(prior(&tx, id)?.is_none());
    }
    assert_eq!(device_readback(&tx, execution_id)?.0, closed);
    Ok(())
}

#[test]
fn failed_explicit_cancel_retains_expired_requests_until_its_retry_settles() -> Result<()> {
    use onboard_skill_execution_sdk::execution::DeviceSubmission;

    let mut database = Connection::open_in_memory()?;
    let tx = database.transaction()?;
    store_schema::create(&tx)?;
    let submission_window = AdmissionWindow {
        generation: 1,
        deadline_ms: 10,
        query_until_ms: 20,
        clock_epoch: "current".into(),
        ..AdmissionWindow::default()
    };
    let start_window = AdmissionWindow {
        deadline_ms: 15,
        query_until_ms: 25,
        ..submission_window.clone()
    };
    let submit_id = RequestId {
        operation_id: "submit".into(),
        window: Some(submission_window),
        ..RequestId::default()
    };
    let start_id = RequestId {
        operation_id: "start".into(),
        window: Some(start_window.clone()),
        ..RequestId::default()
    };
    let submit = SubmitTask {
        request_id: Some(submit_id.clone()),
        ..SubmitTask::default()
    };
    let task_id = insert_task(&tx, &submit, None, "owner", "owner")?;
    let execution = insert_execution(
        &tx,
        ExecutionReceipt {
            handoff_from_execution_id: None,
            supported_handoff: false,
            task_id,
            deadline_ms: 15,
            operation_window: Some(start_window),
            binding: Some(Binding::default()),
            ..ExecutionReceipt::default()
        },
        &Value::default(),
    )?;
    let execution_id = execution.execution_id;
    let closed = |handed_back| DeviceReceipt {
        outcome: serde_json::to_vec(&ControlOutcome::Closed {
            grant: 7,
            device_generation: Some(9),
            handed_back,
            world_reset_verified: false,
            evidence: String::new(),
        })
        .unwrap(),
        reason: String::new(),
    };
    let mut device = DeviceAction {
        execution_id,
        revision: 1,
        acquisition: Some(closed(true)),
        release: Some(closed(false)),
        recovery_release: Some(DeviceSubmission {
            operation: 3,
            receipt: Some(closed(true)),
        }),
        cancel_release: Some(DeviceSubmission {
            operation: 4,
            receipt: Some(closed(false)),
        }),
        ..DeviceAction::default()
    };
    assert!(record_device(&tx, &device, None)?);
    let submitted = Outcome::TaskReceipt(task_receipt(task_id, 1, &submit, "owner"));
    remember(&tx, &submit_id, Some(b"submit"), &submitted)?;
    remember(
        &tx,
        &start_id,
        Some(b"start"),
        &Outcome::ExecutionReceipt(execution),
    )?;

    let mut cursor = RequestExpiry::default();
    for _ in 0..2 {
        prune_next_request(&tx, "current", &mut cursor, 25)?;
    }
    for id in [&submit_id, &start_id] {
        assert!(prior(&tx, id)?.is_some());
    }
    assert_eq!(next_request_expiration(&tx, "current", &cursor)?, None);
    assert!(request_has_device_obligation(
        &tx,
        &submitted,
        true,
        &mut BTreeMap::new()
    )?);
    assert!(!request_has_device_obligation(
        &tx,
        &submitted,
        false,
        &mut BTreeMap::new()
    )?);

    device.cancel_recovery_release = Some(DeviceSubmission {
        operation: 5,
        receipt: Some(DeviceReceipt::default()),
    });
    assert!(record_device(&tx, &device, None)?);
    assert!(request_has_device_obligation(
        &tx,
        &submitted,
        false,
        &mut BTreeMap::new()
    )?);
    device.cancel_recovery_release.as_mut().unwrap().receipt = Some(closed(false));
    assert!(record_device(&tx, &device, None)?);
    assert!(request_has_device_obligation(
        &tx,
        &submitted,
        true,
        &mut BTreeMap::new()
    )?);
    assert!(!request_has_device_obligation(
        &tx,
        &submitted,
        false,
        &mut BTreeMap::new()
    )?);
    device
        .cancel_recovery_history
        .push(device.cancel_recovery_release.take().unwrap());
    device.cancel_recovery_release = Some(DeviceSubmission {
        operation: 6,
        receipt: Some(closed(true)),
    });
    assert!(record_device(&tx, &device, None)?);
    let (epoch, boundary) = request_revisit_boundary(&tx, execution_id)?;
    assert_eq!((epoch.as_str(), boundary), ("current", 20));
    cursor.rewind_to(boundary)?;
    for _ in 0..2 {
        prune_next_request(&tx, "current", &mut cursor, 25)?;
    }
    for id in [&submit_id, &start_id] {
        assert!(prior(&tx, id)?.is_none());
    }
    assert_eq!(device_readback(&tx, execution_id)?.0, device);
    Ok(())
}

#[test]
fn previous_boot_device_requests_become_reclaimable_after_handback() -> Result<()> {
    let mut database = Connection::open_in_memory()?;
    let tx = database.transaction()?;
    store_schema::create(&tx)?;
    let submission = |clock_epoch: &str| SubmitTask {
        request_id: Some(RequestId {
            window: Some(AdmissionWindow {
                clock_epoch: clock_epoch.into(),
                ..AdmissionWindow::default()
            }),
            ..RequestId::default()
        }),
        ..SubmitTask::default()
    };
    let submitted = submission("previous");
    let task_id = insert_task(&tx, &submitted, NonZeroU64::new(100), "owner", "owner")?;
    let receipt = insert_execution(
        &tx,
        ExecutionReceipt {
            handoff_from_execution_id: None,
            supported_handoff: false,
            task_id,
            task_revision: 1,
            deadline_ms: 100,
            binding: Some(Binding::default()),
            ..ExecutionReceipt::default()
        },
        &Value::default(),
    )?;
    let mut action = DeviceAction {
        execution_id: receipt.execution_id,
        revision: 1,
        release: Some(DeviceReceipt {
            outcome: serde_json::to_vec(&ControlOutcome::Pending).unwrap(),
            reason: String::new(),
        }),
        ..DeviceAction::default()
    };
    assert!(record_device(&tx, &action, None)?);
    let unrelated_task = insert_task(
        &tx,
        &submission("current"),
        NonZeroU64::new(100),
        "owner",
        "owner",
    )?;
    let unrelated = insert_execution(
        &tx,
        ExecutionReceipt {
            handoff_from_execution_id: None,
            supported_handoff: false,
            task_id: unrelated_task,
            task_revision: 1,
            deadline_ms: 100,
            binding: Some(Binding::default()),
            ..ExecutionReceipt::default()
        },
        &Value::default(),
    )?;
    // A whole-history device scan would attempt to decode this unrelated row.
    tx.execute(
        "UPDATE executions SET device = X'80' WHERE id = ?1",
        [integer(unrelated.execution_id)?],
    )?;
    assert_eq!(
        execution_window(&tx, action.execution_id)?.clock_epoch,
        "previous"
    );
    assert_eq!(
        execution_window(&tx, unrelated.execution_id)?.clock_epoch,
        "current"
    );

    let outcomes = [
        Outcome::TaskReceipt(task_receipt(task_id, 1, &submitted, "owner")),
        Outcome::ExecutionReceipt(receipt),
        crate::admission::failure(FailureCode::NotAdmitted, "fixture disposition"),
    ];
    let mut ids = Vec::new();
    for (position, outcome) in outcomes.into_iter().enumerate() {
        let id = RequestId {
            operation_id: position.to_string(),
            window: Some(AdmissionWindow {
                generation: if position < 2 { 1 } else { 2 },
                clock_epoch: "previous".into(),
                ..AdmissionWindow::default()
            }),
            ..RequestId::default()
        };
        remember(&tx, &id, None, &outcome)?;
        ids.push(id);
    }
    prune_previous_boot_requests(&tx, "current", 1)?;
    for id in &ids {
        assert!(prior(&tx, id)?.is_some());
    }

    action.release.as_mut().unwrap().outcome = serde_json::to_vec(&ControlOutcome::Closed {
        grant: 1,
        device_generation: Some(1),
        handed_back: true,
        world_reset_verified: false,
        evidence: "confirmed fixture handback".into(),
    })
    .unwrap();
    assert!(record_device(&tx, &action, None)?);
    prune_previous_boot_requests(&tx, "current", 1)?;
    assert!(prior(&tx, &ids[0])?.is_none());
    assert!(prior(&tx, &ids[1])?.is_none());
    assert!(prior(&tx, &ids[2])?.is_some());
    assert_eq!(device_readback(&tx, action.execution_id)?.0, action);
    Ok(())
}

#[test]
fn closing_admissions_unblocks_a_query_waiting_for_its_client() {
    let path = std::env::temp_dir().join(format!(
        "skill-query-stop-{}-{}.sqlite",
        std::process::id(),
        crate::now_ms()
    ));
    let mut store = Store::open(
        &path,
        "fixture",
        2,
        device_lookup_slots(1).unwrap(),
        AdmissionState::Open,
    )
    .unwrap();
    let (mut reply, _client) = UnixStream::pair().unwrap();
    rustix::net::sockopt::set_socket_send_buffer_size(&reply, 4096).unwrap();
    reply.set_nonblocking(true).unwrap();
    let mut fill = Ok(0);
    while fill.is_ok() {
        fill = reply.write(&[0; 4096]);
    }
    assert_eq!(fill.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    reply.set_nonblocking(false).unwrap();
    reply
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let (settlement, _provider) = UnixStream::pair().unwrap();
    for (owner, socket) in [
        (DeviceLookupOwner::Query(0), reply.try_clone().unwrap()),
        (DeviceLookupOwner::Settlement, settlement),
    ] {
        *store.device_lookup(owner) = Some(DeviceLookup {
            deadline_ms: u64::MAX,
            until_cancelled: None,
            predecessor_task: None,
            socket,
        });
    }
    let (sent, received) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || sent.send(reply.write_all(b"receipt")).unwrap());
        assert!(received.recv_timeout(Duration::from_millis(20)).is_err());
        store.revoke_device_queries();
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    });
    assert!(store.device_lookup(DeviceLookupOwner::Settlement).is_some());
    drop(store);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn revision_discards_evidence_delivered_before_the_next_claim()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!(
        "skill-revision-{}-{}.sqlite",
        std::process::id(),
        crate::now_ms()
    ));
    let mut store = Store::open(
        &path,
        "fixture",
        2,
        device_lookup_slots(0)?,
        AdmissionState::Open,
    )?;
    let target = Value {
        scalar: Some(Scalar::Boolean(true)),
    };
    let tx = store.transaction()?;
    let task_id = insert_task(
        &tx,
        &SubmitTask::default(),
        NonZeroU64::new(100),
        "owner",
        "owner",
    )?;
    let receipt = insert_execution(
        &tx,
        ExecutionReceipt {
            handoff_from_execution_id: None,
            supported_handoff: false,
            task_id,
            task_revision: 1,
            deadline_ms: 100,
            binding: Some(Binding::default()),
            ..ExecutionReceipt::default()
        },
        &target,
    )?;
    let (work, _) = claim_work(&tx, 1, None, false, None, None)?.expect("original execution");
    assert!(finish(
        &tx,
        &work,
        ExecutionState::AwaitingEvidence,
        None,
        "",
        false,
        false
    )?);
    tx.commit()?;
    let sample = Observation {
        value: Some(target.clone()),
        ..Observation::default()
    };
    assert!(deliver_observation(
        &store.connection,
        receipt.execution_id,
        1,
        2,
        &sample
    )?);
    let tx = store.transaction()?;
    apply_revision(&tx, receipt.execution_id, 2, 100, &target, None)?;
    let (revised, synchronized) =
        claim_work(&tx, 3, None, false, None, None)?.expect("revised execution");
    tx.commit()?;
    drop(store);
    std::fs::remove_file(path)?;
    assert_eq!(revised.receipt, receipt);
    assert_eq!(revised.revision, 2);
    assert!(synchronized.is_none());
    Ok(())
}
