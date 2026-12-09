// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

//! Reference Skill Execution Runtime for Linux.

#![forbid(unsafe_code)]

mod admission;
mod catalog;
mod choice;
mod decision;
mod device;
mod evidence;
mod execution;
mod guest;
mod local_io;
pub mod managed;
mod motion;
pub mod motion_qualification;
mod observation;
mod s2;
mod server;
mod store;
mod store_schema;
mod task;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use onboard_skill_execution_sdk::identity::{Binding, TypeRef};
use onboard_skill_execution_sdk::motion::{MotionReply, MotionRequest};
use onboard_skill_execution_sdk::skill::{EvidenceRef, Observation, Value};

pub use catalog::{BindingSelection, EntrySelection, LibrarySelection};
pub use decision::{
    ChoiceSnapshot, DecisionProvider, LocalDecisionPort, LocalSelection, SelectPreferred,
};
pub use device::{ControlBinding, DeviceReadbackLimits, RobotControl};
pub use s2::{MemoryRevision, S2DecisionPort};
pub use task::{MethodStep, TaskMethod};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("runtime configuration is invalid: {0}")]
    Configuration(String),
    #[error("runtime I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("runtime store failed: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("runtime record could not be decoded: {0}")]
    Decode(#[from] prost::DecodeError),
    #[error("skill module is incompatible: {0}")]
    Module(#[from] wasmi::Error),
    #[error("runtime store contains an inconsistent record")]
    CorruptStore,
    #[error("runtime store lock was poisoned")]
    Poisoned,
    #[error("runtime worker panicked")]
    WorkerPanic,
    #[error("runtime drain deadline elapsed with unsettled executions")]
    DrainTimedOut,
    #[error("runtime drain could not confirm an original device handback")]
    DrainHandbackUnconfirmed,
}

impl Error {
    fn config(message: &str) -> Self {
        Self::Configuration(message.to_owned())
    }
}

/// The Onboard assembly supplies the resolved release, authority and resource budgets.
pub struct Config<S = BTreeMap<String, Arc<dyn ObservationSource>>> {
    pub database_path: PathBuf,
    pub library: LibrarySelection,
    pub principals: BTreeMap<u32, Access>,
    pub sources: S,
    pub limits: Limits,
    pub task_methods: Vec<TaskMethod>,
    pub executor_principal: String,
    pub robot_control: Option<RobotControl>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Access {
    pub principal: String,
    pub bindings: BTreeSet<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub task_window_ms: u64,
    pub retention_policy: String,
    pub retention_ms: u64,
    pub max_settled_previous_boot_requests: std::num::NonZeroU64,
    pub finalization_bound_ms: u64,
    #[serde(rename = "io_timeout_ms", deserialize_with = "managed::milliseconds")]
    pub io_timeout: Duration,
    pub max_api_connections: std::num::NonZeroUsize,
    pub artifact_bytes: usize,
    pub guest_memory_bytes: usize,
    pub guest_table_elements: usize,
    pub guest_fuel: u64,
    pub early_cancel_reserve: u64,
    pub max_active_tasks: u64,
    pub max_task_steps: u32,
}

pub enum EvidenceUnavailable {
    Unknown(String),
    AwaitingEvidence(Box<PendingObservation>),
}

/// Delivers the original sample once. Returns false if the sample is ineligible
/// or the execution can no longer accept evidence.
pub type ObservationDelivery = Box<dyn FnOnce(Observation) -> Result<bool> + Send>;

/// The provider has identified a sample whose value is still synchronizing.
pub struct PendingObservation {
    pub reference: EvidenceRef,
    pub reason: String,
    /// Registers delivery after the wait is committed. Registration must return
    /// promptly and may deliver immediately if the original sample is ready.
    pub when_available: Box<dyn FnOnce(ObservationDelivery) + Send>,
}

/// Provides immutable snapshots for an assembly-owned evidence source.
///
/// Implementations return within the supplied boot-clock deadline.
pub trait ObservationSource: Send + Sync {
    fn supports_snapshots(&self) -> bool {
        true
    }

    /// Fixed value type, when the provider serves only one type.
    fn value_type(&self) -> Option<&TypeRef> {
        None
    }

    fn motion_source(&self) -> Option<&dyn MotionSource> {
        None
    }

    /// Stream-backed sources withdraw evidence when its original stream ends.
    fn evidence_current(&self, _evidence: &EvidenceRef) -> bool {
        true
    }

    fn snapshot(
        &self,
        binding: &Binding,
        clock_epoch: &str,
        deadline_ms: u64,
    ) -> std::result::Result<Observation, EvidenceUnavailable>;
}

struct ObservationCapabilities<'a> {
    snapshots: bool,
    motion: bool,
    value_type: Option<&'a TypeRef>,
}

impl<'a> From<&'a dyn ObservationSource> for ObservationCapabilities<'a> {
    fn from(source: &'a dyn ObservationSource) -> Self {
        Self {
            snapshots: source.supports_snapshots(),
            motion: source.motion_source().is_some(),
            value_type: source.value_type(),
        }
    }
}

/// Reads measured evidence for the original finite grid from its trusted source.
/// The provider returns within the supplied boot-clock deadline.
pub trait MotionSource: Send + Sync {
    fn read(&self, request: &MotionRequest) -> std::result::Result<MotionReply, String>;

    fn supports_stop_witness(&self) -> bool {
        false
    }

    /// Read a fresh, contiguous stop window after an ordinary simulation handback.
    fn wait_for_stop(
        &self,
        _run_binding: &str,
        _clock_epoch: &str,
        _device_generation: u64,
        _resources: &[String],
        _release_received_at_ns: Option<u64>,
        _deadline_ms: u64,
    ) -> std::result::Result<(), String> {
        Err("no simulation stop witness is configured".into())
    }
}

pub struct Runtime {
    catalog: catalog::Catalog,
    guest: guest::GuestEngine,
    principals: BTreeMap<u32, Access>,
    sources: BTreeMap<String, Arc<dyn ObservationSource>>,
    limits: Limits,
    clock_epoch: String,
    task_methods: BTreeMap<String, TaskMethod>,
    executor_principal: String,
    robot_control: Option<RobotControl>,
    store: Mutex<store::Store>,
    database_path: PathBuf,
    changed: Condvar,
    stopping: AtomicBool,
    bounded_simulation: bool,
}

struct PreparedRuntime<M = wasmi::Module> {
    catalog: catalog::Catalog<M>,
    principals: BTreeMap<u32, Access>,
    limits: Limits,
    task_methods: BTreeMap<String, TaskMethod>,
    executor_principal: String,
    robot_control: Option<RobotControl>,
    database_path: PathBuf,
    device_lookup_slots: std::num::NonZeroUsize,
    bounded_simulation: bool,
}

impl Runtime {
    fn deadline_transaction<T>(
        &self,
        store: &mut store::Store,
        operation: impl FnOnce(&rusqlite::Transaction<'_>, u64) -> Result<T>,
    ) -> Result<T> {
        let previous_changes = store.connection.total_changes();
        let tx = store.transaction()?;
        let now = now_ms();
        let oldest = if store::next_deadline(&tx)?.is_some_and(|deadline| deadline <= now) {
            store::expire(&tx, now)?
        } else {
            None
        };
        let late = || {
            oldest
                .map(|deadline| now_ms().saturating_sub(deadline))
                .filter(|elapsed| *elapsed > self.limits.finalization_bound_ms)
        };
        let mut closed = None;
        if let Some(elapsed) = late()
            && store::admissions_open(&tx)?
        {
            store::close_admissions(&tx)?;
            closed = Some(elapsed);
        }
        let result = operation(&tx, now)?;
        tx.commit()?;

        if closed.is_none()
            && let Some(elapsed) = late()
            && store::admissions_open(&store.connection)?
        {
            // The original disposition is already durable. A late commit closes
            // the admission generation before the Store lock is released.
            let tx = store.transaction()?;
            store::close_admissions(&tx)?;
            tx.commit()?;
            closed = Some(elapsed);
        }
        if let Some(elapsed) = closed {
            store.revoke_decision();
            eprintln!(
                "task finalization exceeded the {} ms bound after {elapsed} ms; admissions closed",
                self.limits.finalization_bound_ms
            );
        }
        if store.connection.total_changes() != previous_changes {
            let now = now_ms();
            store.revoke_stale_decision(now)?;
            store.revoke_stale_device_lookup(now)?;
            self.changed.notify_all();
        }
        Ok(result)
    }

    pub fn open(config: Config) -> Result<Self> {
        let guest = config.limits.guest_engine()?;
        let (runtime, sources) =
            config.prepare(false, |assets| Ok(guest.compile(&assets.read()?)?))?;
        runtime.validate_sources(&sources, |source| source.as_ref().into())?;
        runtime.open(sources, clock_epoch()?, guest, store::AdmissionState::Open)
    }
}

impl Limits {
    fn guest_engine(&self) -> Result<guest::GuestEngine> {
        Ok(guest::GuestEngine::new(
            self.guest_memory_bytes,
            self.guest_table_elements,
            self.guest_fuel,
        )?)
    }
}

impl<S> Config<S> {
    fn prepare<M>(
        self,
        bounded_simulation: bool,
        qualify: impl FnMut(catalog::EntryAssets<'_>) -> Result<M>,
    ) -> Result<(PreparedRuntime<M>, S)> {
        let Config {
            database_path,
            library,
            principals,
            sources,
            limits,
            task_methods,
            executor_principal,
            robot_control,
        } = self;
        if !database_path.is_absolute()
            || limits.task_window_ms == 0
            || limits.retention_policy.is_empty()
            || limits.retention_ms == 0
            || limits
                .task_window_ms
                .checked_add(limits.retention_ms)
                .is_none_or(|value| value > i64::MAX as u64)
            || limits.finalization_bound_ms == 0
            || limits.io_timeout.is_zero()
            || Instant::now().checked_add(limits.io_timeout).is_none()
            || limits.early_cancel_reserve == 0
            || limits.max_active_tasks == 0
            || limits.max_task_steps == 0
            || executor_principal.is_empty()
        {
            return Err(Error::config(
                "database path, retention, timing, and admission limits are required",
            ));
        }
        let catalog = catalog::Catalog::load(library, &limits, qualify)?;
        let mut identities = BTreeSet::new();
        if principals.is_empty()
            || principals.values().any(|access| {
                access.principal.is_empty()
                    || access.bindings.is_empty()
                    || access.principal == executor_principal
                    || !identities.insert(&access.principal)
            })
        {
            return Err(Error::config(
                "principals require unique nonempty identities and binding permissions",
            ));
        }
        for allowed in principals.values().flat_map(|access| &access.bindings) {
            if !catalog
                .entries
                .values()
                .any(|entry| entry.bindings.contains_key(allowed))
            {
                return Err(Error::Configuration(format!(
                    "permission refers to an unknown binding: {allowed}"
                )));
            }
        }
        let task_methods = task::validate_methods(
            task_methods,
            &catalog,
            &limits,
            robot_control.as_ref(),
            bounded_simulation,
        )?;
        if bounded_simulation {
            task::validate_bounded_simulation(&catalog, &task_methods)?;
        }
        device::validate(robot_control.as_ref(), &catalog, limits.io_timeout)?;
        let device_lookup_slots = store::device_lookup_slots(
            robot_control
                .as_ref()
                .map_or(0, |control| control.readback.concurrency.get()),
        )?;
        Ok((
            PreparedRuntime {
                catalog,
                principals,
                limits,
                task_methods,
                executor_principal,
                robot_control,
                database_path,
                device_lookup_slots,
                bounded_simulation,
            },
            sources,
        ))
    }
}

impl<M> PreparedRuntime<M> {
    fn validate_sources<'a, S: 'a>(
        &self,
        sources: &'a BTreeMap<String, S>,
        capabilities: impl Fn(&'a S) -> ObservationCapabilities<'a>,
    ) -> Result<()> {
        let mut unused: BTreeSet<_> = sources.keys().map(String::as_str).collect();
        for (entry_id, entry) in &self.catalog.entries {
            for binding in entry.bindings.values() {
                let name = binding.evidence_source.as_str();
                let source = sources.get(name).map(&capabilities).ok_or_else(|| {
                    Error::Configuration(format!("no observation provider for {name}"))
                })?;
                unused.remove(name);
                if entry.uses_motion() {
                    if !source.motion {
                        return Err(Error::config(
                            "a verified finite motion entry requires a motion provider",
                        ));
                    }
                } else if !source.snapshots
                    || source
                        .value_type
                        .is_some_and(|ty| Some(ty) != entry.contract.observation_type.as_ref())
                {
                    return Err(Error::Configuration(format!(
                        "observation provider {} does not match the type required by {}",
                        binding.evidence_source, entry_id
                    )));
                }
            }
        }
        if let Some(name) = unused.first() {
            return Err(Error::Configuration(format!(
                "observation provider {name} is unused by the enabled entries"
            )));
        }
        Ok(())
    }
}

impl PreparedRuntime {
    fn open(
        self,
        sources: BTreeMap<String, Arc<dyn ObservationSource>>,
        clock_epoch: String,
        guest: guest::GuestEngine,
        admission: store::AdmissionState,
    ) -> Result<Runtime> {
        let store = store::Store::open(
            &self.database_path,
            &clock_epoch,
            self.limits.max_settled_previous_boot_requests.get(),
            self.device_lookup_slots,
            admission,
        )?;
        Ok(Runtime {
            catalog: self.catalog,
            guest,
            principals: self.principals,
            sources,
            limits: self.limits,
            clock_epoch,
            task_methods: self.task_methods,
            executor_principal: self.executor_principal,
            robot_control: self.robot_control,
            store: Mutex::new(store),
            database_path: self.database_path,
            changed: Condvar::new(),
            stopping: AtomicBool::new(false),
            bounded_simulation: self.bounded_simulation,
        })
    }
}

fn now_ms() -> u64 {
    boot_time_ns() / 1_000_000
}

fn boot_time_ns() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

fn clock_epoch() -> Result<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let epoch = boot.trim();
    if epoch.is_empty() {
        return Err(Error::config(
            "the Linux boot clock identity is unavailable",
        ));
    }
    Ok(epoch.to_owned())
}

fn value_is_present(value: Option<&Value>) -> bool {
    value.is_some_and(|value| value.scalar.is_some())
}
