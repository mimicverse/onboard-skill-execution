// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use onboard_robot_control_sdk::monotonic_ns;
use onboard_skill_execution_sdk::identity::Binding;
use onboard_skill_execution_sdk::motion::{MotionBasis, MotionReply, MotionRequest};
use onboard_skill_execution_sdk::skill::Observation;
use onboard_skill_execution_sdk::wire::{read_frame, write_frame};
use prost::Message;
use rustix::net::{SocketAddrUnix, sockopt::socket_peercred};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::catalog::hex_digest;
use crate::local_io::{DeadlineStream, connect_local};
use crate::{EvidenceUnavailable, MotionSource, ObservationSource, now_ms};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    socket_path: PathBuf,
    provider_uid: u32,
    machine: String,
    reference_frame: String,
    reference_point: String,
    calibration_version: String,
    calibration_sha256: String,
    stop_witness: Option<StopWitnessSettings>,
}

impl Settings {
    fn validate(&self) -> io::Result<(SocketAddrUnix, [u8; 32])> {
        let calibration = hex_digest(&self.calibration_sha256).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid motion calibration SHA-256",
            )
        })?;
        if !self.socket_path.is_absolute()
            || [
                &self.machine,
                &self.reference_frame,
                &self.reference_point,
                &self.calibration_version,
            ]
            .iter()
            .any(|value| value.trim().is_empty())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid motion source settings",
            ));
        }
        if let Some(stop) = &self.stop_witness {
            stop.validate()?;
        }
        Ok((SocketAddrUnix::new(&self.socket_path)?, calibration))
    }

    pub(crate) fn resolve(self, io_timeout: Duration) -> io::Result<Arc<Source>> {
        let (address, calibration) = self.validate()?;
        Ok(Arc::new(Source {
            address,
            provider_uid: self.provider_uid,
            basis: MotionBasis {
                machine: self.machine,
                reference_frame: self.reference_frame,
                reference_point: self.reference_point,
                calibration_version: self.calibration_version,
                calibration_sha256: calibration.to_vec(),
            },
            io_timeout,
            stop_witness: self.stop_witness,
        }))
    }
}

pub(crate) struct Source {
    address: SocketAddrUnix,
    provider_uid: u32,
    basis: MotionBasis,
    io_timeout: Duration,
    stop_witness: Option<StopWitnessSettings>,
}

impl ObservationSource for Source {
    fn supports_snapshots(&self) -> bool {
        false
    }

    fn motion_source(&self) -> Option<&dyn MotionSource> {
        Some(self)
    }

    fn snapshot(&self, _: &Binding, _: &str, _: u64) -> Result<Observation, EvidenceUnavailable> {
        Err(EvidenceUnavailable::Unknown(
            "the motion provider supplies completed windows".into(),
        ))
    }
}

impl Source {
    pub(crate) fn basis(&self) -> &MotionBasis {
        &self.basis
    }

    fn exchange<Request: Message, Reply: Message + Default>(
        &self,
        request: &Request,
        deadline_ms: u64,
    ) -> io::Result<Reply> {
        let budget = self
            .io_timeout
            .min(Duration::from_millis(deadline_ms.saturating_sub(now_ms())));
        let deadline = Instant::now()
            .checked_add(budget)
            .filter(|_| !budget.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "motion deadline reached"))?;
        let phase = |stage| {
            move |error: io::Error| io::Error::new(error.kind(), format!("{stage}: {error}"))
        };
        let socket = connect_local(&self.address).map_err(phase("connect motion socket"))?;
        if socket_peercred(&socket)?.uid.as_raw() != self.provider_uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "motion provider UID mismatch",
            ));
        }
        let mut socket = DeadlineStream::until(socket, deadline);
        write_frame(&mut socket, request).map_err(phase("write motion request"))?;
        let reply = read_frame(&mut socket).map_err(phase("read motion reply"))?;
        if Instant::now() >= deadline || now_ms() >= deadline_ms {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "motion deadline reached",
            ));
        }
        Ok(reply)
    }
}

impl MotionSource for Source {
    fn supports_stop_witness(&self) -> bool {
        self.stop_witness.is_some()
    }

    fn wait_for_stop(
        &self,
        run_binding: &str,
        clock_epoch: &str,
        generation: u64,
        resources: &[String],
        release_received_at_ns: Option<u64>,
        deadline_ms: u64,
    ) -> Result<(), String> {
        self.wait_for_stop_witness(
            run_binding,
            clock_epoch,
            generation,
            resources,
            release_received_at_ns,
            deadline_ms,
        )
    }

    fn read(&self, request: &MotionRequest) -> Result<MotionReply, String> {
        let reply: MotionReply = self
            .exchange(request, request.deadline_ms)
            .map_err(|error| format!("motion provider: {error}"))?;
        if reply.basis.as_ref() != Some(&self.basis) {
            return Err("motion provider basis does not match the configured source".into());
        }
        Ok(reply)
    }
}

/// Projected by the launcher from the actual Control scene and StopWindow inputs.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopWitnessSettings {
    scene_sha256: String,
    max_feedback_age_ns: u64,
    max_sample_gap_ns: u64,
    minimum_duration_ns: u64,
    stopped_velocity_rad_per_s: f64,
}

impl StopWitnessSettings {
    fn validate(&self) -> io::Result<()> {
        if hex_digest(&self.scene_sha256).is_none()
            || self.max_feedback_age_ns <= self.minimum_duration_ns
            || self.minimum_duration_ns == 0
            || self.max_sample_gap_ns == 0
            || !self.stopped_velocity_rad_per_s.is_finite()
            || self.stopped_velocity_rad_per_s <= 0.0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid simulation stop witness settings",
            ));
        }
        Ok(())
    }
}

#[derive(Message)]
struct WitnessRequest {
    #[prost(uint32, tag = "1")]
    version: u32,
    #[prost(uint64, tag = "4")]
    deadline_ms: u64,
    #[prost(bytes = "vec", tag = "6")]
    body: Vec<u8>,
}

#[derive(Message)]
struct WitnessReply {
    #[prost(bytes = "vec", tag = "6")]
    body: Vec<u8>,
}

#[derive(Deserialize)]
struct StopPage {
    generation: String,
    torque_off_ns: String,
    samples: Vec<StopFrame>,
    next: Option<usize>,
    truncated: bool,
}

#[derive(Deserialize)]
struct StopFrame {
    step: u64,
    first_observed_ns: String,
    last_observed_ns: String,
    axes: Vec<StopAxis>,
}

#[derive(Deserialize)]
struct StopAxis {
    joint: String,
    torque_off: bool,
    velocity_rad_per_s: f64,
}

impl Source {
    fn stop_reply(
        &self,
        identity: &Value,
        action: Value,
        deadline_ms: u64,
    ) -> Result<Value, String> {
        let mut request = identity.clone();
        request["action"] = action;
        let request = WitnessRequest {
            version: onboard_skill_execution_sdk::motion::VERSION,
            deadline_ms,
            body: serde_json::to_vec(&request).map_err(|error| error.to_string())?,
        };
        let frame: WitnessReply = loop {
            match self.exchange(&request, deadline_ms) {
                Ok(frame) => break frame,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::TimedOut
                    ) =>
                {
                    if now_ms() >= deadline_ms {
                        return Err(format!(
                            "simulation stop witness I/O deadline reached: {error}"
                        ));
                    }
                    // Ready and Stop are read-only. Reconnect for the same page on
                    // the next deadline clock tick, with the original time limit.
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(format!("simulation stop witness: {error}")),
            }
        };
        let reply: Value =
            serde_json::from_slice(&frame.body).map_err(|error| error.to_string())?;
        if let Some(reason) = reply.get("unavailable") {
            return Err(format!("simulation stop witness unavailable: {reason}"));
        }
        if reply.get("world") != identity.get("run_binding")
            || ["scene_sha256", "clock_epoch", "time_namespace"]
                .iter()
                .any(|key| reply.get(key) != identity.get(key))
        {
            return Err("simulation stop witness identity did not match".into());
        }
        Ok(reply)
    }

    fn wait_for_stop_witness(
        &self,
        run_binding: &str,
        clock_epoch: &str,
        generation: u64,
        resources: &[String],
        release_received_at_ns: Option<u64>,
        deadline_ms: u64,
    ) -> Result<(), String> {
        let stop = self
            .stop_witness
            .as_ref()
            .ok_or("no simulation stop witness is configured")?;
        let now = monotonic_ns();
        let after = release_received_at_ns.unwrap_or(now);
        if after > now {
            return Err(
                "ordinary Release confirmation time is outside the current monotonic clock".into(),
            );
        }
        let deadline_ms =
            deadline_ms
                .min(now_ms().saturating_add(
                    u64::try_from(self.io_timeout.as_millis()).unwrap_or(u64::MAX),
                ));
        let namespace = std::fs::metadata("/proc/self/ns/time")
            .map_err(|error| format!("simulation time namespace: {error}"))?
            .ino();
        let identity = json!({
            "run_binding": run_binding, "clock_epoch": clock_epoch, "time_namespace": namespace,
            "scene_sha256": stop.scene_sha256,
        });
        let ready = self.stop_reply(&identity, json!({"kind": "ready"}), deadline_ms)?;
        let period = ready["stop_timestep_ns"]
            .as_u64()
            .filter(|period| *period > 0 && *period <= stop.max_sample_gap_ns)
            .filter(|_| ready["stop_ready"].as_bool() == Some(true))
            .ok_or("simulation stop witness is not ready")?;
        let capacity = ready["stop_capacity_samples"]
            .as_u64()
            .filter(|count| (1..=256).contains(count))
            .ok_or("invalid simulation stop witness capacity")? as usize;
        let expected_generation = generation.to_string();
        let mut frames = Vec::new();
        while now_ms() < deadline_ms {
            let offset = frames.len();
            let page: StopPage = serde_json::from_value(self.stop_reply(
                &identity,
                json!({"kind": "stop", "generation": generation, "offset": offset}),
                deadline_ms,
            )?)
            .map_err(|error| format!("invalid simulation stop page: {error}"))?;
            if page.generation != expected_generation
                || page.samples.len() > capacity - offset
                || page.next.is_some_and(|next| {
                    page.samples.is_empty() || next != offset + page.samples.len()
                })
            {
                return Err("simulation stop witness generation or coverage did not match".into());
            }
            let torque_off = page
                .torque_off_ns
                .parse::<u64>()
                .map_err(|_| "invalid simulation torque-off time")?;
            frames.extend(page.samples);
            if page.next.is_some() {
                continue;
            }
            if stop.qualifies(
                &frames,
                resources,
                after.max(torque_off),
                monotonic_ns(),
                period,
            ) {
                return Ok(());
            }
            if page.truncated || frames.len() == capacity {
                break;
            }
            // Sample on the plant's existing grid within the Start and I/O deadlines.
            let left = deadline_ms.saturating_sub(now_ms());
            std::thread::sleep(Duration::from_nanos(period).min(Duration::from_millis(left)));
        }
        Err("no fresh same-generation stop window before the handoff deadline".into())
    }
}

impl StopWitnessSettings {
    fn qualifies(
        &self,
        frames: &[StopFrame],
        resources: &[String],
        after: u64,
        now: u64,
        period: u64,
    ) -> bool {
        let mut window = None;
        let mut prior = None;
        for frame in frames {
            let bounds = frame
                .first_observed_ns
                .parse::<u64>()
                .ok()
                .zip(frame.last_observed_ns.parse::<u64>().ok());
            let eligible = bounds.filter(|(first, last)| {
                after < *first
                    && first <= last
                    && *last <= now
                    && now - first < self.max_feedback_age_ns
                    && frame.axes.iter().map(|axis| &axis.joint).eq(resources)
                    && frame.axes.iter().all(|axis| {
                        axis.torque_off
                            && axis.velocity_rad_per_s.is_finite()
                            && axis.velocity_rad_per_s.abs() <= self.stopped_velocity_rad_per_s
                    })
            });
            let Some((first, last)) = eligible else {
                window = None;
                prior = None;
                continue;
            };
            if !prior.is_some_and(|(step, finish): (u64, u64)| {
                step.checked_add(1) == Some(frame.step)
                    && first > finish
                    && first - finish <= self.max_sample_gap_ns
            }) {
                window = Some(frame.step);
            }
            prior = Some((frame.step, last));
        }
        window.zip(prior).is_some_and(|(first, (last, _))| {
            last.saturating_sub(first).saturating_mul(period) >= self.minimum_duration_ns
        })
    }
}
