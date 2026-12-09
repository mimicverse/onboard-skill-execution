// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use prost::{Message, Oneof};

use crate::identity::{Binding, TypeRef, ValueEncoding};

#[derive(Clone, PartialEq, Message)]
pub struct Value {
    #[prost(oneof = "Scalar", tags = "1, 2, 3")]
    pub scalar: Option<Scalar>,
}

#[derive(Clone, Copy, PartialEq, Oneof)]
pub enum Scalar {
    #[prost(bool, tag = "1")]
    Boolean(bool),
    #[prost(sint64, tag = "2")]
    SignedInteger(i64),
    #[prost(message, tag = "3")]
    WalkTarget(WalkTarget),
}

/// A fixed-point planar velocity in body axes. Positive directions are
/// forward, left, and right-hand yaw about the up axis.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct WalkTarget {
    #[prost(sint32, tag = "1")]
    pub forward_mm_per_s: i32,
    #[prost(sint32, tag = "2")]
    pub lateral_mm_per_s: i32,
    #[prost(sint32, tag = "3")]
    pub yaw_mrad_per_s: i32,
}

impl WalkTarget {
    /// The canonical type reference for this payload in a skill contract.
    pub fn type_ref() -> TypeRef {
        TypeRef {
            name: "walk_target".to_owned(),
            version: "1".to_owned(),
            unit: "mm/s,mm/s,mrad/s".to_owned(),
            reference_frame: "body".to_owned(),
            encoding: ValueEncoding::WalkTarget as i32,
        }
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct Observation {
    #[prost(message, optional, tag = "1")]
    pub reference: Option<EvidenceRef>,
    #[prost(message, optional, tag = "2")]
    pub value_type: Option<TypeRef>,
    #[prost(message, optional, tag = "3")]
    pub value: Option<Value>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct EvidenceRef {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(message, optional, tag = "2")]
    pub binding: Option<Binding>,
    #[prost(uint64, tag = "3")]
    pub sampled_at_ms: u64,
    #[prost(uint64, tag = "4")]
    pub valid_until_ms: u64,
    #[prost(string, tag = "5")]
    pub clock_epoch: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_target_v1_wire_layout() {
        let value = Value {
            scalar: Some(Scalar::WalkTarget(WalkTarget {
                forward_mm_per_s: 100,
                lateral_mm_per_s: -20,
                yaw_mrad_per_s: 10,
            })),
        };
        let encoded = [0x1a, 7, 0x08, 0xc8, 0x01, 0x10, 0x27, 0x18, 0x14];
        assert_eq!(value.encode_to_vec(), encoded);
        assert_eq!(Value::decode(encoded.as_slice()).unwrap(), value);
    }
}
