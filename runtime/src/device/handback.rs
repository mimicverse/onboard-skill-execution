// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use onboard_skill_execution_sdk::execution::HandbackRecoveryStatus;
use onboard_skill_execution_sdk::wire::{FailureCode, Outcome};

use super::{
    CachedOutcome, DeviceAction, DeviceReadback, DeviceSubmission, Runtime, cached_outcome,
    control, pending, save_outcome, store, unconfirmed,
};
use crate::{Error, Result, admission::failure};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct GrantGeneration {
    grant: u64,
    generation: u64,
}

impl GrantGeneration {
    pub(super) fn matches_acquisition(self, outcome: &control::Outcome) -> bool {
        matches!(outcome, control::Outcome::Granted { grant, device_generation, .. }
            if (*grant, *device_generation) == (self.grant, self.generation))
            || self.closed(outcome).is_some()
    }

    pub(super) fn closed(self, outcome: &control::Outcome) -> Option<bool> {
        match outcome {
            control::Outcome::Closed {
                grant,
                device_generation: Some(generation),
                handed_back,
                ..
            } if (*grant, *generation) == (self.grant, self.generation) => Some(*handed_back),
            _ => None,
        }
    }

    pub(super) fn accepts_recovery(self, outcome: &control::Outcome) -> bool {
        outcome == &control::Outcome::Pending || self.closed(outcome).is_some()
    }
}

pub(super) fn failed_release(action: &DeviceAction) -> Option<GrantGeneration> {
    failed_outcome(action.release.as_ref()?)
}

fn failed_outcome(receipt: &super::DeviceReceipt) -> Option<GrantGeneration> {
    let (target, handed_back) = closed_generation(receipt)?;
    (!handed_back).then_some(target)
}

fn closed_generation(receipt: &super::DeviceReceipt) -> Option<(GrantGeneration, bool)> {
    match serde_json::from_slice(&receipt.outcome).ok()? {
        control::Outcome::Closed {
            grant,
            device_generation: Some(generation),
            handed_back,
            ..
        } => Some((GrantGeneration { grant, generation }, handed_back)),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Recovery {
    Grant,
    Cancel,
}

enum Attempt {
    Stage(u64),
    Reconcile(u64),
    Recorded(DeviceSubmission),
    Conflict,
}

#[derive(Clone, Copy)]
pub(crate) enum RecoveryRequest {
    Explicit(Option<u64>),
    CancelContinuation(u64),
}

impl RecoveryRequest {
    fn predecessor(self) -> Option<u64> {
        match self {
            Self::Explicit(predecessor) => predecessor,
            Self::CancelContinuation(predecessor) => Some(predecessor),
        }
    }
}

impl Recovery {
    pub(super) fn select(action: &DeviceAction) -> Option<(Self, GrantGeneration)> {
        Self::Cancel
            .failed_target(action)
            .map(|target| (Self::Cancel, target))
            .or_else(|| {
                Self::Grant
                    .failed_target(action)
                    .map(|target| (Self::Grant, target))
            })
    }

    pub(super) fn failed_target(self, action: &DeviceAction) -> Option<GrantGeneration> {
        match self {
            Self::Grant if action.release.is_some() => failed_release(action),
            Self::Grant => {
                let origin = action.locomotion_origin.as_ref()?;
                if (origin.execution_id, origin.revision) != (action.execution_id, action.revision)
                {
                    return None;
                }
                if action.cancel_release.as_ref().is_some_and(|cancel| {
                    !matches!(
                        cached_outcome(&CachedOutcome::new(), cancel.receipt.as_ref()),
                        Some(control::Outcome::Denied(_))
                    )
                }) {
                    return None;
                }
                // Control can fence the original manual grant without a Release request.
                // Keep the recovery target after Acquire closes if a Release was staged.
                let (target, handed_back) = closed_generation(action.acquisition.as_ref()?)?;
                (!handed_back || action.recovery_release.is_some()).then_some(target)
            }
            Self::Cancel => failed_outcome(action.cancel_release.as_ref()?.receipt.as_ref()?),
        }
    }

    fn recorded(self, readback: &DeviceReadback) -> (Option<&DeviceSubmission>, &CachedOutcome) {
        match self {
            Self::Grant => (
                readback.action.recovery_release.as_ref(),
                &readback.outcomes.recovery,
            ),
            Self::Cancel => (
                readback.action.cancel_recovery_release.as_ref(),
                &readback.outcomes.cancel_recovery,
            ),
        }
    }

    fn receipt_mut(
        self,
        readback: &mut DeviceReadback,
    ) -> (&mut Option<DeviceSubmission>, &mut CachedOutcome) {
        match self {
            Self::Grant => (
                &mut readback.action.recovery_release,
                &mut readback.outcomes.recovery,
            ),
            Self::Cancel => (
                &mut readback.action.cancel_recovery_release,
                &mut readback.outcomes.cancel_recovery,
            ),
        }
    }

    fn first_number(self, operation: u64) -> Result<u64> {
        // The original Release and explicit Cancel reserve offsets zero and two.
        let offset = match self {
            Self::Grant => 1,
            Self::Cancel => 3,
        };
        operation.checked_add(offset).ok_or(Error::CorruptStore)
    }

    fn release_target(self, target: GrantGeneration) -> control::ReleaseTarget {
        match self {
            Self::Grant => control::ReleaseTarget::Grant(target.grant),
            Self::Cancel => control::ReleaseTarget::CancelLocomotion(target.grant),
        }
    }

    pub(super) fn can_attempt(self, readback: &DeviceReadback, target: GrantGeneration) -> bool {
        let (recorded, cached) = self.recorded(readback);
        recorded.is_none_or(|release| {
            let outcome = cached_outcome(cached, release.receipt.as_ref());
            unconfirmed(outcome)
                || (self == Self::Cancel
                    && outcome.and_then(|outcome| target.closed(outcome)) == Some(false))
        })
    }

    fn attempt(
        self,
        readback: &DeviceReadback,
        target: GrantGeneration,
        after_cancel_release: Option<u64>,
    ) -> Result<Attempt> {
        let action = &readback.action;
        let first = self.first_number(action.operation)?;
        let number = match after_cancel_release {
            None => first,
            Some(previous) if self == Self::Cancel && previous >= first - 1 => {
                let Some(number) = previous.checked_add(1) else {
                    return Ok(Attempt::Conflict);
                };
                number
            }
            Some(_) => return Ok(Attempt::Conflict),
        };
        let (recorded, cached) = self.recorded(readback);
        let Some(latest) = recorded else {
            return Ok(if number == first {
                Attempt::Stage(number)
            } else {
                Attempt::Conflict
            });
        };
        let outcome = cached_outcome(cached, latest.receipt.as_ref());
        Ok(if number == latest.operation {
            if unconfirmed(outcome) {
                Attempt::Reconcile(number)
            } else {
                Attempt::Recorded(latest.clone())
            }
        } else if self == Self::Cancel
            && after_cancel_release == Some(latest.operation)
            && outcome.and_then(|outcome| target.closed(outcome)) == Some(false)
        {
            Attempt::Stage(number)
        } else if self == Self::Cancel
            && let Some(previous) = historical_cancel_receipt(action, number)
        {
            Attempt::Recorded(previous.clone())
        } else {
            Attempt::Conflict
        })
    }

    fn recorded_reply(self, mut action: DeviceAction, release: DeviceSubmission) -> Outcome {
        if self == Self::Cancel {
            action.cancel_recovery_release = Some(release);
        }
        Outcome::Device(action)
    }
}

pub(super) fn historical_cancel_receipt(
    action: &DeviceAction,
    number: u64,
) -> Option<&DeviceSubmission> {
    let history = &action.cancel_recovery_history;
    let index = history
        .binary_search_by_key(&number, |release| release.operation)
        .ok()?;
    history.get(index)
}

impl Runtime {
    pub(crate) fn continue_explicit_cancel(
        &self,
        readback: DeviceReadback,
        original_reply_deadline_ms: u64,
        worker: usize,
    ) -> Result<()> {
        let now = crate::now_ms();
        if now >= original_reply_deadline_ms {
            return Ok(());
        }
        let control = self.robot_control.as_ref().ok_or(Error::CorruptStore)?;
        let io_ms = u64::try_from(self.limits.io_timeout.as_millis()).unwrap_or(u64::MAX);
        let budget_ms = io_ms.saturating_sub(control.readback.reply_reserve_ms.get());
        // One fresh I/O budget, starting no later than the original reply
        // deadline, bounds the entire continuation of this cancellation.
        let deadline_ms = now.saturating_add(budget_ms);
        let original = readback
            .action
            .cancel_release
            .as_ref()
            .ok_or(Error::CorruptStore)?
            .operation;
        self.recover_handback(
            readback,
            RecoveryRequest::CancelContinuation(original),
            deadline_ms,
            worker,
        )?;
        Ok(())
    }

    pub(super) fn handback_recovery_status(
        &self,
        tx: &rusqlite::Transaction<'_>,
        readback: &DeviceReadback,
        settled: bool,
        original_owner_live: bool,
        observed_acquisition: Option<&control::Outcome>,
    ) -> Result<Option<HandbackRecoveryStatus>> {
        use HandbackRecoveryStatus as Status;
        let action = &readback.action;
        let outcomes = &readback.outcomes;
        let Some((recovery, target)) = Recovery::select(action) else {
            return Ok(None);
        };
        if !recovery.can_attempt(readback, target) {
            return Ok(None);
        }
        let (recorded, _) = recovery.recorded(readback);
        let stored_acquisition = cached_outcome(&outcomes.acquisition, action.acquisition.as_ref());
        let acquisition = observed_acquisition.or(stored_acquisition);
        if recovery == Recovery::Grant
            && recorded.is_none()
            && [stored_acquisition, acquisition]
                .into_iter()
                .flatten()
                .any(|outcome| target.closed(outcome) == Some(true))
        {
            return Ok(None);
        }
        let (binding, revision) = store::execution_binding_revision(tx, action.execution_id)?;
        if revision != action.revision
            || action.locomotion_origin.as_ref().is_some_and(|origin| {
                (origin.execution_id, origin.revision) != (action.execution_id, action.revision)
            })
            || !self
                .robot_control
                .as_ref()
                .and_then(|provider| provider.bindings.get(&binding))
                .is_some_and(|current| {
                    current.run_binding == action.run_binding && current.mode == action.mode
                })
            || store::execution_window(tx, action.execution_id)?.clock_epoch != self.clock_epoch
            || !store::admissions_open(tx)?
        {
            return Ok(Some(Status::Unavailable));
        }
        Ok(Some(if !settled || original_owner_live {
            Status::WaitingForSettlement
        } else if acquisition.is_some_and(|outcome| target.closed(outcome).is_some()) {
            Status::Ready
        } else {
            Status::WaitingForControl
        }))
    }

    pub(crate) fn recover_handback(
        &self,
        readback: DeviceReadback,
        request: RecoveryRequest,
        deadline_ms: u64,
        worker: usize,
    ) -> Result<Outcome> {
        let action = self.commit_readback(readback)?;
        let Some((recovery, target)) = Recovery::select(&action) else {
            return Ok(failure(
                FailureCode::Conflict,
                "the original Release or Cancel has no failed generation handback",
            ));
        };
        let readback = DeviceReadback::new(action);
        match recovery.attempt(&readback, target, request.predecessor())? {
            Attempt::Recorded(release) => {
                return Ok(recovery.recorded_reply(readback.action, release));
            }
            Attempt::Conflict => return Ok(attempt_conflict()),
            Attempt::Reconcile(_) if matches!(request, RecoveryRequest::CancelContinuation(_)) => {
                return Ok(Outcome::Device(readback.action));
            }
            Attempt::Stage(_) | Attempt::Reconcile(_) => {}
        }
        match readback.action.handback_recovery_status() {
            HandbackRecoveryStatus::Unspecified => return Ok(Outcome::Device(readback.action)),
            HandbackRecoveryStatus::WaitingForSettlement | HandbackRecoveryStatus::Unavailable => {
                return Ok(unready(readback.action.handback_recovery_status()));
            }
            HandbackRecoveryStatus::WaitingForControl | HandbackRecoveryStatus::Ready => {}
        }
        let owner = store::DeviceLookupOwner::Query(worker);
        let result = self.with_device_lookup(deadline_ms, owner, None, |socket, deadline| {
            let mut client =
                Self::bind_device(socket, &readback.action, self.device_deadline(deadline)).ok()?;
            Some(self.recover_on_session(
                readback,
                recovery,
                target,
                request,
                &mut client,
                deadline,
            ))
        })?;
        match result {
            Some((result, _)) => result,
            None => Ok(failure(
                FailureCode::Unavailable,
                "the Control session is unavailable",
            )),
        }
    }

    fn recover_on_session(
        &self,
        mut readback: DeviceReadback,
        recovery: Recovery,
        target: GrantGeneration,
        request: RecoveryRequest,
        client: &mut control::Client,
        deadline_ms: u64,
    ) -> Result<Outcome> {
        let action = &readback.action;
        // A historical session permits original queries, but cannot authorize a new Release.
        if !matches!(client.call(&control::Request::QueryMode {
            binding: action.run_binding.clone(), mode: action.mode.clone(),
        }), Ok(control::Outcome::Mode { binding, mode, .. }) if binding == action.run_binding && mode == action.mode)
        {
            return Ok(failure(
                FailureCode::Unavailable,
                "the original Control mode is unavailable",
            ));
        }
        let acquired = client.call(&control::Request::Query(control::Operation {
            kind: control::OperationKind::Acquire,
            number: action.operation,
        }));
        let Ok(acquired) = acquired else {
            return Ok(failure(
                FailureCode::Unavailable,
                "the original acquisition could not be read",
            ));
        };
        let (number, staged) = {
            let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            let original_owner_live = guard
                .live
                .live_locomotion
                .as_ref()
                .is_some_and(|owner| owner.execution_id == action.execution_id);
            let tx = guard.transaction()?;
            let (latest, settled) = store::device_readback(&tx, action.execution_id)?;
            if latest.revision != action.revision
                || latest.operation != action.operation
                || latest.run_binding != action.run_binding
                || latest.mode != action.mode
                || Recovery::select(&latest) != Some((recovery, target))
            {
                return Ok(failure(
                    FailureCode::Conflict,
                    "the original device recovery identity changed",
                ));
            }
            if crate::now_ms() >= deadline_ms {
                return Ok(failure(
                    FailureCode::Unavailable,
                    "handback recovery deadline reached",
                ));
            }
            let mut latest = DeviceReadback::new(latest);
            let status = self.handback_recovery_status(
                &tx,
                &latest,
                settled,
                original_owner_live,
                Some(&acquired),
            )?;
            let attempt = recovery.attempt(&latest, target, request.predecessor())?;
            let (number, stage) = match attempt {
                Attempt::Stage(number) => (number, true),
                Attempt::Reconcile(_)
                    if matches!(request, RecoveryRequest::CancelContinuation(_)) =>
                {
                    return Ok(Outcome::Device(latest.action));
                }
                Attempt::Reconcile(number) => (number, false),
                Attempt::Recorded(release) => {
                    latest.action.handback_recovery_status = status.map(|value| value as i32);
                    return Ok(recovery.recorded_reply(latest.action, release));
                }
                Attempt::Conflict => return Ok(attempt_conflict()),
            };
            match status {
                Some(HandbackRecoveryStatus::Ready) if stage => {
                    let (recorded, cached) = recovery.receipt_mut(&mut latest);
                    let previous = recorded.replace(DeviceSubmission {
                        operation: number,
                        receipt: Some(pending()),
                    });
                    *cached = CachedOutcome::default();
                    if let Some(previous) = previous {
                        latest.action.cancel_recovery_history.push(previous);
                    }
                    if !store::record_device(&tx, &latest.action, None)? {
                        return Err(Error::CorruptStore);
                    }
                }
                Some(HandbackRecoveryStatus::Ready) => {}
                Some(status) => return Ok(unready(status)),
                None => return Ok(Outcome::Device(latest.action)),
            }
            tx.commit()?;
            readback = latest;
            (number, stage)
        };
        if target.closed(&acquired).is_some() {
            readback.action.acquisition = Some(save_outcome(
                &mut readback.outcomes.acquisition,
                Ok(acquired),
            ));
        }
        let (recorded, cached) = recovery.receipt_mut(&mut readback);
        if let Some(recorded) = recorded
            && recorded.operation == number
            && unconfirmed(cached_outcome(cached, recorded.receipt.as_ref()))
            && crate::now_ms() < deadline_ms
        {
            // Resolve a staged attempt first. Only an explicit call may send
            // its same number if Control has no record of the operation.
            let existing = if staged {
                Ok(control::Outcome::NotFound)
            } else {
                client.call(&control::Request::Query(control::Operation {
                    kind: control::OperationKind::Release,
                    number,
                }))
            };
            let result = match existing {
                Ok(control::Outcome::NotFound) if crate::now_ms() < deadline_ms => {
                    client.call(&control::Request::Release {
                        number,
                        target: recovery.release_target(target),
                    })
                }
                result => result,
            };
            if let Ok(outcome) = result
                && target.accepts_recovery(&outcome)
            {
                recorded.receipt = Some(save_outcome(cached, Ok(outcome)));
            }
        }
        let action = self.commit_readback(readback)?;
        if recovery == Recovery::Cancel
            && let Some(release) = historical_cancel_receipt(&action, number).cloned()
        {
            return Ok(recovery.recorded_reply(action, release));
        }
        Ok(Outcome::Device(action))
    }
}

fn attempt_conflict() -> Outcome {
    failure(
        FailureCode::Conflict,
        "recovery requires a recorded failed explicit Cancel Release number",
    )
}

fn unready(status: HandbackRecoveryStatus) -> Outcome {
    match status {
        HandbackRecoveryStatus::WaitingForSettlement => failure(
            FailureCode::PendingReconciliation,
            "the original execution is still settling",
        ),
        HandbackRecoveryStatus::WaitingForControl => failure(
            FailureCode::PendingReconciliation,
            "Control has not confirmed closure of the original grant and generation",
        ),
        _ => failure(
            FailureCode::Unavailable,
            "handback recovery requires current local execution authority",
        ),
    }
}
