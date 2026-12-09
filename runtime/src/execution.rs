// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::sync::Arc;
use std::sync::atomic::Ordering;

use onboard_robot_control_sdk::WalkGrid;
use onboard_skill_execution_sdk::execution::ExecutionReceipt;
use onboard_skill_execution_sdk::execution::{ChoiceEvent, ExecutionReport, ExecutionState};
use onboard_skill_execution_sdk::library::WalkPlan;
use onboard_skill_execution_sdk::motion::{
    MotionEvidence, MotionMeasurement, MotionRequest, MotionWindowId, TerminalPostureRequest,
    VERSION,
};
use onboard_skill_execution_sdk::skill::WalkTarget;
use onboard_skill_execution_sdk::skill::{
    EffectInput, EffectResult, EffectStatus, EffectVerdict, EvidenceRef, Observation,
    ProgramDisposition, ProgramInput, ProgramResult, Scalar, TerminalPosture, Value, WalkMotion,
};

use crate::catalog::{Entry, matches_type};
use crate::device::{DeviceTarget, LocomotionSession, ManualCommand};
use crate::guest::Guest;
use crate::{Error, EvidenceUnavailable, PendingObservation, Result, Runtime, TaskMethod, store};

#[derive(Clone, Copy, PartialEq, Eq)]
struct HandoffContinuation {
    successor: u64,
    confirmed: bool,
}

struct CompletionContext<'a> {
    resumed: bool,
    method: Option<&'a TaskMethod>,
    locomotion: Option<&'a LocomotionSession>,
}

type LocomotionGuard<'a> = (
    std::sync::MutexGuard<'a, store::Store>,
    Option<HandoffContinuation>,
);

struct Completion {
    state: ExecutionState,
    report: Option<ExecutionReport>,
    reason: String,
    succeeded: bool,
    choice: Option<ChoiceEvent>,
    pending: Option<Box<PendingObservation>>,
    device_effective: Option<bool>,
}

impl Runtime {
    pub(crate) fn run_executions(
        self: &Arc<Self>,
        device_entries: Option<&str>,
        device: bool,
    ) -> Result<()> {
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        let mut locomotion: Option<LocomotionSession> = None;
        let mut handoff = None;
        while !self.stopping.load(Ordering::Acquire) {
            let next_handoff;
            (guard, next_handoff) = self.maintain_locomotion_session(guard, &mut locomotion)?;
            if let Some(next_handoff) = next_handoff {
                handoff = Some(next_handoff);
            }
            let continuation = handoff.take();
            let (admitted, work) = self.deadline_transaction(&mut guard, |tx, now| {
                let admitted = !device && self.drive_tasks(tx, now)?;
                let powered = if let Some(session) = &locomotion {
                    store::handoff_successor(tx, session.origin.execution_id, Some(true))?
                } else {
                    None
                };
                let only_task = locomotion
                    .as_ref()
                    .filter(|_| powered.is_none())
                    .map(|session| session.task_id);
                let work = store::claim_work(
                    tx,
                    now,
                    device_entries,
                    device,
                    only_task,
                    powered.or(continuation.map(|handoff| handoff.successor)),
                )?;
                Ok((admitted, work))
            })?;
            let Some((work, synchronized)) = work else {
                if admitted || continuation.is_some() {
                    continue;
                }
                guard = match locomotion
                    .as_ref()
                    .map(|session| session.renewal_delay(self.limits.io_timeout))
                {
                    Some(delay) => {
                        self.changed
                            .wait_timeout(guard, delay)
                            .map_err(|_| Error::Poisoned)?
                            .0
                    }
                    None => self.changed.wait(guard).map_err(|_| Error::Poisoned)?,
                };
                continue;
            };
            let method = if device && self.task_methods.values().any(TaskMethod::owns_locomotion) {
                store::task(&guard.connection, work.receipt.task_id, &work.owner)?
                    .and_then(|task| self.method(&task.submitted))
                    .filter(|method| method.owns_locomotion())
            } else {
                None
            };
            drop(guard);
            let resumed = synchronized.is_some();
            let completion =
                self.run_claimed_work(&work, synchronized, continuation, method, &mut locomotion)?;
            guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            let pending = self.commit_execution_completion(
                &mut guard,
                &work,
                completion,
                CompletionContext {
                    resumed,
                    method,
                    locomotion: locomotion.as_ref(),
                },
            )?;
            if let Some(pending) = pending {
                drop(guard);
                self.observe_delivery(&work, *pending);
                guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            }
        }
        drop(guard);
        if let Some(session) = locomotion {
            self.close_locomotion(session, false)?;
        }
        Ok(())
    }

    fn maintain_locomotion_session<'a>(
        &'a self,
        mut guard: std::sync::MutexGuard<'a, store::Store>,
        locomotion: &mut Option<LocomotionSession>,
    ) -> Result<LocomotionGuard<'a>> {
        let Some(session) = locomotion.as_mut() else {
            return Ok((guard, None));
        };
        let mut live = self.locomotion_is_live(&guard, session)?;
        if live && session.renewal_delay(self.limits.io_timeout).is_zero() {
            drop(guard);
            live = session.renew(self);
            guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            live = live && self.locomotion_is_live(&guard, session)?;
        }
        if live {
            return Ok((guard, None));
        }
        self.deadline_transaction(&mut guard, |tx, _| {
            store::interrupt_task(
                tx,
                session.task_id,
                "the original locomotion authorization is closed",
            )
        })?;
        let successor = if self.bounded_simulation {
            store::handoff_successor(&guard.connection, session.origin.execution_id, Some(false))?
        } else {
            None
        };
        drop(guard);
        let confirmed = self.close_locomotion(
            locomotion.take().ok_or(Error::CorruptStore)?,
            successor.is_some(),
        )?;
        let guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        Ok((
            guard,
            successor.map(|successor| HandoffContinuation {
                successor,
                confirmed,
            }),
        ))
    }

    fn run_claimed_work(
        &self,
        work: &store::Work,
        synchronized: Option<Observation>,
        continuation: Option<HandoffContinuation>,
        method: Option<&TaskMethod>,
        locomotion: &mut Option<LocomotionSession>,
    ) -> Result<Completion> {
        if continuation
            == Some(HandoffContinuation {
                successor: work.receipt.execution_id,
                confirmed: false,
            })
        {
            return Ok(Completion {
                state: ExecutionState::Failed,
                report: None,
                reason: "Robot Control did not confirm supporting locomotion and same-generation handback".into(),
                succeeded: false,
                choice: None,
                pending: None,
                device_effective: Some(false),
            });
        }
        if work.receipt.supported_handoff && !self.prepare_supported_handoff(work, locomotion)? {
            return Ok(Completion {
                state: ExecutionState::Failed,
                report: None,
                reason: "the original manual grant did not confirm support for the handoff".into(),
                succeeded: false,
                choice: None,
                pending: None,
                device_effective: Some(false),
            });
        }
        Ok(self.execute(
            work,
            synchronized,
            method.map(|method| (method, locomotion)),
        ))
    }

    fn commit_execution_completion(
        &self,
        guard: &mut store::Store,
        work: &store::Work,
        mut completion: Completion,
        context: CompletionContext<'_>,
    ) -> Result<Option<Box<PendingObservation>>> {
        let has_method = context.method.is_some();
        let manual = context
            .method
            .is_some_and(|method| method.manual_authorization_ms.is_some());
        let (completed, recheck) = self.deadline_transaction(guard, |tx, now| {
            if completion.choice.as_ref().is_some_and(|event| {
                event.contract.as_ref().is_some_and(|spec| {
                    event.deadline_ms.saturating_sub(now) < spec.minimum_decision_ms
                })
            }) {
                completion.choice = None;
                completion.state = ExecutionState::TimedOut;
                completion.reason = "the required choice budget elapsed before publication".into();
            }
            let invoked = completion.device_effective.unwrap_or_else(|| {
                completion
                    .report
                    .as_ref()
                    .is_some_and(|report| report.program.is_some())
            });
            let completed = store::finish(
                tx,
                work,
                completion.state,
                completion.report.as_ref(),
                &completion.reason,
                invoked,
                context.resumed,
            )?;
            if completed {
                if let Some(choice) = &completion.choice {
                    store::open_choice(tx, choice)?;
                }
                let owns_locomotion = context
                    .locomotion
                    .is_some_and(|owner| owner.task_id == work.receipt.task_id);
                if completion.succeeded || manual && owns_locomotion {
                    store::complete_step(tx, &work.receipt)?;
                } else if has_method
                    || (completion.state == ExecutionState::Failed
                        && self.catalog.entries[&work.receipt.entry_id].uses_motion()
                        && store::current_task_for_execution(
                            tx,
                            work.receipt.execution_id,
                            &work.owner,
                        )?
                        .and_then(|task| self.method(&task.submitted))
                        .is_some_and(|method| method.steps.len() == 1))
                {
                    store::interrupt_task(tx, work.receipt.task_id, &completion.reason)?;
                }
            }
            if !completed && manual {
                store::interrupt_task(
                    tx,
                    work.receipt.task_id,
                    "the manual motion operation was interrupted",
                )?;
            }
            let recheck = (completion.device_effective.is_some() && now >= work.deadline_ms)
                .then(|| store::execution_window(tx, work.receipt.execution_id))
                .transpose()?;
            Ok((completed, recheck))
        })?;
        if recheck.is_some_and(|window| {
            guard.revisit_request_expiration(window.query_until_ms, crate::now_ms())
        }) {
            self.changed.notify_all();
        }
        Ok(completed.then_some(completion.pending).flatten())
    }

    /// Put a walking predecessor into support through its next ordinary speed
    /// operation. The receiving Control policy remains the authority for pose.
    fn prepare_supported_handoff(
        &self,
        successor: &store::Work,
        owner: &mut Option<LocomotionSession>,
    ) -> Result<bool> {
        let Some(old) = owner.as_mut().filter(|old| {
            successor.receipt.handoff_from_execution_id == Some(old.origin.execution_id)
        }) else {
            return Ok(false);
        };
        if self.handoff_source_supporting(old)? {
            return Ok(true);
        }
        {
            let guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            if !self.locomotion_is_live(&guard, old)? {
                return Ok(false);
            }
        }
        let origin = old.origin.execution_id;
        let preparation = {
            let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            let generation = guard.generation;
            self.deadline_transaction(&mut guard, |tx, now| {
                if !self.locomotion_is_live_for_handoff(tx, successor, old.task_id)? {
                    return Ok(None);
                }
                let Some(task) = store::task(tx, old.task_id, &successor.owner)? else {
                    return Ok(None);
                };
                let Some(receipt) = store::execution(tx, origin, &successor.owner)?
                    .and_then(|record| record.receipt)
                else {
                    return Ok(None);
                };
                let entry = &self.catalog.entries[&receipt.entry_id];
                if task.current_execution.is_some()
                    || task.next_step == 0
                    || entry.contract.walk_plan.is_none()
                    || successor.deadline_ms.saturating_sub(now) < entry.contract.max_runtime_ms
                {
                    return Ok(None);
                }
                let Some(window) =
                    self.operation_window(successor.deadline_ms, generation, old.task_id, now)
                else {
                    return Ok(None);
                };
                let step = store::insert_execution(
                    tx,
                    ExecutionReceipt {
                        execution_id: 0,
                        task_revision: task.receipt.revision,
                        deadline_ms: successor.deadline_ms,
                        step: task.next_step,
                        operation_window: Some(window),
                        handoff_from_execution_id: None,
                        supported_handoff: false,
                        input_evidence: None,
                        ..receipt
                    },
                    &Value {
                        scalar: Some(Scalar::WalkTarget(WalkTarget::default())),
                    },
                )?;
                Ok(store::claim_work(
                    tx,
                    now,
                    None,
                    true,
                    Some(old.task_id),
                    Some(step.execution_id),
                )?
                .map(|(work, _)| work))
            })?
        };
        let Some(preparation) = preparation else {
            return Ok(false);
        };
        let Some(method) = ({
            let guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            store::task(
                &guard.connection,
                preparation.receipt.task_id,
                &preparation.owner,
            )?
            .and_then(|task| self.method(&task.submitted))
        }) else {
            return Err(Error::CorruptStore);
        };
        let completion = self.execute(&preparation, None, Some((method, owner)));
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        self.deadline_transaction(&mut guard, |tx, _| {
            if store::finish(
                tx,
                &preparation,
                completion.state,
                completion.report.as_ref(),
                &completion.reason,
                completion.device_effective == Some(true),
                false,
            )? {
                store::complete_step(tx, &preparation.receipt)?;
            }
            Ok(completion.succeeded)
        })
    }

    pub(crate) fn locomotion_is_live_for_handoff(
        &self,
        connection: &rusqlite::Connection,
        successor: &store::Work,
        predecessor_task: u64,
    ) -> Result<bool> {
        Ok(!self.stopping.load(Ordering::Acquire)
            && store::admissions_open(connection)?
            && store::task_active(connection, predecessor_task)?
            && store::callback_active(connection, successor.receipt.execution_id)?)
    }

    fn execute(
        &self,
        work: &store::Work,
        synchronized: Option<Observation>,
        locomotion: Option<(&TaskMethod, &mut Option<LocomotionSession>)>,
    ) -> Completion {
        let entry = &self.catalog.entries[&work.receipt.entry_id];
        let motion = entry
            .contract
            .walk_plan
            .as_ref()
            .map(DeviceTarget::Walk)
            .or_else(|| entry.is_transition().then_some(DeviceTarget::Transition));
        if let Some(target) = motion {
            return match locomotion {
                Some((method, owner)) => self.execute_manual_motion(work, method, target, owner),
                None => self.execute_plan(entry, work, target),
            };
        }
        let result = entry
            .validate_target(Some(&work.target))
            .map_err(str::to_owned)
            .and_then(|_| self.read_and_check(entry, work, synchronized));
        let mut completion = match result {
            Ok(completion) => completion,
            Err(error) => Completion {
                state: ExecutionState::Failed,
                report: None,
                reason: error,
                succeeded: false,
                choice: None,
                pending: None,
                device_effective: None,
            },
        };
        if entry.uses_robot_control() {
            completion.device_effective = Some(false);
            if completion.succeeded {
                let evidence = completion
                    .report
                    .as_ref()
                    .and_then(|report| report.observation.as_ref())
                    .and_then(|observation| observation.reference.as_ref());
                let result = evidence.ok_or(Error::CorruptStore).and_then(|sample| {
                    self.operate_device(
                        work,
                        DeviceTarget::Hold(sample, entry.contract.max_sample_age_ms),
                        entry.contract.max_runtime_ms,
                        None,
                    )
                });
                match result {
                    Ok(settlement) => {
                        completion.device_effective = Some(settlement.adopted);
                        completion.succeeded = settlement.adopted && settlement.handed_back;
                        if !completion.succeeded {
                            completion.state = ExecutionState::Failed;
                            completion.reason =
                                "Robot Control did not confirm both adoption and handback".into();
                        }
                    }
                    Err(error) => {
                        completion.succeeded = false;
                        completion.state = ExecutionState::Failed;
                        completion.reason = error.to_string();
                    }
                }
            }
        }
        completion
    }

    fn execute_manual_motion(
        &self,
        work: &store::Work,
        method: &TaskMethod,
        target: DeviceTarget<'_>,
        owner: &mut Option<LocomotionSession>,
    ) -> Completion {
        let result = self.operate_manual_motion(work, method, target, owner);
        let (state, mut reason) = match &result {
            Ok(ManualCommand::Adopted) => (ExecutionState::Finished, String::new()),
            Ok(ManualCommand::Rejected) => (
                ExecutionState::Failed,
                "Robot Control rejected the manual Walk update".into(),
            ),
            Ok(ManualCommand::Unconfirmed) => (
                ExecutionState::Failed,
                "Robot Control did not confirm the manual motion command".into(),
            ),
            Err(error) => (ExecutionState::Failed, error.to_string()),
        };
        if !matches!(result, Ok(ManualCommand::Adopted | ManualCommand::Rejected))
            && owner
                .as_ref()
                .is_some_and(|session| session.task_id == work.receipt.task_id)
            && let Some(session) = owner.take()
            && let Err(error) = self.close_locomotion(session, false)
        {
            reason = error.to_string();
        }
        Completion {
            state,
            report: None,
            reason,
            succeeded: state == ExecutionState::Finished,
            choice: None,
            pending: None,
            device_effective: Some(state == ExecutionState::Finished),
        }
    }

    fn execute_plan(
        &self,
        entry: &Entry,
        work: &store::Work,
        target: DeviceTarget<'_>,
    ) -> Completion {
        let failed = |reason: String| {
            let mut completion = self.without_sample(
                entry,
                EffectStatus::Unknown,
                "no trustworthy motion window is available for this execution".to_owned(),
            );
            completion.state = ExecutionState::Failed;
            completion.reason = reason;
            completion
        };
        if let Err(error) = entry.validate_target(Some(&work.target)) {
            return failed(error.into());
        }
        let mut captured = None;
        let settlement = match self.operate_device(
            work,
            target,
            entry.contract.max_runtime_ms,
            Some(&mut |grid| captured = Some(self.check_motion_effects(entry, work, target, grid))),
        ) {
            Ok(settlement) => settlement,
            Err(error) => return failed(error.to_string()),
        };
        let mut completion = match (
            settlement.plan_completed && settlement.handed_back,
            captured,
        ) {
            (true, Some(Ok(completion))) => completion,
            (true, Some(Err(reason))) => self.without_sample(entry, EffectStatus::Unknown, reason),
            _ => failed("Robot Control did not confirm the plan and handback".into()),
        };
        completion.device_effective = Some(settlement.adopted);
        completion
    }

    fn check_motion_effects(
        &self,
        entry: &Entry,
        work: &store::Work,
        target: DeviceTarget<'_>,
        grid: &WalkGrid,
    ) -> std::result::Result<Completion, String> {
        self.check_callback(work)?;
        let binding = work
            .receipt
            .binding
            .as_ref()
            .ok_or("execution binding is absent")?;
        let source = self
            .sources
            .get(&binding.evidence_source)
            .and_then(|source| source.motion_source())
            .ok_or("the bound motion provider is absent")?;
        let control_binding = self
            .robot_control
            .as_ref()
            .and_then(|control| control.bindings.get(&binding.id))
            .ok_or("the Robot Control binding is absent")?;
        let measurement = match target {
            DeviceTarget::Walk(plan) => MotionMeasurement::Walk(plan.clone()),
            DeviceTarget::Transition => {
                MotionMeasurement::TerminalPosture(TerminalPostureRequest {})
            }
            DeviceTarget::Hold(..) => return Err("the command has no motion grid".into()),
        };
        let request = MotionRequest {
            version: VERSION,
            window: Some(MotionWindowId {
                run_binding: control_binding.run_binding.clone(),
                binding: Some(binding.clone()),
                execution_id: work.receipt.execution_id,
                revision: work.revision,
                grant: grid.grant,
                device_generation: grid.first.generation,
                first_slot_request: grid.first.request,
                clock_epoch: grid.started_at.boot.clone(),
                started_at_ns: grid.started_at.ns,
                period_ns: grid.period_ns,
                slots: grid.slots,
            }),
            measurement: Some(measurement),
            deadline_ms: work.deadline_ms,
        };
        let reply = source.read(&request)?;
        if reply.version != VERSION || reply.window != request.window {
            return Err("motion evidence does not match the original execution grid".into());
        }
        let mut input = ProgramInput {
            target: Some(work.target.clone()),
            ..ProgramInput::default()
        };
        let now_ns = onboard_robot_control_sdk::monotonic_ns();
        let age = entry.contract.max_sample_age_ms;
        match (target, reply.evidence) {
            (DeviceTarget::Walk(plan), Some(MotionEvidence::Walk(motion)))
                if complete_motion(&motion, grid, plan, now_ns, age) =>
            {
                input.walk_motion = Some(motion);
            }
            (DeviceTarget::Transition, Some(MotionEvidence::TerminalPosture(posture)))
                if eligible_terminal_posture(&posture, grid, now_ns, age) =>
            {
                input.terminal_posture = Some(posture);
            }
            _ => {
                return Err(
                    "the provider did not supply qualified evidence for the original grid".into(),
                );
            }
        }
        let reference = input_reference(&input)?;
        if reference.id.is_empty()
            || reference.binding.as_ref() != Some(binding)
            || reference.clock_epoch != self.clock_epoch
            || !valid_time(reference, crate::now_ms(), age)
        {
            return Err("the original motion evidence reference is invalid or expired".into());
        }
        self.check_callback(work)?;
        let mut guest = self
            .guest
            .instantiate(&entry.module)
            .map_err(|error| error.to_string())?;
        let program: ProgramResult = guest
            .call("skill_run", &input)
            .map_err(|error| error.to_string())?;
        validate_program(entry, &program, input_reference(&input)?)?;
        if program.disposition() == ProgramDisposition::AwaitingChoice {
            return Err("finite motion effect checking cannot open a choice".into());
        }
        self.check_effects(entry, work, &mut guest, input, program)
    }

    fn check_callback(&self, work: &store::Work) -> std::result::Result<(), String> {
        let guard = self.store.lock().map_err(|_| Error::Poisoned.to_string())?;
        let active = store::callback_active(&guard.connection, work.receipt.execution_id)
            .map_err(|error| error.to_string())?;
        if self.stopping.load(Ordering::Acquire) || crate::now_ms() >= work.deadline_ms || !active {
            return Err("ordinary callbacks are closed for this execution".to_owned());
        }
        Ok(())
    }

    fn observe_delivery(self: &Arc<Self>, work: &store::Work, pending: PendingObservation) {
        let contract = &self.catalog.entries[&work.receipt.entry_id].contract;
        let value_type = contract.observation_type.clone();
        let max_age = contract.max_sample_age_ms;
        let (id, revision) = (work.receipt.execution_id, work.revision);
        let runtime = Arc::downgrade(self);
        let expected = pending.reference;
        (pending.when_available)(Box::new(move |sample| {
            if sample.reference.as_ref() != Some(&expected)
                || sample.value_type != value_type
                || !matches_type(sample.value.as_ref(), value_type.as_ref())
            {
                return Ok(false);
            }
            let Some(runtime) = runtime.upgrade() else {
                return Ok(false);
            };
            let guard = runtime.store.lock().map_err(|_| Error::Poisoned)?;
            let now = crate::now_ms();
            if runtime.stopping.load(Ordering::Acquire) || !valid_time(&expected, now, max_age) {
                return Ok(false);
            }
            let accepted =
                store::deliver_observation(&guard.connection, id, revision, now, &sample)?;
            if accepted {
                runtime.changed.notify_all();
            }
            Ok(accepted)
        }));
    }

    fn read_and_check(
        &self,
        entry: &Entry,
        work: &store::Work,
        synchronized: Option<Observation>,
    ) -> std::result::Result<Completion, String> {
        let binding = work
            .receipt
            .binding
            .as_ref()
            .ok_or("execution binding is absent")?;
        let mut now = crate::now_ms();
        if now >= work.deadline_ms {
            return Err("the execution deadline passed before the callback".to_owned());
        }
        let observation = if let Some(sample) = synchronized {
            sample
        } else if let Some(input) = &work.receipt.input_evidence {
            self.load_input_evidence(
                work,
                input,
                binding,
                entry.contract.observation_type.as_ref(),
            )?
        } else {
            let source = self
                .sources
                .get(&binding.evidence_source)
                .ok_or("evidence provider is absent")?;
            match source.snapshot(binding, &self.clock_epoch, work.deadline_ms) {
                Ok(observation) => observation,
                Err(EvidenceUnavailable::Unknown(reason)) => {
                    return Ok(self.without_sample(entry, EffectStatus::Unknown, reason));
                }
                Err(EvidenceUnavailable::AwaitingEvidence(pending)) => {
                    let expected = &pending.reference;
                    if expected.id.is_empty()
                        || expected.binding.as_ref() != Some(binding)
                        || expected.clock_epoch != self.clock_epoch
                        || pending.reason.is_empty()
                    {
                        return Err("pending evidence identity or reason is invalid".to_owned());
                    }
                    if !valid_time(expected, crate::now_ms(), entry.contract.max_sample_age_ms) {
                        return Ok(self.without_sample(
                            entry,
                            EffectStatus::Unknown,
                            "the pending observation is outside its evidence window".to_owned(),
                        ));
                    }
                    let mut completion = self.without_sample(
                        entry,
                        EffectStatus::AwaitingEvidence,
                        pending.reason.clone(),
                    );
                    if let Some(report) = &mut completion.report {
                        report.observation = Some(Observation {
                            reference: Some(expected.clone()),
                            value_type: entry.contract.observation_type.clone(),
                            value: None,
                        });
                    }
                    completion.pending = Some(pending);
                    return Ok(completion);
                }
            }
        };
        now = crate::now_ms();
        let evidence = observation
            .reference
            .as_ref()
            .ok_or("evidence reference is absent")?;
        if evidence.id.is_empty()
            || evidence.binding.as_ref() != Some(binding)
            || evidence.clock_epoch != self.clock_epoch
        {
            return Err("evidence identity or binding does not match the execution".to_owned());
        }
        if observation.value_type != entry.contract.observation_type
            || !matches_type(
                observation.value.as_ref(),
                entry.contract.observation_type.as_ref(),
            )
        {
            return Err("observation has an incompatible type or encoding".to_owned());
        }
        if !valid_time(evidence, now, entry.contract.max_sample_age_ms) {
            return Ok(self.without_sample(
                entry,
                EffectStatus::Unknown,
                "the observation is outside its evidence window".to_owned(),
            ));
        }
        self.check_callback(work)?;
        let mut guest = self
            .guest
            .instantiate(&entry.module)
            .map_err(|error| format!("could not instantiate the skill: {error}"))?;
        let input = ProgramInput {
            target: Some(work.target.clone()),
            observation: Some(observation),
            choice: entry.contract.choice.clone(),
            answered_event_id: work.answered_event_id,
            walk_motion: None,
            terminal_posture: None,
        };
        let program: ProgramResult = guest
            .call("skill_run", &input)
            .map_err(|error| error.to_string())?;
        let reference = input
            .observation
            .as_ref()
            .and_then(|sample| sample.reference.as_ref())
            .ok_or("fixed observation reference is absent")?;
        validate_program(entry, &program, reference)?;
        if program.disposition() == ProgramDisposition::AwaitingChoice {
            if !program.facts.is_empty() {
                return Err("an open choice cannot establish result slots".into());
            }
            let spec = input
                .choice
                .ok_or("the skill contract does not permit a choice")?;
            let observation = input
                .observation
                .ok_or("the choice has no fixed observation")?;
            let choice = self.build_choice(
                work,
                spec,
                observation,
                entry.contract.max_sample_age_ms,
                entry.contract.max_runtime_ms,
            )?;
            return Ok(Completion {
                state: ExecutionState::AwaitingChoice,
                report: Some(ExecutionReport {
                    program: Some(program),
                    effects: None,
                    sealed_at_ms: 0,
                    clock_epoch: self.clock_epoch.clone(),
                    observation: None,
                    walk_motion: None,
                    terminal_posture: None,
                }),
                reason: String::new(),
                succeeded: false,
                choice: Some(choice),
                pending: None,
                device_effective: None,
            });
        }
        self.check_effects(entry, work, &mut guest, input, program)
    }

    fn check_effects(
        &self,
        entry: &Entry,
        work: &store::Work,
        guest: &mut Guest,
        input: ProgramInput,
        program: ProgramResult,
    ) -> std::result::Result<Completion, String> {
        let input = EffectInput {
            contract: Some(entry.contract.clone()),
            input: Some(input),
            program: Some(program),
        };
        self.check_callback(work)?;
        let effects: EffectResult = guest
            .call("effect_check", &input)
            .map_err(|error| error.to_string())?;
        let program = input.program.ok_or("fixed program result is absent")?;
        let input = input.input.ok_or("fixed evidence input is absent")?;
        let reference = input_reference(&input)?;
        validate_verdicts(entry, &program, &effects, reference)?;
        let sealed_at_ms = crate::now_ms();
        let now_ns = onboard_robot_control_sdk::monotonic_ns();
        let age = entry.contract.max_sample_age_ms;
        if !valid_time(reference, sealed_at_ms, age)
            || input
                .walk_motion
                .as_ref()
                .is_some_and(|motion| !fresh_motion(motion, now_ns, age))
            || input
                .terminal_posture
                .as_ref()
                .is_some_and(|posture| !fresh_sample(posture.sampled_at_ns, now_ns, age))
        {
            return Ok(self.without_sample(
                entry,
                EffectStatus::Unknown,
                "the evidence expired before report sealing".to_owned(),
            ));
        }
        let succeeded = program.disposition() == ProgramDisposition::Completed
            && effects
                .verdicts
                .iter()
                .all(|result| result.status() == EffectStatus::Established);
        Ok(Completion {
            state: ExecutionState::Finished,
            report: Some(ExecutionReport {
                program: Some(program),
                effects: Some(effects),
                sealed_at_ms,
                clock_epoch: self.clock_epoch.clone(),
                observation: input.observation,
                walk_motion: input.walk_motion,
                terminal_posture: input.terminal_posture,
            }),
            reason: String::new(),
            succeeded,
            choice: None,
            pending: None,
            device_effective: None,
        })
    }

    fn without_sample(&self, entry: &Entry, status: EffectStatus, reason: String) -> Completion {
        let waiting = status == EffectStatus::AwaitingEvidence;
        let effects = EffectResult {
            verdicts: entry
                .contract
                .results
                .iter()
                .map(|slot| EffectVerdict {
                    slot: slot.id.clone(),
                    status: status as i32,
                    reason: reason.clone(),
                    evidence: Vec::new(),
                })
                .collect(),
        };
        Completion {
            state: if waiting {
                ExecutionState::AwaitingEvidence
            } else {
                ExecutionState::Finished
            },
            report: Some(ExecutionReport {
                program: None,
                effects: Some(effects),
                sealed_at_ms: if waiting { 0 } else { crate::now_ms() },
                clock_epoch: self.clock_epoch.clone(),
                observation: None,
                walk_motion: None,
                terminal_posture: None,
            }),
            reason,
            succeeded: false,
            choice: None,
            pending: None,
            device_effective: None,
        }
    }
}

fn input_reference(input: &ProgramInput) -> std::result::Result<&EvidenceRef, String> {
    input
        .observation
        .as_ref()
        .and_then(|observation| observation.reference.as_ref())
        .or_else(|| {
            input
                .walk_motion
                .as_ref()
                .and_then(|motion| motion.reference.as_ref())
        })
        .or_else(|| {
            input
                .terminal_posture
                .as_ref()
                .and_then(|posture| posture.reference.as_ref())
        })
        .ok_or_else(|| "fixed evidence reference is absent".to_owned())
}

fn complete_motion(
    motion: &WalkMotion,
    grid: &onboard_robot_control_sdk::WalkGrid,
    plan: &WalkPlan,
    now_ns: u64,
    max_age_ms: u64,
) -> bool {
    let Some(walk_end) = plan.hold_slots.checked_add(plan.walk_slots) else {
        return false;
    };
    let Some(first_stop) = walk_end
        .checked_add(plan.settling_slots)
        .and_then(|slot| slot.checked_add(1))
    else {
        return false;
    };
    first_stop <= grid.slots
        && motion.samples.len() as u64 == 3 + u64::from(grid.slots - first_stop)
        && fresh_motion(motion, now_ns, max_age_ms)
        && motion
            .samples
            .iter()
            .zip(
                [plan.hold_slots, walk_end]
                    .into_iter()
                    .chain(first_stop..=grid.slots),
            )
            .all(|(sample, offset)| {
                grid.period_ns
                    .checked_mul(u64::from(offset))
                    .and_then(|span| grid.started_at.ns.checked_add(span))
                    == Some(sample.sampled_at_ns)
                    && sample.forward_position_mm.is_finite()
                    && sample.planar_speed_mm_per_s.is_finite()
                    && sample.planar_speed_mm_per_s >= 0.0
            })
}

fn eligible_terminal_posture(
    posture: &TerminalPosture,
    grid: &WalkGrid,
    now_ns: u64,
    max_age_ms: u64,
) -> bool {
    let last_interval = grid
        .slots
        .checked_sub(1)
        .and_then(|offset| grid.period_ns.checked_mul(u64::from(offset)))
        .and_then(|offset| grid.started_at.ns.checked_add(offset))
        .and_then(|start| start.checked_add(grid.period_ns).map(|end| (start, end)));
    let &[x, y, z] = posture.projected_gravity.as_slice() else {
        return false;
    };
    let gravity_norm_squared = x * x + y * y + z * z;
    posture.physics_step > 0
        && posture.body_height_m.is_some_and(f64::is_finite)
        && (gravity_norm_squared - 1.0).abs() <= f64::EPSILON.sqrt()
        && last_interval.is_some_and(|(start, end)| {
            start < posture.sampled_at_ns && posture.sampled_at_ns <= end
        })
        && fresh_sample(posture.sampled_at_ns, now_ns, max_age_ms)
}

fn fresh_motion(motion: &WalkMotion, now_ns: u64, max_age_ms: u64) -> bool {
    motion
        .samples
        .last()
        .is_some_and(|last| fresh_sample(last.sampled_at_ns, now_ns, max_age_ms))
}

fn fresh_sample(sampled_at_ns: u64, now_ns: u64, max_age_ms: u64) -> bool {
    sampled_at_ns <= now_ns && now_ns - sampled_at_ns <= max_age_ms.saturating_mul(1_000_000)
}

pub(crate) fn valid_time(evidence: &EvidenceRef, now: u64, max_age: u64) -> bool {
    evidence.sampled_at_ms <= now
        && evidence.valid_until_ms > now
        && now - evidence.sampled_at_ms <= max_age
}

fn validate_program(
    entry: &Entry,
    result: &ProgramResult,
    evidence: &EvidenceRef,
) -> std::result::Result<(), String> {
    let disposition = result.disposition();
    if matches!(
        disposition,
        ProgramDisposition::Unspecified | ProgramDisposition::AwaitingEvidence
    ) || (disposition != ProgramDisposition::Completed && result.reason.is_empty())
        || (disposition == ProgramDisposition::Completed
            && result.facts.len() != entry.contract.results.len())
    {
        return Err(
            "skill program did not return the contract's result slots and disposition".to_owned(),
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    for fact in &result.facts {
        let slot = entry
            .contract
            .results
            .iter()
            .find(|slot| slot.id == fact.slot)
            .ok_or("the skill program returned an undeclared result slot")?;
        if !seen.insert(&fact.slot)
            || fact.value_type != slot.value_type
            || (crate::value_is_present(fact.value.as_ref())
                && !matches_type(fact.value.as_ref(), slot.value_type.as_ref()))
            || fact.evidence.iter().any(|reference| reference != evidence)
            || (disposition == ProgramDisposition::Completed
                && (!matches_type(fact.value.as_ref(), slot.value_type.as_ref())
                    || fact.evidence.as_slice() != std::slice::from_ref(evidence)))
        {
            return Err("a result slot has invalid encoding, type, or evidence".to_owned());
        }
    }
    Ok(())
}

fn validate_verdicts(
    entry: &Entry,
    program: &ProgramResult,
    effects: &EffectResult,
    evidence: &EvidenceRef,
) -> std::result::Result<(), String> {
    if effects.verdicts.len() != entry.contract.results.len() {
        return Err("the effect checker did not cover the contract".to_owned());
    }
    let mut seen = std::collections::BTreeSet::new();
    for result in &effects.verdicts {
        let status = result.status();
        if !seen.insert(&result.slot)
            || !entry
                .contract
                .results
                .iter()
                .any(|slot| slot.id == result.slot)
            || matches!(
                status,
                EffectStatus::Unspecified | EffectStatus::AwaitingEvidence
            )
            || (status != EffectStatus::Established && result.reason.is_empty())
            || result
                .evidence
                .iter()
                .any(|reference| reference != evidence)
            || (matches!(status, EffectStatus::Established | EffectStatus::Refuted)
                && !program.facts.iter().any(|fact| {
                    fact.slot == result.slot
                        && crate::value_is_present(fact.value.as_ref())
                        && !result.evidence.is_empty()
                        && result.evidence == fact.evidence
                }))
        {
            return Err(
                "the effect checker returned an invalid result or evidence binding".to_owned(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        TerminalPosture, WalkMotion, WalkPlan, complete_motion, eligible_terminal_posture,
    };
    use onboard_robot_control_sdk::{BootTime, DeviceTransaction, WalkGrid};
    use onboard_skill_execution_sdk::skill::WalkMotionSample;

    #[test]
    fn terminal_posture_comes_after_the_start_of_the_original_final_slot() {
        let grid = WalkGrid {
            grant: 1,
            first: DeviceTransaction {
                generation: 7,
                request: 8,
            },
            slots: 5,
            started_at: BootTime {
                boot: "fixture-boot".into(),
                ns: 10_000_000,
            },
            period_ns: 20_000_000,
        };
        let end = 110_000_000;
        let mut posture = TerminalPosture {
            reference: None,
            sampled_at_ns: end,
            physics_step: 20,
            body_height_m: Some(0.31),
            projected_gravity: vec![0.0, 0.0, -1.0],
        };
        assert!(eligible_terminal_posture(&posture, &grid, end, 50));
        posture.sampled_at_ns = end - grid.period_ns;
        assert!(!eligible_terminal_posture(&posture, &grid, end, 50));
        posture.sampled_at_ns = end + 1;
        assert!(!eligible_terminal_posture(&posture, &grid, end + 1, 50));
        posture.sampled_at_ns = end;
        assert!(!eligible_terminal_posture(
            &posture,
            &grid,
            end + 51_000_000,
            50
        ));
        posture.body_height_m = None;
        assert!(!eligible_terminal_posture(&posture, &grid, end, 50));
    }

    #[test]
    fn walk_motion_uses_forward_boundaries_and_only_the_controlled_stop_tail() {
        let plan = WalkPlan {
            target: None,
            period_ms: 20,
            hold_slots: 150,
            walk_slots: 250,
            stop_slots: 150,
            settling_slots: 50,
        };
        let grid = WalkGrid {
            grant: 1,
            first: DeviceTransaction {
                generation: 7,
                request: 8,
            },
            slots: 550,
            started_at: BootTime {
                boot: "fixture-boot".into(),
                ns: 3_000_000_000,
            },
            period_ns: 20_000_000,
        };
        let end = grid.started_at.ns + u64::from(grid.slots) * grid.period_ns;
        let mut motion = WalkMotion {
            reference: None,
            samples: [150_u64, 400]
                .into_iter()
                .chain(451..=550)
                .map(|slot| WalkMotionSample {
                    sampled_at_ns: grid.started_at.ns + slot * grid.period_ns,
                    forward_position_mm: 120.0,
                    planar_speed_mm_per_s: 10.0,
                })
                .collect(),
        };
        assert!(complete_motion(&motion, &grid, &plan, end, 80));
        assert!(!complete_motion(
            &motion,
            &grid,
            &plan,
            end + 81_000_000,
            80
        ));
        motion.samples[2].sampled_at_ns -= grid.period_ns;
        assert!(!complete_motion(&motion, &grid, &plan, end, 80));
        motion.samples[2].sampled_at_ns += grid.period_ns;
        motion.samples.last_mut().unwrap().sampled_at_ns += 1;
        assert!(!complete_motion(&motion, &grid, &plan, end + 1, 80));
        motion.samples.pop();
        assert!(!complete_motion(&motion, &grid, &plan, end, 80));
    }
}
