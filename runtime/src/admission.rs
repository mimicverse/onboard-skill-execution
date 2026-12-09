// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use onboard_skill_execution_sdk::execution::{
    Cancel, CancelReceipt, CancelTarget, Cancellation, DeviceAction, Discover, DiscoveredEntry,
    Discovery, ExecutionQuery, ExecutionReceipt, ExecutionState, LocomotionOrigin, Query, Revise,
    Start,
};
use onboard_skill_execution_sdk::identity::{
    AdmissionWindow, Binding, OperationKind, ReleaseRef, RequestId,
};
use onboard_skill_execution_sdk::task::{OrchestrationMode, TaskState};
use onboard_skill_execution_sdk::wire::{Failure, FailureCode, Operation, Outcome};
use prost::Message;
use rusqlite::Transaction;

use crate::catalog::{Entry, digest};
use crate::{Access, Error, MethodStep, Result, Runtime, TaskMethod, store};

pub(crate) fn failure(code: FailureCode, detail: &str) -> Outcome {
    Outcome::Failure(Failure {
        code: code as i32,
        detail: detail.to_owned(),
    })
}

pub(crate) fn undisclosed() -> Outcome {
    failure(FailureCode::Forbidden, "disclosure is not permitted")
}

fn expired_original() -> Outcome {
    failure(FailureCode::Expired, "the original query period has ended")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartDriver {
    Application,
    SupportedHandoff(Option<u64>),
    Executor,
}

impl StartDriver {
    fn orchestration(self) -> OrchestrationMode {
        match self {
            Self::Application | Self::SupportedHandoff(_) => OrchestrationMode::ApplicationDriven,
            Self::Executor => OrchestrationMode::ExecutorDriven,
        }
    }
}

impl Runtime {
    pub(crate) fn handle(&self, access: &Access, operation: Operation) -> Result<Outcome> {
        let mut store = self.store.lock().map_err(|_| Error::Poisoned)?;
        let generation = store.generation;
        let live_owner = store
            .live
            .live_locomotion
            .as_ref()
            .filter(|owner| owner.settlement.is_none())
            .map(|owner| owner.execution_id);
        self.deadline_transaction(&mut store, |tx, now| {
            let result = match operation {
                Operation::TaskPreflight(request) => {
                    if store::admissions_open(tx)? {
                        self.preflight(access, request, generation, now)
                    } else {
                        failure(
                            FailureCode::Unavailable,
                            "the admission generation is not open",
                        )
                    }
                }
                Operation::SubmitTask(request) => {
                    self.submit(tx, access, request, generation, now)?
                }
                Operation::WithdrawSubmission(request) => {
                    self.withdraw_submission(tx, access, request, generation, now)?
                }
                Operation::QueryTask(request) => {
                    self.query_task(tx, access, request, generation, now)?
                }
                Operation::Discover(request) => {
                    self.discover(tx, access, request, generation, now)?
                }
                Operation::Start(request) => self.start(
                    tx,
                    access,
                    request,
                    (generation, now),
                    StartDriver::Application,
                )?,
                Operation::StartSupportedHandoff(request) => self.start(
                    tx,
                    access,
                    request,
                    (generation, now),
                    StartDriver::SupportedHandoff(live_owner),
                )?,
                Operation::Query(request) => {
                    self.query_execution(tx, access, request, generation, now)?
                }
                Operation::AmendTask(request) => {
                    self.amend(tx, access, request, generation, now)?
                }
                Operation::Revise(request) => {
                    self.revise(tx, access, request, OperationKind::Revise, generation, now)?
                }
                Operation::AnswerTaskChoice(answer) => self.revise(
                    tx,
                    access,
                    Revise {
                        request_id: answer.request_id,
                        update: answer.update,
                    },
                    OperationKind::AnswerTaskChoice,
                    generation,
                    now,
                )?,
                Operation::RecoverHandback(request) => {
                    self.device_snapshot(tx, access, request.execution_id, true)?
                }
                Operation::CancelLocomotion(request) => {
                    self.cancel_locomotion_task(tx, access, request.execution_id)?
                }
                Operation::Cancel(request) => self.cancel(tx, access, request, generation, now)?,
            };
            Ok(result)
        })
    }

    fn discover(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        request: Discover,
        generation: u64,
        now: u64,
    ) -> Result<Outcome> {
        let Some(task) = self.visible_task(tx, request.task_id, access)? else {
            return Ok(undisclosed());
        };
        if task.state != TaskState::Active
            || task.deadline.is_some_and(|deadline| now >= deadline.get())
        {
            return Ok(failure(
                FailureCode::TaskClosed,
                "the task has closed ordinary dispatch",
            ));
        }
        if let Some(rejection) = self.check_release(&task, request.release.as_ref()) {
            return Ok(rejection);
        }
        let window = if task.deadline.is_some() {
            store::bound_window(&task.receipt)?
        } else {
            let Some(window) = self.operation_window(0, generation, request.task_id, now) else {
                return Ok(failure(
                    FailureCode::Unavailable,
                    "the operation window is unavailable",
                ));
            };
            window
        };
        let planned = self.planned_step(&task);
        let step = planned.map(|(step, _)| step);
        let entries = self
            .catalog
            .entries
            .iter()
            .filter(|(id, entry)| eligible_entry(self, &task, step, id, entry))
            .flat_map(|(_, entry)| {
                entry
                    .bindings
                    .values()
                    .filter(|binding| eligible_binding(&task, access, step, binding))
                    .map(|binding| DiscoveredEntry {
                        entry: Some(entry.verified.clone()),
                        binding: Some(binding.clone()),
                    })
            })
            .collect();
        let next_step = planned.map(|_| task.next_step);
        let planned_target = planned
            .filter(|_| task.deadline.is_some() || task.next_step == 0)
            .map(|(_, target)| target.clone());
        let input_evidence =
            if let Some(slot) = planned.and_then(|(step, _)| step.previous_result.as_deref()) {
                let Some(evidence) = self.planned_evidence(tx, &task, slot, now)? else {
                    return Ok(failure(
                        FailureCode::Unavailable,
                        "the preceding result is unavailable or has expired",
                    ));
                };
                Some(evidence)
            } else {
                None
            };
        Ok(Outcome::Discovery(Discovery {
            release: task.receipt.release,
            task_revision: task.receipt.revision,
            entries,
            window: Some(window),
            next_step,
            planned_target,
            input_evidence,
        }))
    }

    fn start(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        request: Start,
        (generation, now): (u64, u64),
        driver: StartDriver,
    ) -> Result<Outcome> {
        let (id, window) =
            match checked_identity(request.request_id.as_ref(), access, OperationKind::Start) {
                Ok(pair) if pair.1.task_id != 0 => pair,
                _ => {
                    return Ok(failure(
                        FailureCode::InvalidRequest,
                        "invalid execution request identity",
                    ));
                }
            };
        let Some(task) = self.visible_task(tx, window.task_id, access)? else {
            return Ok(undisclosed());
        };
        let mut encoded = request.encode_to_vec();
        if matches!(driver, StartDriver::SupportedHandoff(_)) {
            // A valid protobuf message cannot start with the zero field tag.
            encoded.insert(0, 0);
        }
        let hash = digest(&encoded);
        if let Some(prior) = self.resolve(tx, access, id, generation, now, Some(&hash))? {
            return Ok(prior);
        }
        if !self.matches_task_window(&task, window, now)? {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "the execution window does not match the task",
            ));
        }
        let admitted = self.admit_execution(tx, access, &task, &request, driver, now)?;
        store::remember(tx, id, Some(&hash), &admitted)?;
        Ok(admitted)
    }

    pub(crate) fn admit_execution(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        task: &store::Task,
        request: &Start,
        driver: StartDriver,
        now: u64,
    ) -> Result<Outcome> {
        let supported = matches!(driver, StartDriver::SupportedHandoff(_));
        let window = if task.deadline.is_some() {
            task.receipt.window.as_ref()
        } else {
            request
                .request_id
                .as_ref()
                .and_then(|id| id.window.as_ref())
        }
        .ok_or(Error::CorruptStore)?;
        if task.state != TaskState::Active {
            return Ok(failure(
                FailureCode::TaskClosed,
                "the task has closed ordinary dispatch",
            ));
        }
        if task.receipt.orchestration_mode() != driver.orchestration() {
            return Ok(failure(
                FailureCode::Forbidden,
                "the task has a different advancing principal",
            ));
        }
        if request.task_id != task.receipt.task_id
            || request.task_revision != task.receipt.revision
            || request.step != task.next_step
        {
            return Ok(failure(
                FailureCode::Conflict,
                "the task identity or revision does not match",
            ));
        }
        if let Some(rejection) = self.check_release(task, request.release.as_ref()) {
            return Ok(rejection);
        }
        let planned = self.planned_step(task);
        if task.submitted.method_version.is_some() && planned.is_none() {
            return Ok(failure(
                FailureCode::TaskClosed,
                "the task has no remaining step",
            ));
        }
        let step = planned.map(|(step, _)| step);
        let Some((entry, binding)) = self
            .catalog
            .entries
            .get(&request.entry_id)
            .filter(|entry| eligible_entry(self, task, step, &request.entry_id, entry))
            .and_then(|entry| {
                let binding = entry.bindings.get(&request.binding.as_ref()?.id)?;
                eligible_binding(task, access, step, binding).then_some((entry, binding))
            })
        else {
            return Ok(undisclosed());
        };
        if request.binding.as_ref() != Some(binding) {
            return Ok(failure(
                FailureCode::BindingMismatch,
                "the expected binding does not match",
            ));
        }
        let manual_update = task.next_step != 0
            && self
                .method(&task.submitted)
                .is_some_and(|method| method.manual_authorization_ms.is_some());
        if manual_update
            && let Some(original) = store::first_execution(tx, task.receipt.task_id)?
            && store::handoff_successor(tx, original, Some(true))?.is_some()
        {
            return Ok(failure(
                FailureCode::Unavailable,
                "a supported handoff is still pending",
            ));
        }
        let validation = if manual_update {
            request
                .target
                .as_ref()
                .filter(|value| {
                    entry.contract.walk_plan.is_some()
                        && matches!(
                            value.scalar,
                            Some(onboard_skill_execution_sdk::skill::Scalar::WalkTarget(_))
                        )
                })
                .ok_or("a manual Walk update requires a typed velocity")
        } else {
            entry.validate_target(request.target.as_ref())
        };
        let target = match validation {
            Ok(target) => target,
            Err(reason) => return Ok(failure(FailureCode::InvalidRequest, reason)),
        };
        if !manual_update && planned.is_some_and(|(_, expected)| expected != target) {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "the target is outside the fixed task revision",
            ));
        }
        if request.deadline_ms > window.deadline_ms
            || request.deadline_ms > self.admission_deadline(now)
            || request.deadline_ms.saturating_sub(now) < entry.contract.max_runtime_ms
        {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "the execution has insufficient time before the deadline",
            ));
        }
        if task.current_execution.is_some() {
            return Ok(failure(
                FailureCode::TaskClosed,
                "an execution has already been admitted for this step",
            ));
        }
        if store::in_use(tx, &request.entry_id, &binding.id)? {
            return Ok(failure(
                FailureCode::CapacityUnavailable,
                "the selected entry and binding are in use",
            ));
        }
        let input_evidence =
            if let Some(slot) = planned.and_then(|(step, _)| step.previous_result.as_deref()) {
                let Some(evidence) = self.planned_evidence(tx, task, slot, now)? else {
                    return Ok(failure(
                        FailureCode::Unavailable,
                        "the preceding result is unavailable or has expired",
                    ));
                };
                Some(evidence)
            } else {
                None
            };
        if let StartDriver::SupportedHandoff(live) = driver
            && (live.is_none() || live != request.handoff_from_execution_id)
        {
            return Ok(failure(
                FailureCode::NotAdmitted,
                "supported handoff requires the original live owner",
            ));
        }
        let predecessor = if let Some(id) = request.handoff_from_execution_id {
            if !self.bounded_simulation
                || driver.orchestration() != OrchestrationMode::ApplicationDriven
                || request.step != 0
                || !self
                    .method(&task.submitted)
                    .is_some_and(TaskMethod::owns_locomotion)
            {
                return Ok(failure(
                    FailureCode::InvalidRequest,
                    "handoff requires a new manual simulation execution",
                ));
            }
            let Some(prior) =
                self.handoff_predecessor(tx, access, id, request, window.generation, supported)?
            else {
                return Ok(failure(
                    FailureCode::NotAdmitted,
                    "the original manual owner cannot hand off to this execution",
                ));
            };
            Some(prior)
        } else {
            None
        };
        let receipt = store::insert_execution(
            tx,
            ExecutionReceipt {
                handoff_from_execution_id: request.handoff_from_execution_id,
                supported_handoff: supported,
                execution_id: 0,
                task_id: request.task_id,
                task_revision: request.task_revision,
                entry_id: request.entry_id.clone(),
                binding: Some(binding.clone()),
                deadline_ms: request.deadline_ms,
                release: request.release.clone(),
                step: request.step,
                input_evidence,
                operation_window: task.deadline.is_none().then(|| window.clone()),
            },
            target,
        )?;
        if let Some(mut prior) = predecessor
            && !supported
            && prior.state == TaskState::Active
        {
            crate::task::record_withdrawal(tx, &mut prior)?;
        }
        Ok(Outcome::ExecutionReceipt(receipt))
    }

    fn handoff_predecessor(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        original: u64,
        successor: &Start,
        generation: u64,
        supported: bool,
    ) -> Result<Option<store::Task>> {
        if original == 0 || original > i64::MAX as u64 {
            return Ok(None);
        }
        let Some(record) = store::execution(tx, original, &access.principal)? else {
            return Ok(None);
        };
        let state = record.state();
        let Some((receipt, action)) = record.receipt.zip(record.device) else {
            return Ok(None);
        };
        let Some(binding) = receipt.binding.as_ref() else {
            return Ok(None);
        };
        if state != ExecutionState::Finished
            || receipt.task_id == successor.task_id
            || receipt.step != 0
            || receipt.operation_window.as_ref().is_none_or(|window| {
                window.generation != generation || window.clock_epoch != self.clock_epoch
            })
            || !access.bindings.contains(&binding.id)
            || action.cancel_release.is_some()
            || action
                .locomotion_origin
                .as_ref()
                .is_none_or(|origin| origin.execution_id != original)
            || !self.has_original_control_binding(&binding.id, &action)
        {
            return Ok(None);
        }
        let Some(control) = self.robot_control.as_ref() else {
            return Ok(None);
        };
        let scopes_match = control
            .bindings
            .get(&binding.id)
            .zip(
                successor
                    .binding
                    .as_ref()
                    .and_then(|binding| control.bindings.get(&binding.id)),
            )
            .is_some_and(|(previous, next)| {
                previous.run_binding == next.run_binding && previous.resources == next.resources
            });
        let stop_witness = || {
            self.sources
                .get(&binding.evidence_source)
                .and_then(|source| source.motion_source())
                .is_some_and(|source| source.supports_stop_witness())
        };
        if !scopes_match
            || !supported && !stop_witness()
            || store::handoff_successor(tx, original, None)?.is_some()
        {
            return Ok(None);
        }
        Ok(self
            .visible_task(tx, receipt.task_id, access)?
            .filter(|prior| {
                prior.current_execution.is_none()
                    && match prior.state {
                        TaskState::Active => action.release.is_none(),
                        TaskState::Interrupted if !supported => {
                            crate::device::ordinary_handback_generation(&action).is_some()
                        }
                        _ => false,
                    }
            }))
    }

    fn check_release(&self, task: &store::Task, expected: Option<&ReleaseRef>) -> Option<Outcome> {
        (expected != task.receipt.release.as_ref() || expected != Some(&self.catalog.reference))
            .then(|| {
                failure(
                    FailureCode::ReleaseMismatch,
                    "the task and expected release do not match",
                )
            })
    }

    fn device_snapshot(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        id: u64,
        recover: bool,
    ) -> Result<Outcome> {
        if id > i64::MAX as u64 {
            return Ok(undisclosed());
        }
        let Some((binding, device)) = store::execution_device(tx, id, &access.principal)?
            .filter(|(binding, _)| access.bindings.contains(binding))
        else {
            return Ok(undisclosed());
        };
        let Some(bytes) = device else {
            return Ok(failure(
                FailureCode::NotAdmitted,
                "the execution has no recorded device operation",
            ));
        };
        let action = DeviceAction::decode(bytes.as_slice())?;
        if recover && !self.has_original_control_binding(&binding, &action) {
            return Ok(failure(
                FailureCode::BindingMismatch,
                "handback recovery requires the original active Control binding",
            ));
        }
        Ok(Outcome::Device(action))
    }

    fn has_original_control_binding(&self, binding: &str, action: &DeviceAction) -> bool {
        self.robot_control
            .as_ref()
            .and_then(|provider| provider.bindings.get(binding))
            .is_some_and(|current| {
                current.run_binding == action.run_binding && current.mode == action.mode
            })
    }

    fn cancel_locomotion_task(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        execution_id: u64,
    ) -> Result<Outcome> {
        if execution_id > i64::MAX as u64 {
            return Ok(undisclosed());
        }
        let Some(record) = store::execution(tx, execution_id, &access.principal)? else {
            return Ok(undisclosed());
        };
        let receipt = record.receipt.ok_or(Error::CorruptStore)?;
        let binding = receipt.binding.ok_or(Error::CorruptStore)?;
        if !access.bindings.contains(&binding.id) {
            return Ok(undisclosed());
        }
        let Some(mut task) = self.visible_task(tx, receipt.task_id, access)? else {
            return Ok(undisclosed());
        };
        let origin = LocomotionOrigin {
            execution_id,
            revision: record.revision,
        };
        if receipt.step != 0
            || !self
                .method(&task.submitted)
                .is_some_and(crate::TaskMethod::owns_locomotion)
            || record
                .device
                .as_ref()
                .is_some_and(|action| action.locomotion_origin.as_ref() != Some(&origin))
            || store::execution_window(tx, execution_id)?.clock_epoch != self.clock_epoch
        {
            return Ok(failure(
                FailureCode::Conflict,
                "cancel requires the original manual execution in the current boot",
            ));
        }
        if let Some(action) = &record.device
            && !self.has_original_control_binding(&binding.id, action)
        {
            return Ok(failure(
                FailureCode::BindingMismatch,
                "cancellation requires the original active Control binding",
            ));
        }
        if task.state == TaskState::Active {
            crate::task::record_withdrawal(tx, &mut task)?;
        }
        // The worker must stage Acquire under the same Store before sending it.
        // A missing device record therefore needs no Control cancellation.
        let mut action = record.device.unwrap_or_else(|| DeviceAction {
            execution_id,
            revision: origin.revision,
            locomotion_origin: Some(origin),
            ..DeviceAction::default()
        });
        if self.bounded_simulation
            && store::admissions_open(tx)?
            && crate::device::reserve_manual_cancel(&mut action)?
            && !store::record_device(tx, &action, None)?
        {
            return Err(Error::CorruptStore);
        }
        Ok(Outcome::Device(action))
    }

    fn query_execution(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        request: Query,
        generation: u64,
        now: u64,
    ) -> Result<Outcome> {
        let (id, checked_task) = match request.query {
            Some(ExecutionQuery::ExecutionId(id)) if id <= i64::MAX as u64 => (id, None),
            Some(ExecutionQuery::Device(id) | ExecutionQuery::ControlReceipts(id))
                if id <= i64::MAX as u64 =>
            {
                return self.device_snapshot(tx, access, id, false);
            }
            Some(ExecutionQuery::CancelRelease(query)) => {
                return Ok(
                    match self.device_snapshot(tx, access, query.execution_id, false)? {
                        Outcome::Device(action) => {
                            crate::device::cancel_release_receipt(&action, query.release_number)
                                .cloned()
                                .map_or_else(
                                    || {
                                        failure(
                                            FailureCode::NotAdmitted,
                                            "the explicit Cancel Release is not recorded",
                                        )
                                    },
                                    Outcome::CancelReleaseReceipt,
                                )
                        }
                        outcome => outcome,
                    },
                );
            }
            Some(ExecutionQuery::Report(report))
                if report.execution_id <= i64::MAX as u64 && report.revision <= i64::MAX as u64 =>
            {
                if !store::execution_status(tx, report.execution_id, &access.principal)?
                    .is_some_and(|(_, binding)| access.bindings.contains(&binding))
                {
                    return Ok(undisclosed());
                }
                return Ok(
                    match store::revision_report(
                        tx,
                        report.execution_id,
                        report.revision,
                        &access.principal,
                    )? {
                        Some(report) => Outcome::HistoricalReport(report),
                        None => failure(
                            FailureCode::NotAdmitted,
                            "the revision has no recorded report",
                        ),
                    },
                );
            }
            Some(ExecutionQuery::Request(id))
                if matches!(id.kind(), OperationKind::Start | OperationKind::Revise) =>
            {
                let (id, window) = match checked_identity(Some(&id), access, id.kind()) {
                    Ok(pair) if pair.1.task_id != 0 => pair,
                    _ => return Ok(undisclosed()),
                };
                let Some(task) = self.visible_task(tx, window.task_id, access)? else {
                    return Ok(undisclosed());
                };
                match self.resolve(tx, access, id, generation, now, None)? {
                    Some(Outcome::ExecutionReceipt(receipt)) => {
                        (receipt.execution_id, Some(task.receipt))
                    }
                    Some(Outcome::RevisionReceipt(receipt)) => {
                        if !store::execution_status(tx, receipt.execution_id, &access.principal)?
                            .is_some_and(|(_, binding)| access.bindings.contains(&binding))
                        {
                            return Ok(undisclosed());
                        }
                        return Ok(Outcome::RevisionReceipt(receipt));
                    }
                    Some(other) => return Ok(other),
                    None => {
                        return Ok(failure(
                            FailureCode::PendingReconciliation,
                            "execution has no recorded disposition",
                        ));
                    }
                }
            }
            _ => {
                return Ok(failure(
                    FailureCode::InvalidRequest,
                    "an execution query identity is required",
                ));
            }
        };
        let Some(mut record) = store::execution(tx, id, &access.principal)? else {
            return Ok(undisclosed());
        };
        Ok(
            match record
                .receipt
                .as_ref()
                .and_then(|receipt| receipt.binding.as_ref())
            {
                Some(binding) if access.bindings.contains(&binding.id) => {
                    let receipt = record.receipt.as_ref().ok_or(Error::CorruptStore)?;
                    if let Some(window) = &receipt.operation_window {
                        record.window = Some(window.clone());
                        return Ok(Outcome::ExecutionRecord(record));
                    }
                    let task = match checked_task {
                        Some(task) if task.task_id == receipt.task_id => task,
                        Some(_) => return Err(Error::CorruptStore),
                        None => {
                            self.task_for(tx, receipt.task_id, access)?
                                .ok_or(Error::CorruptStore)?
                                .receipt
                        }
                    };
                    record.window = Some(store::bound_window(&task)?);
                    Outcome::ExecutionRecord(record)
                }
                _ => undisclosed(),
            },
        )
    }

    fn cancel(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        request: Cancel,
        generation: u64,
        now: u64,
    ) -> Result<Outcome> {
        let id = match request.target {
            Some(CancelTarget::ExecutionId(id)) if id <= i64::MAX as u64 => id,
            Some(CancelTarget::OriginalStart(id)) => {
                let Ok((id, window)) = checked_identity(Some(&id), access, OperationKind::Start)
                else {
                    return Ok(failure(
                        FailureCode::InvalidRequest,
                        "cancellation requires an original Start identity",
                    ));
                };
                let Some(task) = self.visible_task(tx, window.task_id, access)? else {
                    return Ok(undisclosed());
                };
                if !self.matches_task_window(&task, window, now)? {
                    return Ok(failure(
                        FailureCode::InvalidRequest,
                        "the cancellation window does not match the task",
                    ));
                }
                if task.deadline.is_some()
                    && window.clock_epoch == self.clock_epoch
                    && now >= window.query_until_ms
                {
                    return Ok(expired_original());
                }
                match self.resolve(tx, access, id, generation, now, None)? {
                    Some(Outcome::ExecutionReceipt(receipt)) => receipt.execution_id,
                    Some(Outcome::Failure(reason)) if reason.code() == FailureCode::Cancelled => {
                        return Ok(cancellation(None, Cancellation::RecordedBeforeAdmission));
                    }
                    Some(other) => return Ok(other),
                    None if task.state != TaskState::Active => {
                        return Ok(failure(
                            FailureCode::TaskClosed,
                            "the task has closed ordinary dispatch",
                        ));
                    }
                    None => {
                        return match self.cancel_before_admission(
                            tx,
                            id,
                            generation,
                            now,
                            "the original Start was cancelled before admission",
                        )? {
                            Outcome::Failure(reason) if reason.code() == FailureCode::Cancelled => {
                                Ok(cancellation(None, Cancellation::RecordedBeforeAdmission))
                            }
                            other => Ok(other),
                        };
                    }
                }
            }
            _ => {
                return Ok(failure(
                    FailureCode::InvalidRequest,
                    "a cancellation identity is required",
                ));
            }
        };
        let Some((state, binding)) = store::execution_status(tx, id, &access.principal)? else {
            return Ok(undisclosed());
        };
        if !access.bindings.contains(&binding) {
            return Ok(undisclosed());
        }
        let reason = "cancelled by the authorized caller";
        let disposition = store::cancel_execution(tx, id, state, reason)?;
        if matches!(disposition, Cancellation::Requested | Cancellation::Settled)
            && self
                .task_methods
                .values()
                .any(crate::TaskMethod::owns_locomotion)
            && let Some(task) = store::current_task_for_execution(tx, id, &access.principal)?
            && self
                .method(&task.submitted)
                .is_some_and(crate::TaskMethod::owns_locomotion)
        {
            store::interrupt_task(tx, task.receipt.task_id, reason)?;
        }
        Ok(cancellation(Some(id), disposition))
    }

    pub(crate) fn cancel_before_admission(
        &self,
        tx: &Transaction<'_>,
        id: &RequestId,
        generation: u64,
        now: u64,
        detail: &str,
    ) -> Result<Outcome> {
        if store::open_cancellations(tx, generation, now)? >= self.limits.early_cancel_reserve {
            store::close_admissions(tx)?;
            return Ok(failure(
                FailureCode::NotAdmitted,
                "the admission generation was closed after the cancellation reserve filled",
            ));
        }
        let cancelled = failure(FailureCode::Cancelled, detail);
        store::remember(tx, id, None, &cancelled)?;
        Ok(cancelled)
    }

    pub(crate) fn resolve(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        id: &RequestId,
        generation: u64,
        now: u64,
        content: Option<&[u8]>,
    ) -> Result<Option<Outcome>> {
        let window = id.window.as_ref().ok_or(Error::CorruptStore)?;
        let expired = window.clock_epoch == self.clock_epoch && now >= window.query_until_ms;
        if let Some(prior) = store::prior(tx, id)? {
            if expired {
                if !store::request_has_device_obligation(
                    tx,
                    &prior.outcome,
                    true,
                    &mut Default::default(),
                )? {
                    return Ok(Some(expired_original()));
                }
                let visible = match &prior.outcome {
                    Outcome::TaskReceipt(receipt) => {
                        self.visible_task(tx, receipt.task_id, access)?.is_some()
                    }
                    Outcome::ExecutionReceipt(receipt) => receipt
                        .binding
                        .as_ref()
                        .is_some_and(|binding| access.bindings.contains(&binding.id)),
                    Outcome::RevisionReceipt(receipt) => {
                        store::execution_status(tx, receipt.execution_id, &access.principal)?
                            .is_some_and(|(_, binding)| access.bindings.contains(&binding))
                    }
                    _ => return Err(Error::CorruptStore),
                };
                if !visible {
                    return Ok(Some(undisclosed()));
                }
            }
            if let Some(sent) = content {
                match prior.digest.as_deref() {
                    Some(known) if sent != known => {
                        return Ok(Some(failure(
                            FailureCode::Conflict,
                            "the operation identity was used with different content",
                        )));
                    }
                    None => store::attach_cancelled_content(tx, id, sent)?,
                    _ => {}
                }
            }
            return Ok(Some(prior.outcome));
        }
        if expired {
            return Ok(Some(expired_original()));
        }
        if matches!(
            id.kind(),
            OperationKind::AmendTask | OperationKind::AnswerTaskChoice
        ) {
            let mut other = id.clone();
            other.set_kind(if id.kind() == OperationKind::AmendTask {
                OperationKind::AnswerTaskChoice
            } else {
                OperationKind::AmendTask
            });
            if store::prior(tx, &other)?.is_some() {
                return Ok(Some(failure(
                    FailureCode::Conflict,
                    "the task operation identity was used for a different operation",
                )));
            }
        }
        if window.clock_epoch != self.clock_epoch {
            return Ok(Some(failure(
                FailureCode::PendingReconciliation,
                "the original disposition could not be established across boots",
            )));
        }
        let admission = if window.generation != generation || now >= window.deadline_ms {
            store::AdmissionState::Closed
        } else {
            store::admission_state(tx)?
        };
        Ok(match admission {
            store::AdmissionState::Open => None,
            store::AdmissionState::Prepared => Some(failure(
                FailureCode::Unavailable,
                "the admission generation is prepared",
            )),
            store::AdmissionState::Closed => Some(failure(
                FailureCode::NotAdmitted,
                "the window is closed and no original disposition was recorded",
            )),
        })
    }
}

fn eligible_entry(
    runtime: &Runtime,
    task: &store::Task,
    step: Option<&MethodStep>,
    id: &str,
    entry: &Entry,
) -> bool {
    runtime.allows_execution(entry)
        && match step {
            Some(step) => step.entry_id == id,
            None => entry.admits_direct_contract(&task.receipt.contract_id),
        }
}

fn eligible_binding(
    task: &store::Task,
    access: &Access,
    step: Option<&MethodStep>,
    binding: &Binding,
) -> bool {
    binding.object == task.submitted.object
        && access.bindings.contains(&binding.id)
        && step.is_none_or(|step| step.binding_id == binding.id)
}

pub(crate) fn checked_identity<'a>(
    id: Option<&'a RequestId>,
    access: &Access,
    kind: OperationKind,
) -> std::result::Result<(&'a RequestId, &'a AdmissionWindow), ()> {
    let id = id.ok_or(())?;
    let window = id.window.as_ref().ok_or(())?;
    if id.kind() != kind
        || id.principal != access.principal
        || id.operation_id.is_empty()
        || id.operation_id.len() > 128
        || window.generation == 0
        || window.clock_epoch.is_empty()
        || window.retention_policy.is_empty()
        || window.query_until_ms <= window.deadline_ms
        || window.query_until_ms > i64::MAX as u64
        || window.task_id > i64::MAX as u64
    {
        return Err(());
    }
    Ok((id, window))
}

fn cancellation(execution_id: Option<u64>, disposition: Cancellation) -> Outcome {
    Outcome::CancelReceipt(CancelReceipt {
        execution_id,
        disposition: disposition as i32,
    })
}
