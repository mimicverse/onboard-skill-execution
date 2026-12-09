// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use onboard_skill_execution_sdk::library::{
    LibraryRelease, POSTURE_TRANSITION_SCOPE, WALK_PLAN_SCOPE,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    num::NonZeroU64,
};

use super::{Motion, Request, approval::invalid};

#[derive(Deserialize)]
pub(super) struct TaskMethod {
    method_id: String,
    version: String,
    decision: Option<serde::de::IgnoredAny>,
    #[serde(
        rename = "locomotion_session",
        default,
        deserialize_with = "reject_locomotion_session"
    )]
    _removed_group: (),
    manual_authorization_ms: Option<NonZeroU64>,
    steps: Vec<TaskStep>,
}

#[derive(Deserialize)]
pub(super) struct TaskStep {
    pub(super) entry_id: String,
    pub(super) entry_sha256: Option<String>,
    pub(super) contract: Option<ReportedContract>,
    binding_id: String,
    pub(super) allowed_targets: Option<Vec<serde_json::Value>>,
    previous_result: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
pub(super) struct ReportedContract {
    pub(super) id: String,
    pub(super) version: String,
    pub(super) sha256: String,
}

pub(super) struct SelectedMotion<'a> {
    pub motion: &'a Motion,
    pub step: &'a TaskStep,
    pub manual: bool,
}

pub(super) fn select_motions<'a>(
    request: &'a Request,
    library: &LibraryRelease,
) -> io::Result<Vec<SelectedMotion<'a>>> {
    let mut methods = BTreeMap::new();
    for method in &request.task_methods {
        let key = (method.method_id.as_str(), method.version.as_str());
        if methods.insert(key, method).is_some() {
            return Err(invalid("Motion qualification has an ambiguous task method"));
        }
    }
    let mut selected = Vec::with_capacity(request.motions.len());
    let mut entries = BTreeSet::new();
    let mut binding_modes = BTreeMap::new();
    for motion in &request.motions {
        let selection = &motion.selection;
        let key = (
            selection.method_id.as_str(),
            selection.method_version.as_str(),
        );
        let method = methods.remove(&key).ok_or_else(|| {
            invalid("Motion qualification requires one installed task method per selection")
        })?;
        let [step] = method.steps.as_slice() else {
            return Err(invalid("An approved motion method requires one fixed step"));
        };
        if method.method_id.is_empty()
            || method.version.is_empty()
            || method.decision.is_some()
            || step.previous_result.is_some()
            || step.entry_id.is_empty()
            || !entries.insert(step.entry_id.as_str())
            || step.binding_id.is_empty()
            || step.binding_id != selection.binding_id
        {
            return Err(invalid(format!(
                "Task method {} version {} is not uniquely approved for its motion entry and binding",
                method.method_id, method.version
            )));
        }
        let mode = selection.control.mode.as_str();
        if mode.is_empty()
            || binding_modes
                .insert(step.binding_id.as_str(), mode)
                .is_some_and(|prior| prior != mode)
        {
            return Err(invalid(
                "A selected motion binding requires one Control mode",
            ));
        }
        selected.push(SelectedMotion {
            motion,
            step,
            manual: method.manual_authorization_ms.is_some(),
        });
    }
    let motion_entries: BTreeSet<_> = library
        .entries
        .iter()
        .filter_map(|verified| verified.entry.as_ref())
        .filter(|entry| {
            matches!(
                entry.operating_scope.as_str(),
                POSTURE_TRANSITION_SCOPE | WALK_PLAN_SCOPE
            )
        })
        .map(|entry| entry.id.as_str())
        .collect();
    if methods.values().any(|method| {
        method.manual_authorization_ms.is_some()
            || method
                .steps
                .iter()
                .any(|step| motion_entries.contains(step.entry_id.as_str()))
    }) {
        return Err(invalid(
            "Motion qualification is missing an installed task method",
        ));
    }
    Ok(selected)
}

fn reject_locomotion_session<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(serde::de::Error::custom(
        "Grouped locomotion methods are not supported",
    ))
}
