// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::path::{Path, PathBuf};

use onboard_skill_execution_sdk::identity::TypeRef;
use onboard_skill_execution_sdk::library::{EntryMetadata, MotionPurpose, SkillEntry};
use serde_json::{Value, json};

use super::{ConfiguredSource, ManagedValue, PreparedProfile, Sources};
use crate::catalog::{Entry, EntrySelection, format_digest};
use crate::{Error, Result, TaskMethod};

pub(super) struct ReportAssets {
    artifact: PathBuf,
    report: PathBuf,
}

impl From<&EntrySelection> for ReportAssets {
    fn from(selection: &EntrySelection) -> Self {
        Self {
            artifact: selection.artifact_path.clone(),
            report: selection.verification_path.clone(),
        }
    }
}

impl PreparedProfile<ReportAssets> {
    fn reported_asset<'a>(&self, path: &'a Path) -> Result<&'a str> {
        path.strip_prefix(&self.installation_root)
            .unwrap_or(path)
            .to_str()
            .ok_or_else(|| Error::config("a report asset path must be representable in JSON"))
    }

    pub(super) fn skill_catalog(&self, library_sha256: &str) -> Result<Value> {
        let runtime = &self.runtime;
        let reference = &runtime.catalog.reference;
        let entries = runtime
            .catalog
            .entries
            .values()
            .map(|entry| self.catalog_entry(entry))
            .collect::<Result<Vec<_>>>()?;
        let task_methods = runtime
            .task_methods
            .values()
            .map(|method| self.method(method, false))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({
            "schema_version": 1,
            "library_format_version": runtime.catalog.format as u32,
            "library": {
                "publisher": reference.publisher,
                "library": reference.library,
                "version": reference.version,
                "sha256": library_sha256,
                "path": self.reported_asset(&self.library_manifest)?,
            },
            "entries": entries,
            "task_methods": task_methods,
        }))
    }

    fn catalog_entry(&self, entry: &Entry<ReportAssets>) -> Result<Value> {
        let skill = entry.verified.entry.as_ref().ok_or(Error::CorruptStore)?;
        let bindings: Vec<_> = entry
            .bindings
            .values()
            .map(|binding| {
                let dispatch = self
                    .runtime
                    .robot_control
                    .as_ref()
                    .and_then(|control| control.bindings.get(&binding.id))
                    .filter(|_| entry.uses_robot_control());
                json!({
                    "binding_id": binding.id,
                    "generation": binding.generation,
                    "role": binding.role,
                    "object": binding.object,
                    "evidence_source": binding.evidence_source,
                    "scope_version": binding.scope_version,
                    "dispatch": dispatch,
                })
            })
            .collect();
        Ok(json!({
            "entry_id": skill.id,
            "entry_sha256": format_digest(&entry.verified.entry_sha256),
            "contract": contract_description(entry, skill),
            "operating_scope": skill.operating_scope,
            "wasm": {
                "path": self.reported_asset(&entry.module.artifact)?,
                "sha256": format_digest(&skill.artifact_sha256),
                "load_abi": skill.load_abi,
                "target_abi": skill.target_abi,
            },
            "verification": {
                "path": self.reported_asset(&entry.module.report)?,
                "sha256": format_digest(&entry.verified.verification_report_sha256),
                "scope": skill.operating_scope,
                "test_evidence_sha256": format_digest(&entry.test_evidence_sha256),
                "motion_purpose": entry.motion_purpose.map(motion_purpose),
            },
            "bindings": bindings,
            "metadata": skill.metadata.as_ref().map(metadata),
            "uses_robot_control": entry.uses_robot_control(),
            "uses_motion": entry.uses_motion(),
            "direct_contract": entry.admits_direct_contract(&entry.contract.id),
            "execution_allowed": entry.allows_execution(self.runtime.bounded_simulation),
        }))
    }

    pub(super) fn motion_qualification(&self, library_sha256: &str) -> Result<Value> {
        let Sources::Configured(sources) = &self.sources else {
            return Err(Error::config(
                "motion qualification requires configured observations",
            ));
        };
        let runtime = &self.runtime;
        let catalog = &runtime.catalog.entries;
        let entries = catalog
            .iter()
            .filter(|(_, entry)| entry.uses_motion())
            .map(|(id, entry)| {
                let control = runtime
                    .robot_control
                    .as_ref()
                    .expect("validated motion control");
                let bindings = entry
                    .bindings
                    .values()
                    .map(|binding| {
                        let Some(ConfiguredSource::Motion(source)) =
                            sources.get(&binding.evidence_source)
                        else {
                            return Err(Error::config(
                                "missing installed motion observation basis",
                            ));
                        };
                        let basis = source.basis();
                        Ok(json!({
                            "binding_id": binding.id,
                            "evidence_source": binding.evidence_source,
                            "dispatch": control.bindings[&binding.id],
                            "motion_basis": {
                                "machine": basis.machine,
                                "reference_frame": basis.reference_frame,
                                "reference_point": basis.reference_point,
                                "calibration_version": basis.calibration_version,
                                "calibration_sha256": format_digest(&basis.calibration_sha256),
                            },
                        }))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!({
                    "id": id,
                    "report": self.reported_asset(&entry.module.report)?,
                    "bindings": bindings,
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        let task_methods = runtime
            .task_methods
            .values()
            .filter(|method| {
                method
                    .steps
                    .iter()
                    .any(|step| catalog[&step.entry_id].uses_motion())
            })
            .map(|method| self.method(method, true))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({
            "library": self.reported_asset(&self.library_manifest)?,
            "library_sha256": library_sha256,
            "entries": entries,
            "task_methods": task_methods,
        }))
    }

    fn method(&self, method: &TaskMethod, motion_qualification: bool) -> Result<Value> {
        let catalog = &self.runtime.catalog.entries;
        let steps = method
            .steps
            .iter()
            .map(|step| {
                let entry = &catalog[&step.entry_id];
                let skill = entry.verified.entry.as_ref().ok_or(Error::CorruptStore)?;
                let allowed_targets = step
                    .allowed_targets
                    .iter()
                    .map(|value| {
                        value
                            .scalar
                            .map(ManagedValue::from)
                            .ok_or(Error::CorruptStore)
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!({
                    "entry_id": step.entry_id,
                    "entry_sha256": format_digest(&entry.verified.entry_sha256),
                    "binding_id": step.binding_id,
                    "allowed_targets": allowed_targets,
                    "previous_result": step.previous_result,
                    "contract": contract_description(entry, skill),
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut report = json!({
            "method_id": method.method_id,
            "version": method.version,
            "decision": method.decision.as_ref().map(|_| true),
            "steps": steps,
        });
        let mut operations = vec!["start", "cancel"];
        if let Some(authority) = method.manual_authorization_ms {
            let transition = catalog[&method.steps[0].entry_id].is_transition();
            report["manual_authorization_ms"] = json!(authority);
            report["manual_motion"] = json!(if transition { "transition" } else { "walk" });
            if !transition {
                operations.extend(["update_target", "stop"]);
            }
        }
        if !motion_qualification {
            report["operations"] = json!(operations);
            report["execution_allowed"] = json!(method.steps.iter().all(|step| {
                catalog[&step.entry_id].allows_execution(self.runtime.bounded_simulation)
            }));
        }
        Ok(report)
    }
}

fn contract_description(entry: &Entry<ReportAssets>, skill: &SkillEntry) -> Value {
    let contract = &entry.contract;
    let results: Vec<_> = contract
        .results
        .iter()
        .map(|slot| {
            json!({
                "id": slot.id,
                "value_type": slot.value_type.as_ref().map(value_type),
                "effect": slot.effect,
            })
        })
        .collect();
    json!({
        "id": contract.id,
        "version": contract.version,
        "sha256": format_digest(&skill.contract_sha256),
        "role": contract.role,
        "applicable_scenario": contract.applicable_scenario,
        "predispatch_information": contract.predispatch_information,
        "exit_condition": contract.exit_condition,
        "target_type": contract.target_type.as_ref().map(value_type),
        "observation_type": contract.observation_type.as_ref().map(value_type),
        "results": results,
        "max_sample_age_ms": contract.max_sample_age_ms,
        "max_runtime_ms": contract.max_runtime_ms,
    })
}

fn value_type(value: &TypeRef) -> Value {
    json!({
        "name": value.name,
        "version": value.version,
        "unit": value.unit,
        "reference_frame": value.reference_frame,
        "encoding": value.encoding,
    })
}

fn metadata(metadata: &EntryMetadata) -> Value {
    let materials: Vec<_> = metadata
        .materials
        .iter()
        .map(|material| {
            json!({
                "role": material.role,
                "media_type": material.media_type,
                "sha256": format_digest(&material.sha256),
                "size_bytes": material.size_bytes,
            })
        })
        .collect();
    let warnings: Vec<_> = metadata
        .required_warnings
        .iter()
        .map(|warning| {
            json!({
                "id": warning.id,
                "text": warning.text,
            })
        })
        .collect();
    json!({
        "display_name": metadata.display_name,
        "description": metadata.description,
        "maturity": metadata.maturity,
        "materials": materials,
        "required_warnings": warnings,
    })
}

fn motion_purpose(purpose: MotionPurpose) -> &'static str {
    match purpose {
        MotionPurpose::ColdValidation => "cold_validation",
        MotionPurpose::BoundedSimulationExecution => "bounded_simulation_execution",
        MotionPurpose::QualifiedEffect => "qualified_effect",
    }
}
