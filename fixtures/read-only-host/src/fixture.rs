// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

// Build a contract-tested Library Release and start the real runtime with an injected source.

#[path = "../../../runtime/src/guest.rs"]
mod guest;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use onboard_skill_execution_runtime::{
    Access, BindingSelection, ChoiceSnapshot, Config, DecisionProvider, EntrySelection,
    EvidenceUnavailable, LibrarySelection, Limits, LocalDecisionPort, LocalSelection,
    MemoryRevision, MethodStep, ObservationSource, PendingObservation, RobotControl, Runtime,
    S2DecisionPort, SelectPreferred, TaskMethod,
};
use onboard_skill_execution_sdk::identity::{Binding, ReleaseRef, TypeRef, ValueEncoding};
use onboard_skill_execution_sdk::library::{
    ChoiceAuthority, ChoiceContract, EntryMetadata, HOLD_AND_ENABLE_SCOPE, LibraryRelease,
    ResultSlot, SkillContract, SkillEntry, VerificationReport, VerifiedEntry,
};
use onboard_skill_execution_sdk::skill::{
    EffectInput, EffectResult, EffectStatus, EvidenceRef, Observation, ProgramDisposition,
    ProgramInput, ProgramResult, Scalar, Value, WASM_LOAD_ABI, WASM_TARGET_ABI, WalkTarget,
};
use prost::Message;
use sha2::{Digest, Sha256};

const MEMORY: usize = 4 * 1024 * 1024;
const TABLE_ELEMENTS: usize = 1024;
const FUEL: u64 = 2_000_000;

pub fn reading_type() -> TypeRef {
    TypeRef {
        name: "sensor.fixture.reading".to_owned(),
        version: "1".to_owned(),
        unit: "count".to_owned(),
        reference_frame: "fixture-sensor".to_owned(),
        encoding: ValueEncoding::SignedInteger as i32,
    }
}

pub fn serve_fixture(
    artifact: &Path,
    root: &Path,
    reading: i64,
    fault: Option<String>,
    robot_control: Option<RobotControl>,
) -> Result<(), Box<dyn Error>> {
    let mut config = fixture_config(artifact, root, reading, fault, robot_control.is_some())?;
    config.robot_control = robot_control;
    let runtime = Runtime::open(config)?;
    let socket = root.join("runtime.sock");
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    println!("fixture runtime is ready");
    runtime.serve(listener)?;
    Ok(())
}

pub fn fixture_config(
    artifact: &Path,
    root: &Path,
    reading: i64,
    fault: Option<String>,
    device_enabled: bool,
) -> Result<Config, Box<dyn Error>> {
    let managed_choice = fault.as_deref() == Some("managed-choice");
    let walk_target = fault.as_deref() == Some("walk-target");
    let (ty, value) = if managed_choice || fault.as_deref() == Some("control-observation") {
        (
            TypeRef {
                name: "joint.torque_enabled".into(),
                version: "1".into(),
                unit: "1".into(),
                reference_frame: "elbow".into(),
                encoding: ValueEncoding::Boolean as i32,
            },
            Scalar::Boolean(false),
        )
    } else {
        (reading_type(), Scalar::SignedInteger(reading))
    };
    let binding = Binding {
        id: "fixture-sensor-input".to_owned(),
        generation: 1,
        role: "sensor".to_owned(),
        object: "fixture-sensor".to_owned(),
        evidence_source: "fixture-source".to_owned(),
        scope_version: 1,
    };
    let contract = SkillContract {
        id: "observe-reading".to_owned(),
        version: "1".to_owned(),
        target_type: Some(if walk_target {
            WalkTarget::type_ref()
        } else {
            TypeRef {
                name: "sensor.fixture.read".to_owned(),
                version: "1".to_owned(),
                unit: "1".to_owned(),
                reference_frame: "fixture-sensor".to_owned(),
                encoding: ValueEncoding::Boolean as i32,
            }
        }),
        observation_type: Some(ty.clone()),
        results: vec![ResultSlot {
            id: "reading".to_owned(),
            value_type: Some(ty.clone()),
            effect: "The retained observation establishes the reading".to_owned(),
        }],
        role: binding.role.clone(),
        max_sample_age_ms: if managed_choice { 10_000 } else { 1000 },
        max_runtime_ms: if managed_choice { 3000 } else { 250 },
        applicable_scenario: "Read the latest fixture sensor observation".to_owned(),
        predispatch_information: "The caller selects the read target and sensor binding".to_owned(),
        exit_condition: "Return the reading or evidence disposition before the deadline".to_owned(),
        walk_plan: None,
        choice: match fault.as_deref() {
            Some("choice-delegator") => Some(ChoiceAuthority::Delegator),
            Some(
                "choice-advancer" | "choice-hold-after" | "decision-hold" | "s2" | "managed-choice",
            ) => Some(ChoiceAuthority::Advancer),
            _ => None,
        }
        .map(|authority| ChoiceContract {
            authority: authority as i32,
            prompt: "Choose how to continue the observation".to_owned(),
            options: [true, false]
                .into_iter()
                .map(|choice| Value {
                    scalar: Some(Scalar::Boolean(choice)),
                })
                .collect(),
            minimum_decision_ms: 25,
        }),
    };
    let image = fs::read(artifact)?;
    let proof = verify(&image, &contract, &binding, &ty)?;
    let entry = SkillEntry {
        id: "observe-reading-wasm".to_owned(),
        contract_id: contract.id.clone(),
        contract_sha256: sha256(&contract.encode_to_vec()),
        artifact_sha256: sha256(&image),
        load_abi: if fault.as_deref() == Some("load-abi") {
            "unsupported-abi"
        } else {
            WASM_LOAD_ABI
        }
        .to_owned(),
        target_abi: if fault.as_deref() == Some("target-abi") {
            "unsupported-target"
        } else {
            WASM_TARGET_ABI
        }
        .to_owned(),
        metadata: Some(EntryMetadata {
            display_name: "Observe Reading".to_owned(),
            description: "Read-only fixture skill".to_owned(),
            maturity: "test".to_owned(),
            materials: Vec::new(),
            required_warnings: Vec::new(),
        }),
        operating_scope: if device_enabled {
            HOLD_AND_ENABLE_SCOPE
        } else {
            "read_only"
        }
        .to_owned(),
    };
    let entry_digest = sha256(&entry.encode_to_vec());
    let report = VerificationReport {
        entry_sha256: if fault.as_deref() == Some("entry-digest") {
            vec![0; 32]
        } else {
            entry_digest.clone()
        },
        verification_scope: entry.operating_scope.clone(),
        test_evidence_sha256: sha256(&proof),
        passed: true,
        motion_purpose: None,
    }
    .encode_to_vec();
    let reference = ReleaseRef {
        publisher: "mimicverse.ai".to_owned(),
        library: "skill-execution-test-library".to_owned(),
        version: "0.1.0".to_owned(),
        sha256: Vec::new(),
    };
    let local_decision: Option<Arc<dyn LocalDecisionPort>> = contract
        .choice
        .as_ref()
        .filter(|choice| choice.authority() == ChoiceAuthority::Advancer)
        .map(|_| {
            if fault.as_deref() == Some("decision-hold") {
                Arc::new(HeldDecision(root.to_owned())) as Arc<dyn LocalDecisionPort>
            } else {
                Arc::new(SelectPreferred)
            }
        });
    let decision = if fault.as_deref() == Some("s2") {
        Some(DecisionProvider::S2(Arc::new(S2DecisionPort::new(
            root.join("s2.sock"),
            vec![MemoryRevision {
                asset: "fixture-runbook".into(),
                revision: "3".into(),
            }],
            64 * 1024,
        )?)))
    } else {
        local_decision.map(DecisionProvider::Local)
    };
    let release = LibraryRelease {
        publisher: reference.publisher.clone(),
        library: reference.library.clone(),
        version: reference.version.clone(),
        contracts: vec![contract],
        entries: vec![VerifiedEntry {
            entry: Some(entry.clone()),
            entry_sha256: entry_digest,
            verification_report_sha256: sha256(&report),
        }],
        dependencies: Vec::new(),
        format_version: Some(2),
    }
    .encode_to_vec();
    fs::create_dir_all(root)?;
    let manifest_path = root.join("library.pb");
    let verification_path = root.join("verification.pb");
    fs::write(&manifest_path, &release)?;
    fs::write(&verification_path, &report)?;
    fs::write(root.join("verification-evidence.bin"), &proof)?;
    if fault.as_deref() == Some("report-digest") {
        fs::write(&verification_path, b"changed verification bytes")?;
    }
    let method_entry_id = entry.id.clone();
    let evidence_gate = (fault.as_deref() == Some("delayed-evidence"))
        .then(|| UnixListener::bind(root.join("evidence.sock")).map(Arc::new))
        .transpose()?;
    Ok(Config {
        database_path: root.join("state.sqlite3"),
        library: LibrarySelection {
            manifest_sha256: Sha256::digest(&release).into(),
            manifest_path,
            entries: vec![EntrySelection {
                entry_id: entry.id,
                artifact_path: artifact.to_owned(),
                verification_path,
                bindings: vec![BindingSelection {
                    id: binding.id.clone(),
                    generation: binding.generation,
                    object: binding.object.clone(),
                    evidence_source: binding.evidence_source.clone(),
                    scope_version: binding.scope_version,
                }],
            }],
        },
        principals: BTreeMap::from([(
            rustix::process::getuid().as_raw(),
            Access {
                principal: "fixture-client".to_owned(),
                bindings: BTreeSet::from([binding.id.clone()]),
            },
        )]),
        sources: BTreeMap::from([(
            binding.evidence_source.clone(),
            Arc::new(Sensor {
                ty,
                value,
                hold_until: matches!(fault.as_deref(), Some("hold-source" | "choice-hold-after"))
                    .then(|| root.join("source.release")),
                hold_on_signal: fault.as_deref() == Some("choice-hold-after"),
                audit_path: matches!(
                    fault.as_deref(),
                    Some("use-prior-result" | "delayed-evidence")
                )
                .then(|| root.join("source.samples")),
                evidence_gate,
            }) as Arc<dyn ObservationSource>,
        )]),
        limits: Limits {
            task_window_ms: 10_000,
            retention_policy: "fixture".to_owned(),
            retention_ms: if fault.as_deref() == Some("task-api") {
                250
            } else {
                30_000
            },
            max_settled_previous_boot_requests: std::num::NonZeroU64::new(2).unwrap(),
            finalization_bound_ms: 100,
            io_timeout: Duration::from_secs(3),
            max_api_connections: std::num::NonZeroUsize::new(32).unwrap(),
            artifact_bytes: 2 * 1024 * 1024,
            guest_memory_bytes: MEMORY,
            guest_table_elements: TABLE_ELEMENTS,
            guest_fuel: FUEL,
            early_cancel_reserve: 4,
            max_active_tasks: 16,
            max_task_steps: 4,
        },
        executor_principal: "fixture-task-executor".to_owned(),
        robot_control: None,
        task_methods: vec![TaskMethod {
            method_id: "observe-twice".to_owned(),
            version: "1".to_owned(),
            decision,
            manual_authorization_ms: None,
            steps: (0..2)
                .map(|step| MethodStep {
                    entry_id: method_entry_id.clone(),
                    binding_id: binding.id.clone(),
                    previous_result: (step == 1
                        && matches!(fault.as_deref(), Some("use-prior-result")))
                    .then(|| "reading".to_owned()),
                    allowed_targets: [true, false]
                        .into_iter()
                        .filter(|target| *target || !device_enabled)
                        .map(|positive| fixture_target(walk_target, positive))
                        .collect(),
                })
                .collect(),
        }],
    })
}

fn fixture_target(walk_target: bool, positive: bool) -> Value {
    let target = if walk_target {
        Scalar::WalkTarget(WalkTarget {
            forward_mm_per_s: if positive { 72 } else { 73 },
            lateral_mm_per_s: -4,
            yaw_mrad_per_s: 2,
        })
    } else {
        Scalar::Boolean(positive)
    };
    Value {
        scalar: Some(target),
    }
}

fn verify(
    image: &[u8],
    contract: &SkillContract,
    binding: &Binding,
    ty: &TypeRef,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let engine = guest::GuestEngine::new(MEMORY, TABLE_ELEMENTS, FUEL)?;
    let module = engine.compile(image)?;
    let mut guest = engine.instantiate(&module)?;
    let (value, contradictory_value) = if ty.encoding() == ValueEncoding::Boolean {
        (Scalar::Boolean(false), Scalar::Boolean(true))
    } else {
        (Scalar::SignedInteger(72), Scalar::SignedInteger(73))
    };
    let sensor = Sensor {
        ty: ty.clone(),
        value,
        hold_until: None,
        hold_on_signal: false,
        audit_path: None,
        evidence_gate: None,
    };
    let walk_target = contract.target_type.as_ref() == Some(&WalkTarget::type_ref());
    let input = ProgramInput {
        target: Some(fixture_target(walk_target, true)),
        observation: Some(sensor.sample(binding, "verification-clock", 12)),
        choice: None,
        answered_event_id: None,
        walk_motion: None,
        terminal_posture: None,
    };
    let program: ProgramResult = guest.call("skill_run", &input)?;
    assert_eq!(program.disposition(), ProgramDisposition::Completed);
    assert_eq!(program.facts.as_slice().len(), 1);
    assert_eq!(
        program.facts[0]
            .value
            .as_ref()
            .and_then(|value| value.scalar),
        Some(value)
    );
    let mut call = EffectInput {
        contract: Some(contract.clone()),
        input: Some(input),
        program: Some(program),
    };
    let established: EffectResult = guest.call("effect_check", &call)?;
    assert_eq!(established.verdicts[0].status(), EffectStatus::Established);
    let changed = call.input.as_mut().ok_or("missing verifier input")?;
    changed.target = Some(fixture_target(walk_target, false));
    let contradictory: ProgramResult = guest.call("skill_run", changed)?;
    assert_eq!(
        contradictory.facts[0]
            .value
            .as_ref()
            .and_then(|value| value.scalar),
        Some(contradictory_value),
    );
    call.program = Some(contradictory);
    let refuted: EffectResult = guest.call("effect_check", &call)?;
    assert_eq!(refuted.verdicts[0].status(), EffectStatus::Refuted);
    call.input
        .as_mut()
        .ok_or("missing verifier input")?
        .observation = None;
    let unknown: EffectResult = guest.call("effect_check", &call)?;
    assert_eq!(unknown.verdicts[0].status(), EffectStatus::Unknown);
    let mut proof = Vec::new();
    if let Some(spec) = &contract.choice {
        let choice_input = ProgramInput {
            target: Some(Value {
                scalar: Some(Scalar::Boolean(true)),
            }),
            observation: Some(sensor.sample(binding, "verification-clock", 12)),
            choice: Some(spec.clone()),
            answered_event_id: None,
            walk_motion: None,
            terminal_posture: None,
        };
        let waiting: ProgramResult = guest.call("skill_run", &choice_input)?;
        assert_eq!(waiting.disposition(), ProgramDisposition::AwaitingChoice);
        let answered = ProgramInput {
            answered_event_id: Some(1),
            ..choice_input
        };
        let finished: ProgramResult = guest.call("skill_run", &answered)?;
        assert_eq!(finished.disposition(), ProgramDisposition::Completed);
        for result in [waiting, finished] {
            result.encode_length_delimited(&mut proof)?;
        }
    }
    for result in [established, refuted, unknown] {
        result.encode_length_delimited(&mut proof)?;
    }
    Ok(proof)
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

pub struct Sensor {
    pub ty: TypeRef,
    pub value: Scalar,
    pub hold_until: Option<PathBuf>,
    pub hold_on_signal: bool,
    pub audit_path: Option<PathBuf>,
    pub evidence_gate: Option<Arc<UnixListener>>,
}

struct HeldDecision(PathBuf);

impl LocalDecisionPort for HeldDecision {
    fn evaluate(&self, snapshot: &ChoiceSnapshot) -> Option<LocalSelection> {
        let directory = self.0.join(format!("decision-{}", snapshot.task_revision));
        fs::create_dir_all(&directory).ok()?;
        fs::write(directory.join("entered"), []).ok()?;
        while !directory.join("release").exists() {
            if boot_ms() >= snapshot.deadline_ms {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        SelectPreferred.evaluate(snapshot)
    }
}

impl Sensor {
    fn sample(&self, binding: &Binding, epoch: &str, now: u64) -> Observation {
        Observation {
            reference: Some(EvidenceRef {
                id: format!("fixture-sample-{now}"),
                binding: Some(binding.clone()),
                sampled_at_ms: now,
                valid_until_ms: now + 1000,
                clock_epoch: epoch.to_owned(),
            }),
            value_type: Some(self.ty.clone()),
            value: Some(Value {
                scalar: Some(self.value),
            }),
        }
    }
}

impl ObservationSource for Sensor {
    fn snapshot(
        &self,
        binding: &Binding,
        epoch: &str,
        deadline: u64,
    ) -> Result<Observation, EvidenceUnavailable> {
        if let Some(path) = &self.audit_path {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut marker| marker.write_all(b"sample\n"))
                .map_err(|error| EvidenceUnavailable::Unknown(error.to_string()))?;
        }
        if let Some(path) = &self.hold_until
            && (!self.hold_on_signal || path.with_extension("pause").exists())
        {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path.with_extension("entered"))
                .and_then(|mut marker| marker.write_all(b"enter\n"))
                .map_err(|error| EvidenceUnavailable::Unknown(error.to_string()))?;
            while !path.exists() {
                if boot_ms() >= deadline {
                    return Err(EvidenceUnavailable::Unknown(
                        "fixture source reached its deadline".to_owned(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let mut sample = self.sample(binding, epoch, boot_ms());
        if let Some(gate) = &self.evidence_gate {
            let gate = Arc::clone(gate);
            return Err(EvidenceUnavailable::AwaitingEvidence(Box::new(
                PendingObservation {
                    reference: sample
                        .reference
                        .clone()
                        .expect("fixture sample has identity"),
                    reason: "the original fixture sample is synchronizing".to_owned(),
                    when_available: Box::new(move |deliver| {
                        std::thread::spawn(move || -> Result<(), Box<dyn Error + Send + Sync>> {
                            let (mut stream, _) = gate.accept()?;
                            let mut mode = [0];
                            stream.read_exact(&mut mode)?;
                            if mode == [1] {
                                sample
                                    .reference
                                    .as_mut()
                                    .unwrap()
                                    .id
                                    .push_str("-replacement");
                            }
                            stream.write_all(&[u8::from(deliver(sample)?)])?;
                            Ok(())
                        });
                    }),
                },
            )));
        }
        Ok(sample)
    }
}

fn boot_ms() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000
}
