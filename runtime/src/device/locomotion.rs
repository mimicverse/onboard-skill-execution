// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use onboard_skill_execution_sdk::execution::{
    DeviceAction, DeviceSubmission, HandbackRecoveryStatus, LocomotionOrigin,
};
use onboard_skill_execution_sdk::skill::{Scalar, WalkTarget};
use onboard_skill_execution_sdk::task::TaskState;
use onboard_skill_execution_sdk::wire::{FailureCode, Outcome};
use prost::Message;

use super::{
    CachedOutcome, DeviceReadback, DeviceTarget, ReceiptOutcomes, Runtime, cached_outcome, control,
    pending, project_cancel_dispatch, save_outcome, store, unconfirmed, was_adopted,
};
use crate::local_io::DeadlineStream;
use crate::store::LocomotionSettlement;
use crate::{Error, Result, TaskMethod};

/// The existing device worker owns this connection until the original grant closes.
pub(crate) struct LocomotionSession {
    pub(crate) task_id: u64,
    pub(crate) principal: String,
    claim_duration_ms: u64,
    claim: control::ExecutionBinding,
    pub(crate) origin: LocomotionOrigin,
    grant: u64,
    generation: u64,
    until: control::BootTime,
    socket: UnixStream,
    disconnected: bool,
}

impl LocomotionSession {
    fn call(
        &mut self,
        io_timeout: Duration,
        request: &control::Request,
    ) -> io::Result<control::Outcome> {
        self.call_after_send(io_timeout, request, || Ok(()))
    }

    fn call_after_send(
        &mut self,
        io_timeout: Duration,
        request: &control::Request,
        after_send: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<control::Outcome> {
        let result = self.socket.try_clone().and_then(|socket| {
            let mut stream = DeadlineStream::new(socket, io_timeout);
            control::RequestFrame::encode(request)?.write_to(&mut stream)?;
            after_send()?;
            control::read_outcome(&mut stream)
        });
        if result.is_err() {
            // A partially read reply cannot be the prefix of another exchange.
            // EOF closes the original Control authorization.
            self.disconnected = true;
            let _ = self.socket.shutdown(Shutdown::Both);
        }
        result
    }

    pub(crate) fn renewal_delay(&self, io_timeout: Duration) -> Duration {
        let remaining =
            Duration::from_nanos(self.claim.until.ns.saturating_sub(control::monotonic_ns()));
        remaining.saturating_sub(io_timeout.saturating_mul(2))
    }

    pub(crate) fn renew(&mut self, runtime: &Runtime) -> bool {
        self.renew_within(runtime.limits.io_timeout)
    }

    fn renew_within(&mut self, budget: Duration) -> bool {
        let now = control::monotonic_ns();
        let mut claim = self.claim.clone();
        let previous = &self.claim.until;
        let cutoff = previous.ns;
        let timeout = budget.min(Duration::from_nanos(cutoff.saturating_sub(now)));
        if timeout.is_zero() {
            return false;
        }
        // Keep the same one-millisecond reserve as the opening claim.
        claim.until.ns = now.saturating_add(
            self.claim_duration_ms
                .saturating_sub(1)
                .saturating_mul(1_000_000),
        );
        let grant = self.grant;
        match self.call(
            timeout,
            &control::Request::RenewManualLocomotion {
                grant,
                claim: claim.clone(),
            },
        ) {
            Ok(control::Outcome::ManualLocomotionRenewed {
                grant: actual,
                authorized_until,
            }) if actual == grant
                && authorized_until.boot == self.claim.until.boot
                && authorized_until.ns > cutoff
                && authorized_until.ns > control::monotonic_ns()
                && authorized_until.ns <= claim.until.ns =>
            {
                claim.until = authorized_until;
                self.claim = claim;
                true
            }
            _ => false,
        }
    }
}

pub(crate) enum ManualCommand {
    Adopted,
    Rejected,
    Unconfirmed,
}

enum HandoffSupport {
    Pending,
    Supporting { powered_ready: Option<bool> },
    Unavailable,
}

impl Runtime {
    pub(crate) fn handoff_source_supporting(
        &self,
        session: &mut LocomotionSession,
    ) -> Result<bool> {
        let number = {
            let guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            store::device_readback(&guard.connection, session.origin.execution_id)?
                .0
                .operation
        };
        Ok(matches!(
            handoff_support_status(session, self.limits.io_timeout, number),
            HandoffSupport::Supporting { .. }
        ))
    }

    fn renew_powered_predecessor(
        &self,
        work: &store::Work,
        session: &mut LocomotionSession,
        successor_until: u64,
    ) -> Result<bool> {
        let io_timeout = self.limits.io_timeout;
        let remaining = || {
            Duration::from_millis(work.deadline_ms.saturating_sub(crate::now_ms())).min(
                Duration::from_nanos(successor_until.saturating_sub(control::monotonic_ns())),
            )
        };
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        let number = store::device_readback(&guard.connection, session.origin.execution_id)?
            .0
            .operation;
        while !remaining().is_zero()
            && !session.disconnected
            && self.locomotion_is_live_for_handoff(&guard.connection, work, session.task_id)?
        {
            drop(guard);
            let support = handoff_support_status(session, io_timeout.min(remaining()), number);
            guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            if !self.locomotion_is_live_for_handoff(&guard.connection, work, session.task_id)? {
                return Ok(false);
            }
            match support {
                HandoffSupport::Supporting {
                    powered_ready: Some(true),
                } => {
                    drop(guard);
                    // Refresh only the original grant, immediately before offering the successor.
                    return Ok(session.renew_within(io_timeout.min(remaining())));
                }
                HandoffSupport::Pending
                | HandoffSupport::Supporting {
                    powered_ready: Some(false),
                } => {
                    let delay = session.renewal_delay(io_timeout);
                    if delay.is_zero() {
                        drop(guard);
                        if !session.renew_within(io_timeout.min(remaining())) {
                            return Ok(false);
                        }
                        guard = self.store.lock().map_err(|_| Error::Poisoned)?;
                    } else {
                        guard = self
                            .changed
                            .wait_timeout(
                                guard,
                                delay.min(remaining()).min(Duration::from_millis(20)),
                            )
                            .map_err(|_| Error::Poisoned)?
                            .0;
                    }
                }
                _ => return Ok(false),
            }
        }
        Ok(false)
    }

    pub(crate) fn locomotion_is_live(
        &self,
        store: &store::Store,
        session: &LocomotionSession,
    ) -> Result<bool> {
        if session.disconnected
            || !store::admissions_open(&store.connection)?
            || !store::task(&store.connection, session.task_id, &session.principal)?
                .is_some_and(|task| task.state == TaskState::Active)
        {
            return Ok(false);
        }
        let (original, _) = store::device_readback(&store.connection, session.origin.execution_id)?;
        let acquired = original
            .acquisition
            .as_ref()
            .and_then(|receipt| serde_json::from_slice::<control::Outcome>(&receipt.outcome).ok());
        Ok(matches!(
            acquired,
            Some(control::Outcome::ManualLocomotionGranted { .. })
        ))
    }

    pub(crate) fn operate_manual_motion(
        &self,
        work: &store::Work,
        method: &TaskMethod,
        target: DeviceTarget<'_>,
        owner: &mut Option<LocomotionSession>,
    ) -> Result<ManualCommand> {
        let transition = matches!(target, DeviceTarget::Transition);
        let config = self.robot_control.as_ref().ok_or(Error::CorruptStore)?;
        let key = work.receipt.binding.as_ref().ok_or(Error::CorruptStore)?;
        let binding = config.bindings.get(&key.id).ok_or(Error::CorruptStore)?;
        let step = work.receipt.step;
        let origin = if step == 0 {
            if !work.receipt.supported_handoff && owner.is_some() {
                return Err(Error::CorruptStore);
            }
            LocomotionOrigin {
                execution_id: work.receipt.execution_id,
                revision: work.revision,
            }
        } else {
            let Some(owner) = owner.as_ref().filter(|s| s.task_id == work.receipt.task_id) else {
                return Ok(ManualCommand::Unconfirmed);
            };
            owner.origin.clone()
        };
        // Submit 1 belongs to the original enable. A new Start never reuses a speed number.
        let number = u64::from(step) + 2;
        let mut action = DeviceAction {
            execution_id: work.receipt.execution_id,
            revision: work.revision,
            operation: number,
            run_binding: binding.run_binding.clone(),
            mode: binding.mode.clone(),
            step,
            locomotion_origin: Some(origin),
            ..DeviceAction::default()
        };
        let command = match (target, work.target.scalar) {
            (DeviceTarget::Walk(_), Some(Scalar::WalkTarget(velocity))) => {
                control::Command::WalkVelocity {
                    mode: binding.mode.clone(),
                    velocity: body_velocity(velocity),
                }
            }
            (DeviceTarget::Transition, Some(Scalar::Boolean(true))) if step == 0 => {
                control::Command::SelectTransition {
                    mode: binding.mode.clone(),
                }
            }
            _ => return Err(Error::CorruptStore),
        };
        let mut outcomes = ReceiptOutcomes::default();
        if step == 0
            && !self.open_locomotion(work, method, target, &mut action, &mut outcomes, owner)?
        {
            return Ok(ManualCommand::Unconfirmed);
        }
        let Some(session) = owner
            .as_mut()
            .filter(|session| session.task_id == work.receipt.task_id)
        else {
            return Ok(ManualCommand::Unconfirmed);
        };
        let claim_until = session.claim.until.clone();
        let mut until = self.device_deadline(work.deadline_ms);
        until.ns = until.ns.min(claim_until.ns);
        if step == 0 && !work.receipt.supported_handoff {
            let opening = session.until.clone();
            if !self.enable_locomotion(session, &mut action, &mut outcomes, target, 1, &opening)? {
                return Ok(ManualCommand::Unconfirmed);
            }
        }
        let remaining = until.ns.saturating_sub(control::monotonic_ns());
        if remaining == 0 {
            return Ok(ManualCommand::Unconfirmed);
        }
        action.submission = Some(pending());
        if !self.stage_device(&action, target)? {
            return Ok(ManualCommand::Unconfirmed);
        }
        let exchange = self.limits.io_timeout.min(Duration::from_nanos(remaining));
        let reply = session.call(
            exchange,
            &control::Request::Submit {
                number,
                grant: session.grant,
                command,
                until,
            },
        );
        action.submission = Some(save_outcome(&mut outcomes.submission, reply));
        self.record_device(&action)?;
        let remaining =
            Duration::from_nanos(claim_until.ns.saturating_sub(control::monotonic_ns()));
        let (condition, wait) = if transition {
            (control::WaitCondition::TransitionFinished, remaining)
        } else {
            (
                control::WaitCondition::Receipt,
                self.limits.io_timeout.min(remaining),
            )
        };
        let deadline = work
            .deadline_ms
            .min(crate::now_ms().saturating_add(millis(wait)));
        self.wait_device_receipt(
            &mut action,
            &mut outcomes,
            control::Operation {
                kind: control::OperationKind::Submit,
                number,
            },
            condition,
            deadline,
            true,
        )?;
        Ok(
            match cached_outcome(&outcomes.submission, action.submission.as_ref()) {
                Some(control::Outcome::ManualMotionAdopted(adoption))
                    if !transition
                        && adoption.number == number
                        && adoption.transaction.generation == session.generation
                        && adoption.commanded_velocity.is_some()
                        && !session.disconnected =>
                {
                    ManualCommand::Adopted
                }
                Some(control::Outcome::ManualTransitionFinished {
                    first_adoption,
                    terminal_transaction,
                    completed_at,
                }) if transition
                    && !session.disconnected
                    && first_adoption.number == number
                    && first_adoption.transaction.generation == session.generation
                    && terminal_transaction.generation == session.generation
                    && first_adoption.adopted_at.boot == claim_until.boot
                    && completed_at.boot == claim_until.boot
                    && first_adoption.adopted_at.ns <= completed_at.ns
                    && completed_at.ns < claim_until.ns =>
                {
                    ManualCommand::Adopted
                }
                Some(control::Outcome::Denied(_)) if step != 0 && !session.disconnected => {
                    ManualCommand::Rejected
                }
                _ => ManualCommand::Unconfirmed,
            },
        )
    }

    fn enable_locomotion(
        &self,
        session: &mut LocomotionSession,
        action: &mut DeviceAction,
        outcomes: &mut ReceiptOutcomes,
        target: DeviceTarget<'_>,
        number: u64,
        until: &control::BootTime,
    ) -> Result<bool> {
        action.preparation = Some(DeviceSubmission {
            operation: number,
            receipt: Some(pending()),
        });
        if !self.stage_device(action, target)? {
            return Ok(false);
        }
        let remaining = Duration::from_nanos(until.ns.saturating_sub(control::monotonic_ns()));
        let reply = session.call(
            self.limits.io_timeout.min(remaining),
            &control::Request::Submit {
                number,
                grant: session.grant,
                command: control::Command::HoldAndEnable,
                until: until.clone(),
            },
        );
        let adopted = reply.as_ref().is_ok_and(was_adopted);
        action
            .preparation
            .as_mut()
            .ok_or(Error::CorruptStore)?
            .receipt = Some(save_outcome(&mut outcomes.preparation, reply));
        self.record_device(action)?;
        Ok(adopted)
    }

    fn open_locomotion(
        &self,
        work: &store::Work,
        method: &TaskMethod,
        target: DeviceTarget<'_>,
        action: &mut DeviceAction,
        outcomes: &mut ReceiptOutcomes,
        owner: &mut Option<LocomotionSession>,
    ) -> Result<bool> {
        let config = self.robot_control.as_ref().ok_or(Error::CorruptStore)?;
        let modes = vec![action.mode.clone()];
        let origin = action
            .locomotion_origin
            .clone()
            .ok_or(Error::CorruptStore)?;
        let claim_duration_ms = method
            .manual_authorization_ms
            .ok_or(Error::CorruptStore)?
            .get();
        let now = crate::now_ms();
        let opening_ms = work
            .deadline_ms
            .min(now.saturating_add(millis(self.limits.io_timeout.saturating_mul(2))));
        let socket = (config.connect)(self.limits.io_timeout)?;
        let owner_socket = socket.try_clone()?;
        let claim = control::ExecutionBinding {
            run_binding: action.run_binding.clone(),
            execution: origin.execution_id.to_string(),
            step: action.step.to_string(),
            target_revision: origin.revision,
            modes: modes.iter().cloned().collect(),
            until: self.device_deadline(now.saturating_add(claim_duration_ms)),
        };
        let mut client = control::Client::bind_execution(socket, &claim)?;
        let mut until = self.device_deadline(if work.receipt.supported_handoff {
            work.deadline_ms
        } else {
            opening_ms
        });
        let selected_binding = method
            .steps
            .first()
            .and_then(|step| config.bindings.get(&step.binding_id))
            .ok_or(Error::CorruptStore)?;
        if let Some(Scalar::WalkTarget(speed)) = work.target.scalar {
            let selected = client.call(&control::Request::QueryMode {
                binding: action.run_binding.clone(),
                mode: action.mode.clone(),
            })?;
            let speed = body_velocity(speed);
            if !matches!(selected, control::Outcome::Mode { binding, mode, walk_control: Some(limits), .. }
            if binding == action.run_binding && mode == action.mode
                && (limits.forward_m_per_s[0]..=limits.forward_m_per_s[1]).contains(&speed.forward_m_per_s)
                && (limits.lateral_m_per_s[0]..=limits.lateral_m_per_s[1]).contains(&speed.lateral_m_per_s)
                && (limits.yaw_rad_per_s[0]..=limits.yaw_rad_per_s[1]).contains(&speed.yaw_rad_per_s))
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the requested velocity is outside the installed Walk mode",
                )
                .into());
            }
        }
        let reply = if work.receipt.supported_handoff {
            let Some(old) = owner.as_mut().filter(|old| {
                !old.disconnected
                    && work.receipt.handoff_from_execution_id == Some(old.origin.execution_id)
                    && old.claim.run_binding == action.run_binding
            }) else {
                return Ok(false);
            };
            until.ns = until.ns.min(claim.until.ns);
            if !self.renew_powered_predecessor(work, old, until.ns)? {
                return Ok(false);
            }
            let previous_task = old.task_id;
            until.ns = until.ns.min(old.claim.until.ns);
            let deadline_ms = work.deadline_ms.min(
                crate::now_ms()
                    .saturating_add(until.ns.saturating_sub(control::monotonic_ns()) / 1_000_000),
            );
            let request = control::Request::AcquireManualLocomotionHandoff {
                number: action.operation,
                binding: action.run_binding.clone(),
                modes,
                resources: selected_binding.resources.clone(),
                until: until.clone(),
                predecessor: control::LocomotionPredecessor {
                    grant: old.grant,
                    device_generation: old.generation,
                },
            };
            let lookup = store::DeviceLookupOwner::Settlement;
            let Some(deadline_ms) = self.register_device_lookup(
                lookup,
                &owner_socket,
                deadline_ms,
                Some(action.execution_id),
                Some(previous_task),
            )?
            else {
                return Ok(false);
            };
            let result = (|| {
                action.acquisition = Some(pending());
                if !self.stage_device(action, target)? {
                    return Ok(None);
                }
                let remaining = Duration::from_millis(deadline_ms.saturating_sub(crate::now_ms()));
                let mut stream = DeadlineStream::new(owner_socket.try_clone()?, remaining);
                let mut writer = DeadlineStream::new(
                    owner_socket.try_clone()?,
                    remaining.min(self.limits.io_timeout),
                );
                let reply = control::RequestFrame::encode(&request)
                    .and_then(|request| request.write_to(&mut writer))
                    .and_then(|()| control::read_outcome(&mut stream));
                Ok::<_, Error>(Some(reply))
            })();
            self.finish_device_lookup(lookup)?;
            let Some(reply) = result? else {
                return Ok(false);
            };
            reply
        } else {
            if let Some(original) = work.receipt.handoff_from_execution_id {
                self.confirm_stop_witness(work, original, selected_binding)?;
            }
            action.acquisition = Some(pending());
            if !self.stage_device(action, target)? {
                return Ok(false);
            }
            client.call(&control::Request::AcquireManualLocomotion {
                number: action.operation,
                binding: action.run_binding.clone(),
                modes,
                resources: selected_binding.resources.clone(),
                until: until.clone(),
            })
        };
        let active = match &reply {
            Ok(control::Outcome::ManualLocomotionGranted {
                grant,
                device_generation,
                binding,
                mode,
                resources: granted_resources,
            }) if binding == &action.run_binding
                && mode == &action.mode
                && granted_resources == &selected_binding.resources =>
            {
                Some((*grant, *device_generation))
            }
            _ => None,
        };
        action.acquisition = Some(save_outcome(&mut outcomes.acquisition, reply));
        drop(client);
        let next = active.map(|(grant, generation)| LocomotionSession {
            origin,
            grant,
            generation,
            until,
            socket: owner_socket,
            disconnected: false,
            task_id: work.receipt.task_id,
            principal: work.owner.clone(),
            claim_duration_ms,
            claim,
        });
        if work.receipt.supported_handoff {
            return self.finish_powered_handoff(action, outcomes, owner, next);
        }
        {
            let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            if !store::record_device(&guard.connection, action, None)? {
                return Err(Error::CorruptStore);
            }
            if next.is_some() {
                if guard.live.live_locomotion.is_some() {
                    return Err(Error::CorruptStore);
                }
                guard.live.live_locomotion = Some(store::LocomotionOwner {
                    execution_id: action.execution_id,
                    settlement: None,
                });
            }
        }
        if next.is_none() && outcomes.needs_lookup(action) {
            self.settle_after_release(action, outcomes, work.deadline_ms, true)?;
        }
        *owner = next;
        Ok(owner.is_some())
    }

    /// Read the recorded number on a separate authenticated connection. It
    /// cannot take over an owning socket after a lost or partial reply.
    fn reconcile_powered_acquire(&self, action: &DeviceAction) -> Result<Option<control::Outcome>> {
        let deadline = crate::now_ms().saturating_add(millis(self.limits.io_timeout));
        let outcome = self.with_device_lookup(
            deadline,
            store::DeviceLookupOwner::Settlement,
            None,
            |socket, cutoff| {
                let remaining = Duration::from_millis(cutoff.saturating_sub(crate::now_ms()));
                let mut stream = DeadlineStream::new(socket.try_clone().ok()?, remaining);
                let _client =
                    Self::bind_device(socket, action, self.device_deadline(cutoff)).ok()?;
                let query = acquisition_query(action.operation);
                loop {
                    control::RequestFrame::encode(&query)
                        .ok()?
                        .write_to(&mut stream)
                        .ok()?;
                    match control::read_outcome(&mut stream).ok()? {
                        control::Outcome::Pending => {
                            // Acquire has no Wait for both grant and transfer receipts.
                            // Poll the original number within the single lookup deadline.
                            std::thread::sleep(
                                stream.remaining().ok()?.min(Duration::from_millis(20)),
                            );
                        }
                        outcome @ (control::Outcome::ManualLocomotionGranted { .. }
                        | control::Outcome::ManualLocomotionTransferred { .. }
                        | control::Outcome::Closed { .. }
                        | control::Outcome::Denied(_)) => return Some(outcome),
                        _ => return None,
                    }
                }
            },
        )?;
        Ok(outcome.map(|(outcome, _)| outcome))
    }

    fn finish_powered_handoff(
        &self,
        action: &mut DeviceAction,
        outcomes: &mut ReceiptOutcomes,
        owner: &mut Option<LocomotionSession>,
        mut next: Option<LocomotionSession>,
    ) -> Result<bool> {
        let old = owner.as_mut().ok_or(Error::CorruptStore)?;
        let mut original = {
            let guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            store::device_readback(&guard.connection, old.origin.execution_id)?.0
        };
        self.record_device(action)?;
        let prior_reply = match old.call(
            self.limits.io_timeout,
            &acquisition_query(original.operation),
        ) {
            Ok(reply) if reply != control::Outcome::Pending => Some(reply),
            _ => self.reconcile_powered_acquire(&original)?,
        };
        let old_identity = (old.grant, old.generation);
        let transferred_to = match &prior_reply {
            Some(control::Outcome::ManualLocomotionTransferred {
                grant,
                device_generation,
                successor_grant,
                successor_generation,
            }) if (*grant, *device_generation) == old_identity
                && *successor_grant != *grant
                && *successor_generation != *device_generation =>
            {
                Some((*successor_grant, *successor_generation))
            }
            _ => None,
        };
        let same_old_open = matches!(&prior_reply,
            Some(control::Outcome::ManualLocomotionGranted { grant, device_generation, .. })
            if (*grant, *device_generation) == old_identity);
        let successful = next
            .as_ref()
            .is_some_and(|next| transferred_to == Some((next.grant, next.generation)));
        if !successful {
            // The original provider fences the successor on owning EOF. A
            // query may recover its receipt but cannot recover its write side.
            drop(next.take());
            if !matches!(
                cached_outcome(&outcomes.acquisition, action.acquisition.as_ref()),
                Some(control::Outcome::Denied(_))
            ) && let Some(reply) = self.reconcile_powered_acquire(action)?
            {
                action.acquisition = Some(save_outcome(&mut outcomes.acquisition, Ok(reply)));
            }
        }
        let keep_original = !old.disconnected
            && same_old_open
            && matches!(
                cached_outcome(&outcomes.acquisition, action.acquisition.as_ref()),
                Some(control::Outcome::Denied(_) | control::Outcome::AcquireAbsent { .. })
            );
        if transferred_to.is_some()
            || matches!(&prior_reply, Some(control::Outcome::Closed {
                grant, device_generation: Some(generation), ..
            }) if (*grant, *generation) == old_identity)
        {
            original.acquisition = Some(save_outcome(
                &mut CachedOutcome::new(),
                Ok(prior_reply.ok_or(Error::CorruptStore)?),
            ));
        }
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        if guard
            .live
            .live_locomotion
            .as_ref()
            .is_none_or(|live| live.execution_id != old.origin.execution_id)
        {
            return Err(Error::CorruptStore);
        }
        let tx = guard.transaction()?;
        if !store::record_device(&tx, action, None)? || !store::record_device(&tx, &original, None)?
        {
            return Err(Error::CorruptStore);
        }
        if !keep_original {
            store::interrupt_task(
                &tx,
                old.task_id,
                if transferred_to.is_some() {
                    "the original locomotion grant transferred to its successor"
                } else {
                    "the original locomotion grant could not be kept after the handoff attempt"
                },
            )?;
        }
        tx.commit()?;
        if !keep_original {
            guard.live.live_locomotion = next.as_ref().map(|_| store::LocomotionOwner {
                execution_id: action.execution_id,
                settlement: None,
            });
            *owner = next;
        }
        self.changed.notify_all();
        Ok(successful)
    }

    pub(crate) fn cancel_locomotion(
        &self,
        readback: DeviceReadback,
        deadline_ms: u64,
        worker: usize,
        continuation: &mut Option<DeviceReadback>,
    ) -> Result<Outcome> {
        use crate::admission::failure;
        if let Some(outcome) =
            self.wait_for_owner_cancel(readback.action.execution_id, deadline_ms)?
        {
            return Ok(outcome);
        }
        let owner = store::DeviceLookupOwner::Query(worker);
        let result = self.with_device_lookup(deadline_ms, owner, None, |socket, cutoff| {
            Some((|| {
                let (mut current, staged_here) = {
                    let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
                    let settling =
                        guard.live.live_locomotion.as_ref().is_some_and(|owner| {
                            owner.execution_id == readback.action.execution_id
                        });
                    let tx = guard.transaction()?;
                    let (mut action, writable) =
                        store::device_readback(&tx, readback.action.execution_id)?;
                    let outcomes = ReceiptOutcomes::default();
                    if !cancel_needs_control(&action) || terminal_cancel(&action, &outcomes) {
                        return Ok(Outcome::Device(action));
                    }
                    if !writable || settling {
                        return Ok(cancel_still_settling());
                    }
                    if !store::admissions_open(&tx)? || crate::now_ms() >= cutoff {
                        return Ok(failure(
                            FailureCode::Unavailable,
                            "explicit cancellation admission closed",
                        ));
                    }
                    if manual_generation(&action, &outcomes).is_none() {
                        return Ok(failure(
                            FailureCode::PendingReconciliation,
                            "the original manual grant is unconfirmed",
                        ));
                    }
                    reserve_manual_cancel(&mut action)?;
                    let cancel = action.cancel_release.as_mut().ok_or(Error::CorruptStore)?;
                    let staged_here = cancel.receipt.is_none();
                    if staged_here {
                        cancel.receipt = Some(pending());
                        if !store::record_device(&tx, &action, None)? {
                            return Err(Error::CorruptStore);
                        }
                    }
                    tx.commit()?;
                    (DeviceReadback::new(action), staged_here)
                };
                let target = manual_generation(&current.action, &current.outcomes);
                let (grant, _) = target.ok_or(Error::CorruptStore)?;
                let mut client = match Self::bind_device(
                    socket,
                    &current.action,
                    self.device_deadline(cutoff),
                ) {
                    Ok(client) => client,
                    Err(_) => {
                        return Ok(failure(
                            FailureCode::Unavailable,
                            "the original Control execution could not be bound",
                        ));
                    }
                };
                let receipt = current
                    .action
                    .cancel_release
                    .as_mut()
                    .ok_or(Error::CorruptStore)?;
                if unconfirmed(cached_outcome(
                    &current.outcomes.cancel,
                    receipt.receipt.as_ref(),
                )) && crate::now_ms() < cutoff
                    && let Ok(reply) = client.call(&control::Request::Release {
                        number: receipt.operation,
                        target: control::ReleaseTarget::CancelLocomotion(grant),
                    })
                    && manual_cancel_outcome(target, &reply)
                {
                    let failed = matches!(
                        reply,
                        control::Outcome::Closed {
                            handed_back: false,
                            ..
                        }
                    );
                    receipt.receipt = Some(save_outcome(&mut current.outcomes.cancel, Ok(reply)));
                    let action = self.commit_readback(current)?;
                    if staged_here
                        && failed
                        && action.handback_recovery_status() == HandbackRecoveryStatus::Ready
                    {
                        *continuation = Some(DeviceReadback::new(action.clone()));
                    }
                    return Ok(Outcome::Device(action));
                }
                Ok(cancel_still_settling())
            })())
        })?;
        match result {
            Some((result, _)) => result,
            None => Ok(failure(
                FailureCode::Unavailable,
                "the Control session is unavailable",
            )),
        }
    }

    fn wait_for_owner_cancel(&self, execution: u64, deadline_ms: u64) -> Result<Option<Outcome>> {
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        loop {
            let (mut action, _) = store::device_readback(&guard.connection, execution)?;
            let outcomes = ReceiptOutcomes::default();
            if !cancel_needs_control(&action) || terminal_cancel(&action, &outcomes) {
                return Ok(Some(Outcome::Device(action)));
            }
            let Some(owner) = guard
                .live
                .live_locomotion
                .as_ref()
                .filter(|owner| owner.execution_id == execution)
            else {
                return Ok(None);
            };
            let remaining = deadline_ms.saturating_sub(crate::now_ms());
            if remaining == 0
                || self.stopping.load(std::sync::atomic::Ordering::Acquire)
                || !store::admissions_open(&guard.connection)?
                || action.cancel_release.is_none()
                || manual_generation(&action, &outcomes).is_none()
            {
                return Ok(Some(cancel_still_settling()));
            }
            match owner.settlement {
                Some(LocomotionSettlement::ExplicitCancel { dispatched: true }) => {
                    project_cancel_dispatch(&mut action, true);
                    return Ok(Some(Outcome::Device(action)));
                }
                Some(LocomotionSettlement::Protection) => return Ok(Some(cancel_still_settling())),
                Some(LocomotionSettlement::ExplicitCancel { dispatched: false }) | None => {}
            }
            guard = self
                .changed
                .wait_timeout(guard, Duration::from_millis(remaining))
                .map_err(|_| Error::Poisoned)?
                .0;
        }
    }

    fn confirm_stop_witness(
        &self,
        work: &store::Work,
        original: u64,
        binding: &super::ControlBinding,
    ) -> Result<()> {
        let invalid = |detail| io::Error::new(io::ErrorKind::InvalidData, detail);
        let (prior_binding, action) = {
            let guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            let (prior_binding, Some(bytes)) =
                store::execution_device(&guard.connection, original, &work.owner)?
                    .ok_or_else(|| invalid("the original simulation owner is unavailable"))?
            else {
                return Err(invalid("the original simulation owner has no device receipt").into());
            };
            (prior_binding, DeviceAction::decode(bytes.as_slice())?)
        };
        let generation = ordinary_handback_generation(&action)
            .filter(|_| action.run_binding == binding.run_binding)
            .ok_or_else(|| {
                invalid("the original ordinary Release did not confirm same-generation handback")
            })?;
        let source = self
            .catalog
            .entries
            .values()
            .find_map(|entry| entry.bindings.get(&prior_binding))
            .and_then(|b| self.sources.get(&b.evidence_source))
            .and_then(|source| source.motion_source())
            .ok_or_else(|| invalid("no stop witness source for the original simulation binding"))?;
        source
            .wait_for_stop(
                &binding.run_binding,
                &self.clock_epoch,
                generation,
                &binding.resources,
                action.ordinary_release_received_at_ns,
                work.deadline_ms,
            )
            .map_err(io::Error::other)?;
        Ok(())
    }

    pub(crate) fn close_locomotion(
        &self,
        mut session: LocomotionSession,
        check_handoff: bool,
    ) -> Result<bool> {
        let mut outcomes = ReceiptOutcomes::default();
        let (mut action, explicit) = {
            let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            let tx = guard.transaction()?;
            let (mut original, _) = store::device_readback(&tx, session.origin.execution_id)?;
            if original.locomotion_origin.as_ref() != Some(&session.origin)
                || original.release.is_some()
            {
                return Err(Error::CorruptStore);
            }
            let explicit = if self.bounded_simulation
                && !self.stopping.load(std::sync::atomic::Ordering::Acquire)
                && !session.disconnected
                && store::admissions_open(&tx)?
                && control::monotonic_ns() < session.claim.until.ns
                && matches!(
                    cached_outcome(&outcomes.acquisition, original.acquisition.as_ref()),
                    Some(control::Outcome::ManualLocomotionGranted { grant, device_generation, .. })
                        if (*grant, *device_generation) == (session.grant, session.generation)
                ) {
                original
                    .cancel_release
                    .as_mut()
                    .filter(|cancel| cancel.receipt.is_none())
                    .map(|cancel| {
                        cancel.receipt = Some(pending());
                        cancel.operation
                    })
            } else {
                None
            };
            if !session.disconnected && explicit.is_none() {
                original.release = Some(pending());
            }
            if !session.disconnected && !store::record_device(&tx, &original, None)? {
                return Err(Error::CorruptStore);
            }
            tx.commit()?;
            let owner = guard
                .live
                .live_locomotion
                .as_mut()
                .filter(|owner| owner.execution_id == session.origin.execution_id)
                .ok_or(Error::CorruptStore)?;
            owner.settlement = Some(if explicit.is_some() {
                LocomotionSettlement::ExplicitCancel { dispatched: false }
            } else {
                LocomotionSettlement::Protection
            });
            self.changed.notify_all();
            (original, explicit)
        };
        let (grant, generation) = (session.grant, session.generation);
        let supporting = check_handoff
            && explicit.is_none()
            && !session.disconnected
            && matches!(
                handoff_support_status(&mut session, self.limits.io_timeout, action.operation),
                HandoffSupport::Supporting { .. }
            );
        let mut handoff_confirmed = false;
        let same_handback = |outcome: &control::Outcome| {
            matches!(
                outcome, control::Outcome::Closed { grant: closed, device_generation: Some(closed_generation), handed_back: true, .. }
                if *closed == grant && *closed_generation == generation
            )
        };
        if let Some(number) = explicit {
            let remaining = session
                .claim
                .until
                .ns
                .saturating_sub(control::monotonic_ns());
            let result = session.call_after_send(
                self.limits.io_timeout.min(Duration::from_nanos(remaining)),
                &control::Request::Release {
                    number,
                    target: control::ReleaseTarget::CancelLocomotion(grant),
                },
                || {
                    let mut guard = self
                        .store
                        .lock()
                        .map_err(|_| io::Error::other(Error::Poisoned))?;
                    let owner = guard
                        .live
                        .live_locomotion
                        .as_mut()
                        .filter(|owner| owner.execution_id == action.execution_id)
                        .ok_or_else(|| io::Error::other(Error::CorruptStore))?;
                    owner.settlement =
                        Some(LocomotionSettlement::ExplicitCancel { dispatched: true });
                    self.changed.notify_all();
                    Ok(())
                },
            );
            let accepted = result
                .as_ref()
                .is_ok_and(|reply| *reply == control::Outcome::Pending || same_handback(reply));
            let confirmed_at_ms = result.as_ref().is_ok_and(same_handback).then(crate::now_ms);
            if let Ok(reply) = result
                && manual_cancel_outcome(Some((grant, generation)), &reply)
            {
                let cancel = action.cancel_release.as_mut().ok_or(Error::CorruptStore)?;
                cancel.receipt = Some(save_outcome(&mut outcomes.cancel, Ok(reply)));
            }
            if !accepted && !session.disconnected {
                action.release = Some(pending());
            }
            {
                let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
                let owner = guard
                    .live
                    .live_locomotion
                    .as_mut()
                    .filter(|owner| owner.execution_id == session.origin.execution_id)
                    .ok_or(Error::CorruptStore)?;
                if !accepted {
                    owner.settlement = Some(LocomotionSettlement::Protection);
                }
                if !store::record_device(&guard.connection, &action, None)? {
                    return Err(Error::CorruptStore);
                }
                if let Some(received_at_ms) = confirmed_at_ms {
                    guard.record_drain_handback_time(received_at_ms);
                }
                self.changed.notify_all();
            }
        }
        if action.release.is_some() && !session.disconnected {
            let release = session.call(
                self.limits.io_timeout,
                &control::Request::Release {
                    number: action.operation,
                    target: control::ReleaseTarget::Grant(grant),
                },
            );
            let confirmed = release.as_ref().is_ok_and(same_handback);
            action.ordinary_release_received_at_ns = confirmed.then(control::monotonic_ns);
            handoff_confirmed = supporting && confirmed;
            action.release = Some(save_outcome(&mut outcomes.release, release));
            self.record_device_with_handback_time(&action, confirmed.then(crate::now_ms))?;
        }
        let origin = session.origin;
        drop(session.socket);
        let deadline_ms = crate::now_ms().saturating_add(millis(self.limits.io_timeout));
        self.settle_after_release(&mut action, &mut outcomes, deadline_ms, true)?;
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        if guard
            .live
            .live_locomotion
            .take()
            .is_none_or(|owner| owner.execution_id != origin.execution_id)
        {
            return Err(Error::CorruptStore);
        }
        self.changed.notify_all();
        Ok(handoff_confirmed)
    }
}

pub(crate) fn ordinary_handback_generation(action: &DeviceAction) -> Option<u64> {
    if action.cancel_release.is_some() {
        return None;
    }
    let control::Outcome::Closed {
        grant,
        device_generation: Some(generation),
        handed_back: true,
        ..
    } = serde_json::from_slice(&action.release.as_ref()?.outcome).ok()?
    else {
        return None;
    };
    match serde_json::from_slice(&action.acquisition.as_ref()?.outcome).ok()? {
        control::Outcome::ManualLocomotionGranted {
            grant: owner,
            device_generation,
            ..
        }
        | control::Outcome::Closed {
            grant: owner,
            device_generation: Some(device_generation),
            ..
        } if owner == grant && device_generation == generation => Some(generation),
        _ => None,
    }
}

fn acquisition_query(number: u64) -> control::Request {
    control::Request::Query(control::Operation {
        kind: control::OperationKind::Acquire,
        number,
    })
}

fn handoff_support_status(
    session: &mut LocomotionSession,
    timeout: Duration,
    number: u64,
) -> HandoffSupport {
    let start = control::monotonic_ns();
    let budget = timeout.min(Duration::from_nanos(
        session.claim.until.ns.saturating_sub(start),
    ));
    if budget.is_zero() {
        return HandoffSupport::Unavailable;
    }
    let status = match session.call(budget, &control::Request::QueryLocomotion { number }) {
        Ok(control::Outcome::ManualLocomotionStatus(status)) => status,
        Ok(control::Outcome::Pending) => return HandoffSupport::Pending,
        _ => return HandoffSupport::Unavailable,
    };
    let now = control::monotonic_ns();
    let current = status.grant == session.grant
        && status.device_generation == session.generation
        && session.claim.modes.contains(&status.mode)
        && status.observed_at.boot == session.claim.until.boot
        && status.authorized_until.boot == session.claim.until.boot
        && status.observed_at.ns <= now
        && now < status.authorized_until.ns.min(session.claim.until.ns)
        && now.saturating_sub(status.observed_at.ns)
            <= u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
    if !current {
        return HandoffSupport::Unavailable;
    }
    if status.phase != control::ManualLocomotionPhase::Supporting {
        return HandoffSupport::Pending;
    }
    if status.last_adoption.as_ref().is_some_and(|adoption| {
        adoption.transaction.generation == session.generation
            && adoption.adopted_at.boot == session.claim.until.boot
            && adoption.adopted_at.ns <= status.observed_at.ns
            && adoption.commanded_velocity.is_none_or(|velocity| {
                velocity.forward_m_per_s == 0.0
                    && velocity.lateral_m_per_s == 0.0
                    && velocity.yaw_rad_per_s == 0.0
            })
    }) {
        HandoffSupport::Supporting {
            powered_ready: status.powered_handoff_ready,
        }
    } else {
        HandoffSupport::Unavailable
    }
}

fn terminal_cancel(action: &DeviceAction, outcomes: &ReceiptOutcomes) -> bool {
    action.cancel_release.as_ref().is_some_and(|cancel| {
        cached_outcome(&outcomes.cancel, cancel.receipt.as_ref()).is_some_and(|reply| {
            *reply != control::Outcome::Pending
                && manual_cancel_outcome(manual_generation(action, outcomes), reply)
        })
    })
}

fn cancel_still_settling() -> Outcome {
    crate::admission::failure(
        FailureCode::PendingReconciliation,
        "the original manual grant is still settling",
    )
}

pub(crate) fn cancel_needs_control(action: &DeviceAction) -> bool {
    action.operation != 0
        && !matches!(
            cached_outcome(&CachedOutcome::new(), action.acquisition.as_ref()),
            Some(
                control::Outcome::Denied(_) | control::Outcome::ManualLocomotionTransferred { .. }
            )
        )
}

pub(crate) fn reserve_manual_cancel(action: &mut DeviceAction) -> Result<bool> {
    if !cancel_needs_control(action) || action.cancel_release.is_some() {
        return Ok(false);
    }
    // The original Release and handback recovery own the two prior numbers.
    action.cancel_release = Some(DeviceSubmission {
        operation: action.operation.checked_add(2).ok_or(Error::CorruptStore)?,
        receipt: None,
    });
    Ok(true)
}

pub(super) fn manual_generation(
    action: &DeviceAction,
    outcomes: &ReceiptOutcomes,
) -> Option<(u64, u64)> {
    match cached_outcome(&outcomes.acquisition, action.acquisition.as_ref())? {
        control::Outcome::ManualLocomotionGranted {
            grant,
            device_generation,
            ..
        }
        | control::Outcome::Closed {
            grant,
            device_generation: Some(device_generation),
            ..
        } => Some((*grant, *device_generation)),
        _ => None,
    }
}

pub(super) fn manual_cancel_outcome(
    target: Option<(u64, u64)>,
    outcome: &control::Outcome,
) -> bool {
    matches!(outcome, control::Outcome::Denied(_))
        || (target.is_some() && *outcome == control::Outcome::Pending)
        || matches!(outcome, control::Outcome::Closed { grant, device_generation: Some(generation), .. }
            if target == Some((*grant, *generation)))
}

fn body_velocity(value: WalkTarget) -> control::BodyVelocity {
    control::BodyVelocity {
        forward_m_per_s: f64::from(value.forward_mm_per_s) / 1_000.0,
        lateral_m_per_s: f64::from(value.lateral_mm_per_s) / 1_000.0,
        yaw_rad_per_s: f64::from(value.yaw_mrad_per_s) / 1_000.0,
    }
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}
