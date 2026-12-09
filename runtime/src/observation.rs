// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use onboard_robot_control_sdk as control;
use onboard_skill_execution_sdk::identity::{Binding, TypeRef, ValueEncoding};
use onboard_skill_execution_sdk::skill::{EvidenceRef, Observation, Scalar, Value};
use rustix::net::SocketAddrUnix;
use serde::Deserialize;

use crate::catalog::valid_type;
use crate::local_io::{DeadlineStream, connect_local};
use crate::{
    EvidenceUnavailable, ObservationCapabilities, ObservationSource, boot_time_ns, now_ms,
};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum SourceSettings {
    WalkMotion(crate::motion::Settings),
    RobotControlJoint {
        socket_path: PathBuf,
        run_binding: String,
        axis: u8,
        joint: String,
        field: JointField,
        value_type: BooleanType,
        valid_for_ms: u64,
    },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JointField {
    TorqueEnabled,
    Alarm,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BooleanType {
    name: String,
    version: String,
    unit: String,
    reference_frame: String,
}

impl SourceSettings {
    pub(crate) fn resolve(self, io_timeout: Duration) -> io::Result<ConfiguredSource> {
        let (socket_path, run_binding, axis, joint, field, value_type, valid_for_ms) = match self {
            Self::WalkMotion(settings) => {
                return settings.resolve(io_timeout).map(ConfiguredSource::Motion);
            }
            Self::RobotControlJoint {
                socket_path,
                run_binding,
                axis,
                joint,
                field,
                value_type,
                valid_for_ms,
            } => (
                socket_path,
                run_binding,
                axis,
                joint,
                field,
                value_type,
                valid_for_ms,
            ),
        };
        let value_type = TypeRef {
            name: value_type.name,
            version: value_type.version,
            unit: value_type.unit,
            reference_frame: value_type.reference_frame,
            encoding: ValueEncoding::Boolean as i32,
        };
        if !socket_path.is_absolute()
            || run_binding.trim().is_empty()
            || joint.trim().is_empty()
            || valid_for_ms == 0
            || now_ms().checked_add(valid_for_ms).is_none()
            || !valid_type(Some(&value_type))
        {
            return Err(invalid("invalid Robot Control joint observation settings"));
        }
        Ok(ConfiguredSource::Joint(Box::new(JointSource {
            address: SocketAddrUnix::new(socket_path)?,
            run_binding,
            axis,
            joint,
            field,
            value_type,
            valid_for_ms,
        })))
    }
}

pub(crate) enum ConfiguredSource {
    Motion(Arc<crate::motion::Source>),
    Joint(Box<JointSource>),
}

impl ConfiguredSource {
    pub(crate) fn capabilities(&self) -> ObservationCapabilities<'_> {
        match self {
            Self::Motion(source) => (source.as_ref() as &dyn ObservationSource).into(),
            Self::Joint(source) => ObservationCapabilities {
                snapshots: true,
                motion: false,
                value_type: Some(&source.value_type),
            },
        }
    }

    pub(crate) fn open(
        self,
        io_timeout: Duration,
        epoch: &str,
    ) -> io::Result<Arc<dyn ObservationSource>> {
        match self {
            Self::Motion(source) => Ok(source),
            Self::Joint(source) => source.open(io_timeout, epoch),
        }
    }
}

pub(crate) struct JointSource {
    address: SocketAddrUnix,
    run_binding: String,
    axis: u8,
    joint: String,
    field: JointField,
    value_type: TypeRef,
    valid_for_ms: u64,
}

impl JointSource {
    fn open(self, io_timeout: Duration, epoch: &str) -> io::Result<Arc<dyn ObservationSource>> {
        let latest = Arc::new(Mutex::new(Err(
            "Robot Control has not published joint feedback",
        )));
        let link = Arc::new(Mutex::new(ObservationLink::default()));
        let first = self.subscribe(epoch, observation_deadline(io_timeout)?, &link, false)?;
        let mut source = Source {
            run_binding: self.run_binding.clone(),
            epoch: epoch.to_owned(),
            value_type: self.value_type.clone(),
            valid_for_ms: self.valid_for_ms,
            latest,
            link,
            reader: None,
        };
        let latest = Arc::clone(&source.latest);
        let link = Arc::clone(&source.link);
        let epoch = source.epoch.clone();
        source.reader = Some(
            thread::Builder::new()
                .name("control-observation".into())
                .spawn(move || {
                    self.read_subscriptions(first, &epoch, io_timeout, &link, &latest)
                })?,
        );
        Ok(Arc::new(source))
    }

    fn read_subscriptions(
        &self,
        mut subscription: Subscription,
        epoch: &str,
        io_timeout: Duration,
        link: &Mutex<ObservationLink>,
        latest: &Mutex<Latest>,
    ) {
        let mut recovery_deadline = None;
        loop {
            let end = JointFeed {
                start: subscription.started_at,
                axis: self.axis,
                joint: &self.joint,
                field: self.field,
                clock: subscription.clock,
            }
            .read(subscription.stream, subscription.next_sequence, latest);
            *latest.lock().unwrap() = Err(end.reason());
            link.lock().unwrap().stream = None;
            let FeedEnd::Disconnected(had_feedback) = end else {
                return;
            };
            if had_feedback || recovery_deadline.is_none() {
                recovery_deadline = observation_deadline(io_timeout).ok();
            }
            let Some(deadline) = recovery_deadline else {
                return;
            };
            if !had_feedback {
                thread::park_timeout(
                    Duration::from_millis(1)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            match self.subscribe(epoch, deadline, link, true) {
                Ok(connected) => subscription = connected,
                Err(_) => {
                    link.lock().unwrap().stream = None;
                    return;
                }
            }
        }
    }

    fn subscribe(
        &self,
        epoch: &str,
        deadline: Instant,
        link: &Mutex<ObservationLink>,
        recovering: bool,
    ) -> io::Result<Subscription> {
        let mut backoff = Duration::from_millis(1);
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Robot Control did not confirm the observation stream within the I/O budget",
                ));
            }
            if link.lock().unwrap().stopped {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match self.connect(epoch, deadline, link) {
                Ok(Some(subscription)) => return Ok(subscription),
                Ok(None) => {}
                Err(error)
                    if recovering
                        && matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionRefused
                                | io::ErrorKind::NotFound
                                | io::ErrorKind::WouldBlock
                        ) => {}
                Err(error) => return Err(error),
            }
            link.lock().unwrap().stream = None;
            // An empty connection provides no grant or rejection category.
            // Reattempt only within the original observation I/O budget.
            thread::park_timeout(backoff.min(deadline.saturating_duration_since(Instant::now())));
            backoff = backoff.saturating_mul(2);
        }
    }

    fn connect(
        &self,
        epoch: &str,
        deadline: Instant,
        link: &Mutex<ObservationLink>,
    ) -> io::Result<Option<Subscription>> {
        let clock = Offset::capture();
        let connecting_at = control::monotonic_ns();
        let socket = connect_local(&self.address)?;
        {
            let mut link = link.lock().unwrap();
            if link.stopped {
                return Err(io::ErrorKind::Interrupted.into());
            }
            link.stream = Some(socket.try_clone()?);
        }
        let mut stream = DeadlineStream::until(socket, deadline);
        let Some(first) = control::read_observation(&mut stream)? else {
            return Ok(None);
        };
        stream.remaining()?;
        let control::Observation::Started {
            binding,
            started_at,
            next_sequence,
        } = first
        else {
            return Err(invalid("Robot Control observation stream did not start"));
        };
        if binding != self.run_binding
            || started_at.boot != epoch
            || started_at.ns < connecting_at
            || started_at.ns > control::monotonic_ns()
            || clock.overlap().is_none()
        {
            return Err(invalid(
                "Robot Control observation stream identity or clock mismatch",
            ));
        }
        let stream = stream.into_inner();
        stream.set_read_timeout(None)?;
        Ok(Some(Subscription {
            stream,
            started_at,
            next_sequence,
            clock,
        }))
    }
}

fn observation_deadline(budget: Duration) -> io::Result<Instant> {
    Instant::now()
        .checked_add(budget)
        .ok_or_else(|| invalid("invalid Robot Control observation I/O budget"))
}

struct Subscription {
    stream: UnixStream,
    started_at: control::BootTime,
    next_sequence: u64,
    clock: Offset,
}

#[derive(Default)]
struct ObservationLink {
    stream: Option<UnixStream>,
    stopped: bool,
}

struct Source {
    run_binding: String,
    epoch: String,
    value_type: TypeRef,
    valid_for_ms: u64,
    latest: Arc<Mutex<Latest>>,
    link: Arc<Mutex<ObservationLink>>,
    reader: Option<JoinHandle<()>>,
}

impl ObservationSource for Source {
    fn value_type(&self) -> Option<&TypeRef> {
        Some(&self.value_type)
    }

    fn evidence_current(&self, evidence: &EvidenceRef) -> bool {
        // The last segment is the original sample time on the provider clock.
        // Feedback accepted on a new stream cannot predate its Started frame.
        let Some(first_ns) = evidence
            .id
            .rsplit_once('/')
            .and_then(|(_, ns)| ns.parse::<u64>().ok())
        else {
            return false;
        };
        evidence.clock_epoch == self.epoch
            && self.latest.lock().unwrap().is_ok_and(|sample| {
                (sample.started_at_ns..=sample.first_ns).contains(&first_ns)
                    && sample.clock.overlap().is_some()
            })
    }

    fn snapshot(
        &self,
        binding: &Binding,
        clock_epoch: &str,
        deadline_ms: u64,
    ) -> Result<Observation, EvidenceUnavailable> {
        let unknown = |reason: &str| EvidenceUnavailable::Unknown(reason.to_owned());
        let sample = (*self.latest.lock().unwrap()).map_err(unknown)?;
        let now = now_ms();
        if clock_epoch != self.epoch || sample.clock.overlap().is_none() {
            return Err(unknown("Robot Control observation clock changed"));
        }
        let valid_until_ms = sample.sampled_at_ms.saturating_add(self.valid_for_ms);
        if deadline_ms <= now || valid_until_ms <= now {
            return Err(unknown(
                "Robot Control joint feedback is outside its evidence window",
            ));
        }
        Ok(Observation {
            reference: Some(EvidenceRef {
                id: format!(
                    "{}/{}/{}/{}/{}",
                    self.run_binding,
                    sample.transaction.generation,
                    sample.transaction.request,
                    sample.axis,
                    sample.first_ns,
                ),
                binding: Some(binding.clone()),
                sampled_at_ms: sample.sampled_at_ms,
                valid_until_ms,
                clock_epoch: self.epoch.clone(),
            }),
            value_type: Some(self.value_type.clone()),
            value: Some(Value {
                scalar: Some(Scalar::Boolean(sample.value)),
            }),
        })
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        {
            let mut link = self.link.lock().unwrap();
            link.stopped = true;
            if let Some(stream) = link.stream.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        if let Some(reader) = self.reader.take() {
            reader.thread().unpark();
            let _ = reader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_feedback_keeps_the_joint_sequence_without_changing_the_sample() -> io::Result<()> {
        let stamp = || control::BootTime {
            boot: "fixture-boot".into(),
            ns: control::monotonic_ns(),
        };
        for second_feedback in [false, true] {
            let feed = JointFeed {
                start: stamp(),
                axis: 17,
                joint: "fixture-joint",
                field: JointField::TorqueEnabled,
                clock: Offset::capture(),
            };
            let (stream, mut provider) = UnixStream::pair()?;
            let feedback = |sequence, enabled| {
                let at = stamp();
                control::Observation::Feedback {
                    sequence,
                    transaction: control::DeviceTransaction {
                        generation: 18,
                        request: sequence,
                    },
                    started_at: at.clone(),
                    finished_at: at.clone(),
                    synchronized: true,
                    samples: vec![(
                        17,
                        Some("fixture-joint".into()),
                        control::JointObservation::Measured {
                            first_observed_at: at.clone(),
                            last_observed_at: at,
                            position_rad: None,
                            velocity_rad_per_s: None,
                            torque_enabled: enabled,
                            alarm: false,
                        },
                    )],
                }
            };
            control::send_observation(&mut provider, &feedback(1, true))?;
            let gimbal_at = stamp();
            control::send_observation(
                &mut provider,
                &control::Observation::GimbalFeedback {
                    sequence: 2,
                    grant: 6,
                    device_generation: 20,
                    device_frame_sequence: 7,
                    observed_at: gimbal_at.clone(),
                    state: 0,
                    active_axis: 0,
                    calibrated_mask: 0,
                    fault: 0,
                    uptime_ms: 1,
                    last_request_sequence: 0,
                    estimate: Some(control::GimbalEstimate {
                        yaw_deg: 1.0,
                        pitch_deg: 2.0,
                        yaw_rate_deg_per_s: 0.0,
                        pitch_reference: Some(control::GimbalPitchReference::CommandCenter),
                    }),
                    body_joints_supported: Some(true),
                    body_joints: Some(control::GimbalBodyJoints {
                        roll_deg: 3.0,
                        roll_rate_deg_per_s: 0.0,
                        yaw_target_deg: 1.0,
                        pitch_target_deg: 2.0,
                        roll_target_deg: 3.0,
                        valid_until: control::BootTime {
                            boot: gimbal_at.boot,
                            ns: gimbal_at.ns + 10_000_000,
                        },
                    }),
                },
            )?;
            let observed_at = stamp();
            let body_feedback = control::BodyFeedbackSample {
                first_observed_at: observed_at.clone(),
                last_observed_at: observed_at.clone(),
                valid_until: control::BootTime {
                    boot: observed_at.boot,
                    ns: observed_at.ns + 10_000_000,
                },
                angular_velocity_rad_per_s: [0.0; 3],
                projected_gravity: [0.0, 0.0, -1.0],
            };
            for (sequence, sample) in [(3, Some(body_feedback)), (4, None)] {
                control::send_observation(
                    &mut provider,
                    &control::Observation::BodyFeedback {
                        sequence,
                        binding: "fixture-binding".into(),
                        sample,
                    },
                )?;
            }
            let standby_at = stamp();
            let standby_feedback = control::StandbyFeedbackSample {
                started_at: standby_at.clone(),
                finished_at: standby_at.clone(),
                valid_until: control::BootTime {
                    boot: standby_at.boot.clone(),
                    ns: standby_at.ns + 10_000_000,
                },
                synchronized: true,
                samples: vec![(
                    17,
                    Some("fixture-joint".into()),
                    control::JointObservation::Measured {
                        first_observed_at: standby_at.clone(),
                        last_observed_at: standby_at,
                        position_rad: None,
                        velocity_rad_per_s: None,
                        torque_enabled: false,
                        alarm: false,
                    },
                )],
            };
            for (sequence, sample) in [(5, Some(standby_feedback)), (6, None)] {
                control::send_observation(
                    &mut provider,
                    &control::Observation::StandbyFeedback {
                        sequence,
                        binding: "fixture-binding".into(),
                        sample,
                    },
                )?;
            }
            if second_feedback {
                control::send_observation(&mut provider, &feedback(7, false))?;
            }
            drop(provider);
            let latest = Mutex::new(Err("no joint feedback"));
            assert!(matches!(
                feed.read(stream, 1, &latest),
                FeedEnd::Disconnected(true)
            ));
            let sample = latest.into_inner().unwrap().unwrap();
            assert_eq!(sample.value, !second_feedback);
            assert_eq!(
                sample.transaction.request,
                if second_feedback { 7 } else { 1 }
            );
        }
        Ok(())
    }
}

type Latest = Result<Sample, &'static str>;

#[derive(Clone, Copy)]
struct Sample {
    transaction: control::DeviceTransaction,
    axis: u8,
    started_at_ns: u64,
    first_ns: u64,
    sampled_at_ms: u64,
    clock: Offset,
    value: bool,
}

enum FeedEnd {
    Disconnected(bool),
    Invalid(&'static str),
}

impl FeedEnd {
    fn reason(&self) -> &'static str {
        match self {
            Self::Disconnected(_) => "Robot Control observation stream disconnected",
            Self::Invalid(reason) => reason,
        }
    }
}

struct JointFeed<'a> {
    start: control::BootTime,
    axis: u8,
    joint: &'a str,
    field: JointField,
    clock: Offset,
}

impl JointFeed<'_> {
    fn read(&self, mut stream: UnixStream, mut expected: u64, latest: &Mutex<Latest>) -> FeedEnd {
        let mut had_feedback = false;
        loop {
            let frame = match control::read_observation(&mut stream) {
                Ok(Some(frame)) => frame,
                Ok(None) => return FeedEnd::Disconnected(had_feedback),
                Err(_) => return FeedEnd::Invalid("Robot Control observation frame read failed"),
            };
            let sequence = match frame {
                control::Observation::Feedback { sequence, .. }
                | control::Observation::GimbalFeedback { sequence, .. }
                | control::Observation::BodyFeedback { sequence, .. }
                | control::Observation::StandbyFeedback { sequence, .. }
                | control::Observation::TeachingFeedback { sequence, .. }
                | control::Observation::TeachingEnded { sequence, .. }
                | control::Observation::Receipt { sequence, .. } => sequence,
                control::Observation::Started { .. } => {
                    return FeedEnd::Invalid("Robot Control restarted the observation stream");
                }
            };
            if sequence < expected {
                return FeedEnd::Invalid("Robot Control observation sequences moved backwards");
            }
            let Some(next) = sequence.checked_add(1) else {
                return FeedEnd::Invalid("Robot Control observation sequences were exhausted");
            };
            let Some(clock) = self.clock.overlap() else {
                return FeedEnd::Invalid("Robot Control observation clock changed");
            };
            if sequence > expected {
                *latest.lock().unwrap() = Err("Robot Control observation sequence gap");
            } else if let control::Observation::Feedback {
                transaction,
                started_at,
                finished_at,
                samples,
                ..
            } = frame
            {
                let sample = self.sample(transaction, started_at, finished_at, samples, clock);
                had_feedback |= sample.is_ok();
                *latest.lock().unwrap() = sample;
            }
            expected = next;
        }
    }

    fn sample(
        &self,
        transaction: control::DeviceTransaction,
        started: control::BootTime,
        finished: control::BootTime,
        samples: Vec<(u8, Option<String>, control::JointObservation)>,
        clock: Offset,
    ) -> Latest {
        let mut samples = samples
            .into_iter()
            .filter(|(axis, _, _)| *axis == self.axis);
        let Some((
            _,
            Some(joint),
            control::JointObservation::Measured {
                first_observed_at: first,
                last_observed_at: last,
                torque_enabled,
                alarm,
                ..
            },
        )) = samples.next()
        else {
            return Err("Robot Control did not measure the configured axis");
        };
        if joint != self.joint || samples.next().is_some() {
            return Err("Robot Control joint feedback does not match the configured axis");
        }
        if [&started, &first, &last, &finished]
            .into_iter()
            .any(|time| time.boot != self.start.boot)
            || !(self.start.ns <= started.ns
                && started.ns <= first.ns
                && first.ns <= last.ns
                && last.ns <= finished.ns
                && finished.ns <= control::monotonic_ns())
        {
            return Err("Robot Control joint feedback has invalid sample times");
        }
        let sampled_at_ms = first
            .ns
            .checked_add(clock.earliest)
            .ok_or("Robot Control sample time exceeds the boot clock")?
            / 1_000_000;
        Ok(Sample {
            transaction,
            axis: self.axis,
            started_at_ns: self.start.ns,
            first_ns: first.ns,
            sampled_at_ms,
            clock,
            value: match self.field {
                JointField::TorqueEnabled => torque_enabled,
                JointField::Alarm => alarm,
            },
        })
    }
}

/// Enclose the boot-minus-monotonic offset in two monotonic reads. Use the
/// earliest compatible time so the conversion can never extend sample life.
#[derive(Clone, Copy)]
struct Offset {
    earliest: u64,
    latest: u64,
}

impl Offset {
    fn capture() -> Self {
        let before = control::monotonic_ns();
        let boot = boot_time_ns();
        let after = control::monotonic_ns();
        Self {
            earliest: boot.saturating_sub(after),
            latest: boot.saturating_sub(before),
        }
    }

    fn overlap(self) -> Option<Self> {
        let current = Self::capture();
        let earliest = self.earliest.max(current.earliest);
        let latest = self.latest.min(current.latest);
        (earliest <= latest).then_some(Self { earliest, latest })
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
