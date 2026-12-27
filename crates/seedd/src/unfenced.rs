//! #9680: what this home's daemons started without the worker fence, kept on
//! disk until the OS shows it gone, so no Harness key is stored beside any of
//! it, after a restart too. Every call is made under the spawn gate.
//!
//! A start counts as running while its process group has a member, a process
//! carries its stamp (Linux, which also finds one that left the group), or its
//! worker scope holds a process (Linux).

use std::collections::HashSet;
use std::io::{ErrorKind, Write};
use std::path::Path;

use nix::sys::signal::killpg;
use nix::unistd::Pid;
use rsid_core::error::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::launch::refusal;

const FILE: &str = "daemon.unfenced-work";

#[derive(Default, Serialize, Deserialize)]
struct Record {
    /// The boot its process groups belong to.
    boot: String,
    work: Vec<Work>,
}

#[derive(Serialize, Deserialize)]
struct Work {
    /// What a refusal calls it.
    name: String,
    /// What its processes inherit: the turn's model invocation or the job id.
    stamp: Uuid,
    group: Option<i32>,
}

fn boot() -> String {
    #[cfg(target_os = "linux")]
    let id =
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map(|id| id.trim().to_owned());
    #[cfg(target_os = "macos")]
    let id = rsid_core::os_boot::macos_boot_session_uuid()
        .map(|id| id.to_string())
        .ok_or(ErrorKind::NotFound);
    // Unknown: nothing is forgotten for being from another boot.
    id.unwrap_or_default()
}

fn unusable(home: &Path) -> rsid_core::error::DaemonError {
    refusal(
        "harness_unfenced_record_unusable",
        format!(
            "cannot use {}; remove it only once nothing unfenced still runs",
            home.join(FILE).display()
        ),
    )
}

fn load(home: &Path) -> Result<Record> {
    let mut record: Record = match std::fs::read(home.join(FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| unusable(home))?,
        Err(error) if error.kind() == ErrorKind::NotFound => Record::default(),
        Err(_) => return Err(unusable(home)),
    };
    let now = boot();
    if !now.is_empty() && record.boot != now {
        // No process outlives its boot, and group numbers are reused.
        if !record.boot.is_empty() {
            record.work.clear();
        }
        record.boot = now;
    }
    Ok(record)
}

fn save(home: &Path, record: &Record) -> Result<()> {
    let write = || -> std::io::Result<()> {
        let mut file = tempfile::Builder::new()
            .prefix("daemon.")
            .tempfile_in(home)?;
        file.write_all(&serde_json::to_vec(record)?)?;
        file.as_file().sync_all()?;
        file.persist(home.join(FILE))?;
        Ok(())
    };
    write().map_err(|_| unusable(home))
}

/// The stamps some process of this user still carries. A process that gave up
/// being readable is found by its group or scope only.
#[cfg(target_os = "linux")]
fn carried() -> std::io::Result<HashSet<Uuid>> {
    let keys = [
        format!("{}=", rsi_common::identity::ENV_MODEL_INVOCATION_ID),
        format!("{}=", rsi_common::identity::ENV_JOB_ID),
    ];
    let own = std::process::id().to_string();
    let mut found = HashSet::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(pid) = name.to_str() else { continue };
        if pid == own || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(environment) = std::fs::read(entry.path().join("environ")) else {
            continue;
        };
        found.extend(
            environment
                .split(|byte| *byte == 0)
                .filter_map(|field| std::str::from_utf8(field).ok())
                .filter_map(|field| keys.iter().find_map(|key| field.strip_prefix(key.as_str())))
                .filter_map(|value| Uuid::parse_str(value).ok()),
        );
    }
    Ok(found)
}

#[cfg(not(target_os = "linux"))]
fn carried() -> std::io::Result<HashSet<Uuid>> {
    Ok(HashSet::new())
}

/// The record without what the OS shows gone.
fn pruned(home: &Path) -> Result<Record> {
    let mut record = load(home)?;
    if !record.work.is_empty() {
        let carried = carried().map_err(|_| unusable(home))?;
        record.work.retain(|work| {
            carried.contains(&work.stamp)
                // Another user's group under a reused number is not ours.
                || work
                    .group
                    .is_some_and(|group| group > 1 && killpg(Pid::from_raw(group), None).is_ok())
                || crate::recovery::worker_scope_may_run(work.stamp)
        });
    }
    Ok(record)
}

/// Record an unfenced start before its process exists.
pub fn starting(home: &Path, name: String, stamp: Uuid) -> Result<()> {
    let mut record = pruned(home)?;
    record.work.retain(|work| work.stamp != stamp);
    record.work.push(Work {
        name,
        stamp,
        group: None,
    });
    save(home, &record)
}

/// Record the process group of a start, once it has one.
pub fn started(home: &Path, stamp: Uuid, leader: Option<u32>) {
    let bind = || -> Result<()> {
        let mut record = load(home)?;
        if let Some(work) = record.work.iter_mut().find(|work| work.stamp == stamp) {
            work.group = leader.and_then(|pid| i32::try_from(pid).ok());
        }
        save(home, &record)
    };
    if let Err(error) = bind() {
        // The stamp still finds it.
        tracing::error!(%stamp, %error, "unfenced start recorded without its process group");
    }
}

/// The names of what may still run.
pub fn running(home: &Path) -> Result<Vec<String>> {
    let record = pruned(home)?;
    save(home, &record)?;
    Ok(record.work.into_iter().map(|work| work.name).collect())
}
