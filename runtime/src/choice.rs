// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use onboard_skill_execution_sdk::execution::{
    ChoiceEvent, ExecutionRecord, ExecutionState, ExecutionUpdate, Revise, RevisionReceipt,
};
use onboard_skill_execution_sdk::identity::{OperationKind, RequestId};
use onboard_skill_execution_sdk::library::{ChoiceAuthority, ChoiceContract};
use onboard_skill_execution_sdk::skill::Observation;
use onboard_skill_execution_sdk::task::TaskState;
use onboard_skill_execution_sdk::wire::{FailureCode, Outcome};
use prost::Message;
use rusqlite::Transaction;

use crate::admission::{checked_identity, failure, undisclosed};
use crate::catalog::digest;
use crate::{Access, Error, Result, Runtime, store};

impl Runtime {
    pub(crate) fn build_choice(
        &self,
        work: &store::Work,
        spec: ChoiceContract,
        observation: Observation,
        max_sample_age_ms: u64,
        exit_budget_ms: u64,
    ) -> std::result::Result<ChoiceEvent, String> {
        let evidence = observation
            .reference
            .as_ref()
            .ok_or("the choice needs observation evidence")?;
        let deadline_ms = evidence
            .valid_until_ms
            .min(evidence.sampled_at_ms.saturating_add(max_sample_age_ms))
            .min(work.deadline_ms.saturating_sub(exit_budget_ms));
        if deadline_ms.saturating_sub(crate::now_ms()) < spec.minimum_decision_ms {
            return Err(
                "the observation and execution deadline do not leave the required choice budget"
                    .into(),
            );
        }
        Ok(ChoiceEvent {
            id: 0,
            execution_id: work.receipt.execution_id,
            revision: work.revision,
            deadline_ms,
            responder: match spec.authority() {
                ChoiceAuthority::Delegator => work.owner.clone(),
                ChoiceAuthority::Advancer => work.driver.clone(),
                ChoiceAuthority::Unspecified => {
                    return Err("the choice has no designated responder".into());
                }
            },
            contract: Some(spec),
            observation: Some(observation),
        })
    }

    pub(crate) fn revise(
        &self,
        tx: &Transaction<'_>,
        access: &Access,
        request: Revise,
        kind: OperationKind,
        generation: u64,
        now: u64,
    ) -> Result<Outcome> {
        let Ok((id, window)) = checked_identity(request.request_id.as_ref(), access, kind) else {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "invalid execution revision identity",
            ));
        };
        let Some(task) = self.visible_task(tx, window.task_id, access)? else {
            return Ok(undisclosed());
        };
        if &store::bound_window(&task.receipt)? != window {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "the revision window does not match the task",
            ));
        }
        let hash = digest(&request.encode_to_vec());
        if let Some(prior) = self.resolve(tx, access, id, generation, now, Some(&hash))? {
            if let Outcome::RevisionReceipt(receipt) = &prior
                && !store::execution_status(tx, receipt.execution_id, &access.principal)?
                    .is_some_and(|(_, binding)| access.bindings.contains(&binding))
            {
                return Ok(undisclosed());
            }
            return Ok(prior);
        }
        let record = match request.update.as_ref() {
            Some(update) if update.execution_id <= i64::MAX as u64 => {
                store::execution(tx, update.execution_id, &access.principal)?
            }
            _ => None,
        };
        let outcome = match (request.update.as_ref(), record.as_ref()) {
            (Some(update), Some(record)) => {
                let receipt = record.receipt.as_ref().ok_or(Error::CorruptStore)?;
                if receipt.task_id != task.receipt.task_id
                    || !receipt
                        .binding
                        .as_ref()
                        .is_some_and(|binding| access.bindings.contains(&binding.id))
                {
                    undisclosed()
                } else {
                    self.admit_revision(tx, &task, record, update, id, now)?
                }
            }
            (None, _) => failure(
                FailureCode::InvalidRequest,
                "the execution update is missing",
            ),
            _ => undisclosed(),
        };
        store::remember(tx, id, Some(&hash), &outcome)?;
        Ok(outcome)
    }

    pub(crate) fn admit_revision(
        &self,
        tx: &Transaction<'_>,
        task: &store::Task,
        record: &ExecutionRecord,
        update: &ExecutionUpdate,
        id: &RequestId,
        now: u64,
    ) -> Result<Outcome> {
        let receipt = record.receipt.as_ref().ok_or(Error::CorruptStore)?;
        if matches!(
            record.state(),
            ExecutionState::Cancelled | ExecutionState::Cancelling
        ) {
            return Ok(failure(
                FailureCode::Cancelled,
                "execution cancellation has closed revisions",
            ));
        }
        if task.state != TaskState::Active || task.current_execution != Some(receipt.execution_id) {
            return Ok(failure(
                FailureCode::TaskClosed,
                "the task has closed dispatch for this execution",
            ));
        }
        if self
            .method(&task.submitted)
            .is_some_and(crate::TaskMethod::owns_locomotion)
        {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "manual Walk commands cannot be revised",
            ));
        }
        if update.task_revision != task.receipt.revision
            || update.expected_revision != record.revision
        {
            return Ok(failure(
                FailureCode::Conflict,
                "the expected task or execution revision does not match",
            ));
        }
        if receipt.release != task.receipt.release
            || receipt.release.as_ref() != Some(&self.catalog.reference)
        {
            return Ok(failure(
                FailureCode::ReleaseMismatch,
                "the original skill release is unavailable",
            ));
        }
        let entry = self
            .catalog
            .entries
            .get(&receipt.entry_id)
            .ok_or(Error::CorruptStore)?;
        let binding = receipt.binding.as_ref().ok_or(Error::CorruptStore)?;
        if update.binding.as_ref() != Some(binding)
            || entry.bindings.get(&binding.id) != Some(binding)
        {
            return Ok(failure(
                FailureCode::BindingMismatch,
                "the expected run binding does not match",
            ));
        }
        let target = match entry.validate_target(update.target.as_ref()) {
            Ok(target) => target,
            Err(reason) => return Ok(failure(FailureCode::InvalidRequest, reason)),
        };
        if self
            .planned_step(task)
            .is_some_and(|(step, _)| !step.allowed_targets.contains(target))
        {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "the revised target is outside the qualified task scope",
            ));
        }
        if update.deadline_ms > record.deadline_ms
            || update.deadline_ms.saturating_sub(now) < entry.contract.max_runtime_ms
        {
            return Ok(failure(
                FailureCode::InvalidRequest,
                "the revised deadline exceeds the execution window or leaves insufficient time",
            ));
        }
        if let Some(event) = &record.choice {
            let contract = event.contract.as_ref().ok_or(Error::CorruptStore)?;
            let kind = match contract.authority() {
                ChoiceAuthority::Delegator => OperationKind::AnswerTaskChoice,
                ChoiceAuthority::Advancer => OperationKind::Revise,
                ChoiceAuthority::Unspecified => return Err(Error::CorruptStore),
            };
            if id.kind() != kind || event.responder != id.principal {
                return Ok(failure(
                    FailureCode::Forbidden,
                    "the choice requires its designated responder and operation",
                ));
            }
            if update.event_id != Some(event.id)
                || now >= event.deadline_ms
                || !contract.options.contains(target)
            {
                return Ok(failure(
                    FailureCode::Conflict,
                    "the answer does not match the open choice event",
                ));
            }
        } else if update.event_id.is_some() || id.kind() == OperationKind::AnswerTaskChoice {
            return Ok(failure(
                FailureCode::Conflict,
                "the referenced choice is closed",
            ));
        } else if id.principal != task.receipt.driver {
            return Ok(failure(
                FailureCode::Forbidden,
                "the task has a different advancing principal",
            ));
        } else if !matches!(
            record.state(),
            ExecutionState::Admitted | ExecutionState::AwaitingEvidence
        ) {
            return Ok(failure(
                FailureCode::Conflict,
                "execution is not ready to revise",
            ));
        }
        let revision = record.revision.checked_add(1).ok_or(Error::CorruptStore)?;
        store::apply_revision(
            tx,
            receipt.execution_id,
            revision,
            update.deadline_ms,
            target,
            update.event_id,
        )?;
        Ok(Outcome::RevisionReceipt(RevisionReceipt {
            execution_id: receipt.execution_id,
            revision,
            consumed_event_id: update.event_id,
        }))
    }
}
