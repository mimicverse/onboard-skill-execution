// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use onboard_skill_execution_sdk::execution::{ExecutionUpdate, Revise};
use onboard_skill_execution_sdk::identity::{OperationKind, ReleaseRef, RequestId};
use onboard_skill_execution_sdk::skill::{EvidenceRef, Observation, Value};
use onboard_skill_execution_sdk::wire::Outcome;
use prost::Message;
use rusqlite::{Connection, Transaction};

use crate::catalog::digest;
use crate::{Error, Result, Runtime, S2DecisionPort, store};

/// Fixed input to the local decision provider bound by the assembly.
pub struct ChoiceSnapshot {
    pub task_id: u64,
    pub task_revision: u64,
    pub execution_id: u64,
    pub execution_revision: u64,
    pub choice_id: u64,
    pub release: ReleaseRef,
    pub principal: String,
    pub object: String,
    pub entry: String,
    pub prompt: String,
    pub observed: Observation,
    pub candidates: Vec<Value>,
    pub preferred: Value,
    pub deadline_ms: u64,
}

/// A selection refers back to the supplied candidate list and observation.
pub struct LocalSelection {
    pub candidate_index: usize,
    pub evidence: EvidenceRef,
}

pub(crate) enum DecisionReply {
    Selected(LocalSelection),
    Clarification,
}

pub trait LocalDecisionPort: Send + Sync {
    /// Evaluates a frozen snapshot and returns within its boot-clock deadline.
    fn evaluate(&self, snapshot: &ChoiceSnapshot) -> Option<LocalSelection>;
}

/// Decision source bound by the assembly for an executor-driven method.
#[derive(Clone)]
pub enum DecisionProvider {
    Local(Arc<dyn LocalDecisionPort>),
    S2(Arc<S2DecisionPort>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecisionKind {
    Local,
    S2,
}

impl DecisionProvider {
    pub(crate) fn kind(&self) -> DecisionKind {
        match self {
            Self::Local(_) => DecisionKind::Local,
            Self::S2(_) => DecisionKind::S2,
        }
    }
}

/// Selects only the method's fixed preference from the supplied options.
pub struct SelectPreferred;

impl LocalDecisionPort for SelectPreferred {
    fn evaluate(&self, snapshot: &ChoiceSnapshot) -> Option<LocalSelection> {
        Some(LocalSelection {
            candidate_index: snapshot
                .candidates
                .iter()
                .position(|value| value == &snapshot.preferred)?,
            evidence: snapshot.observed.reference.clone()?,
        })
    }
}

struct DecisionWork {
    snapshot: ChoiceSnapshot,
    provider: DecisionProvider,
}

impl Runtime {
    pub(crate) fn run_decisions(&self, kind: DecisionKind) -> Result<()> {
        let mut attempted = BTreeMap::new();
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        while !self.stopping.load(Ordering::Acquire) {
            if !store::admissions_open(&guard.connection)? {
                break;
            }
            let now = crate::now_ms();
            let Some(work) = self.next_decision(&guard.connection, &mut attempted, kind, now)?
            else {
                guard = self.changed.wait(guard).map_err(|_| Error::Poisoned)?;
                continue;
            };
            drop(guard);
            let result = match &work.provider {
                DecisionProvider::Local(provider) => provider
                    .evaluate(&work.snapshot)
                    .map(DecisionReply::Selected),
                DecisionProvider::S2(provider) => self.evaluate_s2(provider, &work.snapshot)?,
            };
            guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            if self.stopping.load(Ordering::Acquire) || !store::admissions_open(&guard.connection)?
            {
                break;
            }
            self.deadline_transaction(&mut guard, |tx, now| {
                if store::admissions_open(tx)? {
                    self.apply_decision(tx, work, result, now)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn evaluate_s2(
        &self,
        provider: &S2DecisionPort,
        snapshot: &ChoiceSnapshot,
    ) -> Result<Option<DecisionReply>> {
        if !self.s2_evidence_current(snapshot, crate::now_ms()) {
            return Ok(None);
        }
        let scope = store::DecisionScope {
            task_id: snapshot.task_id,
            task_revision: snapshot.task_revision,
            execution_id: snapshot.execution_id,
            execution_revision: snapshot.execution_revision,
            choice_id: snapshot.choice_id,
        };
        let Ok(stream) = provider.connect() else {
            return Ok(None);
        };
        {
            let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
            if self.stopping.load(Ordering::Acquire)
                || !store::admissions_open(&guard.connection)?
                || !guard.decision_is_current(scope, crate::now_ms())?
            {
                return Ok(None);
            }
            guard.live.active_decision = Some((scope, stream.try_clone()?));
        }
        let mut authorization_error = None;
        let outcome = provider.evaluate(stream, snapshot, || {
            let current = self
                .store
                .lock()
                .map_err(|_| Error::Poisoned)
                .and_then(|guard| {
                    if guard.live.active_decision.is_none() {
                        return Ok(false);
                    }
                    guard.decision_is_current(scope, crate::now_ms())
                });
            match current {
                Ok(allowed) => allowed && self.s2_evidence_current(snapshot, crate::now_ms()),
                Err(error) => {
                    authorization_error = Some(error);
                    false
                }
            }
        });
        self.store
            .lock()
            .map_err(|_| Error::Poisoned)?
            .revoke_decision();
        if let Some(error) = authorization_error {
            return Err(error);
        }
        Ok(outcome.ok().flatten())
    }

    fn next_decision(
        &self,
        connection: &Connection,
        attempted: &mut BTreeMap<u64, (u64, u64)>,
        kind: DecisionKind,
        now: u64,
    ) -> Result<Option<DecisionWork>> {
        let choices = store::executor_choices(connection, &self.executor_principal)?;
        attempted.retain(|task_id, _| choices.iter().any(|(id, _, _)| id == task_id));
        for (task_id, owner, execution_id) in choices {
            let Some(access) = self
                .principals
                .values()
                .find(|access| access.principal == owner)
            else {
                continue;
            };
            let Some(task) = self.task_for(connection, task_id, access)? else {
                continue;
            };
            let Some((step, preferred)) = self.planned_step(&task) else {
                continue;
            };
            let Some(provider) = self
                .method(&task.submitted)
                .and_then(|method| method.decision.as_ref())
                .filter(|provider| provider.kind() == kind)
            else {
                continue;
            };
            let Some(record) = store::execution(connection, execution_id, &owner)? else {
                continue;
            };
            let Some(event) = record.choice else {
                continue;
            };
            let identity = (task.receipt.revision, event.id);
            if attempted.get(&task_id) == Some(&identity) {
                continue;
            }
            attempted.insert(task_id, identity);
            let (Some(contract), Some(observed), Some(receipt)) =
                (event.contract, event.observation, record.receipt)
            else {
                return Err(Error::CorruptStore);
            };
            let (Some(evidence), Some(binding)) = (observed.reference.as_ref(), receipt.binding)
            else {
                return Err(Error::CorruptStore);
            };
            let Some(entry) = self.catalog.entries.get(&step.entry_id) else {
                continue;
            };
            if event.responder != self.executor_principal
                || !self.discloses(access, &task)
                || receipt.entry_id != step.entry_id
                || entry.bindings.get(&step.binding_id) != Some(&binding)
                || !self.allows_execution(entry)
                || !access.bindings.contains(&binding.id)
                || !self.decision_evidence_valid(evidence, event.deadline_ms, now)
                || evidence.binding.as_ref() != Some(&binding)
            {
                continue;
            }
            let candidates: Vec<_> = contract
                .options
                .into_iter()
                .filter(|target| step.allowed_targets.contains(target))
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let preferred = preferred.clone();
            return Ok(Some(DecisionWork {
                provider: provider.clone(),
                snapshot: ChoiceSnapshot {
                    task_id,
                    task_revision: task.receipt.revision,
                    execution_id,
                    execution_revision: record.revision,
                    choice_id: event.id,
                    release: task.receipt.release.ok_or(Error::CorruptStore)?,
                    principal: owner,
                    object: binding.object,
                    entry: receipt.entry_id,
                    prompt: contract.prompt,
                    observed,
                    candidates,
                    preferred,
                    deadline_ms: event.deadline_ms,
                },
            }));
        }
        Ok(None)
    }

    fn decision_evidence_valid(&self, evidence: &EvidenceRef, deadline: u64, now: u64) -> bool {
        evidence.clock_epoch == self.clock_epoch
            && evidence.sampled_at_ms <= now
            && now < deadline.min(evidence.valid_until_ms)
    }

    fn s2_evidence_current(&self, snapshot: &ChoiceSnapshot, now: u64) -> bool {
        snapshot
            .observed
            .reference
            .as_ref()
            .is_some_and(|evidence| {
                self.decision_evidence_valid(evidence, snapshot.deadline_ms, now)
                    && evidence
                        .binding
                        .as_ref()
                        .and_then(|binding| self.sources.get(&binding.evidence_source))
                        .is_some_and(|source| source.evidence_current(evidence))
            })
    }

    fn apply_decision(
        &self,
        tx: &Transaction<'_>,
        work: DecisionWork,
        decision: Option<DecisionReply>,
        now: u64,
    ) -> Result<()> {
        let snapshot = work.snapshot;
        let Some(access) = self
            .principals
            .values()
            .find(|access| access.principal == snapshot.principal)
        else {
            return Ok(());
        };
        let Some(task) = self.task_for(tx, snapshot.task_id, access)? else {
            return Ok(());
        };
        let Some(record) = store::execution(tx, snapshot.execution_id, &snapshot.principal)? else {
            return Ok(());
        };
        let Some(event) = record.choice.as_ref() else {
            return Ok(());
        };
        if task.receipt.revision != snapshot.task_revision
            || task.receipt.release.as_ref() != Some(&snapshot.release)
            || record.revision != snapshot.execution_revision
            || event.id != snapshot.choice_id
            || !self.discloses(access, &task)
        {
            return Ok(());
        }
        let Some(evidence) = event
            .observation
            .as_ref()
            .and_then(|sample| sample.reference.as_ref())
        else {
            return Ok(());
        };
        let valid = if work.provider.kind() == DecisionKind::S2 {
            self.s2_evidence_current(&snapshot, now)
        } else {
            self.decision_evidence_valid(evidence, event.deadline_ms, now)
        };
        if !valid {
            return Ok(());
        }
        let selection = match decision {
            Some(DecisionReply::Selected(selection)) => selection,
            Some(DecisionReply::Clarification) => {
                store::task_decision_note(
                    tx,
                    snapshot.task_id,
                    "the S2 host requested clarification",
                )?;
                return Ok(());
            }
            None => return Ok(()),
        };
        let Some(target) = snapshot.candidates.get(selection.candidate_index) else {
            return Ok(());
        };
        if evidence != &selection.evidence {
            return Ok(());
        }
        let window = store::bound_window(&task.receipt)?;
        let id = RequestId {
            principal: self.executor_principal.clone(),
            operation_id: format!("choice:{}", event.id),
            kind: OperationKind::Revise as i32,
            window: Some(window),
        };
        let receipt = record.receipt.as_ref().ok_or(Error::CorruptStore)?;
        let update = ExecutionUpdate {
            execution_id: snapshot.execution_id,
            task_revision: snapshot.task_revision,
            expected_revision: snapshot.execution_revision,
            binding: receipt.binding.clone(),
            target: Some(target.clone()),
            deadline_ms: record.deadline_ms,
            event_id: Some(event.id),
        };
        let outcome = self.admit_revision(tx, &task, &record, &update, &id, now)?;
        if matches!(outcome, Outcome::RevisionReceipt(_)) {
            let request = Revise {
                request_id: Some(id.clone()),
                update: Some(update),
            };
            store::remember(tx, &id, Some(&digest(&request.encode_to_vec())), &outcome)?;
        }
        Ok(())
    }
}
