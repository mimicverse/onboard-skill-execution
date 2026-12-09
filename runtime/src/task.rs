// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::collections::BTreeMap;

use onboard_skill_execution_sdk::execution::Start;
use onboard_skill_execution_sdk::identity::{AdmissionWindow, Binding, OperationKind, RequestId};
use onboard_skill_execution_sdk::library::{ChoiceAuthority, SkillContract};
use onboard_skill_execution_sdk::skill::Value;
use onboard_skill_execution_sdk::task::{
    AdmissionState, AmendTask, Amendment, AmendmentReceipt, Guarantee, OrchestrationMode,
    QueryTask, SubmitTask, TaskAdmission, TaskAdmissionStatus, TaskPreflight, TaskQuery, TaskState,
    WithdrawSubmission,
};
use onboard_skill_execution_sdk::wire::{FailureCode, Outcome};
use prost::Message;
use rusqlite::{Connection, Transaction};

use crate::admission::{checked_identity, failure, undisclosed};
use crate::catalog::{Catalog, digest};
use crate::{Access, DecisionProvider, Error, Limits, Result, RobotControl, Runtime, store};

/// A bounded task method selected by the assembly for the active release.
pub struct TaskMethod {
    pub method_id: String,
    pub version: String,
    pub steps: Vec<MethodStep>,
    pub decision: Option<DecisionProvider>,
    /// An approved rolling Control authorization for operator-driven motion.
    pub manual_authorization_ms: Option<std::num::NonZeroU64>,
}

impl TaskMethod {
    pub(crate) fn owns_locomotion(&self) -> bool {
        self.manual_authorization_ms.is_some()
    }
}

/// A qualified entry, binding, and target set for one ordered step.
pub struct MethodStep {
    pub entry_id: String,
    pub binding_id: String,
    pub allowed_targets: Vec<Value>,
    /// A result slot supplied by the immediately preceding step on the same binding.
    pub previous_result: Option<String>,
}

pub(crate) fn validate_methods<M>(
    methods: Vec<TaskMethod>,
    catalog: &Catalog<M>,
    limits: &Limits,
    control: Option<&RobotControl>,
    bounded_simulation: bool,
) -> Result<BTreeMap<String, TaskMethod>> {
    let mut registered = BTreeMap::new();
    for method in methods {
        if method.method_id.is_empty()
            || method.version.is_empty()
            || method.steps.is_empty()
            || method.steps.len() > limits.max_task_steps as usize
            || registered.contains_key(&method.method_id)
        {
            return Err(Error::config("invalid or duplicate task method"));
        }
        let mut object = None;
        let mut previous: Option<(&SkillContract, &Binding)> = None;
        let mut budget = 0_u64;
        for step in &method.steps {
            let Some(entry) = catalog.entries.get(&step.entry_id) else {
                return Err(Error::config(
                    "task method refers to an unavailable skill entry",
                ));
            };
            let Some(binding) = entry.bindings.get(&step.binding_id) else {
                return Err(Error::config(
                    "task method refers to an unavailable binding",
                ));
            };
            if object.is_some_and(|expected| expected != &binding.object)
                || step.allowed_targets.is_empty()
                || step
                    .allowed_targets
                    .iter()
                    .any(|value| entry.validate_target(Some(value)).is_err())
            {
                return Err(Error::config(
                    "task method requires one object and qualified typed targets",
                ));
            }
            if entry.uses_motion()
                && (method.steps.len() != 1
                    || method.decision.is_some()
                    || step.allowed_targets.len() != 1
                    || step.previous_result.is_some())
            {
                return Err(Error::config(
                    "motion requires a single approved step and target",
                ));
            }
            if let Some(slot) = &step.previous_result
                && !previous.is_some_and(|(contract, prior_binding)| {
                    prior_binding == binding
                        && contract.results.iter().any(|result| {
                            result.id == *slot
                                && result.value_type == entry.contract.observation_type
                        })
                })
            {
                return Err(Error::config(
                    "a dependent step requires a matching prior result type and binding",
                ));
            }
            previous = Some((&entry.contract, binding));
            object = Some(&binding.object);
            budget = budget
                .checked_add(entry.contract.max_runtime_ms)
                .ok_or_else(|| Error::config("task method timing exceeds the admission horizon"))?;
        }
        if budget >= limits.task_window_ms {
            return Err(Error::config(
                "task method timing exceeds the admission horizon",
            ));
        }
        if let Some(window) = method.manual_authorization_ms {
            let [step] = method.steps.as_slice() else {
                return Err(Error::config("manual motion requires one approved entry"));
            };
            let entry = &catalog.entries[&step.entry_id];
            let io_reserve = limits.io_timeout.saturating_mul(2);
            let minimum_authority = if entry.is_transition() {
                io_reserve.saturating_add(std::time::Duration::from_millis(
                    entry.contract.max_runtime_ms,
                ))
            } else {
                io_reserve
            };
            if !entry.uses_motion()
                || !entry.allows_execution(bounded_simulation)
                || !control.is_some_and(|control| control.bindings.contains_key(&step.binding_id))
                || std::time::Duration::from_millis(window.get()) <= minimum_authority
            {
                return Err(Error::config("invalid approved manual motion authority"));
            }
        }
        registered.insert(method.method_id.clone(), method);
    }
    Ok(registered)
}

pub(crate) fn validate_bounded_simulation<M>(
    catalog: &Catalog<M>,
    methods: &BTreeMap<String, TaskMethod>,
) -> Result<()> {
    if !cfg!(target_arch = "x86_64") {
        return Err(Error::config(
            "bounded simulation requires the native x86-64 simulation Runtime",
        ));
    }
    let mut motion = catalog
        .entries
        .iter()
        .filter(|(_, entry)| entry.uses_motion())
        .peekable();
    if motion.peek().is_none() {
        return Err(Error::config("bounded simulation requires motion entries"));
    }
    for (entry_id, entry) in motion {
        if !entry.has_bounded_simulation_approval() {
            return Err(Error::Configuration(format!(
                "motion entry {entry_id} does not have bounded simulation approval"
            )));
        }
        let mut uses = methods
            .values()
            .filter(|method| method.steps.iter().any(|step| &step.entry_id == entry_id));
        let (Some(method), None) = (uses.next(), uses.next()) else {
            return Err(Error::Configuration(format!(
                "bounded motion entry {entry_id} requires one selected method"
            )));
        };
        if method.decision.is_some()
            || !matches!(method.steps.as_slice(), [step] if step.allowed_targets.len() == 1)
        {
            return Err(Error::Configuration(format!(
                "bounded motion method {} requires one fixed step and target",
                method.method_id
            )));
        }
    }
    Ok(())
}

impl Runtime {
    pub(crate) fn allows_execution(&self, entry: &crate::catalog::Entry) -> bool {
        entry.allows_execution(self.bounded_simulation)
    }

    pub(crate) fn admission_deadline(&self, now: u64) -> u64 {
        now.saturating_add(self.limits.task_window_ms)
    }

    pub(crate) fn task_for(
        &self,
        db: &Connection,
        id: u64,
        access: &Access,
    ) -> Result<Option<store::Task>> {
        if id > i64::MAX as u64 {
            return Ok(None);
        }
        store::task(db, id, &access.principal)
    }

    pub(crate) fn visible_task(
        &self,
        db: &Connection,
        id: u64,
        access: &Access,
    ) -> Result<Option<store::Task>> {
        Ok(self
            .task_for(db, id, access)?
            .filter(|task| self.discloses(access, task)))
    }

    pub(crate) fn method(&self, task: &SubmitTask) -> Option<&TaskMethod> {
        let version = task.method_version.as_ref()?;
        self.task_methods
            .get(&task.contract_id)
            .filter(|method| &method.version == version)
    }

    pub(crate) fn planned_step<'a>(
        &'a self,
        task: &'a store::Task,
    ) -> Option<(&'a MethodStep, &'a Value)> {
        let method = self.method(&task.submitted)?;
        let step = if method.owns_locomotion() {
            let entry = &self.catalog.entries[&method.steps.first()?.entry_id];
            if entry.is_transition() && task.next_step != 0 {
                return None;
            }
            0
        } else {
            task.next_step as usize
        };
        Some((method.steps.get(step)?, task.submitted.targets.get(step)?))
    }

    pub(crate) fn discloses(&self, access: &Access, task: &store::Task) -> bool {
        self.task_access(access, &task.submitted)
    }

    fn task_access(&self, access: &Access, task: &SubmitTask) -> bool {
        if task.method_version.is_some() {
            return self.method(task).is_some_and(|method| {
                method.steps.iter().all(|step| {
                    access.bindings.contains(&step.binding_id)
                        && self
                            .catalog
                            .entries
                            .get(&step.entry_id)
                            .and_then(|entry| entry.bindings.get(&step.binding_id))
                            .is_some_and(|binding| binding.object == task.object)
                })
            });
        }
        self.catalog.entries.values().any(|entry| {
            entry.contract.id == task.contract_id
                && entry.bindings.values().any(|binding| {
                    access.bindings.contains(&binding.id) && binding.object == task.object
                })
        })
    }

    pub(crate) fn qualified(&self, task: &SubmitTask, first_step: u32, horizon: u64) -> bool {
        if task.goal.is_empty() || task.guarantee() != Guarantee::BestEffort {
            return false;
        }
        if task.method_version.is_none() {
            return task.orchestration_mode() == OrchestrationMode::ApplicationDriven
                && task.targets.is_empty()
                && self.catalog.entries.values().any(|entry| {
                    entry.admits_direct_contract(&task.contract_id)
                        && entry.contract.max_runtime_ms <= horizon
                });
        }
        let Some(method) = self.method(task) else {
            return false;
        };
        if method.owns_locomotion()
            && task.orchestration_mode() != OrchestrationMode::ApplicationDriven
        {
            return false;
        }
        let mut remaining = horizon;
        task.orchestration_mode() != OrchestrationMode::Unspecified
            && method.steps.len() == task.targets.len()
            && method
                .steps
                .iter()
                .zip(&task.targets)
                .enumerate()
                .all(|(index, (step, target))| {
                    let entry = &self.catalog.entries[&step.entry_id];
                    if task.orchestration_mode() == OrchestrationMode::ExecutorDriven
                        && method.decision.is_none()
                        && entry
                            .contract
                            .choice
                            .as_ref()
                            .is_some_and(|choice| choice.authority() == ChoiceAuthority::Advancer)
                    {
                        return false;
                    }
                    if index >= first_step as usize || method.manual_authorization_ms.is_some() {
                        if !self.allows_execution(entry) {
                            return false;
                        }
                        let Some(next) = remaining.checked_sub(entry.contract.max_runtime_ms)
                        else {
                            return false;
                        };
                        remaining = next;
                    }
                    step.allowed_targets.contains(target)
                })
    }

    pub(crate) fn preflight(
        &self,
        access: &Access,
        request: TaskPreflight,
        generation: u64,
        now: u64,
    ) -> Outcome {
        let Some(window) = self.operation_window(request.deadline_ms, generation, 0, now) else {
            return failure(
                FailureCode::InvalidRequest,
                "deadline is outside the admission horizon",
            );
        };
        Outcome::TaskAdmission(TaskAdmission {
            principal: access.principal.clone(),
            now_ms: now,
            window: Some(window),
            release: Some(self.catalog.reference.clone()),
            finalization_bound_ms: self.limits.finalization_bound_ms,
        })
    }

    pub(crate) fn operation_window(
        &self,
        requested_deadline: u64,
        generation: u64,
        task_id: u64,
        now: u64,
    ) -> Option<AdmissionWindow> {
        let latest = self.admission_deadline(now);
        let deadline = if requested_deadline == 0 {
            latest
        } else {
            requested_deadline
        };
        let query_until = deadline.saturating_add(self.limits.retention_ms);
        (deadline > now && deadline <= latest && query_until <= i64::MAX as u64).then(|| {
            AdmissionWindow {
                generation,
                clock_epoch: self.clock_epoch.clone(),
                deadline_ms: deadline,
                query_until_ms: query_until,
                retention_policy: self.limits.retention_policy.clone(),
                task_id,
            }
        })
    }

    pub(crate) fn submit(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        request: SubmitTask,
        generation: u64,
        now: u64,
    ) -> Result<Outcome> {
        let (id, window) = match checked_identity(
            request.request_id.as_ref(),
            access,
            OperationKind::SubmitTask,
        ) {
            Ok(pair) if pair.1.task_id == 0 => pair,
            _ => {
                return Ok(failure(
                    FailureCode::InvalidRequest,
                    "invalid task submission identity",
                ));
            }
        };
        let hash = digest(&request.encode_to_vec());
        if let Some(prior) = self.resolve(tx, access, id, generation, now, Some(&hash))? {
            return Ok(prior);
        }
        if !self.accepts_operation_window(window, now) {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "invalid task admission window",
            ));
        }
        let admitted = if request.release.as_ref() != Some(&self.catalog.reference) {
            failure(
                FailureCode::ReleaseMismatch,
                "the selected release does not match",
            )
        } else if !self.task_access(access, &request) {
            undisclosed()
        } else if !self.qualified(&request, 0, window.deadline_ms - now) {
            failure(
                FailureCode::InvalidRequest,
                "the delegation or method is not qualified for this window",
            )
        } else if store::active_task_count(tx)? >= self.limits.max_active_tasks {
            failure(
                FailureCode::CapacityUnavailable,
                "task admission capacity is exhausted",
            )
        } else {
            let driver = if request.orchestration_mode() == OrchestrationMode::ExecutorDriven {
                &self.executor_principal
            } else {
                &access.principal
            };
            let deadline =
                std::num::NonZeroU64::new(window.deadline_ms).ok_or(Error::CorruptStore)?;
            let manual = self
                .method(&request)
                .is_some_and(|method| method.manual_authorization_ms.is_some());
            let id = store::insert_task(
                tx,
                &request,
                (!manual).then_some(deadline),
                &access.principal,
                driver,
            )?;
            Outcome::TaskReceipt(store::task_receipt(id, 1, &request, driver))
        };
        store::remember(tx, id, Some(&hash), &admitted)?;
        Ok(admitted)
    }

    pub(crate) fn accepts_operation_window(&self, window: &AdmissionWindow, now: u64) -> bool {
        window.query_until_ms.checked_sub(window.deadline_ms) == Some(self.limits.retention_ms)
            && window.retention_policy == self.limits.retention_policy
            && window.deadline_ms <= self.admission_deadline(now)
    }

    pub(crate) fn matches_task_window(
        &self,
        task: &store::Task,
        window: &AdmissionWindow,
        now: u64,
    ) -> Result<bool> {
        let original = store::bound_window(&task.receipt)?;
        Ok(if task.deadline.is_some() {
            &original == window
        } else {
            original.task_id == window.task_id
                && original.generation == window.generation
                && original.clock_epoch == window.clock_epoch
                && self.accepts_operation_window(window, now)
        })
    }

    pub(crate) fn read_admission(&self, reader: &Connection) -> Result<Outcome> {
        let (generation, state) = store::admission_status(reader)?;
        let state = match state {
            store::AdmissionState::Prepared => AdmissionState::Prepared,
            store::AdmissionState::Open => AdmissionState::Open,
            store::AdmissionState::Closed => AdmissionState::Closed,
        };
        Ok(Outcome::TaskAdmissionStatus(TaskAdmissionStatus {
            state: state as i32,
            generation,
            clock_epoch: self.clock_epoch.clone(),
            release: Some(self.catalog.reference.clone()),
        }))
    }

    pub(crate) fn read_task_id(
        &self,
        reader: &mut Connection,
        access: &Access,
        id: u64,
    ) -> Result<Option<Outcome>> {
        let snapshot = reader.transaction()?;
        let task = self.visible_task(&snapshot, id, access)?;
        if task
            .as_ref()
            .is_some_and(|task| task.state == TaskState::Active)
        {
            // Choice and execution deadlines can precede the task deadline.
            snapshot.commit()?;
            return Ok(None);
        }
        let outcome = task_record_outcome(&snapshot, task)?;
        snapshot.commit()?;
        Ok(Some(outcome))
    }

    pub(crate) fn query_task(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        request: QueryTask,
        generation: u64,
        now: u64,
    ) -> Result<Outcome> {
        let id = match request.query {
            Some(TaskQuery::TaskId(id)) if id <= i64::MAX as u64 => id,
            Some(TaskQuery::Submission(id)) => {
                let id = match checked_identity(Some(&id), access, OperationKind::SubmitTask) {
                    Ok((id, window)) if window.task_id == 0 => id,
                    _ => return Ok(undisclosed()),
                };
                match self.resolve(tx, access, id, generation, now, None)? {
                    Some(Outcome::TaskReceipt(receipt)) => receipt.task_id,
                    Some(other) => return Ok(other),
                    None => {
                        return Ok(failure(
                            FailureCode::PendingReconciliation,
                            "submission has no recorded disposition",
                        ));
                    }
                }
            }
            Some(TaskQuery::TaskOperation(id))
                if matches!(
                    id.kind(),
                    OperationKind::AmendTask | OperationKind::AnswerTaskChoice
                ) =>
            {
                let Ok((id, window)) = checked_identity(Some(&id), access, id.kind()) else {
                    return Ok(undisclosed());
                };
                if self.visible_task(tx, window.task_id, access)?.is_none() {
                    return Ok(undisclosed());
                }
                let outcome = self
                    .resolve(tx, access, id, generation, now, None)?
                    .unwrap_or_else(|| {
                        failure(
                            FailureCode::PendingReconciliation,
                            "task operation has no recorded disposition",
                        )
                    });
                if let Outcome::RevisionReceipt(receipt) = &outcome
                    && !store::execution_status(tx, receipt.execution_id, &access.principal)?
                        .is_some_and(|(_, binding)| access.bindings.contains(&binding))
                {
                    return Ok(undisclosed());
                }
                return Ok(outcome);
            }
            _ => {
                return Ok(failure(
                    FailureCode::InvalidRequest,
                    "a task query identity is required",
                ));
            }
        };
        task_record_outcome(tx, self.visible_task(tx, id, access)?)
    }

    pub(crate) fn amend(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        request: AmendTask,
        generation: u64,
        now: u64,
    ) -> Result<Outcome> {
        let Ok((id, window)) = checked_identity(
            request.request_id.as_ref(),
            access,
            OperationKind::AmendTask,
        ) else {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "invalid task amendment identity",
            ));
        };
        let Some(mut task) = self.visible_task(tx, window.task_id, access)? else {
            return Ok(undisclosed());
        };
        if !self.matches_task_window(&task, window, now)? {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "the task operation window does not match",
            ));
        }
        let hash = digest(&request.encode_to_vec());
        if let Some(prior) = self.resolve(tx, access, id, generation, now, Some(&hash))? {
            return Ok(prior);
        }
        let outcome = self.apply_amendment(tx, &mut task, &request, now)?;
        store::remember(tx, id, Some(&hash), &outcome)?;
        Ok(outcome)
    }

    pub(crate) fn withdraw_submission(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        request: WithdrawSubmission,
        generation: u64,
        now: u64,
    ) -> Result<Outcome> {
        let Ok((id, window)) = checked_identity(
            request.submission.as_ref(),
            access,
            OperationKind::SubmitTask,
        ) else {
            return Ok(undisclosed());
        };
        if window.task_id != 0 {
            return Ok(undisclosed());
        }
        match self.resolve(tx, access, id, generation, now, None)? {
            Some(Outcome::TaskReceipt(receipt)) => {
                let Some(mut task) = self.visible_task(tx, receipt.task_id, access)? else {
                    return Ok(undisclosed());
                };
                if task.state == TaskState::Active {
                    record_withdrawal(tx, &mut task)?;
                    return task_record_outcome(
                        tx,
                        self.visible_task(tx, receipt.task_id, access)?,
                    );
                }
                task_record_outcome(tx, Some(task))
            }
            Some(other) => Ok(other),
            None if !self.accepts_operation_window(window, now) => Ok(failure(
                FailureCode::InvalidRequest,
                "invalid task admission window",
            )),
            None => self.cancel_before_admission(
                tx,
                id,
                generation,
                now,
                "the original task submission was withdrawn before admission",
            ),
        }
    }

    fn apply_amendment(
        &self,
        tx: &Transaction<'_>,
        task: &mut store::Task,
        request: &AmendTask,
        now: u64,
    ) -> Result<Outcome> {
        if task.state != TaskState::Active {
            return Ok(match request.amendment {
                Some(Amendment::Withdraw(true)) => amendment_receipt(task),
                _ => failure(
                    FailureCode::TaskClosed,
                    "the task has closed ordinary dispatch",
                ),
            });
        }
        if task.receipt.revision != request.expected_revision {
            return Ok(failure(
                FailureCode::Conflict,
                "the expected task revision does not match",
            ));
        }
        let retired = match &request.amendment {
            Some(Amendment::Withdraw(true)) => {
                record_withdrawal(tx, task)?;
                return Ok(amendment_receipt(task));
            }
            Some(Amendment::Change(change)) => {
                if self
                    .method(&task.submitted)
                    .is_some_and(TaskMethod::owns_locomotion)
                {
                    return Ok(failure(
                        FailureCode::InvalidRequest,
                        "the selected manual motion is fixed for the original task",
                    ));
                }
                if task.receipt.method_version.is_none() && task.current_execution.is_some() {
                    return Ok(failure(
                        FailureCode::TaskClosed,
                        "the single execution delegation has been used",
                    ));
                }
                let mut revised = task.submitted.clone();
                revised.goal.clone_from(&change.goal);
                revised.targets.clone_from(&change.targets);
                let affected = task
                    .submitted
                    .targets
                    .iter()
                    .zip(&revised.targets)
                    .position(|(prior, updated)| prior != updated)
                    .and_then(|index| u32::try_from(index).ok())
                    .filter(|index| *index <= task.next_step);
                let next_step = affected.unwrap_or(task.next_step);
                let deadline = task
                    .receipt
                    .window
                    .as_ref()
                    .ok_or(Error::CorruptStore)?
                    .deadline_ms;
                if !self.qualified(&revised, next_step, deadline.saturating_sub(now)) {
                    return Ok(failure(
                        FailureCode::InvalidRequest,
                        "the revised delegation is not qualified",
                    ));
                }
                task.submitted = revised;
                task.receipt.goal.clone_from(&task.submitted.goal);
                task.receipt.revision = task
                    .receipt
                    .revision
                    .checked_add(1)
                    .ok_or(Error::CorruptStore)?;
                task.next_step = next_step;
                affected.and_then(|_| task.current_execution.take())
            }
            _ => {
                return Ok(failure(
                    FailureCode::InvalidRequest,
                    "an amendment or withdrawal is required",
                ));
            }
        };
        store::amend_task(tx, task, retired)?;
        Ok(amendment_receipt(task))
    }

    pub(crate) fn drive_tasks(&self, tx: &Transaction<'_>, now: u64) -> Result<bool> {
        if self.task_methods.is_empty() || !store::admissions_open(tx)? {
            return Ok(false);
        }
        for (task_id, principal) in store::executor_candidates(tx, &self.executor_principal)? {
            let Some(access) = self
                .principals
                .values()
                .find(|access| access.principal == principal)
            else {
                continue;
            };
            let Some(task) = self.task_for(tx, task_id, access)? else {
                continue;
            };
            let Some((step, target)) = self.planned_step(&task) else {
                continue;
            };
            let window = store::bound_window(&task.receipt)?;
            let id = RequestId {
                principal: self.executor_principal.clone(),
                operation_id: format!("{}:{}", task.receipt.revision, task.next_step),
                kind: OperationKind::Start as i32,
                window: Some(window.clone()),
            };
            let binding = self.catalog.entries[&step.entry_id].bindings[&step.binding_id].clone();
            let request = Start {
                handoff_from_execution_id: None,
                request_id: Some(id.clone()),
                task_id,
                task_revision: task.receipt.revision,
                entry_id: step.entry_id.clone(),
                binding: Some(binding),
                target: Some(target.clone()),
                deadline_ms: window.deadline_ms,
                release: task.receipt.release.clone(),
                step: task.next_step,
            };
            let outcome = self.admit_execution(
                tx,
                access,
                &task,
                &request,
                crate::admission::StartDriver::Executor,
                now,
            )?;
            if matches!(outcome, Outcome::ExecutionReceipt(_)) {
                store::remember(tx, &id, Some(&digest(&request.encode_to_vec())), &outcome)?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(crate) fn record_withdrawal(tx: &Transaction<'_>, task: &mut store::Task) -> Result<()> {
    task.state = TaskState::Interrupted;
    let retired = task.current_execution.take();
    store::amend_task(tx, task, retired)
}

fn amendment_receipt(task: &store::Task) -> Outcome {
    Outcome::AmendmentReceipt(AmendmentReceipt {
        task: Some(task.receipt.clone()),
        state: task.state as i32,
    })
}

fn task_record_outcome(connection: &Connection, task: Option<store::Task>) -> Result<Outcome> {
    match task {
        Some(task) => Ok(Outcome::TaskRecord(store::task_record(connection, task)?)),
        None => Ok(undisclosed()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::num::{NonZeroU64, NonZeroUsize};
    use std::time::Duration;

    use onboard_skill_execution_sdk::identity::{Binding, ReleaseRef, TypeRef, ValueEncoding};
    use onboard_skill_execution_sdk::library::{
        LibraryFormat, MotionPurpose, SkillContract, SkillEntry, VerifiedEntry, WALK_PLAN_SCOPE,
    };
    use onboard_skill_execution_sdk::skill::{Scalar, Value};

    use super::*;
    use crate::catalog::{Catalog, Entry};
    use crate::{ControlBinding, DeviceReadbackLimits};

    fn test_limits() -> Limits {
        Limits {
            task_window_ms: 60_000,
            retention_policy: "bounded".into(),
            retention_ms: 60_000,
            max_settled_previous_boot_requests: NonZeroU64::new(16).unwrap(),
            finalization_bound_ms: 1_000,
            io_timeout: Duration::from_millis(500),
            max_api_connections: NonZeroUsize::new(8).unwrap(),
            artifact_bytes: 1024,
            guest_memory_bytes: 65_536,
            guest_table_elements: 64,
            guest_fuel: 10_000,
            early_cancel_reserve: 1,
            max_active_tasks: 4,
            max_task_steps: 4,
        }
    }

    #[test]
    fn bounded_simulation_manual_motion_requires_bounded_simulation_mode() {
        let target_type = TypeRef {
            name: "enable".into(),
            version: "1".into(),
            unit: "1".into(),
            reference_frame: "body".into(),
            encoding: ValueEncoding::Boolean as i32,
        };
        let binding = Binding {
            id: "body".into(),
            role: "body".into(),
            object: "robot".into(),
            evidence_source: "sim".into(),
            generation: 1,
            scope_version: 1,
        };
        let entry = Entry {
            verified: VerifiedEntry {
                entry: Some(SkillEntry {
                    id: "walk".into(),
                    operating_scope: WALK_PLAN_SCOPE.into(),
                    ..SkillEntry::default()
                }),
                ..VerifiedEntry::default()
            },
            contract: SkillContract {
                id: "walk".into(),
                target_type: Some(target_type),
                max_runtime_ms: 1_000,
                ..SkillContract::default()
            },
            module: (),
            bindings: BTreeMap::from([(binding.id.clone(), binding)]),
            motion_purpose: Some(MotionPurpose::BoundedSimulationExecution),
            test_evidence_sha256: vec![0; 32],
        };
        let catalog = Catalog {
            reference: ReleaseRef::default(),
            format: LibraryFormat::EntryMetadata,
            entries: BTreeMap::from([("walk".into(), entry)]),
        };
        let control = RobotControl {
            bindings: BTreeMap::from([(
                "body".into(),
                ControlBinding {
                    run_binding: "body".into(),
                    mode: "bipedal_walk".into(),
                    resources: vec!["hip".into()],
                },
            )]),
            readback: DeviceReadbackLimits {
                concurrency: NonZeroUsize::new(1).unwrap(),
                reply_reserve_ms: NonZeroU64::new(100).unwrap(),
            },
            connect: Box::new(|_| Err(std::io::Error::other("unused"))),
        };
        let limits = test_limits();
        let make_method = || {
            vec![TaskMethod {
                method_id: "bipedal.walk".into(),
                version: "1".into(),
                steps: vec![MethodStep {
                    entry_id: "walk".into(),
                    binding_id: "body".into(),
                    allowed_targets: vec![Value {
                        scalar: Some(Scalar::Boolean(true)),
                    }],
                    previous_result: None,
                }],
                decision: None,
                manual_authorization_ms: NonZeroU64::new(5_000),
            }]
        };

        assert!(
            validate_methods(make_method(), &catalog, &limits, Some(&control), false).is_err(),
            "non-simulation runtime must reject BoundedSimulationExecution manual motion"
        );
        assert!(
            validate_methods(make_method(), &catalog, &limits, Some(&control), true).is_ok(),
            "bounded simulation runtime must accept BoundedSimulationExecution manual motion"
        );
    }
}
