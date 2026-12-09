// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

mod approval;
pub use approval::RuntimeTarget;
use approval::{
    ApprovedEntry, Grid, MotionSelection, Qualification, approved_entry, invalid, load_library,
};

mod methods;
use methods::{SelectedMotion, TaskMethod, select_motions};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    library: PathBuf,
    library_sha256: String,
    motions: Vec<Motion>,
    task_methods: Vec<TaskMethod>,
    #[serde(default)]
    evidence_assets: Vec<EvidenceAsset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Motion {
    report: PathBuf,
    evidence: Option<PathBuf>,
    selection: MotionSelection,
    grid: Grid,
    receipt_capacity: NonZeroU64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceAsset {
    sha256: String,
    path: PathBuf,
}

#[derive(Serialize)]
struct CheckedMotion {
    bounded_motion: bool,
}

pub fn check(
    input: impl io::Read,
    output: impl io::Write,
    target: RuntimeTarget,
) -> io::Result<()> {
    let request: Request = serde_json::from_reader(input)?;
    let library = load_library(&request.library, &request.library_sha256)?;
    let format = library.checked_format().map_err(invalid)?;
    let mut bounded_motion = false;
    let mut has_standard_motion = false;
    for SelectedMotion {
        motion,
        step,
        manual,
    } in select_motions(&request, &library)?
    {
        if motion.selection.control.artifact.target != target
            || motion.selection.skill_runtime.target != target
        {
            return Err(invalid(format!(
                "Motion qualification for {}: installed artifacts differ from the Control target",
                motion.selection.method_id,
            )));
        }
        let targets = step.allowed_targets.as_deref();
        let approval = approved_entry(&library, format, step, &motion.report)?;
        let evidence = evidence_path(motion, &request.evidence_assets, &approval)?;
        let qualified = approval.qualify(
            &fs::read(evidence)?,
            &motion.selection,
            motion.grid,
            motion.receipt_capacity,
            manual,
        )?;
        if (manual || matches!(qualified, Qualification::BoundedSimulation(_)))
            && !matches!(targets, Some([target]) if approval.accepts_initial_target(target))
        {
            return Err(invalid(format!(
                "The installed motion method {} requires one approved initial target",
                motion.selection.method_id,
            )));
        }
        match qualified {
            Qualification::Standard => has_standard_motion = true,
            Qualification::BoundedSimulation(approval) => {
                if !matches!(targets, Some([target]) if *target == approval.target) {
                    return Err(invalid(format!(
                        "the installed bounded execution target for {} differs from the approval",
                        motion.selection.method_id,
                    )));
                }
                bounded_motion = true;
            }
        }
    }
    if bounded_motion && has_standard_motion {
        return Err(invalid(
            "bounded simulation requires bounded approval for every selected motion",
        ));
    }
    serde_json::to_writer(output, &CheckedMotion { bounded_motion })?;
    Ok(())
}

fn evidence_path<'a>(
    motion: &'a Motion,
    assets: &'a [EvidenceAsset],
    approval: &ApprovedEntry<'_>,
) -> io::Result<&'a Path> {
    if let Some(path) = &motion.evidence {
        return Ok(path);
    }
    let digest = approval.evidence_sha256();
    let mut matches = assets.iter().filter(|asset| asset.sha256 == digest);
    let asset = matches
        .next()
        .filter(|_| matches.next().is_none())
        .ok_or_else(|| {
            invalid(format!(
                "Motion method {:?} requires one approved evidence asset with SHA-256 {digest}",
                motion.selection.method_id,
            ))
        })?;
    Ok(&asset.path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use onboard_skill_execution_sdk::library::{
        EntryMaterial, EntryMetadata, LibraryRelease, MotionPurpose, SkillContract, SkillEntry,
        VerificationReport, VerifiedEntry, WALK_PLAN_SCOPE, WalkPlan,
    };
    use onboard_skill_execution_sdk::skill::WalkTarget;
    use prost::Message;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    fn hex_sha256(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn write_fixture(
        directory: &Path,
        target: &str,
        purpose: MotionPurpose,
        bounded_target: Option<Value>,
        manual_ms: Option<u64>,
        receipt_capacity: u64,
    ) -> Value {
        let model_digest = [0x11u8; 32];
        let manifest_digest = [0x22u8; 32];
        let target_vel = WalkTarget {
            forward_mm_per_s: 200,
            lateral_mm_per_s: 0,
            yaw_mrad_per_s: 0,
        };
        let contract = SkillContract {
            id: "bipedal.walk".into(),
            version: "1".into(),
            target_type: Some(WalkTarget::type_ref()),
            observation_type: None,
            results: vec![],
            role: "walk".into(),
            max_sample_age_ms: 100,
            max_runtime_ms: 5000,
            applicable_scenario: "flat".into(),
            predispatch_information: "ready".into(),
            exit_condition: "stopped".into(),
            choice: None,
            walk_plan: Some(WalkPlan {
                target: Some(target_vel),
                period_ms: 20,
                hold_slots: 5,
                walk_slots: 20,
                stop_slots: 5,
                settling_slots: 2,
            }),
        };
        let contract_sha = Sha256::digest(contract.encode_to_vec()).to_vec();
        let entry = SkillEntry {
            id: "walk-entry".into(),
            contract_id: contract.id.clone(),
            contract_sha256: contract_sha,
            artifact_sha256: vec![0x33; 32],
            load_abi: "onboard.skill.wasm.v1".into(),
            target_abi: "wasm32-unknown-unknown".into(),
            operating_scope: WALK_PLAN_SCOPE.into(),
            metadata: Some(EntryMetadata {
                display_name: "Bipedal Walk".into(),
                description: "Walk forward".into(),
                maturity: "qualified".into(),
                materials: vec![
                    EntryMaterial {
                        role: "control_model".into(),
                        media_type: "application/octet-stream".into(),
                        sha256: model_digest.to_vec(),
                        size_bytes: 128,
                    },
                    EntryMaterial {
                        role: "control_manifest".into(),
                        media_type: "application/json".into(),
                        sha256: manifest_digest.to_vec(),
                        size_bytes: 64,
                    },
                ],
                required_warnings: vec![],
            }),
        };
        let entry_sha = Sha256::digest(entry.encode_to_vec()).to_vec();
        let entry_sha_hex = hex_sha256(&entry.encode_to_vec());
        let selection = json!({
            "method_id": "bipedal.walk",
            "method_version": "1",
            "binding_id": "body",
            "control": {
                "artifact": {"target": target, "sha256": "a".repeat(64)},
                "motion_protection_sha256": "b".repeat(64),
                "mode": "bipedal_walk",
                "contract": "walk-v1",
                "model_sha256": hex_sha256(&[]).replace(&hex_sha256(&[]), &"11".repeat(32)),
                "manifest_sha256": "22".repeat(32),
            },
            "control_sdk": {"source_commit": "c".repeat(40), "sha256": "d".repeat(64)},
            "evidence_source": "mujoco-walk",
            "motion_basis": {
                "machine": "sim",
                "reference_frame": "world",
                "reference_point": "base",
                "calibration_version": "1",
                "calibration_sha256": "e".repeat(64),
            },
            "resources": ["hip"],
            "scene_sha256": "f".repeat(64),
            "skill_runtime": {"target": target, "sha256": "9".repeat(64)},
        });
        let mut evidence_doc = json!({
            "entry_sha256": entry_sha_hex,
            "selection": selection,
        });
        if let Some(target_value) = bounded_target {
            evidence_doc["bounded_simulation"] = json!({"target": target_value});
        }
        let evidence_bytes = serde_json::to_vec(&evidence_doc).unwrap();
        let evidence_path = directory.join("walk.evidence.json");
        fs::write(&evidence_path, &evidence_bytes).unwrap();
        let report = VerificationReport {
            entry_sha256: entry_sha.clone(),
            verification_scope: WALK_PLAN_SCOPE.into(),
            test_evidence_sha256: Sha256::digest(&evidence_bytes).to_vec(),
            passed: true,
            motion_purpose: Some(purpose as i32),
        };
        let report_bytes = report.encode_to_vec();
        let report_path = directory.join("walk.verification.pb");
        fs::write(&report_path, &report_bytes).unwrap();
        let library = LibraryRelease {
            publisher: "test".into(),
            library: "motion".into(),
            version: "1".into(),
            contracts: vec![contract],
            entries: vec![VerifiedEntry {
                entry: Some(entry),
                entry_sha256: entry_sha,
                verification_report_sha256: Sha256::digest(&report_bytes).to_vec(),
            }],
            dependencies: vec![],
            format_version: Some(2),
        };
        let library_bytes = library.encode_to_vec();
        let library_path = directory.join("library.pb");
        fs::write(&library_path, &library_bytes).unwrap();
        let allowed = json!({
            "forward_mm_per_s": 200,
            "lateral_mm_per_s": 0,
            "yaw_mrad_per_s": 0,
        });
        let mut method = json!({
            "method_id": "bipedal.walk",
            "version": "1",
            "steps": [{
                "entry_id": "walk-entry",
                "binding_id": "body",
                "allowed_targets": [allowed],
            }],
        });
        if let Some(ms) = manual_ms {
            method["manual_authorization_ms"] = json!(ms);
        }
        json!({
            "library": library_path,
            "library_sha256": hex_sha256(&library_bytes),
            "task_methods": [method],
            "motions": [{
                "report": report_path,
                "evidence": evidence_path,
                "selection": selection,
                "grid": {"period_ns": 20_000_000, "slots": 30},
                "receipt_capacity": receipt_capacity,
            }],
        })
    }

    #[test]
    fn qualifies_standard_board_and_bounded_simulation_and_rejects_mismatched_target() {
        let dir = std::env::temp_dir().join(format!("ob-motion-qual-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let board = write_fixture(
            &dir,
            "linux-aarch64",
            MotionPurpose::QualifiedEffect,
            None,
            Some(5000),
            3,
        );
        let mut out = Vec::new();
        check(
            serde_json::to_vec(&board).unwrap().as_slice(),
            &mut out,
            RuntimeTarget::LinuxAarch64,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({"bounded_motion": false})
        );
        assert!(
            check(
                serde_json::to_vec(&board).unwrap().as_slice(),
                io::sink(),
                RuntimeTarget::LinuxX86_64,
            )
            .is_err()
        );

        let bounded = write_fixture(
            &dir,
            "linux-x86_64",
            MotionPurpose::BoundedSimulationExecution,
            Some(json!({
                "forward_mm_per_s": 200,
                "lateral_mm_per_s": 0,
                "yaw_mrad_per_s": 0,
            })),
            None,
            31,
        );
        out.clear();
        check(
            serde_json::to_vec(&bounded).unwrap().as_slice(),
            &mut out,
            RuntimeTarget::LinuxX86_64,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({"bounded_motion": true})
        );

        let insufficient_receipts = write_fixture(
            &dir,
            "linux-x86_64",
            MotionPurpose::BoundedSimulationExecution,
            Some(json!({
                "forward_mm_per_s": 200,
                "lateral_mm_per_s": 0,
                "yaw_mrad_per_s": 0,
            })),
            None,
            30,
        );
        assert!(
            check(
                serde_json::to_vec(&insufficient_receipts)
                    .unwrap()
                    .as_slice(),
                io::sink(),
                RuntimeTarget::LinuxX86_64,
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
