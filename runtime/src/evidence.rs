// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use onboard_skill_execution_sdk::execution::{ExecutionReport, InputEvidence};
use onboard_skill_execution_sdk::identity::{Binding, TypeRef};
use onboard_skill_execution_sdk::skill::{EffectStatus, Observation, ProgramDisposition};
use rusqlite::Connection;

use crate::catalog::matches_type;
use crate::{Result, Runtime, store};

impl Runtime {
    pub(crate) fn planned_evidence(
        &self,
        connection: &Connection,
        task: &store::Task,
        slot: &str,
        now: u64,
    ) -> Result<Option<InputEvidence>> {
        let Some((step, _)) = self.planned_step(task) else {
            return Ok(None);
        };
        let Some(previous_step) = task.next_step.checked_sub(1) else {
            return Ok(None);
        };
        let Some((report, recorded)) =
            store::preceding_report(connection, task.receipt.task_id, previous_step)?
        else {
            return Ok(None);
        };
        let entry = &self.catalog.entries[&step.entry_id];
        let binding = &entry.bindings[&step.binding_id];
        let Some(observation) = established_observation(
            recorded,
            slot,
            binding,
            entry.contract.observation_type.as_ref(),
            &self.clock_epoch,
        ) else {
            return Ok(None);
        };
        Ok(observation
            .reference
            .filter(|sample| {
                crate::execution::valid_time(sample, now, entry.contract.max_sample_age_ms)
            })
            .map(|sample| InputEvidence {
                report: Some(report),
                slot: slot.to_owned(),
                sample: Some(sample),
            }))
    }

    pub(crate) fn load_input_evidence(
        &self,
        work: &store::Work,
        input: &InputEvidence,
        binding: &Binding,
        value_type: Option<&TypeRef>,
    ) -> std::result::Result<Observation, String> {
        let lookup = input
            .report
            .as_ref()
            .ok_or("previous report reference is absent")?;
        let guard = self
            .store
            .lock()
            .map_err(|_| crate::Error::Poisoned.to_string())?;
        let report = store::revision_report(
            &guard.connection,
            lookup.execution_id,
            lookup.revision,
            &work.owner,
        )
        .map_err(|error| error.to_string())?
        .ok_or("the fixed previous report is absent")?;
        drop(guard);
        established_observation(report, &input.slot, binding, value_type, &self.clock_epoch)
            .filter(|observation| observation.reference == input.sample)
            .ok_or_else(|| {
                "the fixed previous report does not establish the expected observation".to_owned()
            })
    }
}

fn established_observation(
    report: ExecutionReport,
    slot: &str,
    binding: &Binding,
    value_type: Option<&TypeRef>,
    epoch: &str,
) -> Option<Observation> {
    if report.sealed_at_ms == 0 || report.clock_epoch != epoch {
        return None;
    }
    let sample = report.observation?.reference?;
    if sample.binding.as_ref() != Some(binding) || sample.clock_epoch != epoch {
        return None;
    }
    let program = report.program?;
    if program.disposition() != ProgramDisposition::Completed {
        return None;
    }
    let result = program.facts.into_iter().find(|fact| fact.slot == slot)?;
    let verdict = report
        .effects?
        .verdicts
        .into_iter()
        .find(|verdict| verdict.slot == slot)?;
    (verdict.status() == EffectStatus::Established
        && verdict.evidence.contains(&sample)
        && result.value_type.as_ref() == value_type
        && matches_type(result.value.as_ref(), value_type)
        && result.evidence.contains(&sample))
    .then_some(Observation {
        reference: Some(sample),
        value_type: result.value_type,
        value: result.value,
    })
}
