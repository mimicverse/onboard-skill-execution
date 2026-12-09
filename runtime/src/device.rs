// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use onboard_robot_control_sdk as control;
use onboard_skill_execution_sdk::execution::{
    DeviceAction, DeviceReceipt, DeviceSubmission, WalkControl,
};
use onboard_skill_execution_sdk::library::WalkPlan;
use onboard_skill_execution_sdk::skill::EvidenceRef;
use onboard_skill_execution_sdk::wire::{FailureCode, Outcome as SkillOutcome};
use rustix::net::SocketAddrUnix;

use crate::catalog::Catalog;
use crate::local_io::{DeadlineStream, connect_bounded};
use crate::{Error, Result, Runtime, store};

mod handback;
pub(crate) use handback::RecoveryRequest;
mod locomotion;
pub(crate) use locomotion::{
    LocomotionSession, ManualCommand, cancel_needs_control, ordinary_handback_generation,
    reserve_manual_cancel,
};

/// Resolved by Onboard for a qualified Skill Execution binding.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlBinding {
    pub run_binding: String,
    pub mode: String,
    pub resources: Vec<String>,
}

pub struct RobotControl {
    pub bindings: BTreeMap<String, ControlBinding>,
    pub readback: DeviceReadbackLimits,
    /// Connect to the trusted Skill endpoint within the supplied I/O budget.
    /// The Runtime authenticates the execution before sending operations.
    pub connect: Box<dyn Fn(Duration) -> io::Result<UnixStream> + Send + Sync>,
}

/// Onboard's local limits for explicit device receipt lookups.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceReadbackLimits {
    pub concurrency: NonZeroUsize,
    pub reply_reserve_ms: NonZeroU64,
}

#[derive(Clone, Copy)]
pub(crate) enum DeviceTarget<'a> {
    Hold(&'a EvidenceRef, u64),
    Walk(&'a WalkPlan),
    Transition,
}

#[derive(Default)]
pub(crate) struct DeviceSettlement {
    pub(crate) adopted: bool,
    pub(crate) handed_back: bool,
    pub(crate) plan_completed: bool,
}

#[derive(Clone, Copy)]
struct PlanActivation<'a> {
    grant: u64,
    generation: u64,
    until: &'a control::BootTime,
}

impl DeviceTarget<'_> {
    fn is_plan(self) -> bool {
        !matches!(self, Self::Hold(..))
    }

    fn plan_grant_deadline_ms(
        self,
        now_ms: impl FnOnce() -> u64,
        execution_deadline_ms: u64,
        contract_runtime_ms: u64,
    ) -> Option<u64> {
        self.is_plan()
            .then(|| execution_deadline_ms.min(now_ms().saturating_add(contract_runtime_ms)))
    }

    fn command(self, sequence: u64) -> Result<control::Command> {
        let plan = match self {
            Self::Hold(..) => return Ok(control::Command::HoldAndEnable),
            Self::Transition => return Ok(control::Command::Transition { sequence }),
            Self::Walk(plan) => plan,
        };
        let target = plan.target.ok_or(Error::CorruptStore)?;
        let zero = control::BodyVelocity {
            forward_m_per_s: 0.0,
            lateral_m_per_s: 0.0,
            yaw_rad_per_s: 0.0,
        };
        let velocity = control::BodyVelocity {
            forward_m_per_s: f64::from(target.forward_mm_per_s) / 1_000.0,
            lateral_m_per_s: f64::from(target.lateral_mm_per_s) / 1_000.0,
            yaw_rad_per_s: f64::from(target.yaw_mrad_per_s) / 1_000.0,
        };
        let segments = [
            (plan.hold_slots, zero),
            (plan.walk_slots, velocity),
            (plan.stop_slots, zero),
        ]
        .into_iter()
        .map(|(slots, velocity)| {
            Ok(control::WalkSegment {
                slots: NonZeroU32::new(slots).ok_or(Error::CorruptStore)?,
                velocity,
            })
        })
        .collect::<Result<Vec<_>>>()?;
        Ok(control::Command::WalkPlan { sequence, segments })
    }
}

impl RobotControl {
    pub(crate) fn required_connections(&self) -> Result<usize> {
        // An active device execution can retain its owner session during one receipt lookup.
        let execution = if self.bindings.is_empty() { 0 } else { 2 };
        self.readback
            .concurrency
            .get()
            .checked_add(execution)
            .ok_or_else(|| Error::config("the Robot Control Skill connection demand overflows"))
    }

    pub(crate) fn at(
        endpoint: &Path,
        bindings: BTreeMap<String, ControlBinding>,
        readback: DeviceReadbackLimits,
    ) -> Result<Self> {
        if !endpoint.is_absolute() {
            return Err(Error::config(
                "the Robot Control Skill socket must be absolute",
            ));
        }
        let address = SocketAddrUnix::new(endpoint).map_err(io::Error::from)?;
        Ok(Self {
            bindings,
            readback,
            connect: Box::new(move |timeout| connect_bounded(&address, timeout)),
        })
    }
}

pub(crate) fn validate<M>(
    config: Option<&RobotControl>,
    catalog: &Catalog<M>,
    io_timeout: Duration,
) -> Result<()> {
    let required: BTreeSet<_> = catalog
        .entries
        .values()
        .filter(|entry| entry.uses_robot_control())
        .flat_map(|entry| entry.bindings.keys())
        .collect();
    if config
        .map(|control| control.bindings.keys().collect::<BTreeSet<_>>())
        .unwrap_or_default()
        != required
        || config.is_some_and(|control| {
            control.bindings.values().any(|binding| {
                let mut seen = BTreeSet::new();
                binding.run_binding.trim().is_empty()
                    || binding.mode.trim().is_empty()
                    || binding.resources.is_empty()
                    || binding
                        .resources
                        .iter()
                        .any(|resource| resource.trim().is_empty() || !seen.insert(resource))
            })
        })
    {
        return Err(Error::config(
            "each device entry requires one valid Robot Control binding",
        ));
    }
    if let Some(control) = config {
        control.required_connections()?;
        if Duration::from_millis(control.readback.reply_reserve_ms.get()) >= io_timeout {
            return Err(Error::config(
                "the device readback reply reserve must be less than the Runtime I/O timeout",
            ));
        }
    }
    Ok(())
}

impl Runtime {
    fn bind_device(
        socket: UnixStream,
        action: &DeviceAction,
        until: control::BootTime,
    ) -> io::Result<control::Client> {
        let (execution, step, revision) = action.locomotion_origin.as_ref().map_or(
            (action.execution_id, action.step, action.revision),
            |origin| (origin.execution_id, 0, origin.revision),
        );
        control::Client::bind_execution(
            socket,
            &control::ExecutionBinding {
                run_binding: action.run_binding.clone(),
                execution: execution.to_string(),
                step: step.to_string(),
                target_revision: revision,
                modes: [action.mode.clone()].into(),
                until,
            },
        )
    }

    /// Convert the local boot-time budget conservatively to the provider's
    /// monotonic domain. Time in suspend grants no additional ordinary work.
    fn device_deadline(&self, deadline_ms: u64) -> control::BootTime {
        let ns = control::monotonic_ns();
        let remaining = deadline_ms
            .saturating_sub(crate::now_ms())
            .saturating_sub(1);
        control::BootTime {
            boot: self.clock_epoch.clone(),
            ns: ns.saturating_add(remaining.saturating_mul(1_000_000)),
        }
    }

    pub(crate) fn operate_device(
        &self,
        work: &store::Work,
        target: DeviceTarget<'_>,
        contract_runtime_ms: u64,
        mut capture_motion: Option<&mut dyn FnMut(&control::WalkGrid)>,
    ) -> Result<DeviceSettlement> {
        let command = target.command(1)?;
        let identity = work.receipt.binding.as_ref().ok_or(Error::CorruptStore)?;
        let config = self.robot_control.as_ref().ok_or(Error::CorruptStore)?;
        let binding = config
            .bindings
            .get(&identity.id)
            .ok_or(Error::CorruptStore)?;
        let number = work.receipt.execution_id;
        let mut action = DeviceAction {
            execution_id: number,
            revision: work.revision,
            operation: number,
            run_binding: binding.run_binding.clone(),
            mode: binding.mode.clone(),
            step: work.receipt.step,
            acquisition: Some(pending()),
            ..DeviceAction::default()
        };
        let mut outcomes = ReceiptOutcomes::default();
        let deadline = match target {
            DeviceTarget::Hold(evidence, max_age) => {
                work.deadline_ms.min(evidence.valid_until_ms).min(
                    evidence
                        .sampled_at_ms
                        .saturating_add(max_age)
                        .saturating_add(1),
                )
            }
            DeviceTarget::Walk(_) | DeviceTarget::Transition => work.deadline_ms,
        };
        let until = self.device_deadline(deadline);
        let connect = |action: &DeviceAction, until| -> io::Result<_> {
            let socket = (config.connect)(self.limits.io_timeout)?;
            let release = target.is_plan().then(|| socket.try_clone()).transpose()?;
            let client = Self::bind_device(socket, action, until)?;
            Ok((client, release))
        };
        let (mut client, release_socket) = connect(&action, until.clone())?;
        // A motion grant covers the verified plan budget. The session remains
        // available through the execution deadline for original settlement.
        let motion_until = target
            .plan_grant_deadline_ms(crate::now_ms, deadline, contract_runtime_ms)
            .map(|deadline| {
                let mut motion_until = self.device_deadline(deadline);
                motion_until.ns = motion_until.ns.min(until.ns);
                motion_until
            });
        let grant_until = motion_until.as_ref().unwrap_or(&until);
        // The handshake cannot send an Acquire. Check authorization and
        // durably stage the original immediately before its first call.
        if !self.stage_device(&action, target)? {
            return Ok(DeviceSettlement::default());
        }
        let acquired = client.call(&control::Request::Acquire {
            number,
            binding: action.run_binding.clone(),
            mode: action.mode.clone(),
            resources: binding.resources.clone(),
            until: grant_until.clone(),
        });
        let denied = matches!(
            acquired,
            Ok(control::Outcome::Denied(_)
                | control::Outcome::Conflict
                | control::Outcome::NotFound)
        );
        let mut reconnect = acquired.is_err();
        let granted = match &acquired {
            Ok(control::Outcome::Granted {
                grant,
                device_generation,
                ..
            }) => Some(PlanActivation {
                grant: *grant,
                generation: *device_generation,
                until: grant_until,
            }),
            _ => None,
        };
        action.acquisition = Some(save_outcome(&mut outcomes.acquisition, acquired));
        self.record_device(&action)?;
        if denied {
            return Ok(DeviceSettlement::default());
        }
        let mut completed_grid = None;
        if let Some(activation) = granted {
            let grant = activation.grant;
            let mut prepared = true;
            if target.is_plan() {
                // Acquire and the plan share the original number by kind. The
                // enabling Submit has its own number within this execution scope.
                let operation = number.checked_add(1).ok_or(Error::CorruptStore)?;
                action.preparation = Some(DeviceSubmission {
                    operation,
                    receipt: Some(pending()),
                });
                prepared = self.stage_device(&action, target)?;
                if prepared {
                    let enabled = client.call(&control::Request::Submit {
                        number: operation,
                        grant,
                        command: control::Command::HoldAndEnable,
                        until: grant_until.clone(),
                    });
                    reconnect = enabled.is_err();
                    prepared = enabled.as_ref().is_ok_and(was_adopted);
                    action
                        .preparation
                        .as_mut()
                        .ok_or(Error::CorruptStore)?
                        .receipt = Some(save_outcome(&mut outcomes.preparation, enabled));
                    self.record_device(&action)?;
                } else {
                    action.preparation = None;
                }
            }
            if prepared {
                action.submission = Some(pending());
            }
            if prepared && self.stage_device(&action, target)? {
                let submitted = client.call(&control::Request::Submit {
                    number,
                    grant,
                    command,
                    until: grant_until.clone(),
                });
                reconnect = submitted.is_err();
                action.submission = Some(save_outcome(&mut outcomes.submission, submitted));
                self.record_device(&action)?;
                if target.is_plan() {
                    self.wait_plan(
                        &mut action,
                        &mut outcomes,
                        work.deadline_ms,
                        target,
                        activation,
                    )?;
                    let outcome = cached_outcome(&outcomes.submission, action.submission.as_ref());
                    completed_grid = Self::finished_plan(target, activation, outcome)
                        .and_then(|(grid, _, completed)| completed.then_some(grid));
                }
            } else {
                action.submission = None;
            }
        }
        action.release = Some(pending());
        self.record_device(&action)?;
        let request = control::Request::Release {
            number,
            target: control::ReleaseTarget::Application(number),
        };
        let mut release_call = |client: &mut control::Client, socket| {
            let (Some(grid), Some(socket)) = (completed_grid, socket) else {
                return client.call(&request);
            };
            // Send the original release on its authenticated session before
            // reading motion. Neither motion nor the checker owns handback.
            let mut stream = DeadlineStream::new(socket, self.limits.io_timeout);
            control::RequestFrame::encode(&request)?.write_to(&mut stream)?;
            if let Some(capture) = capture_motion.take() {
                capture(grid);
            }
            control::read_outcome(&mut stream)
        };
        let release = if reconnect {
            drop(client);
            drop(release_socket);
            connect(&action, until.clone())
                .and_then(|(mut client, socket)| release_call(&mut client, socket))
        } else {
            let split = completed_grid.is_some() && release_socket.is_some();
            let reply = release_call(&mut client, release_socket);
            if split && reply.is_err() {
                drop(client);
            }
            reply
        };
        action.release = Some(save_outcome(&mut outcomes.release, release));
        self.record_device(&action)?;
        self.settle_after_release(
            &mut action,
            &mut outcomes,
            work.deadline_ms,
            target.is_plan(),
        )?;
        let release = cached_outcome(&outcomes.release, action.release.as_ref());
        let acquire = cached_outcome(&outcomes.acquisition, action.acquisition.as_ref());
        let mut settlement = DeviceSettlement {
            adopted: cached_outcome(&outcomes.submission, action.submission.as_ref())
                .is_some_and(was_adopted),
            handed_back: [release, acquire]
                .into_iter()
                .flatten()
                .any(was_handed_back),
            plan_completed: false,
        };
        if target.is_plan() {
            settlement.adopted = false;
            if let Some(activation) = granted
                && let Some((grid, adopted_slots, completed)) = Self::finished_plan(
                    target,
                    activation,
                    cached_outcome(&outcomes.submission, action.submission.as_ref()),
                )
            {
                settlement.adopted = adopted_slots > 0 && adopted_slots <= grid.slots;
                settlement.handed_back = [release, acquire]
                    .into_iter()
                    .flatten()
                    .any(|outcome| matches!(outcome,
                        control::Outcome::Closed { grant: closed, device_generation: Some(closed_generation), handed_back: true, .. }
                        if *closed == activation.grant && *closed_generation == activation.generation));
                settlement.plan_completed = completed;
                if completed
                    && settlement.handed_back
                    && let Some(capture) = capture_motion
                {
                    capture(grid);
                }
            }
        }
        Ok(settlement)
    }

    fn finished_plan<'a>(
        target: DeviceTarget<'_>,
        activation: PlanActivation<'_>,
        outcome: Option<&'a control::Outcome>,
    ) -> Option<(&'a control::WalkGrid, u32, bool)> {
        let control::Outcome::WalkPlanFinished {
            grid,
            adopted_slots,
            ended_at,
            reason,
        } = outcome?
        else {
            return None;
        };
        let end = Self::plan_grid_end(target, grid, activation)?;
        (ended_at.boot == grid.started_at.boot).then_some((
            grid,
            *adopted_slots,
            *reason == control::MotionEnd::Completed
                && *adopted_slots == grid.slots
                && end <= ended_at.ns,
        ))
    }

    fn plan_grid_end(
        target: DeviceTarget<'_>,
        grid: &control::WalkGrid,
        activation: PlanActivation<'_>,
    ) -> Option<u64> {
        if grid.grant != activation.grant
            || grid.first.generation != activation.generation
            || grid.started_at.boot != activation.until.boot
            || grid.slots == 0
            || grid.period_ns == 0
        {
            return None;
        }
        if let DeviceTarget::Walk(plan) = target {
            let slots = plan
                .hold_slots
                .checked_add(plan.walk_slots)?
                .checked_add(plan.stop_slots)?;
            if grid.slots != slots || grid.period_ns != plan.period_ms.checked_mul(1_000_000)? {
                return None;
            }
        }
        let end = grid
            .started_at
            .ns
            .checked_add(grid.period_ns.checked_mul(u64::from(grid.slots))?)?;
        (end <= activation.until.ns).then_some(end)
    }

    fn wait_plan(
        &self,
        action: &mut DeviceAction,
        outcomes: &mut ReceiptOutcomes,
        deadline_ms: u64,
        target: DeviceTarget<'_>,
        activation: PlanActivation<'_>,
    ) -> Result<()> {
        let number = action.operation;
        if !matches!(
            cached_outcome(&outcomes.submission, action.submission.as_ref()),
            Some(control::Outcome::WalkPlanScheduled(_))
        ) {
            self.wait_device_receipt(
                action,
                outcomes,
                control::Operation {
                    kind: control::OperationKind::Submit,
                    number,
                },
                control::WaitCondition::Receipt,
                deadline_ms,
                true,
            )?;
        }
        if let Some(control::Outcome::WalkPlanScheduled(grid)) =
            cached_outcome(&outcomes.submission, action.submission.as_ref())
            && Self::plan_grid_end(target, grid, activation).is_some()
        {
            self.wait_device_receipt(
                action,
                outcomes,
                control::Operation {
                    kind: control::OperationKind::Submit,
                    number,
                },
                control::WaitCondition::WalkFinished,
                deadline_ms,
                true,
            )?;
        }
        Ok(())
    }

    fn settle_after_release(
        &self,
        action: &mut DeviceAction,
        outcomes: &mut ReceiptOutcomes,
        deadline_ms: u64,
        plan: bool,
    ) -> Result<()> {
        if !outcomes.needs_lookup(action) {
            return Ok(());
        }
        // Preserve visible adoption before a pending handback can consume the
        // remaining budget. This is a single snapshot of the original IDs.
        let needs_handback = outcomes.needs_handback(action);
        if let Some(received_at_ms) = self.read_original_device(
            action,
            outcomes,
            deadline_ms,
            store::DeviceLookupOwner::Settlement,
        )? {
            self.record_settlement(action, outcomes, needs_handback, received_at_ms)?;
        }
        let number = action.operation;
        let acquire = control::Operation {
            kind: control::OperationKind::Acquire,
            number,
        };
        let acquire_unconfirmed = unconfirmed(cached_outcome(
            &outcomes.acquisition,
            action.acquisition.as_ref(),
        ));
        if acquire_unconfirmed {
            self.wait_device_receipt(
                action,
                outcomes,
                acquire,
                control::WaitCondition::Handback,
                deadline_ms,
                false,
            )?;
        }
        self.wait_device_receipt(
            action,
            outcomes,
            control::Operation {
                kind: control::OperationKind::Release,
                number,
            },
            control::WaitCondition::Receipt,
            deadline_ms,
            false,
        )?;
        if !acquire_unconfirmed && outcomes.needs_grant_closure(action) {
            self.wait_device_receipt(
                action,
                outcomes,
                acquire,
                control::WaitCondition::Handback,
                deadline_ms,
                false,
            )?;
        }
        self.wait_device_receipt(
            action,
            outcomes,
            control::Operation {
                kind: control::OperationKind::Submit,
                number,
            },
            if plan {
                control::WaitCondition::WalkFinished
            } else {
                control::WaitCondition::Receipt
            },
            deadline_ms,
            false,
        )?;
        if let Some(preparation) = &action.preparation {
            let operation = control::Operation {
                kind: control::OperationKind::Submit,
                number: preparation.operation,
            };
            self.wait_device_receipt(
                action,
                outcomes,
                operation,
                control::WaitCondition::Receipt,
                deadline_ms,
                false,
            )?;
        }
        Ok(())
    }

    fn wait_device_receipt(
        &self,
        action: &mut DeviceAction,
        outcomes: &mut ReceiptOutcomes,
        operation: control::Operation,
        condition: control::WaitCondition,
        deadline_ms: u64,
        before_release: bool,
    ) -> Result<()> {
        let handback = condition == control::WaitCondition::Handback;
        let failed_release = handback.then(|| handback::failed_release(action)).flatten();
        let original_release_failed = {
            let (field, cached) = operation_receipt(action, outcomes, operation)?;
            let prior = cached_outcome(cached, field.as_ref());
            if field.is_none() || !(unconfirmed(prior) || handback && awaiting_grant_closure(prior))
            {
                return Ok(());
            }
            failed_release.is_some_and(|release| {
                prior.is_some_and(|outcome| release.matches_acquisition(outcome))
            })
        };
        // A recorded failed Release has no device write in flight. Withdrawal
        // may finish locally while the original handback remains outstanding.
        let until_cancelled =
            (before_release || original_release_failed).then_some(action.execution_id);
        let outcome = self.with_device_lookup(
            deadline_ms,
            store::DeviceLookupOwner::Settlement,
            until_cancelled,
            |socket, deadline_ms| {
                let until = self.device_deadline(deadline_ms);
                let options = socket.try_clone().ok()?;
                let mut client = Self::bind_device(socket, action, until.clone()).ok()?;
                let remaining = Duration::from_millis(deadline_ms.saturating_sub(crate::now_ms()));
                if remaining.is_zero() {
                    return None;
                }
                options.set_read_timeout(Some(remaining)).ok()?;
                drop(options);
                client
                    .call(&control::Request::Wait {
                        operation,
                        condition,
                        until,
                    })
                    .ok()
            },
        )?;
        if let Some((outcome, received_at_ms)) = outcome {
            let needs_handback = outcomes.needs_handback(action);
            let (field, cached) = operation_receipt(action, outcomes, operation)?;
            let prior = cached_outcome(cached, field.as_ref());
            if !matches!(
                outcome,
                control::Outcome::Pending | control::Outcome::NotFound
            ) && prior != Some(&outcome)
                && (!handback || !awaiting_grant_closure(prior) || grant_closure(prior, &outcome))
            {
                *field = Some(save_outcome(cached, Ok(outcome)));
                self.record_settlement(action, outcomes, needs_handback, received_at_ms)?;
            }
        }
        Ok(())
    }

    fn stage_device(&self, action: &DeviceAction, target: DeviceTarget<'_>) -> Result<bool> {
        let guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        let now = crate::now_ms();
        let authorized = match target {
            DeviceTarget::Hold(evidence, max_age) => {
                crate::execution::valid_time(evidence, now, max_age)
            }
            DeviceTarget::Walk(_) | DeviceTarget::Transition => true,
        };
        Ok(!self.stopping.load(Ordering::Acquire)
            && authorized
            && (action.locomotion_origin.is_none() || store::admissions_open(&guard.connection)?)
            && store::record_device(&guard.connection, action, Some(now))?)
    }

    fn record_device(&self, action: &DeviceAction) -> Result<()> {
        self.record_device_with_handback_time(action, None)
    }

    fn record_settlement(
        &self,
        action: &DeviceAction,
        outcomes: &ReceiptOutcomes,
        needed_handback: bool,
        received_at_ms: u64,
    ) -> Result<()> {
        self.record_device_with_handback_time(
            action,
            (needed_handback && !outcomes.needs_handback(action)).then_some(received_at_ms),
        )
    }

    fn record_device_with_handback_time(
        &self,
        action: &DeviceAction,
        confirmed_at_ms: Option<u64>,
    ) -> Result<()> {
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        if !store::record_device(&guard.connection, action, None)? {
            return Err(Error::CorruptStore);
        }
        if let Some(received_at_ms) = confirmed_at_ms {
            guard.record_drain_handback_time(received_at_ms);
        }
        Ok(())
    }

    pub(crate) fn read_device(
        &self,
        mut observed: DeviceReadback,
        deadline_ms: u64,
        worker: usize,
    ) -> Result<DeviceAction> {
        if observed.action.cancel_release.is_some() {
            let guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            if guard.live.live_locomotion.as_ref().is_some_and(|owner| {
                owner.execution_id == observed.action.execution_id && owner.cancel_dispatched()
            }) {
                let (mut action, _) =
                    store::device_readback(&guard.connection, observed.action.execution_id)?;
                project_cancel_dispatch(&mut action, true);
                return Ok(action);
            }
        }
        if !observed.needs_lookup() {
            return self.commit_readback(observed);
        }
        let observed_at = self.read_original_device(
            &mut observed.action,
            &mut observed.outcomes,
            deadline_ms,
            store::DeviceLookupOwner::Query(worker),
        )?;
        if observed_at.is_none() && handback::Recovery::select(&observed.action).is_none() {
            return Ok(observed.action);
        }
        self.commit_readback(observed)
    }

    pub(crate) fn read_control_receipts(
        &self,
        mut readback: DeviceReadback,
        deadline_ms: u64,
        worker: usize,
    ) -> Result<SkillOutcome> {
        let result = self.with_device_lookup(
            deadline_ms,
            store::DeviceLookupOwner::Query(worker),
            None,
            |socket, deadline| {
                let mut session = Self::bind_device(
                    socket,
                    &readback.action,
                    self.device_deadline(crate::now_ms()),
                )
                .ok()?;
                readback.action.locomotion_status = None;
                readback.action.walk_control = None;
                for (kind, number, field, _) in
                    original_receipts(&mut readback.action, &mut readback.outcomes)
                        .into_iter()
                        .flatten()
                {
                    let Some(recorded) = field.as_mut() else {
                        continue;
                    };
                    if crate::now_ms() >= deadline {
                        return None;
                    }
                    let reply = session
                        .call(&control::Request::Query(control::Operation {
                            kind,
                            number,
                        }))
                        .ok()?;
                    *recorded = receipt(&Ok(reply));
                }
                (crate::now_ms() < deadline).then_some(readback.action)
            },
        )?;
        Ok(match result {
            Some((action, _)) => SkillOutcome::Device(action),
            None => crate::admission::failure(
                FailureCode::Unavailable,
                "Control did not return the original operation receipts within the readback deadline",
            ),
        })
    }

    fn commit_readback(&self, mut observed: DeviceReadback) -> Result<DeviceAction> {
        let status = observed.action.locomotion_status.take();
        let walk_control = observed.action.walk_control.take();
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        let session_owner = guard
            .live
            .live_locomotion
            .as_ref()
            .filter(|owner| owner.execution_id == observed.action.execution_id);
        let session_settling = session_owner.is_some_and(|owner| owner.settlement.is_some());
        let cancel_dispatched =
            session_owner.is_some_and(store::LocomotionOwner::cancel_dispatched);
        let session_live = session_owner.is_some();
        let tx = guard.transaction()?;
        let (current, writable) = store::device_readback(&tx, observed.action.execution_id)?;
        let mut current = DeviceReadback::new(current);
        // The device worker retains the only write authority while settling.
        let may_merge = writable && !session_settling;
        let had_obligation = may_merge && current.has_request_obligation(true);
        let mut expired_window = None;
        let merged = may_merge && merge_device_receipts(&mut current, observed);
        if merged {
            if !store::record_device(&tx, &current.action, None)? {
                return Err(Error::CorruptStore);
            }
            if had_obligation && !current.has_request_obligation(true) {
                let (clock_epoch, query_until) =
                    store::request_revisit_boundary(&tx, current.action.execution_id)?;
                if clock_epoch != self.clock_epoch {
                    store::prune_previous_boot_requests(
                        &tx,
                        &self.clock_epoch,
                        self.limits.max_settled_previous_boot_requests.get(),
                    )?;
                } else {
                    expired_window = Some(query_until);
                }
            }
        }
        current.action.handback_recovery_status = self
            .handback_recovery_status(&tx, &current, writable, session_live, None)?
            .map(|value| value as i32);
        tx.commit()?;
        let revisit = expired_window.is_some_and(|query_until| {
            guard.revisit_request_expiration(query_until, crate::now_ms())
        });
        if revisit || (merged && session_live) {
            self.changed.notify_all();
        }
        if session_live && !session_settling {
            current.action.locomotion_status = current_status(&current.action, status);
            if current.action.locomotion_status.is_some() {
                current.action.walk_control = walk_control;
            }
        }
        project_cancel_dispatch(&mut current.action, cancel_dispatched);
        Ok(current.action)
    }

    fn read_original_device(
        &self,
        action: &mut DeviceAction,
        outcomes: &mut ReceiptOutcomes,
        deadline_ms: u64,
        owner: store::DeviceLookupOwner,
    ) -> Result<Option<u64>> {
        let explicit = matches!(owner, store::DeviceLookupOwner::Query(_));
        let manual_origin = action
            .locomotion_origin
            .as_ref()
            .is_some_and(|origin| origin.execution_id == action.execution_id);
        let changed =
            self.with_device_lookup(deadline_ms, owner, None, |socket, deadline_ms| {
                // This lookup can discover the grant before reading its live mode.
                let claim_until = if explicit && manual_origin {
                    deadline_ms
                } else {
                    crate::now_ms()
                };
                let mut session =
                    Self::bind_device(socket, action, self.device_deadline(claim_until)).ok()?;
                let changed = Self::query_device_receipts(
                    &mut session,
                    action,
                    outcomes,
                    deadline_ms,
                    explicit,
                );
                if explicit && crate::now_ms() < deadline_ms {
                    (action.locomotion_status, action.walk_control) =
                        self.query_locomotion_status(&mut session, action, deadline_ms);
                }
                Some(changed || action.locomotion_status.is_some())
            })?;
        Ok(changed.and_then(|(changed, received_at_ms)| changed.then_some(received_at_ms)))
    }

    fn query_locomotion_status(
        &self,
        session: &mut control::Client,
        action: &DeviceAction,
        deadline_ms: u64,
    ) -> (Option<DeviceReceipt>, Option<WalkControl>) {
        let result = (|| {
            let origin = action.locomotion_origin.as_ref()?;
            if origin.execution_id != action.execution_id || !needs_device_handback(action) {
                return None;
            }
            let outcome = session
                .call(&control::Request::QueryLocomotion {
                    number: action.operation,
                })
                .ok()?;
            let walk = if let control::Outcome::ManualLocomotionStatus(live) = &outcome {
                if live.observed_at.boot != self.clock_epoch {
                    return None;
                }
                (crate::now_ms() < deadline_ms)
                    .then(|| {
                        match session.call(&control::Request::QueryMode {
                            binding: action.run_binding.clone(),
                            mode: live.mode.clone(),
                        }) {
                            Ok(control::Outcome::Mode {
                                binding,
                                mode,
                                walk_control: Some(walk),
                                ..
                            }) if binding == action.run_binding && mode == live.mode => {
                                let valid = |[min, max]: [f64; 2]| {
                                    min.is_finite() && max.is_finite() && min <= max
                                };
                                (valid(walk.forward_m_per_s)
                                    && valid(walk.lateral_m_per_s)
                                    && valid(walk.yaw_rad_per_s))
                                .then(|| WalkControl {
                                    forward_m_per_s: walk.forward_m_per_s.to_vec(),
                                    lateral_m_per_s: walk.lateral_m_per_s.to_vec(),
                                    yaw_rad_per_s: walk.yaw_rad_per_s.to_vec(),
                                })
                            }
                            _ => None,
                        }
                    })
                    .flatten()
            } else {
                None
            };
            current_status(action, Some(receipt(&Ok(outcome)))).map(|status| (Some(status), walk))
        })();
        result.unwrap_or_default()
    }

    fn with_device_lookup<T>(
        &self,
        deadline_ms: u64,
        owner: store::DeviceLookupOwner,
        until_cancelled: Option<u64>,
        lookup: impl FnOnce(UnixStream, u64) -> Option<T>,
    ) -> Result<Option<(T, u64)>> {
        let Some(config) = &self.robot_control else {
            return Ok(None);
        };
        let deadline_ms = {
            let guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            let deadline_ms = guard.lookup_cutoff(owner, deadline_ms);
            if !self.device_lookup_allowed(&guard, owner, deadline_ms, until_cancelled)? {
                return Ok(None);
            }
            deadline_ms
        };
        let budget = self.limits.io_timeout.min(Duration::from_millis(
            deadline_ms.saturating_sub(crate::now_ms()),
        ));
        if budget.is_zero() {
            return Ok(None);
        }
        let Ok(socket) = (config.connect)(budget) else {
            return Ok(None);
        };
        let Some(deadline_ms) =
            self.register_device_lookup(owner, &socket, deadline_ms, until_cancelled, None)?
        else {
            return Ok(None);
        };
        let result = lookup(socket, deadline_ms);
        let received_at_ms = crate::now_ms();
        self.finish_device_lookup(owner)?;
        Ok(result.map(|result| (result, received_at_ms)))
    }

    fn device_lookup_allowed(
        &self,
        guard: &store::Store,
        owner: store::DeviceLookupOwner,
        deadline_ms: u64,
        until_cancelled: Option<u64>,
    ) -> Result<bool> {
        if crate::now_ms() >= deadline_ms || self.stopping.load(Ordering::Acquire) {
            return Ok(false);
        }
        if matches!(owner, store::DeviceLookupOwner::Query(_))
            && !store::admissions_open(&guard.connection)?
        {
            return Ok(false);
        }
        match until_cancelled {
            Some(execution) => store::callback_active(&guard.connection, execution),
            None => Ok(true),
        }
    }

    pub(crate) fn register_device_lookup(
        &self,
        owner: store::DeviceLookupOwner,
        socket: &UnixStream,
        deadline_ms: u64,
        until_cancelled: Option<u64>,
        predecessor_task: Option<u64>,
    ) -> Result<Option<u64>> {
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        let deadline_ms = guard.lookup_cutoff(owner, deadline_ms);
        if !self.device_lookup_allowed(&guard, owner, deadline_ms, until_cancelled)? {
            return Ok(None);
        }
        if let Some(task) = predecessor_task
            && (!store::admissions_open(&guard.connection)?
                || !store::task_active(&guard.connection, task)?)
        {
            return Ok(None);
        }
        let Ok(socket) = socket.try_clone() else {
            return Ok(None);
        };
        // Revocation interrupts partial frames and handshake reads as well as
        // a reply that is waiting for the local client to read it.
        *guard.device_lookup(owner) = Some(store::DeviceLookup {
            deadline_ms,
            until_cancelled,
            predecessor_task,
            socket,
        });
        self.changed.notify_all();
        Ok(Some(deadline_ms))
    }

    pub(crate) fn finish_device_lookup(&self, owner: store::DeviceLookupOwner) -> Result<()> {
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        *guard.device_lookup(owner) = None;
        Ok(())
    }

    fn query_device_receipts(
        session: &mut control::Client,
        action: &mut DeviceAction,
        outcomes: &mut ReceiptOutcomes,
        deadline_ms: u64,
        explicit: bool,
    ) -> bool {
        let mut needs_closure = outcomes.needs_grant_closure(action);
        let mut changed = false;
        let recovery_target = action
            .recovery_release
            .as_ref()
            .and_then(|_| handback::Recovery::Grant.failed_target(action));
        let cancel_recovery = action
            .cancel_recovery_release
            .as_ref()
            .map(|release| release.operation);
        let cancel_recovery_target = handback::Recovery::Cancel.failed_target(action);
        let cancel_number = action
            .cancel_release
            .as_ref()
            .map(|release| release.operation);
        let cancel_target = locomotion::manual_generation(action, outcomes);
        let recovery_number = action.recovery_release.as_ref().map(|r| r.operation);
        let mut operations = original_receipts(action, outcomes);
        if explicit {
            // A confirmed Release satisfies explicit handback lookup.
            operations.rotate_right(1);
        } else {
            // Settlement must capture adoption before a slow handback.
            operations.rotate_left(3);
        }
        for (kind, number, field, outcome) in operations.into_iter().flatten() {
            if crate::now_ms() >= deadline_ms {
                break;
            }
            let Some(recorded) = field.as_mut() else {
                continue;
            };
            let prior = cached_outcome(outcome, Some(recorded));
            let closure = needs_closure && kind == control::OperationKind::Acquire;
            if !unconfirmed(prior) && !closure {
                continue;
            }
            let Ok(reply) = session.call(&control::Request::Query(control::Operation {
                kind,
                number,
            })) else {
                break;
            };
            if kind == control::OperationKind::Release
                && Some(number) == cancel_number
                && !locomotion::manual_cancel_outcome(cancel_target, &reply)
            {
                continue;
            }
            if kind == control::OperationKind::Release
                && Some(number) == recovery_number
                && recovery_target.is_none_or(|target| !target.accepts_recovery(&reply))
            {
                continue;
            }
            if kind == control::OperationKind::Release
                && Some(number) == cancel_recovery
                && cancel_recovery_target.is_none_or(|target| !target.accepts_recovery(&reply))
            {
                continue;
            }
            if reply == control::Outcome::NotFound
                || (closure && !grant_closure(prior, &reply))
                || prior == Some(&reply)
            {
                continue;
            }
            if kind == control::OperationKind::Release
                && Some(number) != recovery_number
                && Some(number) != cancel_number
                && Some(number) != cancel_recovery
                && was_handed_back(&reply)
            {
                needs_closure = false;
            }
            *recorded = save_outcome(outcome, Ok(reply));
            changed = true;
        }
        changed
    }
}

type OriginalReceipt<'a> = (
    control::OperationKind,
    u64,
    &'a mut Option<DeviceReceipt>,
    &'a mut CachedOutcome,
);

fn original_receipts<'a>(
    action: &'a mut DeviceAction,
    outcomes: &'a mut ReceiptOutcomes,
) -> [Option<OriginalReceipt<'a>>; 7] {
    let number = action.operation;
    [
        action.cancel_recovery_release.as_mut().map(|release| {
            (
                control::OperationKind::Release,
                release.operation,
                &mut release.receipt,
                &mut outcomes.cancel_recovery,
            )
        }),
        action.cancel_release.as_mut().map(|release| {
            (
                control::OperationKind::Release,
                release.operation,
                &mut release.receipt,
                &mut outcomes.cancel,
            )
        }),
        action.recovery_release.as_mut().map(|r| {
            (
                control::OperationKind::Release,
                r.operation,
                &mut r.receipt,
                &mut outcomes.recovery,
            )
        }),
        Some((
            control::OperationKind::Acquire,
            number,
            &mut action.acquisition,
            &mut outcomes.acquisition,
        )),
        Some((
            control::OperationKind::Submit,
            number,
            &mut action.submission,
            &mut outcomes.submission,
        )),
        action.preparation.as_mut().map(|preparation| {
            (
                control::OperationKind::Submit,
                preparation.operation,
                &mut preparation.receipt,
                &mut outcomes.preparation,
            )
        }),
        Some((
            control::OperationKind::Release,
            number,
            &mut action.release,
            &mut outcomes.release,
        )),
    ]
}

fn current_status(action: &DeviceAction, status: Option<DeviceReceipt>) -> Option<DeviceReceipt> {
    let status = status?;
    let outcomes = ReceiptOutcomes::default();
    if !outcomes.needs_handback(action) {
        return None;
    }
    let control::Outcome::ManualLocomotionGranted {
        grant,
        device_generation,
        binding,
        mode,
        ..
    } = cached_outcome(&outcomes.acquisition, action.acquisition.as_ref())?
    else {
        return None;
    };
    let control::Outcome::ManualLocomotionStatus(live) =
        serde_json::from_slice(&status.outcome).ok()?
    else {
        return None;
    };
    (*grant == live.grant
        && *device_generation == live.device_generation
        && *binding == action.run_binding
        && *mode == live.mode
        && live.observed_at.boot == live.authorized_until.boot
        && live.observed_at.ns < live.authorized_until.ns
        && control::monotonic_ns() < live.authorized_until.ns
        && live.last_adoption.as_ref().is_none_or(|adopted| {
            adopted.number >= action.operation
                && adopted.transaction.generation == *device_generation
                && adopted.adopted_at.boot == live.observed_at.boot
                && adopted.adopted_at.ns <= live.observed_at.ns
        }))
    .then_some(status)
}

pub(crate) fn needs_device_handback(action: &DeviceAction) -> bool {
    ReceiptOutcomes::default().needs_handback(action)
}

pub(crate) fn cancel_release_receipt(
    action: &DeviceAction,
    number: u64,
) -> Option<&DeviceSubmission> {
    [
        action.cancel_release.as_ref(),
        action.cancel_recovery_release.as_ref(),
    ]
    .into_iter()
    .flatten()
    .find(|release| release.operation == number)
    .or_else(|| handback::historical_cancel_receipt(action, number))
}

fn project_cancel_dispatch(action: &mut DeviceAction, dispatched: bool) {
    action.cancel_dispatched_by_owner = dispatched
        && action.cancel_release.as_ref().is_some_and(|cancel| {
            cancel
                .receipt
                .as_ref()
                .is_some_and(|receipt| receipt.outcome.is_empty())
        });
}

pub(crate) struct DeviceReadback {
    pub(crate) action: DeviceAction,
    outcomes: ReceiptOutcomes,
}

impl DeviceReadback {
    pub(crate) fn new(action: DeviceAction) -> Self {
        Self {
            action,
            outcomes: ReceiptOutcomes::default(),
        }
    }

    pub(crate) fn needs_refresh(&self) -> bool {
        self.has_request_obligation(true)
    }

    pub(crate) fn has_request_obligation(&self, current_boot: bool) -> bool {
        // An unissued explicit retry can only be authorized in the original boot.
        // A staged request can still need receipt lookup after a reboot.
        self.needs_lookup()
            || (current_boot
                && (self.action.cancel_release.as_ref().is_some_and(|cancel| {
                    cancel.receipt.is_none() && cancel_needs_control(&self.action)
                }) || handback::Recovery::Cancel
                    .failed_target(&self.action)
                    .is_some_and(|target| handback::Recovery::Cancel.can_attempt(self, target))))
    }

    fn needs_lookup(&self) -> bool {
        self.outcomes.needs_lookup(&self.action)
    }
}

// The decoded outcomes are scoped to one readback or settlement. The action
// still owns the original bytes used in the ledger and public replies.
type CachedOutcome = OnceCell<Option<control::Outcome>>;

#[derive(Default)]
struct ReceiptOutcomes {
    acquisition: CachedOutcome,
    submission: CachedOutcome,
    release: CachedOutcome,
    recovery: CachedOutcome,
    cancel: CachedOutcome,
    cancel_recovery: CachedOutcome,
    preparation: CachedOutcome,
}

impl ReceiptOutcomes {
    fn needs_handback(&self, action: &DeviceAction) -> bool {
        let Some(acquisition) = &action.acquisition else {
            return false;
        };
        if [
            (
                &action.recovery_release,
                &self.recovery,
                handback::Recovery::Grant,
            ),
            (
                &action.cancel_recovery_release,
                &self.cancel_recovery,
                handback::Recovery::Cancel,
            ),
        ]
        .into_iter()
        .any(|(release, cached, recovery)| {
            release
                .as_ref()
                .and_then(|release| cached_outcome(cached, release.receipt.as_ref()))
                .is_some_and(|outcome| {
                    recovery
                        .failed_target(action)
                        .is_some_and(|target| target.closed(outcome) == Some(true))
                })
        }) {
            // The original Acquire may still need its own ledger refresh.
            return false;
        }
        let acquired = cached_outcome(&self.acquisition, Some(acquisition));
        if let Some(cancel) = &action.cancel_release
            && cached_outcome(&self.cancel, cancel.receipt.as_ref())
                .is_some_and(|reply| was_handed_back(reply) && grant_closure(acquired, reply))
        {
            return false;
        }
        let released = cached_outcome(&self.release, action.release.as_ref());
        self.needs_grant_closure(action)
            || unconfirmed(acquired) && !released.is_some_and(was_handed_back)
    }

    fn needs_lookup(&self, action: &DeviceAction) -> bool {
        self.awaiting_receipt(action) || self.needs_grant_closure(action)
    }

    fn needs_grant_closure(&self, action: &DeviceAction) -> bool {
        let acquisition = cached_outcome(&self.acquisition, action.acquisition.as_ref());
        awaiting_grant_closure(acquisition)
            && !cached_outcome(&self.release, action.release.as_ref()).is_some_and(|release| {
                was_handed_back(release) && grant_closure(acquisition, release)
            })
    }

    fn awaiting_receipt(&self, action: &DeviceAction) -> bool {
        [
            (action.acquisition.as_ref(), &self.acquisition),
            (action.submission.as_ref(), &self.submission),
            (action.release.as_ref(), &self.release),
            (
                action
                    .cancel_release
                    .as_ref()
                    .and_then(|release| release.receipt.as_ref()),
                &self.cancel,
            ),
            (
                action
                    .cancel_recovery_release
                    .as_ref()
                    .and_then(|release| release.receipt.as_ref()),
                &self.cancel_recovery,
            ),
            (
                action
                    .recovery_release
                    .as_ref()
                    .and_then(|r| r.receipt.as_ref()),
                &self.recovery,
            ),
            (
                action
                    .preparation
                    .as_ref()
                    .and_then(|step| step.receipt.as_ref()),
                &self.preparation,
            ),
        ]
        .into_iter()
        .any(|(record, cached)| record.is_some() && unconfirmed(cached_outcome(cached, record)))
    }
}

fn operation_receipt<'a>(
    action: &'a mut DeviceAction,
    outcomes: &'a mut ReceiptOutcomes,
    operation: control::Operation,
) -> Result<(&'a mut Option<DeviceReceipt>, &'a mut CachedOutcome)> {
    match operation.kind {
        control::OperationKind::Acquire => Ok((&mut action.acquisition, &mut outcomes.acquisition)),
        control::OperationKind::Release => Ok((&mut action.release, &mut outcomes.release)),
        control::OperationKind::Submit if operation.number == action.operation => {
            Ok((&mut action.submission, &mut outcomes.submission))
        }
        control::OperationKind::Submit => Ok((
            &mut action
                .preparation
                .as_mut()
                .filter(|prepared| prepared.operation == operation.number)
                .ok_or(Error::CorruptStore)?
                .receipt,
            &mut outcomes.preparation,
        )),
        control::OperationKind::Slot(_) => Err(Error::CorruptStore),
    }
}

fn merge_device_receipts(current: &mut DeviceReadback, observed: DeviceReadback) -> bool {
    enum ReceiptUpdate {
        Acquire,
        ReleaseAcceptance,
        Terminal,
    }

    let DeviceReadback {
        action: current,
        outcomes: stored,
    } = current;
    let DeviceReadback {
        action: observed,
        outcomes: latest,
    } = observed;
    if current.execution_id != observed.execution_id
        || current.revision != observed.revision
        || current.operation != observed.operation
        || current.run_binding != observed.run_binding
        || current.mode != observed.mode
        || current.step != observed.step
        || current.locomotion_origin != observed.locomotion_origin
    {
        return false;
    }
    let mut changed = false;
    for (record, outcome, updated, update, operation) in [
        (
            &mut current.acquisition,
            &mut stored.acquisition,
            observed.acquisition,
            latest.acquisition,
            ReceiptUpdate::Acquire,
        ),
        (
            &mut current.submission,
            &mut stored.submission,
            observed.submission,
            latest.submission,
            ReceiptUpdate::Terminal,
        ),
        (
            &mut current.release,
            &mut stored.release,
            observed.release,
            latest.release,
            ReceiptUpdate::Terminal,
        ),
    ]
    .into_iter()
    .chain(
        current
            .preparation
            .as_mut()
            .zip(observed.preparation)
            .filter(|(recorded, latest)| recorded.operation == latest.operation)
            .map(|(recorded, step)| {
                (
                    &mut recorded.receipt,
                    &mut stored.preparation,
                    step.receipt,
                    latest.preparation,
                    ReceiptUpdate::Terminal,
                )
            }),
    )
    .chain(
        current
            .recovery_release
            .as_mut()
            .zip(observed.recovery_release)
            .filter(|(recorded, latest)| recorded.operation == latest.operation)
            .map(|(recorded, step)| {
                (
                    &mut recorded.receipt,
                    &mut stored.recovery,
                    step.receipt,
                    latest.recovery,
                    ReceiptUpdate::ReleaseAcceptance,
                )
            }),
    )
    .chain(
        current
            .cancel_release
            .as_mut()
            .zip(observed.cancel_release)
            .filter(|(recorded, latest)| recorded.operation == latest.operation)
            .map(|(recorded, latest_cancel)| {
                (
                    &mut recorded.receipt,
                    &mut stored.cancel,
                    latest_cancel.receipt,
                    latest.cancel,
                    ReceiptUpdate::ReleaseAcceptance,
                )
            }),
    )
    .chain(
        current
            .cancel_recovery_release
            .as_mut()
            .zip(observed.cancel_recovery_release)
            .filter(|(recorded, latest)| recorded.operation == latest.operation)
            .map(|(recorded, release)| {
                (
                    &mut recorded.receipt,
                    &mut stored.cancel_recovery,
                    release.receipt,
                    latest.cancel_recovery,
                    ReceiptUpdate::ReleaseAcceptance,
                )
            }),
    ) {
        if updated.is_none() || *record == updated {
            continue;
        }
        let prior = cached_outcome(outcome, record.as_ref());
        let latest = cached_outcome(&update, updated.as_ref());
        // A confirmed grant closure belongs to Acquire even when no original
        // Release succeeded. Leave that original Release intact.
        if (matches!(operation, ReceiptUpdate::Acquire)
            && latest.is_some_and(|latest| grant_closure(prior, latest)))
            // Control can acknowledge a staged Release before it settles.
            || (matches!(operation, ReceiptUpdate::ReleaseAcceptance)
                && record.is_some()
                && prior.is_none()
                && latest == Some(&control::Outcome::Pending))
            || (record.is_some() && unconfirmed(prior) && !unconfirmed(latest))
        {
            *record = updated;
            *outcome = update;
            changed = true;
        }
    }
    changed
}

fn awaiting_grant_closure(outcome: Option<&control::Outcome>) -> bool {
    matches!(
        outcome,
        Some(
            control::Outcome::Granted { .. }
                | control::Outcome::ManualLocomotionGranted { .. }
                | control::Outcome::Closed {
                    handed_back: false,
                    ..
                }
        )
    )
}

fn unconfirmed(outcome: Option<&control::Outcome>) -> bool {
    if let Some(control::Outcome::ManualMotionAdopted(adoption)) = outcome {
        return adoption.commanded_velocity.is_none();
    }
    matches!(
        outcome,
        None | Some(
            control::Outcome::Pending
                | control::Outcome::WalkPlanScheduled(_)
                | control::Outcome::ReferenceUnconfirmed { .. }
        )
    )
}

fn cached_outcome<'a>(
    cached: &'a CachedOutcome,
    receipt: Option<&DeviceReceipt>,
) -> Option<&'a control::Outcome> {
    let receipt = receipt?;
    cached
        .get_or_init(|| serde_json::from_slice(&receipt.outcome).ok())
        .as_ref()
}

fn save_outcome(cached: &mut CachedOutcome, result: io::Result<control::Outcome>) -> DeviceReceipt {
    let record = receipt(&result);
    *cached = OnceCell::from(result.ok().filter(|_| !record.outcome.is_empty()));
    record
}

fn grant_closure(prior: Option<&control::Outcome>, current: &control::Outcome) -> bool {
    if let control::Outcome::ManualLocomotionTransferred {
        grant,
        device_generation,
        ..
    } = current
    {
        return matches!(prior, Some(control::Outcome::ManualLocomotionGranted {
            grant: original, device_generation: generation, ..
        }) if (grant, device_generation) == (original, generation));
    }
    let control::Outcome::Closed {
        grant,
        device_generation,
        handed_back,
        ..
    } = current
    else {
        return false;
    };
    match prior {
        Some(control::Outcome::Granted {
            grant: original,
            device_generation: generation,
            ..
        })
        | Some(control::Outcome::ManualLocomotionGranted {
            grant: original,
            device_generation: generation,
            ..
        }) => grant == original && *device_generation == Some(*generation),
        Some(control::Outcome::Closed {
            grant: original,
            device_generation: generation,
            handed_back: false,
            ..
        }) => *handed_back && grant == original && device_generation == generation,
        _ => false,
    }
}

fn was_adopted(outcome: &control::Outcome) -> bool {
    matches!(outcome, control::Outcome::Submitted { axes, .. }
    if !axes.is_empty() && axes.iter().all(|axis| {
        matches!(axis.adoption, control::Adoption::Adopted | control::Adoption::AlreadySatisfied)
    }))
}

fn was_handed_back(outcome: &control::Outcome) -> bool {
    matches!(
        outcome,
        control::Outcome::Closed {
            handed_back: true,
            ..
        }
    )
}

fn pending() -> DeviceReceipt {
    DeviceReceipt {
        outcome: Vec::new(),
        reason: "the provider disposition is unconfirmed".to_owned(),
    }
}

fn receipt(value: &io::Result<control::Outcome>) -> DeviceReceipt {
    match value
        .as_ref()
        .map_err(ToString::to_string)
        .and_then(|outcome| serde_json::to_vec(outcome).map_err(|error| error.to_string()))
    {
        Ok(outcome) => DeviceReceipt {
            outcome,
            reason: String::new(),
        },
        Err(reason) => DeviceReceipt {
            outcome: Vec::new(),
            reason,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_status_requires_the_same_live_grant_and_adoption() {
        let now = control::monotonic_ns();
        let at = |ns| control::BootTime {
            boot: "boot".into(),
            ns,
        };
        let mut action = DeviceAction {
            operation: 2,
            run_binding: "binding".into(),
            acquisition: Some(receipt(&Ok(control::Outcome::ManualLocomotionGranted {
                grant: 7,
                device_generation: 9,
                binding: "binding".into(),
                mode: "walk".into(),
                resources: vec!["joint".into()],
            }))),
            ..DeviceAction::default()
        };
        let live = control::ManualLocomotionStatus {
            grant: 7,
            device_generation: 9,
            mode: "walk".into(),
            phase: control::ManualLocomotionPhase::Walking,
            powered_handoff_ready: None,
            last_adoption: Some(control::ManualMotionAdoption {
                number: 3,
                transaction: control::DeviceTransaction {
                    generation: 9,
                    request: 4,
                },
                adopted_at: at(now),
                commanded_velocity: Some(control::BodyVelocity {
                    forward_m_per_s: 0.1,
                    lateral_m_per_s: 0.0,
                    yaw_rad_per_s: 0.0,
                }),
            }),
            observed_at: at(now),
            authorized_until: at(now + 10_000_000_000),
        };
        let snapshot = |status| {
            Some(receipt(&Ok(control::Outcome::ManualLocomotionStatus(
                Box::new(status),
            ))))
        };
        assert!(current_status(&action, snapshot(live.clone())).is_some());
        let mut mismatched = live.clone();
        mismatched.mode = "another-mode".into();
        assert!(current_status(&action, snapshot(mismatched)).is_none());
        let mut mismatched = live.clone();
        mismatched
            .last_adoption
            .as_mut()
            .unwrap()
            .transaction
            .generation = 8;
        assert!(current_status(&action, snapshot(mismatched)).is_none());
        let mut expired = live.clone();
        expired.authorized_until.ns = now;
        assert!(current_status(&action, snapshot(expired)).is_none());
        action.release = Some(receipt(&Ok(control::Outcome::Closed {
            grant: 7,
            device_generation: Some(9),
            handed_back: true,
            world_reset_verified: false,
            evidence: "stopped".into(),
        })));
        assert!(current_status(&action, snapshot(live)).is_none());
    }

    #[test]
    fn motion_commands_preserve_the_selected_sequence() -> Result<()> {
        let walk = WalkPlan {
            hold_slots: 1,
            walk_slots: 2,
            stop_slots: 1,
            target: Some(Default::default()),
            ..Default::default()
        };
        for (sequence, target) in [
            (1, DeviceTarget::Walk(&walk)),
            (2, DeviceTarget::Transition),
            (3, DeviceTarget::Walk(&walk)),
            (4, DeviceTarget::Transition),
        ] {
            let actual = match target.command(sequence)? {
                control::Command::WalkPlan { sequence, .. }
                | control::Command::Transition { sequence } => sequence,
                _ => panic!("expected a motion command"),
            };
            assert_eq!(actual, sequence);
        }
        Ok(())
    }

    #[test]
    fn plan_grants_use_the_contract_budget_within_the_execution_deadline() {
        let walk = WalkPlan::default();
        for target in [DeviceTarget::Walk(&walk), DeviceTarget::Transition] {
            assert_eq!(
                target.plan_grant_deadline_ms(|| 1_000, 75_891, 15_000),
                Some(16_000)
            );
            assert_eq!(
                target.plan_grant_deadline_ms(|| 1_000, 9_000, 15_000),
                Some(9_000)
            );
            assert_eq!(
                target.plan_grant_deadline_ms(|| 9_000, 8_999, 15_000),
                Some(8_999)
            );
            assert_eq!(
                target.plan_grant_deadline_ms(|| u64::MAX - 1, u64::MAX, 15_000),
                Some(u64::MAX)
            );
        }
        let sample = EvidenceRef::default();
        assert_eq!(
            DeviceTarget::Hold(&sample, 500).plan_grant_deadline_ms(
                || panic!("Hold does not take a new clock sample"),
                75_891,
                15_000
            ),
            None
        );
    }

    #[test]
    fn stale_lookup_snapshots_merge_disjoint_confirmations() {
        let granted = receipt(&Ok(control::Outcome::Granted {
            grant: 5,
            device_generation: 6,
            binding: "binding".into(),
            resources: vec!["joint".into()],
            mode: "discrete".into(),
            until: control::BootTime {
                boot: "boot".into(),
                ns: 100,
            },
        }));
        let mut closed = receipt(&Ok(control::Outcome::Closed {
            grant: 5,
            device_generation: Some(6),
            handed_back: true,
            world_reset_verified: false,
            evidence: "stopped".into(),
        }));
        closed.outcome.insert(0, b' ');
        let snapshot = DeviceAction {
            execution_id: 1,
            revision: 2,
            operation: 3,
            acquisition: Some(granted),
            release: Some(pending()),
            ..DeviceAction::default()
        };
        let first = DeviceAction {
            acquisition: Some(closed.clone()),
            ..snapshot.clone()
        };
        let second = DeviceAction {
            release: Some(closed.clone()),
            ..snapshot.clone()
        };
        for (first, second) in [(&first, &second), (&second, &first)] {
            let mut current = DeviceReadback::new(snapshot.clone());
            assert!(merge_device_receipts(
                &mut current,
                DeviceReadback::new(first.clone())
            ));
            assert!(merge_device_receipts(
                &mut current,
                DeviceReadback::new(second.clone())
            ));
            assert_eq!(current.action.acquisition.as_ref(), Some(&closed));
            assert_eq!(current.action.release.as_ref(), Some(&closed));
            assert!(!current.needs_lookup());
            assert!(!merge_device_receipts(
                &mut current,
                DeviceReadback::new(snapshot.clone())
            ));
        }
        let wrong_revision = DeviceAction {
            revision: 4,
            ..second
        };
        assert!(!merge_device_receipts(
            &mut DeviceReadback::new(snapshot),
            DeviceReadback::new(wrong_revision)
        ));
    }

    #[test]
    fn cancel_dispatch_is_distinct_from_a_provider_receipt() {
        let staged = DeviceAction {
            cancel_release: Some(DeviceSubmission {
                operation: 4,
                receipt: Some(pending()),
            }),
            ..DeviceAction::default()
        };
        let mut projected = staged.clone();
        project_cancel_dispatch(&mut projected, true);
        assert!(projected.cancel_dispatched_by_owner);
        assert_eq!(projected.cancel_release, staged.cancel_release);
        project_cancel_dispatch(&mut projected, false);
        assert_eq!(projected, staged);

        let mut acknowledged = staged.clone();
        acknowledged.cancel_release.as_mut().unwrap().receipt =
            Some(receipt(&Ok(control::Outcome::Pending)));
        project_cancel_dispatch(&mut acknowledged, true);
        assert!(!acknowledged.cancel_dispatched_by_owner);

        let mut current = DeviceReadback::new(staged.clone());
        assert!(merge_device_receipts(
            &mut current,
            DeviceReadback::new(acknowledged.clone())
        ));
        assert_eq!(current.action, acknowledged);
        assert!(!merge_device_receipts(
            &mut current,
            DeviceReadback::new(staged)
        ));
        assert_eq!(current.action, acknowledged);
    }
}
