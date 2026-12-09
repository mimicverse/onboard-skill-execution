// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

//! The Skill Execution entry for an Onboard-managed provider process.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::os::fd::AsFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use onboard_skill_execution_sdk::skill::{Scalar, Value, WalkTarget};
use onboard_skill_execution_sdk::task::{
    AdmissionState as TaskAdmissionState, QueryTask, TaskQuery,
};
use onboard_skill_execution_sdk::wire::{self, Operation, Outcome, Request};
use rustix::net::{SocketAddrUnix, sockopt::socket_peercred};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::{EntrySelection, format_digest};
use crate::guest::GuestEngine;
use crate::local_io::{DeadlineStream, connect_local};
use crate::observation::{ConfiguredSource, SourceSettings};
use crate::store::AdmissionState;
use crate::{
    Access, Config, ControlBinding, DecisionProvider, DeviceReadbackLimits, Error,
    LibrarySelection, Limits, MemoryRevision, MethodStep, ObservationSource, PreparedRuntime,
    Result, RobotControl, S2DecisionPort, SelectPreferred, TaskMethod, clock_epoch,
};

mod catalog_report;

use catalog_report::ReportAssets;

/// Reads the committed admission gate from the expected live Task service.
pub fn check_admission(
    endpoint: &Path,
    expected_pid: i32,
    expected_uid: u32,
    timeout: Duration,
) -> Result<serde_json::Value> {
    if !endpoint.is_absolute() || expected_pid <= 0 || timeout.is_zero() {
        return Err(Error::config(
            "admission status requires an absolute socket, PID, and positive timeout",
        ));
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| Error::config("admission status timeout is out of range"))?;
    let socket = connect_local(&SocketAddrUnix::new(endpoint).map_err(io::Error::from)?)?;
    let peer = socket_peercred(&socket).map_err(io::Error::from)?;
    if peer.pid.as_raw_pid() != expected_pid || peer.uid.as_raw() != expected_uid {
        return Err(Error::config(
            "Task socket peer identity does not match the expected PID and UID",
        ));
    }
    let mut stream = DeadlineStream::until(socket, deadline);
    let operation = Operation::QueryTask(QueryTask {
        query: Some(TaskQuery::AdmissionStatus(())),
    });
    wire::write_frame(
        &mut stream,
        &Request::for_operation(operation.interface(), operation),
    )?;
    let reply: wire::Reply = wire::read_frame(&mut stream)?;
    stream.remaining()?;
    let status = match reply.outcome {
        Some(Outcome::TaskAdmissionStatus(status)) => status,
        Some(Outcome::Failure(failure)) => {
            return Err(Error::config(&format!(
                "admission status was rejected ({:?}): {}",
                failure.code(),
                failure.detail
            )));
        }
        _ => return Err(Error::config("unexpected admission status reply")),
    };
    let state = match status.state() {
        TaskAdmissionState::Prepared => "prepared",
        TaskAdmissionState::Open => "open",
        TaskAdmissionState::Closed => "closed",
        TaskAdmissionState::Unspecified => return Err(Error::config("invalid admission state")),
    };
    let release = status
        .release
        .filter(|release| release.sha256.len() == 32)
        .ok_or_else(|| Error::config("admission status is missing a verified release digest"))?;
    if status.generation == 0 || status.clock_epoch.is_empty() {
        return Err(Error::config(
            "admission status is missing a generation or clock epoch",
        ));
    }
    Ok(serde_json::json!({
        "state": state,
        "generation": status.generation,
        "clock_epoch": status.clock_epoch,
        "release_sha256": format_digest(&release.sha256),
        "peer_pid": peer.pid.as_raw_pid(),
        "peer_uid": peer.uid.as_raw(),
    }))
}

/// Managed profile schema accepted by this entry.
pub const PROFILE_VERSION: u32 = include!("profile-version");

/// Ports resolved by the assembly for its selected providers.
pub struct Providers {
    pub sources: BTreeMap<String, Arc<dyn ObservationSource>>,
    pub task_methods: Vec<TaskMethod>,
}

/// Readiness follows Store recovery and listener setup. A prepared generation
/// keeps admissions closed until activation. Draining closes the generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ready { generation: u64 },
    Prepared { generation: u64 },
    Activated { generation: u64 },
    Draining,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Selects the initial admission state for the supervised process.
pub enum Startup {
    Ordinary,
    Prepared,
}

/// A validated reference to one Onboard-resolved provider configuration.
pub struct Profile(Resolved);

enum Sources {
    Configured(BTreeMap<String, ConfiguredSource>),
    Injected(BTreeMap<String, Arc<dyn ObservationSource>>),
}

impl Sources {
    fn validate<M>(&self, runtime: &PreparedRuntime<M>) -> Result<()> {
        match self {
            Self::Configured(sources) => {
                runtime.validate_sources(sources, ConfiguredSource::capabilities)
            }
            Self::Injected(sources) => {
                runtime.validate_sources(sources, |source| source.as_ref().into())
            }
        }
    }

    fn open(
        self,
        timeout: Duration,
        epoch: &str,
    ) -> Result<BTreeMap<String, Arc<dyn ObservationSource>>> {
        match self {
            Self::Injected(sources) => Ok(sources),
            Self::Configured(sources) => sources
                .into_iter()
                .map(|(name, source)| {
                    let source = source.open(timeout, epoch).map_err(|error| {
                        Error::Configuration(format!("observation source {name}: {error}"))
                    })?;
                    Ok((name, source))
                })
                .collect(),
        }
    }
}

struct PreparedProfile<M = wasmi::Module> {
    runtime: PreparedRuntime<M>,
    sources: Sources,
    installation_root: PathBuf,
    library_manifest: PathBuf,
    socket_path: PathBuf,
    drain_timeout: Duration,
}

impl Profile {
    /// Reads the resolved settings written by Onboard. Relative asset paths are
    /// relative to the installation root, which is the provider working directory.
    pub fn load(path: &Path) -> Result<Self> {
        Self::decode(std::fs::File::open(path)?)
    }

    /// Reports the validated profile's requirements for an offline installation.
    pub fn check_config(path: &Path) -> Result<serde_json::Value> {
        let bytes = std::fs::read(path)?;
        let profile = Self::decode(bytes.as_slice())?;
        let endpoint = profile
            .0
            .robot_control
            .as_ref()
            .map(|control| control.socket_path.clone());
        let (prepared, _) =
            profile.prepare_service(None, |_, selected| ReportAssets::from(selected))?;
        let mut requirements = Vec::new();
        if let Some((socket_path, control)) = endpoint.zip(prepared.runtime.robot_control.as_ref())
        {
            requirements.push(serde_json::json!({
                "socket_path": socket_path,
                "connections": control.required_connections()?,
                "dispatch": control.bindings.values().collect::<Vec<_>>(),
            }));
        }
        let bridge_endpoints: BTreeSet<_> = prepared
            .runtime
            .task_methods
            .values()
            .filter_map(|method| match &method.decision {
                Some(DecisionProvider::S2(port)) => Some(port.bridge_endpoint()),
                _ => None,
            })
            .collect();
        let delivered_release = format_digest(&prepared.runtime.catalog.reference.sha256);
        let s2_requirements: Vec<_> = bridge_endpoints
            .into_iter()
            .map(|(socket_path, frame_bytes)| {
                serde_json::json!({
                    "socket_path": socket_path,
                    "frame_bytes": frame_bytes,
                    "release_digest": delivered_release,
                })
            })
            .collect();
        Ok(serde_json::json!({
            "config_sha256": format!("{:x}", Sha256::digest(&bytes)),
            "task_api": {
                "socket_path": prepared.socket_path,
                "principal_uids": prepared.runtime.principals.keys().collect::<Vec<_>>(),
            },
            "control_skill_endpoint_offers": [],
            "control_skill_endpoint_requirements": requirements,
            "motion_qualification": prepared.motion_qualification(&delivered_release)?,
            "skill_catalog": prepared.skill_catalog(&delivered_release)?,
            "s2_bridge_requirements": s2_requirements,
        }))
    }

    fn decode(reader: impl io::Read) -> Result<Self> {
        let resolved: Resolved = serde_json::from_reader(reader)
            .map_err(|error| Error::Configuration(format!("invalid managed profile: {error}")))?;
        let Resolved {
            schema_version,
            socket_path,
            database_path,
            drain_timeout,
            ..
        } = &resolved;
        if *schema_version != PROFILE_VERSION {
            return Err(Error::config("unsupported managed profile schema version"));
        }
        if drain_timeout.is_zero() || Instant::now().checked_add(*drain_timeout).is_none() {
            return Err(Error::config("a valid drain timeout is required"));
        }
        let (socket_parent, _) = service_file_path(socket_path)?;
        let (database_parent, _) = service_file_path(database_path)?;
        if directory_trees_overlap(socket_parent, database_parent) {
            return Err(Error::config(
                "the Task socket and database require separate directory trees",
            ));
        }
        SocketAddr::from_pathname(socket_path)?;
        Ok(Self(resolved))
    }

    /// Runs the systemd provider in its own managed runtime directory.
    /// The durable SQLite store belongs in the configured persistent directory.
    pub fn serve_systemd(mut self, providers: Option<Providers>, startup: Startup) -> Result<()> {
        let runtime = std::env::var_os("RUNTIME_DIRECTORY")
            .ok_or_else(|| Error::config("a systemd RuntimeDirectory is required"))?;
        let state = std::env::var_os("STATE_DIRECTORY")
            .ok_or_else(|| Error::config("a systemd StateDirectory is required"))?;
        self.0.database_path = verify_storage(
            &self.0.socket_path,
            &self.0.database_path,
            Path::new(&runtime),
            Path::new(&state),
        )?;
        let endpoint = std::env::var_os("NOTIFY_SOCKET")
            .ok_or_else(|| Error::config("a systemd notification socket is required"))?;
        let address = match endpoint.as_encoded_bytes().strip_prefix(b"@") {
            Some(name) => SocketAddr::from_abstract_name(name)?,
            None => SocketAddr::from_pathname(endpoint)?,
        };
        let (prepared, guest) = self.prepare_service(providers, |module, _| module)?;
        let notify = UnixDatagram::unbound()?;
        notify.connect_addr(&address)?;
        let notify = |status| {
            let message = match status {
                Status::Ready { generation } => {
                    format!("READY=1\nSTATUS=Admission generation {generation} is ready")
                }
                Status::Prepared { generation } => {
                    format!("READY=1\nSTATUS=Admission generation {generation} is prepared")
                }
                Status::Activated { generation } => {
                    format!("STATUS=Admission generation {generation} is ready")
                }
                Status::Draining => {
                    "STOPPING=1\nSTATUS=Admission closed and waiting for admitted work".to_owned()
                }
            };
            notify.send(message.as_bytes())?;
            Ok(())
        };
        let (stop, signal) = UnixStream::pair()?;
        let (activate, activate_signal) = UnixStream::pair()?;
        let stop_registration =
            signal_hook::low_level::pipe::register(signal_hook::consts::SIGTERM, signal)?;
        let served =
            signal_hook::low_level::pipe::register(signal_hook::consts::SIGUSR1, activate_signal)
                .map(|registration| {
                    let served = prepared.serve(
                        guest,
                        &stop,
                        (startup == Startup::Prepared).then_some(&activate),
                        notify,
                    );
                    signal_hook::low_level::unregister(registration);
                    served
                });
        signal_hook::low_level::unregister(stop_registration);
        served?
    }

    /// Serves on the profile's socket until the assembly's stop descriptor is
    /// readable or hung up. The caller owns the socket directory and its cleanup.
    /// Return success only after the original admitted work has drained.
    pub fn serve(
        self,
        providers: Providers,
        stop: &impl AsFd,
        notify: impl FnMut(Status) -> io::Result<()>,
    ) -> Result<()> {
        let (prepared, guest) = self.prepare_service(Some(providers), |module, _| module)?;
        prepared.serve(guest, stop, None, notify)
    }

    fn prepare_service<M>(
        self,
        providers: Option<Providers>,
        mut retain: impl FnMut(wasmi::Module, &EntrySelection) -> M,
    ) -> Result<(PreparedProfile<M>, GuestEngine)> {
        let guest = self.0.limits.guest_engine()?;
        let Resolved {
            socket_path,
            database_path,
            drain_timeout,
            principals,
            limits,
            executor_principal,
            mut library,
            robot_control,
            task_methods,
            observation_sources,
            bounded_simulation,
            ..
        } = self.0;
        let root = std::env::current_dir()?;
        let library_manifest = resolve_asset(&root, &library.manifest_path)?;
        library.manifest_path = library_manifest.clone();
        for entry in &mut library.entries {
            entry.artifact_path = resolve_asset(&root, &entry.artifact_path)?;
            entry.verification_path = resolve_asset(&root, &entry.verification_path)?;
        }
        let robot_control = robot_control
            .map(RobotControlSettings::resolve)
            .transpose()?;
        let (sources, task_methods) = if let Some(providers) = providers {
            if task_methods.is_some() || observation_sources.is_some() {
                return Err(Error::config(
                    "injected providers require an unconfigured profile",
                ));
            }
            (Sources::Injected(providers.sources), providers.task_methods)
        } else {
            let configured = observation_sources
                .map(|sources| sources.0)
                .filter(|sources| !sources.is_empty())
                .ok_or_else(|| Error::config("an explicit observation_sources map is required"))?;
            let sources = configured
                .into_iter()
                .map(|(name, settings)| {
                    if name.trim().is_empty() {
                        return Err(Error::config("an observation source ID must be nonempty"));
                    }
                    let source = settings.resolve(limits.io_timeout).map_err(|error| {
                        Error::Configuration(format!("observation source {name}: {error}"))
                    })?;
                    Ok((name, source))
                })
                .collect::<Result<_>>()?;
            let methods = task_methods
                .unwrap_or_default()
                .into_iter()
                .map(TaskMethodInput::resolve)
                .collect::<Result<_>>()?;
            (Sources::Configured(sources), methods)
        };
        let (runtime, sources) = Config {
            database_path,
            library,
            principals: principals.0,
            sources,
            limits,
            task_methods,
            executor_principal,
            robot_control,
        }
        .prepare(bounded_simulation, |assets| {
            let module = guest.compile(&assets.read()?)?;
            Ok(retain(module, assets.selected))
        })?;
        sources.validate(&runtime)?;
        let prepared = PreparedProfile {
            runtime,
            sources,
            installation_root: root,
            library_manifest,
            socket_path,
            drain_timeout,
        };
        Ok((prepared, guest))
    }
}

impl PreparedProfile {
    fn serve(
        self,
        guest: GuestEngine,
        stop: &impl AsFd,
        activation: Option<&UnixStream>,
        notify: impl FnMut(Status) -> io::Result<()>,
    ) -> Result<()> {
        let epoch = clock_epoch()?;
        let sources = self.sources.open(self.runtime.limits.io_timeout, &epoch)?;
        let listener = UnixListener::bind(&self.socket_path)?;
        let metadata = std::fs::symlink_metadata(&self.socket_path)?;
        let cleanup = SocketPath {
            path: self.socket_path,
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let admission = if activation.is_some() {
            AdmissionState::Prepared
        } else {
            AdmissionState::Open
        };
        let runtime = self.runtime.open(sources, epoch, guest, admission)?;
        let served = runtime.serve_managed(listener, stop, activation, self.drain_timeout, notify);
        drop(cleanup);
        served
    }
}

fn service_file_path(path: &Path) -> Result<(&Path, &OsStr)> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && path.is_absolute()
        && !bytes.contains(&0)
        && !path.components().any(|part| part == Component::ParentDir)
        && bytes.rsplit(|byte| *byte == b'/').next() == Some(name.as_encoded_bytes())
    {
        return Ok((parent, name));
    }
    Err(Error::config(
        "the Task socket and database require absolute paths with file names and no parent traversal",
    ))
}

fn directory_trees_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn verify_storage(socket: &Path, database: &Path, runtime: &Path, state: &Path) -> Result<PathBuf> {
    let runtime_path = runtime.canonicalize()?;
    let state_path = state.canonicalize()?;
    let runtime_metadata = runtime_path.metadata()?;
    let state_metadata = state_path.metadata()?;
    if runtime_path != runtime
        || socket.parent() != Some(runtime)
        || !runtime_metadata.is_dir()
        || !state_metadata.is_dir()
        || directory_trees_overlap(&runtime_path, &state_path)
        || (runtime_metadata.dev(), runtime_metadata.ino())
            == (state_metadata.dev(), state_metadata.ino())
    {
        return Err(Error::config(
            "RuntimeDirectory and StateDirectory must resolve to distinct service directories",
        ));
    }
    let (parent, name) = service_file_path(database)?;
    let resolved_parent = parent.canonicalize()?;
    if resolved_parent != parent
        || !resolved_parent.starts_with(&state_path)
        || !resolved_parent.is_dir()
    {
        return Err(Error::config(
            "the database path must use a canonical parent in StateDirectory",
        ));
    }
    let database = resolved_parent.join(name);
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = database.as_os_str().to_owned();
        file.push(suffix);
        match std::fs::symlink_metadata(&file) {
            Ok(metadata) if metadata.is_file() && metadata.nlink() == 1 => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(Error::config(
                    "existing SQLite files must be regular files with a single link",
                ));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(database)
}

struct SocketPath {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|metadata| metadata.dev() == self.device && metadata.ino() == self.inode)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resolved {
    schema_version: u32,
    socket_path: PathBuf,
    database_path: PathBuf,
    #[serde(rename = "drain_timeout_ms", deserialize_with = "milliseconds")]
    drain_timeout: Duration,
    principals: UniqueMap<u32, Access>,
    limits: Limits,
    executor_principal: String,
    library: LibrarySelection,
    robot_control: Option<RobotControlSettings>,
    observation_sources: Option<UniqueMap<String, SourceSettings>>,
    task_methods: Option<Vec<TaskMethodInput>>,
    #[serde(default)]
    bounded_simulation: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RobotControlSettings {
    socket_path: PathBuf,
    bindings: UniqueMap<String, ControlBinding>,
    readback: DeviceReadbackLimits,
}

impl RobotControlSettings {
    fn resolve(self) -> Result<RobotControl> {
        RobotControl::at(&self.socket_path, self.bindings.0, self.readback)
    }
}

struct UniqueMap<K, V>(BTreeMap<K, V>);

impl<'de, K, V> Deserialize<'de> for UniqueMap<K, V>
where
    K: Deserialize<'de> + Ord + fmt::Debug,
    V: Deserialize<'de>,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Entries<K, V>(PhantomData<(K, V)>);

        impl<'de, K, V> Visitor<'de> for Entries<K, V>
        where
            K: Deserialize<'de> + Ord + fmt::Debug,
            V: Deserialize<'de>,
        {
            type Value = UniqueMap<K, V>;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a map with unique keys")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut entries = BTreeMap::new();
                while let Some(key) = map.next_key()? {
                    match entries.entry(key) {
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            slot.insert(map.next_value()?);
                        }
                        std::collections::btree_map::Entry::Occupied(slot) => {
                            return Err(de::Error::custom(format!(
                                "duplicate managed map key {:?}",
                                slot.key()
                            )));
                        }
                    }
                }
                Ok(UniqueMap(entries))
            }
        }

        deserializer.deserialize_map(Entries(PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskMethodInput {
    method_id: String,
    version: String,
    steps: Vec<MethodStepInput>,
    decision: Option<DecisionInput>,
    manual_authorization_ms: Option<std::num::NonZeroU64>,
}

impl TaskMethodInput {
    fn resolve(self) -> Result<TaskMethod> {
        let decision = match self.decision {
            None => None,
            Some(DecisionInput::Local) => Some(DecisionProvider::Local(Arc::new(SelectPreferred))),
            Some(DecisionInput::S2 {
                socket_path,
                memories,
                frame_bytes,
            }) => Some(DecisionProvider::S2(Arc::new(S2DecisionPort::new(
                socket_path,
                memories,
                frame_bytes,
            )?))),
        };
        Ok(TaskMethod {
            method_id: self.method_id,
            version: self.version,
            steps: self.steps.into_iter().map(MethodStep::from).collect(),
            decision,
            manual_authorization_ms: self.manual_authorization_ms,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MethodStepInput {
    entry_id: String,
    binding_id: String,
    allowed_targets: Vec<ManagedValue>,
    previous_result: Option<String>,
}

impl From<MethodStepInput> for MethodStep {
    fn from(step: MethodStepInput) -> Self {
        Self {
            entry_id: step.entry_id,
            binding_id: step.binding_id,
            previous_result: step.previous_result,
            allowed_targets: step
                .allowed_targets
                .into_iter()
                .map(|value| Value {
                    scalar: Some(value.into()),
                })
                .collect(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum ManagedValue {
    Boolean(bool),
    SignedInteger(i64),
    WalkTarget {
        forward_mm_per_s: i32,
        lateral_mm_per_s: i32,
        yaw_mrad_per_s: i32,
    },
}

impl From<ManagedValue> for Scalar {
    fn from(value: ManagedValue) -> Self {
        match value {
            ManagedValue::Boolean(value) => Self::Boolean(value),
            ManagedValue::SignedInteger(value) => Self::SignedInteger(value),
            ManagedValue::WalkTarget {
                forward_mm_per_s,
                lateral_mm_per_s,
                yaw_mrad_per_s,
            } => Self::WalkTarget(WalkTarget {
                forward_mm_per_s,
                lateral_mm_per_s,
                yaw_mrad_per_s,
            }),
        }
    }
}

impl From<Scalar> for ManagedValue {
    fn from(value: Scalar) -> Self {
        match value {
            Scalar::Boolean(value) => Self::Boolean(value),
            Scalar::SignedInteger(value) => Self::SignedInteger(value),
            Scalar::WalkTarget(WalkTarget {
                forward_mm_per_s,
                lateral_mm_per_s,
                yaw_mrad_per_s,
            }) => Self::WalkTarget {
                forward_mm_per_s,
                lateral_mm_per_s,
                yaw_mrad_per_s,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_targets_use_the_managed_profile_json_shape() {
        for target in [
            serde_json::json!(true),
            serde_json::json!(i64::MIN),
            serde_json::json!({
                "forward_mm_per_s": 100,
                "lateral_mm_per_s": -20,
                "yaw_mrad_per_s": 10,
            }),
        ] {
            let scalar =
                Scalar::from(serde_json::from_value::<ManagedValue>(target.clone()).unwrap());
            assert_eq!(
                serde_json::to_value(ManagedValue::from(scalar)).unwrap(),
                target
            );
        }
    }

    #[test]
    fn managed_walk_target_requires_all_three_body_components() {
        let mut target = serde_json::json!({
            "forward_mm_per_s": 100,
            "lateral_mm_per_s": -20,
            "yaw_mrad_per_s": 10,
        });
        let method = serde_json::from_value::<MethodStepInput>(serde_json::json!({
            "entry_id": "walk",
            "binding_id": "body",
            "allowed_targets": [target.clone()],
        }))
        .unwrap();
        assert_eq!(
            MethodStep::from(method).allowed_targets[0].scalar,
            Some(Scalar::WalkTarget(WalkTarget {
                forward_mm_per_s: 100,
                lateral_mm_per_s: -20,
                yaw_mrad_per_s: 10,
            }))
        );
        target.as_object_mut().unwrap().remove("yaw_mrad_per_s");
        assert!(serde_json::from_value::<ManagedValue>(target).is_err());
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum DecisionInput {
    Local,
    S2 {
        socket_path: PathBuf,
        memories: Vec<MemoryRevision>,
        frame_bytes: usize,
    },
}

pub(crate) fn milliseconds<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Duration, D::Error> {
    u64::deserialize(deserializer).map(Duration::from_millis)
}

fn resolve_asset(root: &Path, path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty()
        || path.as_os_str().as_encoded_bytes().contains(&0)
        || path
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return Err(Error::Configuration(format!(
            "managed profile asset {} must be absolute or inside the installation root",
            path.display()
        )));
    }
    Ok(root.join(path))
}
