// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use onboard_skill_execution_sdk::skill::{
    CheckedEffect, CheckedVerdict, EffectChecker, EffectInput, Fact, ProgramInput, ProgramOutput,
    Scalar, SkillProgram, Value,
};

struct ReadObservation;

impl SkillProgram for ReadObservation {
    fn run(input: ProgramInput) -> ProgramOutput {
        let Some(observation) = input.observation else {
            return ProgramOutput::Unknown {
                facts: Vec::new(),
                reason: "observation is absent".to_owned(),
            };
        };
        let target = input.target.and_then(|target| target.scalar);
        if input.choice.is_some()
            && (input.answered_event_id.is_none() || target == Some(Scalar::Boolean(false)))
        {
            return ProgramOutput::AwaitingChoice {
                reason: "the observation is available for a continuation choice".to_owned(),
            };
        }
        // A negative test target deliberately disagrees with the immutable observation.
        let value = match (target, observation.value) {
            (Some(Scalar::WalkTarget(target)), _) => Some(Value {
                scalar: Some(Scalar::SignedInteger(i64::from(target.forward_mm_per_s))),
            }),
            (
                Some(Scalar::Boolean(false)),
                Some(Value {
                    scalar: Some(Scalar::SignedInteger(sample)),
                }),
            ) => Some(Value {
                scalar: Some(Scalar::SignedInteger(sample.wrapping_add(1))),
            }),
            (
                Some(Scalar::Boolean(false)),
                Some(Value {
                    scalar: Some(Scalar::Boolean(sample)),
                }),
            ) => Some(Value {
                scalar: Some(Scalar::Boolean(!sample)),
            }),
            (_, value) => value,
        };
        ProgramOutput::Completed(vec![Fact {
            slot: "reading".to_owned(),
            value_type: observation.value_type,
            value,
            evidence: observation.reference.into_iter().collect(),
        }])
    }
}

struct VerifyObservation;

impl EffectChecker for VerifyObservation {
    fn check(input: EffectInput) -> Vec<CheckedVerdict> {
        let observation = input
            .input
            .as_ref()
            .and_then(|input| input.observation.as_ref());
        let fact = input
            .program
            .as_ref()
            .and_then(|program| program.facts.first());
        let (status, reason, evidence) = match (observation, fact) {
            (Some(sample), Some(fact)) if sample.reference.is_some() && sample.value.is_some() => {
                if sample.value == fact.value
                    && sample.value_type == fact.value_type
                    && sample.reference.as_slice() == fact.evidence
                {
                    (CheckedEffect::Established, "", fact.evidence.clone())
                } else {
                    (
                        CheckedEffect::Refuted,
                        "result differs from the retained observation",
                        sample.reference.clone().into_iter().collect(),
                    )
                }
            }
            _ => (
                CheckedEffect::Unknown,
                "the result or observation is absent",
                Vec::new(),
            ),
        };
        vec![CheckedVerdict {
            slot: "reading".to_owned(),
            status,
            reason: reason.to_owned(),
            evidence,
        }]
    }
}

onboard_skill_execution_sdk::export_read_only_skill!(ReadObservation, VerifyObservation);
