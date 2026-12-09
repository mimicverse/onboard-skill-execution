// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use super::methods::TaskStep;
use onboard_skill_execution_sdk::library::{
    LibraryFormat, LibraryRelease, MotionPurpose, POSTURE_TRANSITION_SCOPE, SkillContract,
    SkillEntry, VerificationReport, WALK_PLAN_SCOPE,
};
use onboard_skill_execution_sdk::{
    identity::{TypeRef, ValueEncoding},
    skill::WalkTarget,
};
use prost::Message;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{fs, io, num::NonZeroU64, path::Path};

#[derive(Deserialize)]
struct Evidence {
    entry_sha256: String,
    selection: EvidenceSelection,
    bounded_simulation: Option<BoundedSimulation>,
}

#[derive(Deserialize)]
struct EvidenceSelection {
    #[serde(default, deserialize_with = "read_reset_pose_sha256")]
    reset_pose_sha256: Option<String>,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

pub(crate) enum Qualification {
    Standard,
    BoundedSimulation(BoundedSimulation),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BoundedSimulation {
    pub(crate) target: Value,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MotionSelection {
    pub(crate) method_id: String,
    pub(crate) method_version: String,
    pub(crate) binding_id: String,
    #[serde(
        default,
        deserialize_with = "read_reset_pose_sha256",
        skip_serializing_if = "Option::is_none"
    )]
    reset_pose_sha256: Option<String>,
    pub(crate) control: ControlSelection,
    pub(crate) control_sdk: ControlSdk,
    pub(crate) evidence_source: String,
    pub(crate) motion_basis: MotionBasis,
    pub(crate) resources: Vec<String>,
    pub(crate) scene_sha256: String,
    pub(crate) skill_runtime: RuntimeArtifact,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) transition_grid: Option<Grid>,
}

fn read_reset_pose_sha256<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<String>, D::Error> {
    let digest = String::deserialize(input)?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(serde::de::Error::custom(
            "reset_pose_sha256 requires a lowercase hexadecimal SHA-256 digest",
        ));
    }
    Ok(Some(digest))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ControlSelection {
    pub(crate) artifact: RuntimeArtifact,
    pub(crate) motion_protection_sha256: String,
    pub(crate) mode: String,
    pub(crate) contract: String,
    pub(crate) model_sha256: String,
    pub(crate) manifest_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) direction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reference_sha256: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ControlSdk {
    pub(crate) source_commit: String,
    pub(crate) sha256: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuntimeArtifact {
    pub(crate) target: RuntimeTarget,
    pub(crate) sha256: String,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
pub enum RuntimeTarget {
    #[serde(rename = "linux-aarch64")]
    LinuxAarch64,
    #[serde(rename = "linux-x86_64")]
    LinuxX86_64,
}

impl RuntimeTarget {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "linux-aarch64" => Some(Self::LinuxAarch64),
            "linux-x86_64" => Some(Self::LinuxX86_64),
            _ => None,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MotionBasis {
    machine: String,
    reference_frame: String,
    reference_point: String,
    calibration_version: String,
    calibration_sha256: String,
}

pub(crate) struct ApprovedEntry<'a> {
    entry: &'a SkillEntry,
    contract: &'a SkillContract,
    entry_sha256: Vec<u8>,
    evidence_sha256: Vec<u8>,
    purpose: MotionPurpose,
}

impl ApprovedEntry<'_> {
    pub(crate) fn evidence_sha256(&self) -> String {
        hex(&self.evidence_sha256)
    }

    pub(crate) fn accepts_initial_target(&self, target: &Value) -> bool {
        match self.entry.operating_scope.as_str() {
            POSTURE_TRANSITION_SCOPE => target.as_bool() == Some(true),
            WALK_PLAN_SCOPE => self
                .contract
                .walk_plan
                .as_ref()
                .and_then(|plan| plan.target)
                .is_some_and(|walk| {
                    *target
                        == serde_json::json!({
                            "forward_mm_per_s": walk.forward_mm_per_s,
                            "lateral_mm_per_s": walk.lateral_mm_per_s,
                            "yaw_mrad_per_s": walk.yaw_mrad_per_s,
                        })
                }),
            _ => false,
        }
    }

    fn evidence(&self, bytes: &[u8]) -> io::Result<Evidence> {
        let error = |message| {
            invalid(format!(
                "Motion qualification for {}: {message}",
                self.entry.id
            ))
        };
        if &Sha256::digest(bytes)[..] != self.evidence_sha256.as_slice() {
            return Err(error("evidence does not match the installed report"));
        }
        let evidence: Evidence = serde_json::from_slice(bytes)?;
        if evidence.entry_sha256 != hex(&self.entry_sha256) {
            return Err(error(
                "evidence does not identify the installed Skill entry",
            ));
        }
        Ok(evidence)
    }

    fn check_policy_materials(&self, control: &ControlSelection) -> io::Result<()> {
        let metadata = self
            .entry
            .metadata
            .as_ref()
            .ok_or_else(|| invalid("skill entry metadata is required"))?;
        for (role, media_type, digest) in [
            (
                "control_model",
                "application/octet-stream",
                Some(control.model_sha256.as_str()),
            ),
            (
                "control_manifest",
                "application/json",
                Some(control.manifest_sha256.as_str()),
            ),
            (
                "transition_reference",
                "application/json",
                control.reference_sha256.as_deref(),
            ),
        ] {
            let mut materials = metadata
                .materials
                .iter()
                .filter(|material| material.role == role);
            match (digest, materials.next()) {
                (None, None) => {}
                (Some(digest), Some(material))
                    if materials.next().is_none()
                        && material.media_type == media_type
                        && hex(&material.sha256) == digest => {}
                _ => {
                    return Err(invalid(format!(
                        "Motion qualification for {}: material {role} does not match the installed Control policy",
                        self.entry.id
                    )));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn qualify(
        &self,
        evidence: &[u8],
        selection: &MotionSelection,
        tracking: Grid,
        receipt_capacity: NonZeroU64,
        manual: bool,
    ) -> io::Result<Qualification> {
        let transition = selection.transition_grid.is_some();
        if selection.control.direction.is_some() != transition
            || selection.control.reference_sha256.is_some() != transition
            || selection.control.artifact.target != selection.skill_runtime.target
        {
            return Err(invalid(format!(
                "Motion qualification for {}: invalid installed motion selection",
                self.entry.id
            )));
        }
        self.check_policy_materials(&selection.control)?;
        if selection.reset_pose_sha256.is_some()
            && selection.control.artifact.target != RuntimeTarget::LinuxX86_64
        {
            return Err(invalid(
                "A selected reset pose requires the simulation target",
            ));
        }
        let bounded = self.purpose == MotionPurpose::BoundedSimulationExecution;
        if manual && !bounded && self.purpose != MotionPurpose::QualifiedEffect {
            return Err(invalid(format!(
                "Motion qualification for {}: manual motion requires execution approval",
                self.entry.id
            )));
        }
        if bounded && selection.skill_runtime.target != RuntimeTarget::LinuxX86_64 {
            return Err(invalid(format!(
                "Motion qualification for {}: bounded execution requires the simulation target",
                self.entry.id
            )));
        }
        let evidence = self.evidence(evidence)?;
        self.check_plan(
            tracking,
            selection.transition_grid,
            receipt_capacity,
            manual,
        )?;
        let Value::Object(mut fields) = serde_json::to_value(selection)? else {
            unreachable!("MotionSelection serializes as an object");
        };
        // Compare both presence and value for this optional deployment capability.
        if selection.reset_pose_sha256 != evidence.selection.reset_pose_sha256 {
            return Err(invalid(format!(
                "Motion qualification for {}: selected reset pose differs from the approval",
                self.entry.id
            )));
        }
        fields.remove("reset_pose_sha256");
        // Evidence also records verification provenance that is not part of the installed selection.
        for (field, actual) in fields {
            if evidence.selection.fields.get(&field) != Some(&actual) {
                return Err(invalid(format!(
                    "Motion qualification for {}: installed {field} differs from the approval",
                    self.entry.id
                )));
            }
        }
        match (bounded, evidence.bounded_simulation) {
            (false, None) => Ok(Qualification::Standard),
            (true, Some(approval)) => Ok(Qualification::BoundedSimulation(approval)),
            (true, None) => Err(invalid(
                "bounded execution requires an approved simulation target",
            )),
            (false, Some(_)) => Err(invalid(
                "a bounded simulation target requires bounded execution evidence",
            )),
        }
    }

    fn check_plan(
        &self,
        tracking: Grid,
        transition: Option<Grid>,
        receipt_capacity: NonZeroU64,
        manual: bool,
    ) -> io::Result<()> {
        let required = self.required_receipts(tracking, transition, manual)?;
        if receipt_capacity.get() < required {
            return Err(invalid(format!(
                "motion entry {:?} requires {required} body control receipts including HoldAndEnable, but the configured capacity is {receipt_capacity}",
                self.entry.id,
            )));
        }
        Ok(())
    }

    fn required_receipts(
        &self,
        tracking: Grid,
        transition: Option<Grid>,
        manual: bool,
    ) -> io::Result<u64> {
        let error = |message| {
            invalid(format!(
                "Motion qualification for {}: {message}",
                self.entry.id
            ))
        };
        if manual && (tracking.period_ns != 20_000_000 || tracking.slots == 0) {
            return Err(error(
                "manual motion requires a 20 ms Control tracking grid",
            ));
        }
        // Manual motion retains enable, an adoption pending settlement, and the
        // current cycle. A standalone finite plan retains its complete grid and enable.
        let receipts = |slots| if manual { 3 } else { slots + 1 };
        if let Some(schedule) = transition {
            if self.entry.operating_scope != POSTURE_TRANSITION_SCOPE
                || self.contract.target_type.as_ref().map(TypeRef::encoding)
                    != Some(ValueEncoding::Boolean)
                || self.contract.walk_plan.is_some()
            {
                return Err(error("installed transition requires a transition entry"));
            }
            if schedule.period_ns == 0
                || schedule.period_ns != tracking.period_ns
                || schedule.slots == 0
                || schedule.slots > tracking.slots
            {
                return Err(error(
                    "loaded transition schedule does not fit the Control tracking grid",
                ));
            }
            return Ok(receipts(u64::from(schedule.slots)));
        }
        let error_for_walk = || error("installed Walk grid cannot run the approved Walk plan");
        let plan = self
            .contract
            .walk_plan
            .as_ref()
            .ok_or_else(error_for_walk)?;
        let slots =
            u64::from(plan.hold_slots) + u64::from(plan.walk_slots) + u64::from(plan.stop_slots);
        if self.entry.operating_scope != WALK_PLAN_SCOPE
            || self.contract.target_type.as_ref() != Some(&WalkTarget::type_ref())
            || (!manual
                && (plan.period_ms.checked_mul(1_000_000) != Some(tracking.period_ns)
                    || slots > u64::from(tracking.slots)))
        {
            return Err(error_for_walk());
        }
        Ok(receipts(slots))
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grid {
    period_ns: u64,
    slots: u32,
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn approved_entry<'a>(
    library: &'a LibraryRelease,
    format: LibraryFormat,
    step: &TaskStep,
    report: &Path,
) -> io::Result<ApprovedEntry<'a>> {
    let id = step.entry_id.as_str();
    let error = |message| invalid(format!("Motion qualification for {id}: {message}"));
    let mut entries = library.entries.iter().filter_map(|verified| {
        let entry = verified.entry.as_ref()?;
        (entry.id == id).then_some((verified, entry))
    });
    let (verified, entry) = entries
        .next()
        .filter(|_| entries.next().is_none())
        .ok_or_else(|| error("expected one matching Skill Library entry"))?;
    entry.checked_metadata(format).map_err(invalid)?;
    if Sha256::digest(entry.encode_to_vec())[..] != verified.entry_sha256[..]
        || step
            .entry_sha256
            .as_ref()
            .is_some_and(|actual| *actual != hex(&verified.entry_sha256))
    {
        return Err(error("installed entry does not match its verified digest"));
    }
    let mut contracts = library
        .contracts
        .iter()
        .filter(|contract| contract.id == entry.contract_id);
    let contract = contracts
        .next()
        .filter(|_| contracts.next().is_none())
        .ok_or_else(|| error("expected one contract referenced by the Skill entry"))?;
    if contract.id.is_empty()
        || contract.version.is_empty()
        || Sha256::digest(contract.encode_to_vec())[..] != entry.contract_sha256[..]
        || step.contract.as_ref().is_some_and(|reported| {
            reported.id != contract.id
                || reported.version != contract.version
                || reported.sha256 != hex(&entry.contract_sha256)
        })
    {
        return Err(error(
            "installed contract does not match the entry's contract reference",
        ));
    }
    let report_bytes = fs::read(report)?;
    if &Sha256::digest(&report_bytes)[..] != verified.verification_report_sha256.as_slice() {
        return Err(error("report does not match the installed Skill Library"));
    }
    let report = VerificationReport::decode(report_bytes.as_slice()).map_err(io::Error::other)?;
    if !report.passed
        || report.entry_sha256 != verified.entry_sha256
        || report.verification_scope != entry.operating_scope
    {
        return Err(error("report does not approve this entry and scope"));
    }
    let purpose = report
        .checked_motion_purpose()
        .map_err(|_| error("report has an unknown motion purpose"))?
        .ok_or_else(|| error("report has no motion purpose"))?;
    Ok(ApprovedEntry {
        entry,
        contract,
        entry_sha256: report.entry_sha256,
        evidence_sha256: report.test_evidence_sha256,
        purpose,
    })
}

pub(crate) fn load_library(path: &Path, expected_sha256: &str) -> io::Result<LibraryRelease> {
    let library = fs::read(path)?;
    if hex(&Sha256::digest(&library)) != expected_sha256 {
        return Err(invalid(
            "Motion qualification library does not match its installed digest",
        ));
    }
    LibraryRelease::decode(library.as_slice()).map_err(io::Error::other)
}

pub(crate) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
