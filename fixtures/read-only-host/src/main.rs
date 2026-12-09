// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

mod fixture;

use std::collections::BTreeMap;
use std::error::Error;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::Arc;

use onboard_skill_execution_runtime::ObservationSource;
use onboard_skill_execution_runtime::managed::{Profile, Providers, Startup, Status};

use fixture::{Sensor, reading_type};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let artifact = args.next().ok_or("missing Wasm artifact path")?;
    if matches!(
        artifact.to_str(),
        Some(
            "--prepare-device-library"
                | "--prepare-observed-device-library"
                | "--prepare-managed-choice-library"
        )
    ) {
        let wasm = args.next().ok_or("missing Wasm artifact path")?;
        let root = args.next().ok_or("missing fixture directory")?;
        let source = match artifact.to_str() {
            Some("--prepare-observed-device-library") => Some("control-observation".to_owned()),
            Some("--prepare-managed-choice-library") => Some("managed-choice".to_owned()),
            _ => None,
        };
        let device_enabled = artifact != "--prepare-managed-choice-library";
        fixture::fixture_config(
            Path::new(&wasm),
            Path::new(&root),
            42,
            source,
            device_enabled,
        )?;
        return Ok(());
    }
    if artifact == "--managed" {
        let profile = args.next().ok_or("missing managed profile path")?;
        let root = args.next().ok_or("missing fixture directory")?;
        let source = args.next().ok_or("missing test provider")?;
        return serve_managed_fixture(Path::new(&profile), Path::new(&root), source == "pending");
    }
    let root = args.next().ok_or("missing fixture directory")?;
    let reading = args
        .next()
        .ok_or("missing observation value")?
        .into_string()
        .map_err(|_| "invalid observation value")?
        .parse::<i64>()?;
    let fault = args
        .next()
        .map(|value| value.to_string_lossy().into_owned());
    fixture::serve_fixture(Path::new(&artifact), Path::new(&root), reading, fault, None)
}

fn serve_managed_fixture(profile: &Path, root: &Path, pending: bool) -> Result<(), Box<dyn Error>> {
    let profile = Profile::load(profile)?;
    let evidence_gate = pending
        .then(|| UnixListener::bind(root.join("evidence.sock")).map(Arc::new))
        .transpose()?;
    let providers = Providers {
        sources: BTreeMap::from([(
            "fixture-source".into(),
            Arc::new(Sensor {
                ty: reading_type(),
                value: onboard_skill_execution_sdk::skill::Scalar::SignedInteger(42),
                hold_until: (!pending).then(|| root.join("source.release")),
                hold_on_signal: false,
                audit_path: Some(root.join("source.samples")),
                evidence_gate,
            }) as Arc<dyn ObservationSource>,
        )]),
        task_methods: Vec::new(),
    };
    if std::env::var_os("NOTIFY_SOCKET").is_some() {
        return profile
            .serve_systemd(Some(providers), Startup::Ordinary)
            .map_err(Into::into);
    }
    profile.serve(providers, &std::io::stdin(), |status| {
        let mut log = std::io::stdout().lock();
        match status {
            Status::Ready { generation } => writeln!(log, "READY=1 generation={generation}")?,
            Status::Prepared { .. } | Status::Activated { .. } => {
                unreachable!("fixture serves ordinary admissions")
            }
            Status::Draining => writeln!(log, "STOPPING=1")?,
        }
        log.flush()
    })?;
    println!("DRAINED=1");
    Ok(())
}
