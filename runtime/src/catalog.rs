// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use onboard_skill_execution_sdk::identity::{Binding, ReleaseRef, TypeRef, ValueEncoding};
use onboard_skill_execution_sdk::library::{
    ChoiceAuthority, HOLD_AND_ENABLE_SCOPE, LibraryFormat, LibraryRelease, MotionPurpose,
    POSTURE_TRANSITION_SCOPE, SkillContract, SkillEntry, VerificationReport, VerifiedEntry,
    WALK_PLAN_SCOPE,
};
use onboard_skill_execution_sdk::skill::{
    Scalar, Value, WASM_LOAD_ABI, WASM_TARGET_ABI, WalkTarget,
};
use prost::Message;
use serde::{Deserialize, Deserializer, de};
use sha2::{Digest, Sha256};

use crate::{Error, Limits, Result};

/// Selected library and entries from the Onboard Release Manifest.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibrarySelection {
    #[serde(rename = "sha256", deserialize_with = "manifest_digest")]
    pub manifest_sha256: [u8; 32],
    #[serde(rename = "manifest")]
    pub manifest_path: PathBuf,
    pub entries: Vec<EntrySelection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntrySelection {
    #[serde(rename = "id")]
    pub entry_id: String,
    #[serde(rename = "artifact")]
    pub artifact_path: PathBuf,
    #[serde(rename = "verification")]
    pub verification_path: PathBuf,
    pub bindings: Vec<BindingSelection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingSelection {
    pub id: String,
    pub generation: u64,
    pub object: String,
    pub evidence_source: String,
    pub scope_version: u64,
}

fn manifest_digest<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<[u8; 32], D::Error> {
    hex_digest(&String::deserialize(deserializer)?)
        .ok_or_else(|| de::Error::custom("invalid managed library SHA-256"))
}

pub(crate) struct Catalog<M = wasmi::Module> {
    pub(crate) reference: ReleaseRef,
    pub(crate) format: LibraryFormat,
    pub(crate) entries: BTreeMap<String, Entry<M>>,
}

pub(crate) struct Entry<M = wasmi::Module> {
    pub(crate) verified: VerifiedEntry,
    pub(crate) contract: SkillContract,
    pub(crate) module: M,
    pub(crate) bindings: BTreeMap<String, Binding>,
    pub(crate) motion_purpose: Option<MotionPurpose>,
    pub(crate) test_evidence_sha256: Vec<u8>,
}

pub(crate) struct EntryAssets<'a> {
    pub(crate) selected: &'a EntrySelection,
    pub(crate) entry: &'a SkillEntry,
    entry_digest: &'a [u8],
    report_digest: &'a [u8],
    limit: usize,
}

impl EntryAssets<'_> {
    fn verify_report(&self) -> Result<(Option<MotionPurpose>, Vec<u8>)> {
        let bytes = checked_read(
            &self.selected.verification_path,
            self.report_digest,
            self.limit,
        )?;
        let report = VerificationReport::decode(bytes.as_slice())?;
        if report.entry_sha256 != self.entry_digest
            || !report.passed
            || report.verification_scope != self.entry.operating_scope
            || report.test_evidence_sha256.len() != 32
        {
            return Err(Error::config(
                "verification report does not qualify the selected entry and scope",
            ));
        }
        if !is_motion(self.entry) {
            return Ok((None, report.test_evidence_sha256));
        }
        let purpose = report
            .checked_motion_purpose()
            .map_err(|_| Error::config("verification report has an unknown motion purpose"))?
            .ok_or_else(|| {
                Error::config("verification report requires an explicit motion purpose")
            })?;
        Ok((Some(purpose), report.test_evidence_sha256))
    }

    pub(crate) fn read(&self) -> Result<Vec<u8>> {
        checked_read(
            &self.selected.artifact_path,
            &self.entry.artifact_sha256,
            self.limit,
        )
    }
}

impl<M> Entry<M> {
    pub(crate) fn uses_robot_control(&self) -> bool {
        self.verified.entry.as_ref().is_some_and(|entry| {
            matches!(
                entry.operating_scope.as_str(),
                HOLD_AND_ENABLE_SCOPE | WALK_PLAN_SCOPE | POSTURE_TRANSITION_SCOPE
            )
        })
    }

    pub(crate) fn is_transition(&self) -> bool {
        self.verified
            .entry
            .as_ref()
            .is_some_and(|entry| entry.operating_scope == POSTURE_TRANSITION_SCOPE)
    }

    pub(crate) fn uses_motion(&self) -> bool {
        self.motion_purpose.is_some()
    }

    pub(crate) fn admits_direct_contract(&self, contract_id: &str) -> bool {
        self.contract.id == contract_id && !self.uses_motion()
    }

    pub(crate) fn has_bounded_simulation_approval(&self) -> bool {
        self.motion_purpose == Some(MotionPurpose::BoundedSimulationExecution)
    }

    pub(crate) fn allows_execution(&self, bounded_simulation: bool) -> bool {
        match self.motion_purpose {
            Some(MotionPurpose::ColdValidation) => false,
            Some(MotionPurpose::BoundedSimulationExecution) => bounded_simulation,
            Some(MotionPurpose::QualifiedEffect) | None => true,
        }
    }

    pub(crate) fn validate_target<'a>(
        &self,
        target: Option<&'a Value>,
    ) -> std::result::Result<&'a Value, &'static str> {
        let target = target
            .filter(|value| matches_type(Some(value), self.contract.target_type.as_ref()))
            .ok_or("the target does not match the contract type")?;
        if let Some(plan) = &self.contract.walk_plan {
            if plan.target.map(Scalar::WalkTarget) != target.scalar {
                return Err("the target does not match the verified Walk plan");
            }
        } else if self.uses_robot_control() && target.scalar != Some(Scalar::Boolean(true)) {
            return Err("the device operation requires an affirmative target");
        }
        Ok(target)
    }
}

fn is_motion(entry: &SkillEntry) -> bool {
    matches!(
        entry.operating_scope.as_str(),
        WALK_PLAN_SCOPE | POSTURE_TRANSITION_SCOPE
    )
}

impl<M> Catalog<M> {
    pub(crate) fn load(
        selection: LibrarySelection,
        limits: &Limits,
        mut qualify: impl FnMut(EntryAssets<'_>) -> Result<M>,
    ) -> Result<Self> {
        if limits.artifact_bytes == 0
            || limits.guest_memory_bytes == 0
            || limits.guest_table_elements == 0
            || limits.guest_fuel == 0
        {
            return Err(Error::config(
                "artifact size and guest execution limits are required",
            ));
        }
        let manifest = checked_read(
            &selection.manifest_path,
            &selection.manifest_sha256,
            limits.artifact_bytes,
        )?;
        let release = LibraryRelease::decode(manifest.as_slice())?;
        let format = release.checked_format().map_err(Error::config)?;
        if release.publisher.is_empty()
            || release.library.is_empty()
            || release.version.is_empty()
            || !release.dependencies.is_empty()
        {
            return Err(Error::config(
                "library identity or dependency resolution is invalid",
            ));
        }
        let reference = ReleaseRef {
            publisher: release.publisher,
            library: release.library,
            version: release.version,
            sha256: selection.manifest_sha256.to_vec(),
        };
        let mut contracts = BTreeMap::new();
        for contract in release.contracts {
            validate_contract(&contract)?;
            let id = contract.id.clone();
            if contracts.insert(id, contract).is_some() {
                return Err(Error::config("duplicate library contract ID"));
            }
        }
        let mut inventory = BTreeMap::new();
        for verified in release.entries {
            let entry = verified
                .entry
                .ok_or_else(|| Error::config("missing skill entry"))?;
            entry.checked_metadata(format).map_err(Error::config)?;
            if entry.id.is_empty()
                || digest(&entry.encode_to_vec()) != verified.entry_sha256.as_slice()
                || inventory
                    .insert(
                        entry.id.clone(),
                        (
                            entry,
                            verified.entry_sha256,
                            verified.verification_report_sha256,
                        ),
                    )
                    .is_some()
            {
                return Err(Error::config("invalid or duplicate skill entry identity"));
            }
        }
        let mut entries = BTreeMap::new();
        for selected in selection.entries {
            let (entry, entry_digest, report_digest) = inventory
                .remove(&selected.entry_id)
                .ok_or_else(|| Error::config("selected skill entry is missing or duplicated"))?;
            let contract = contracts
                .get(&entry.contract_id)
                .ok_or_else(|| Error::config("selected skill contract does not exist"))?;
            if digest(&contract.encode_to_vec()) != entry.contract_sha256.as_slice() {
                return Err(Error::config(
                    "skill contract digest does not match the entry",
                ));
            }
            if entry.load_abi != WASM_LOAD_ABI
                || entry.target_abi != WASM_TARGET_ABI
                || match entry.operating_scope.as_str() {
                    "read_only" => {
                        contract.walk_plan.is_some() || contract.observation_type.is_none()
                    }
                    HOLD_AND_ENABLE_SCOPE | POSTURE_TRANSITION_SCOPE => {
                        contract.walk_plan.is_some()
                            || contract.choice.is_some()
                            || contract.target_type.as_ref().map(TypeRef::encoding)
                                != Some(ValueEncoding::Boolean)
                            || (entry.operating_scope == HOLD_AND_ENABLE_SCOPE)
                                != contract.observation_type.is_some()
                    }
                    WALK_PLAN_SCOPE => contract.walk_plan.is_none(),
                    _ => true,
                }
            {
                return Err(Error::config(
                    "unsupported skill load ABI, target ABI, or operating scope",
                ));
            }
            let assets = EntryAssets {
                selected: &selected,
                entry: &entry,
                entry_digest: &entry_digest,
                report_digest: &report_digest,
                limit: limits.artifact_bytes,
            };
            let (motion_purpose, test_evidence_sha256) = assets.verify_report()?;
            let module = qualify(assets)?;
            let mut bindings = BTreeMap::new();
            for selected_binding in selected.bindings {
                let binding = Binding {
                    id: selected_binding.id,
                    generation: selected_binding.generation,
                    role: contract.role.clone(),
                    object: selected_binding.object,
                    evidence_source: selected_binding.evidence_source,
                    scope_version: selected_binding.scope_version,
                };
                if binding.id.is_empty()
                    || binding.object.is_empty()
                    || binding.evidence_source.is_empty()
                    || binding.generation == 0
                    || binding.scope_version == 0
                    || bindings.insert(binding.id.clone(), binding).is_some()
                {
                    return Err(Error::config("invalid or duplicate run binding"));
                }
            }
            if bindings.is_empty() {
                return Err(Error::config("an enabled entry requires a run binding"));
            }
            entries.insert(
                entry.id.clone(),
                Entry {
                    verified: VerifiedEntry {
                        entry: Some(entry),
                        entry_sha256: entry_digest,
                        verification_report_sha256: report_digest,
                    },
                    contract: contract.clone(),
                    module,
                    bindings,
                    motion_purpose,
                    test_evidence_sha256,
                },
            );
        }
        if entries.is_empty() {
            return Err(Error::config("the release has no enabled entries"));
        }
        Ok(Self {
            reference,
            format,
            entries,
        })
    }
}

fn validate_contract(contract: &SkillContract) -> Result<()> {
    let mut ids = BTreeSet::new();
    if contract.id.is_empty()
        || contract.version.is_empty()
        || contract.role.is_empty()
        || contract.applicable_scenario.is_empty()
        || contract.predispatch_information.is_empty()
        || contract.exit_condition.is_empty()
        || contract.max_sample_age_ms == 0
        || contract.max_runtime_ms == 0
        || !valid_type(contract.target_type.as_ref())
        || (contract.observation_type.is_some() && !valid_type(contract.observation_type.as_ref()))
        || contract.results.is_empty()
        || contract.results.iter().any(|slot| {
            slot.id.is_empty()
                || slot.effect.is_empty()
                || !valid_type(slot.value_type.as_ref())
                || !ids.insert(&slot.id)
        })
    {
        return Err(Error::config("invalid skill contract"));
    }
    if let Some(plan) = &contract.walk_plan
        && (contract.choice.is_some()
            || contract.observation_type.is_some()
            || contract.target_type.as_ref() != Some(&WalkTarget::type_ref())
            || plan.target.is_none()
            || plan.period_ms == 0
            || plan.period_ms.checked_mul(1_000_000).is_none()
            || [plan.hold_slots, plan.walk_slots, plan.stop_slots].contains(&0)
            || plan.settling_slots >= plan.stop_slots
            || plan
                .hold_slots
                .checked_add(plan.walk_slots)
                .and_then(|count| count.checked_add(plan.stop_slots))
                .and_then(|count| plan.period_ms.checked_mul(u64::from(count)))
                .is_none_or(|duration| duration >= contract.max_runtime_ms))
    {
        return Err(Error::config("invalid verified Walk plan"));
    }
    if let Some(choice) = &contract.choice
        && (choice.authority() == ChoiceAuthority::Unspecified
            || choice.prompt.is_empty()
            || choice.options.len() < 2
            || choice.minimum_decision_ms == 0
            || choice.minimum_decision_ms > contract.max_sample_age_ms
            || choice.options.iter().enumerate().any(|(index, value)| {
                !matches_type(Some(value), contract.target_type.as_ref())
                    || choice.options[..index].contains(value)
            }))
    {
        return Err(Error::config("invalid skill choice contract"));
    }
    Ok(())
}

pub(crate) fn valid_type(value: Option<&TypeRef>) -> bool {
    value.is_some_and(|ty| {
        !ty.name.is_empty()
            && !ty.version.is_empty()
            && !ty.unit.is_empty()
            && !ty.reference_frame.is_empty()
            && match ty.encoding() {
                ValueEncoding::Unspecified => false,
                ValueEncoding::WalkTarget => *ty == WalkTarget::type_ref(),
                ValueEncoding::Boolean | ValueEncoding::SignedInteger => true,
            }
    })
}

pub(crate) fn matches_type(value: Option<&Value>, ty: Option<&TypeRef>) -> bool {
    matches!(
        (value.and_then(|v| v.scalar), ty.map(TypeRef::encoding)),
        (Some(Scalar::Boolean(_)), Some(ValueEncoding::Boolean))
            | (
                Some(Scalar::SignedInteger(_)),
                Some(ValueEncoding::SignedInteger)
            )
            | (Some(Scalar::WalkTarget(_)), Some(ValueEncoding::WalkTarget))
    )
}

pub(crate) fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub(crate) fn format_digest(digest: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(text, "{byte:02x}").expect("formatting into a string cannot fail");
    }
    text
}

pub(crate) fn hex_digest(encoded: &str) -> Option<[u8; 32]> {
    let mut digest = [0; 32];
    if encoded.len() != digest.len() * 2 || !encoded.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(encoded.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(digest)
}

fn checked_read(path: &Path, expected: &[u8], limit: usize) -> Result<Vec<u8>> {
    if !path.is_absolute() || expected.len() != 32 {
        return Err(Error::config(
            "a release input needs an absolute path and SHA-256 digest",
        ));
    }
    let canonical = path.canonicalize().map_err(|error| {
        Error::Configuration(format!(
            "cannot resolve release asset {}: {error}",
            path.display()
        ))
    })?;
    if canonical.as_os_str() != path.as_os_str() {
        return Err(Error::Configuration(format!(
            "release asset {} must use its canonical path without aliases",
            path.display()
        )));
    }
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::config("release input is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit || digest(&bytes) != expected {
        return Err(Error::Configuration(format!(
            "release input size or digest mismatch: {}",
            path.display()
        )));
    }
    Ok(bytes)
}
