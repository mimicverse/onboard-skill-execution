// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

mod admission;
mod choice;
mod device;
mod execution;
mod task;
#[cfg(test)]
mod tests;

pub(crate) use admission::{
    AdmissionState, RequestExpiry, activate_admissions, admission_state, admission_status,
    admissions_open, attach_cancelled_content, begin_managed_drain, close_admissions, expire,
    next_deadline, next_request_expiration, open_cancellations, prior, prune_next_request,
    prune_previous_boot_requests, remember, request_has_device_obligation,
};
pub(crate) use choice::{executor_choices, open_choice};
pub(crate) use device::{
    device_readback, execution_binding_revision, execution_device, execution_window, record_device,
    request_revisit_boundary,
};
pub(crate) use execution::{
    apply_revision, callback_active, cancel_execution, claim_work, deliver_observation, execution,
    execution_status, finish, first_execution, handoff_successor, in_use, insert_execution,
    preceding_report, revision_report,
};
pub(crate) use task::{
    active_task_count, amend_task, bound_window, complete_step, current_task_for_execution,
    executor_candidates, insert_task, interrupt_task, task, task_active, task_decision_note,
    task_receipt, task_record,
};

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::net::Shutdown;
use std::num::{NonZeroU64, NonZeroUsize};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Instant;

use onboard_skill_execution_sdk::execution::{
    Cancellation, ChoiceEvent, DeviceAction, ExecutionReceipt, ExecutionRecord, ExecutionReport,
    ExecutionState, ReportQuery,
};
use onboard_skill_execution_sdk::identity::{AdmissionWindow, RequestId};
use onboard_skill_execution_sdk::skill::{Observation, Value};
use onboard_skill_execution_sdk::task::{SubmitTask, TaskReceipt, TaskRecord, TaskState};
use onboard_skill_execution_sdk::wire::{Outcome, Reply};
use prost::Message;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, ToSql, Transaction, TransactionBehavior, params,
    params_from_iter,
};

use crate::{Error, Result, store_schema};

const UNSETTLED_EXECUTIONS: [i32; 6] = [
    ExecutionState::Admitted as i32,
    ExecutionState::AwaitingEvidence as i32,
    ExecutionState::Running as i32,
    ExecutionState::Cancelling as i32,
    ExecutionState::TimingOut as i32,
    ExecutionState::AwaitingChoice as i32,
];

#[derive(Clone, Copy)]
pub(crate) enum DeviceLookupOwner {
    Settlement,
    Query(usize),
}

impl DeviceLookupOwner {
    fn index(self) -> usize {
        match self {
            Self::Settlement => 0,
            Self::Query(worker) => worker + 1,
        }
    }
}

/// Ephemeral OS handles and in-flight coordination guarded by the store lock.
pub(crate) struct LiveCoordinators {
    pub(crate) active_decision: Option<(DecisionScope, UnixStream)>,
    active_device_lookups: Vec<Option<DeviceLookup>>,
    settlement_cutoff_ms: Option<u64>,
    late_drain_handback: bool,
    pub(crate) live_locomotion: Option<LocomotionOwner>,
    pub(crate) request_expiry_revisit: Option<u64>,
}

impl LiveCoordinators {
    fn new(lookup_count: NonZeroUsize) -> Result<Self> {
        let mut active_device_lookups = Vec::new();
        active_device_lookups
            .try_reserve_exact(lookup_count.get())
            .map_err(|_| Error::config("device readback concurrency is out of range"))?;
        active_device_lookups.resize_with(lookup_count.get(), || None);
        Ok(Self {
            active_decision: None,
            active_device_lookups,
            settlement_cutoff_ms: None,
            late_drain_handback: false,
            live_locomotion: None,
            request_expiry_revisit: None,
        })
    }
}

pub(crate) struct Store {
    pub(crate) connection: Connection,
    pub(crate) generation: u64,
    _owner: File,
    pub(crate) live: LiveCoordinators,
}

/// The device worker's live connection and exclusive settlement boundary.
pub(crate) struct LocomotionOwner {
    pub(crate) execution_id: u64,
    pub(crate) settlement: Option<LocomotionSettlement>,
}

impl LocomotionOwner {
    pub(crate) fn cancel_dispatched(&self) -> bool {
        self.settlement == Some(LocomotionSettlement::ExplicitCancel { dispatched: true })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocomotionSettlement {
    Protection,
    ExplicitCancel { dispatched: bool },
}

pub(crate) struct DeviceLookup {
    pub(crate) deadline_ms: u64,
    pub(crate) until_cancelled: Option<u64>,
    pub(crate) predecessor_task: Option<u64>,
    pub(crate) socket: UnixStream,
}

pub(crate) fn device_lookup_slots(query_concurrency: usize) -> Result<NonZeroUsize> {
    // Slot zero is reserved for execution settlement.
    NonZeroUsize::MIN
        .checked_add(query_concurrency)
        .filter(|count| std::alloc::Layout::array::<Option<DeviceLookup>>(count.get()).is_ok())
        .ok_or_else(|| Error::config("device readback concurrency is out of range"))
}

#[derive(Clone, Copy)]
pub(crate) struct DecisionScope {
    pub(crate) task_id: u64,
    pub(crate) task_revision: u64,
    pub(crate) execution_id: u64,
    pub(crate) execution_revision: u64,
    pub(crate) choice_id: u64,
}

pub(crate) struct Task {
    pub(crate) receipt: TaskReceipt,
    pub(crate) submitted: SubmitTask,
    pub(crate) deadline: Option<NonZeroU64>,
    pub(crate) state: TaskState,
    pub(crate) next_step: u32,
    pub(crate) current_execution: Option<u64>,
    reason: String,
}

pub(crate) struct Work {
    pub(crate) receipt: ExecutionReceipt,
    pub(crate) target: Value,
    pub(crate) revision: u64,
    pub(crate) deadline_ms: u64,
    pub(crate) answered_event_id: Option<u64>,
    pub(crate) owner: String,
    pub(crate) driver: String,
}

pub(crate) struct Prior {
    pub(crate) digest: Option<Vec<u8>>,
    pub(crate) outcome: Outcome,
}

impl Store {
    pub(crate) fn open(
        path: &Path,
        clock_epoch: &str,
        previous_boot_capacity: u64,
        lookup_count: NonZeroUsize,
        admission: AdmissionState,
    ) -> Result<Self> {
        let live = LiveCoordinators::new(lookup_count)?;
        let owner = store_schema::lock_owner(path)?;
        let initialize = store_schema::needs_initialization(path, &owner)?;
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::ZERO)?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;",
        )?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if initialize {
            store_schema::create(&tx)?;
        }
        tx.execute_batch(
            "CREATE TEMP VIEW current_task_choices AS
             SELECT t.id AS task_id, t.revision AS task_revision, t.deadline AS task_deadline,
                    t.state AS task_state, t.driver, t.principal, c.execution_id,
                    c.id AS choice_id, c.deadline AS choice_deadline, c.event
             FROM tasks t JOIN choice_events c ON c.execution_id = t.current_execution
             WHERE c.closed = 0",
        )?;
        let generation = tx.query_row(
            "INSERT INTO host VALUES (1, 1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET generation = generation + 1, open = excluded.open
             RETURNING generation",
            [admission as i64],
            |row| unsigned(row.get(0)?),
        )?;
        tx.execute(
            "UPDATE tasks SET state = ?1, reason = 'task host exited'
             WHERE state = ?2",
            params![TaskState::Interrupted as i32, TaskState::Active as i32],
        )?;
        tx.execute(
            "UPDATE executions SET state = ?1, reason = 'skill execution host exited',
             synchronized_observation = NULL
             WHERE state IN (?2, ?3, ?4, ?5, ?6, ?7)",
            params_from_iter(
                [ExecutionState::Interrupted as i32]
                    .into_iter()
                    .chain(UNSETTLED_EXECUTIONS),
            ),
        )?;
        admission::close_open_choices(&tx)?;
        prune_previous_boot_requests(&tx, clock_epoch, previous_boot_capacity)?;
        tx.commit()?;
        Ok(Self {
            connection,
            generation,
            _owner: owner,
            live,
        })
    }

    pub(crate) fn transaction(&mut self) -> Result<Transaction<'_>> {
        Ok(self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    pub(crate) fn revisit_request_expiration(&mut self, query_until: u64, now: u64) -> bool {
        if query_until > now
            || self
                .live
                .request_expiry_revisit
                .is_some_and(|next| next <= query_until)
        {
            return false;
        }
        self.live.request_expiry_revisit = Some(query_until);
        true
    }

    pub(crate) fn decision_is_current(&self, scope: DecisionScope, now: u64) -> Result<bool> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT EXISTS(
                 SELECT 1 FROM current_task_choices c JOIN executions e ON e.id = c.execution_id
                 WHERE c.task_id = ?1 AND c.task_revision = ?2 AND e.id = ?3 AND e.revision = ?4
                   AND c.choice_id = ?5 AND c.choice_deadline > ?6
                   AND c.task_deadline > ?6 AND c.task_state = ?7
             )",
            )?
            .query_row(
                params![
                    integer(scope.task_id)?,
                    integer(scope.task_revision)?,
                    integer(scope.execution_id)?,
                    integer(scope.execution_revision)?,
                    integer(scope.choice_id)?,
                    integer(now)?,
                    TaskState::Active as i32
                ],
                |row| row.get(0),
            )?)
    }

    pub(crate) fn revoke_stale_decision(&mut self, now: u64) -> Result<()> {
        if let Some((scope, _)) = self.live.active_decision.as_ref()
            && !self.decision_is_current(*scope, now)?
        {
            self.revoke_decision();
        }
        Ok(())
    }

    pub(crate) fn revoke_decision(&mut self) {
        if let Some((_, stream)) = self.live.active_decision.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub(crate) fn device_lookup(&mut self, owner: DeviceLookupOwner) -> &mut Option<DeviceLookup> {
        &mut self.live.active_device_lookups[owner.index()]
    }

    pub(crate) fn device_lookup_deadline(&self) -> Option<u64> {
        self.live
            .active_device_lookups
            .iter()
            .flatten()
            .map(|lookup| lookup.deadline_ms)
            .min()
    }

    pub(crate) fn limit_settlement(&mut self, cutoff_ms: u64) {
        self.live.settlement_cutoff_ms = Some(cutoff_ms);
        if let Some(lookup) = self.device_lookup(DeviceLookupOwner::Settlement) {
            lookup.deadline_ms = lookup.deadline_ms.min(cutoff_ms);
        }
    }

    pub(crate) fn lookup_cutoff(&self, owner: DeviceLookupOwner, deadline_ms: u64) -> u64 {
        match owner {
            DeviceLookupOwner::Settlement => self
                .live
                .settlement_cutoff_ms
                .map_or(deadline_ms, |cutoff| deadline_ms.min(cutoff)),
            DeviceLookupOwner::Query(_) => deadline_ms,
        }
    }

    pub(crate) fn record_drain_handback_time(&mut self, received_at_ms: u64) {
        if self
            .live
            .settlement_cutoff_ms
            .is_some_and(|cutoff| received_at_ms >= cutoff)
        {
            self.live.late_drain_handback = true;
        }
    }

    pub(crate) fn finish_managed_drain(
        &mut self,
        deadline: Instant,
        active_device: Option<u64>,
    ) -> Result<bool> {
        let tx = self.transaction()?;
        let drained = admission::finish_drain(&tx)?;
        tx.commit()?;
        if !drained {
            return Ok(false);
        }
        let pending = active_device
            .map(|id| admission::device_handback_pending(&self.connection, id))
            .transpose()?
            .unwrap_or(false);
        if Instant::now() >= deadline || self.live.late_drain_handback {
            return Err(Error::DrainTimedOut);
        }
        if pending {
            if self
                .live
                .live_locomotion
                .as_ref()
                .is_some_and(|owner| active_device == Some(owner.execution_id))
            {
                return Ok(false);
            }
            return Err(Error::DrainHandbackUnconfirmed);
        }
        Ok(true)
    }

    pub(crate) fn revoke_device_queries(&mut self) {
        for slot in &mut self.live.active_device_lookups[1..] {
            revoke_lookup(slot);
        }
    }

    pub(crate) fn revoke_device_lookups(&mut self) {
        for slot in &mut self.live.active_device_lookups {
            revoke_lookup(slot);
        }
    }

    pub(crate) fn revoke_stale_device_lookup(&mut self, now: u64) -> Result<()> {
        for slot in &mut self.live.active_device_lookups {
            if let Some(lookup) = slot
                && (now >= lookup.deadline_ms
                    || match lookup.until_cancelled {
                        Some(execution) => !callback_active(&self.connection, execution)?,
                        None => false,
                    }
                    || match lookup.predecessor_task {
                        Some(task) => {
                            !admissions_open(&self.connection)?
                                || !task_active(&self.connection, task)?
                        }
                        None => false,
                    })
            {
                revoke_lookup(slot);
            }
        }
        Ok(())
    }
}

fn revoke_lookup(slot: &mut Option<DeviceLookup>) {
    if let Some(lookup) = slot.take() {
        let _ = lookup.socket.shutdown(Shutdown::Both);
    }
}

pub(crate) fn open_task_reader(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(std::time::Duration::ZERO)?;
    Ok(connection)
}

fn integer(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::CorruptStore)
}

fn unsigned(value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, value))
}
