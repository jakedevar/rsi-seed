// #1633: macOS provider liveness custody and recovery without cgroups or numeric-PID recovery kills.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat, renameat};
use nix::libc;
use nix::sys::stat::{Mode, SFlag, fchmod, fstat};
use nix::unistd::{UnlinkatFlags, mkdir, unlinkat};
use rsi_common::identity;
use rsi_common::types::{Session, SessionStatus};
use rsid_core::directory_stream::DirectoryStream;
use rsid_core::error::DaemonError;
use rsid_core::libproc_macos;
use rsid_ops::startup_process_identity::{StartupProcessDomain, parse_startup_stamp_observation};
use rsid_providers::claude::StreamEvent;
use rsid_providers::provider_process::ProcessTerminateGuard;
use rsid_providers::provider_spawn::{QuarantineCustody, SpawnedProcess};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::daemon::{Daemon, PreservedStartupSession};

const RECORD_VERSION: u32 = 1;
const TURNS_DIR_NAME: &str = "turns";
const TURNS_DIR_MODE: u32 = 0o700;
const RECORD_SUFFIX: &str = ".macos-provider.json";
const BOOT_UUID_FILENAME: &str = ".macos-boot-uuid";
const RECORD_MAX_BYTES: usize = 256 * 1024;
const BOOT_UUID_MAX_BYTES: usize = 128;
// #1633: macOS KERN_PROCARGS2 sizing returns kern.argmax (1 MiB), so cap at 2 MiB to match libproc_macos::recovery.
const PROCARGS_MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_RECORDED_ARGV: usize = 32;
const MAX_RECORDED_ARG_BYTES: usize = 4096;
const P_WEXIT_RECHECK_GRACE: Duration = Duration::from_millis(500);
const P_WEXIT_RECHECK_POLL: Duration = Duration::from_millis(20);
const UNRECORDED_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const UNRECORDED_PGID_GRACE: Duration = Duration::from_secs(2);
const UNRECORDED_QUARANTINE_KILL_TIMEOUT: Duration = Duration::from_secs(2);
const UNRECORDED_QUARANTINE_POLL: Duration = Duration::from_millis(100);

#[cfg(test)]
static FAIL_RECORD_WRITE_FOR_INVOCATION: std::sync::LazyLock<std::sync::Mutex<HashSet<Uuid>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashSet::new()));

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MacosProviderRecord {
    version: u32,
    session_id: Uuid,
    invocation_id: Uuid,
    ownership_namespace: String,
    boot_session_uuid: Option<Uuid>,
    pid: i32,
    pgid: i32,
    started_micros: u64,
    exec_path: Option<String>,
    argv: Vec<String>,
}

enum PidState {
    Gone,
    Exiting,
    Live(String),
}

enum ProcargsMatch {
    ConfirmedEnv,
    ForeignEnv,
    ConfirmedArgv,
    Unproven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PgidProbe {
    Gone,
    AliveSameUid,
    Eperm,
    Error(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaderProbe {
    Gone,
    Zombie,
    SameUid { pgid: i32, started_micros: u64 },
    OtherUid { started_micros: u64 },
    Unproven(i32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PgidDecision {
    Clear,
    StillLive(String),
}

fn turns_dir(home: &Path) -> PathBuf {
    home.join(TURNS_DIR_NAME)
}

fn record_filename(invocation_id: Uuid) -> String {
    format!("{invocation_id}{RECORD_SUFFIX}")
}

fn spawned_pid(process: &SpawnedProcess) -> Option<u32> {
    match process {
        SpawnedProcess::Claude(p) | SpawnedProcess::Codex(p) | SpawnedProcess::Antigravity(p) => {
            p.pid()
        }
        SpawnedProcess::Local(_) | SpawnedProcess::Harness(_) => None,
    }
}

fn read_procargs2(pid: i32) -> std::result::Result<Vec<u8>, i32> {
    let mut last_err = libc::ENOMEM;
    for _ in 0..3 {
        match libproc_macos::process_arguments(pid, PROCARGS_MAX_BYTES) {
            Ok(args) => return Ok(args),
            Err(code) if code == libc::ENOMEM => {
                last_err = code;
            }
            Err(code) => return Err(code),
        }
    }
    Err(last_err)
}

// #1633: parse only KERN_PROCARGS2 exec_path and argc argv entries, never environment strings.
fn parse_procargs2_argv(raw: &[u8]) -> Option<(&[u8], Vec<&[u8]>)> {
    let argc = usize::try_from(i32::from_ne_bytes(raw.get(..4)?.try_into().ok()?)).ok()?;
    let rest = &raw[4..];
    let path_end = rest.iter().position(|byte| *byte == 0)?;
    let exec_path = &rest[..path_end];
    let rest = &rest[path_end..];
    if argc == 0 {
        return Some((exec_path, Vec::new()));
    }
    let first = rest.iter().position(|byte| *byte != 0)?;
    let mut rest = &rest[first..];
    let mut argv = Vec::with_capacity(argc.min(64));
    for _ in 0..argc {
        let end = rest.iter().position(|byte| *byte == 0)?;
        argv.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    Some((exec_path, argv))
}

// #1633: stop before `--` so prompts are never written into provider liveness records.
fn extract_recorded_argv(raw: &[u8]) -> (Option<String>, Vec<String>) {
    let Some((exec_bytes, argv_bytes)) = parse_procargs2_argv(raw) else {
        return (None, Vec::new());
    };
    let exec_path =
        (!exec_bytes.is_empty()).then(|| String::from_utf8_lossy(exec_bytes).into_owned());
    let mut argv = Vec::new();
    for arg in argv_bytes {
        if arg == b"--" || argv.len() >= MAX_RECORDED_ARGV {
            break;
        }
        if arg.is_empty() || arg.len() > MAX_RECORDED_ARG_BYTES {
            continue;
        }
        argv.push(String::from_utf8_lossy(arg).into_owned());
    }
    (exec_path, argv)
}

fn capture_record(
    socket: &Path,
    session_id: Uuid,
    invocation_id: Uuid,
    pid: i32,
) -> Option<MacosProviderRecord> {
    if pid <= 1 {
        return None;
    }
    // #9737: a provider that ended at once is still this daemon's unreaped
    // child, and must be recorded like a live one.
    let before = libproc_macos::process_snapshot_including_zombie(pid).ok()?;
    if before.pgid <= 1 || before.started_micros == 0 {
        return None;
    }
    let (exec_path, argv) = if before.zombie {
        (None, Vec::new())
    } else {
        match read_procargs2(pid) {
            Ok(raw) => extract_recorded_argv(&raw),
            Err(_) => (None, Vec::new()),
        }
    };
    let after = libproc_macos::process_snapshot_including_zombie(pid).ok()?;
    if after.pgid <= 1 || after.started_micros != before.started_micros {
        return None;
    }
    Some(MacosProviderRecord {
        version: RECORD_VERSION,
        session_id,
        invocation_id,
        ownership_namespace: identity::process_ownership_namespace_for_socket(socket),
        boot_session_uuid: rsid_core::os_boot::macos_boot_session_uuid(),
        pid,
        pgid: after.pgid,
        started_micros: after.started_micros,
        exec_path,
        argv,
    })
}

// #1633: reject symlinks, non-directories, foreign owners, and non-0700 modes on <home>/turns.
fn validate_turns_dir_attrs(
    dir: &Path,
    is_dir: bool,
    is_symlink: bool,
    uid: u32,
    mode: u32,
    expected_uid: u32,
) -> std::result::Result<(), String> {
    if is_symlink {
        return Err(format!(
            "macos provider records directory {} is a symlink; could not be confirmed stopped",
            dir.display()
        ));
    }
    if !is_dir {
        return Err(format!(
            "macos provider records path {} is not a directory; could not be confirmed stopped",
            dir.display()
        ));
    }
    if uid != expected_uid {
        return Err(format!(
            "macos provider records directory {} is owned by uid {uid}, expected {expected_uid}; could not be confirmed stopped",
            dir.display()
        ));
    }
    let perm = mode & 0o7777;
    if perm != TURNS_DIR_MODE {
        return Err(format!(
            "macos provider records directory {} has mode {perm:04o}, expected {TURNS_DIR_MODE:04o}; could not be confirmed stopped",
            dir.display()
        ));
    }
    Ok(())
}

// #1633: pin <home>/turns with symlink_metadata + O_NOFOLLOW|O_DIRECTORY + fstat so every operation uses *at() on a verified real 0700 directory fd.
fn open_verified_turns_dir(
    home: &Path,
    create: bool,
) -> std::result::Result<Option<OwnedFd>, String> {
    identity::check_not_old_harness(home).map_err(|error| error.to_string())?;
    let dir = turns_dir(home);
    identity::check_not_old_harness(&dir).map_err(|error| error.to_string())?;
    let my_uid = nix::unistd::geteuid().as_raw();

    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            match mkdir(&dir, Mode::from_bits_truncate(0o700)) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(errno) => {
                    return Err(format!(
                        "cannot create macOS provider records directory {} ({errno}); could not be confirmed stopped",
                        dir.display()
                    ));
                }
            }
            std::fs::symlink_metadata(&dir).map_err(|err| {
                format!(
                    "cannot inspect macOS provider records directory {} ({err}); could not be confirmed stopped",
                    dir.display()
                )
            })?
        }
        Err(error) => {
            return Err(format!(
                "cannot inspect macOS provider records directory {} ({error}); could not be confirmed stopped",
                dir.display()
            ));
        }
    };

    validate_turns_dir_attrs(
        &dir,
        meta.file_type().is_dir(),
        meta.file_type().is_symlink(),
        meta.uid(),
        meta.mode(),
        my_uid,
    )?;

    let fd = match open(
        &dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) if !create => return Ok(None),
        Err(errno) => {
            return Err(format!(
                "cannot open macOS provider records directory {} ({errno}); could not be confirmed stopped",
                dir.display()
            ));
        }
    };

    let stat = fstat(fd.as_fd()).map_err(|errno| {
        format!(
            "cannot stat macOS provider records directory {} ({errno}); could not be confirmed stopped",
            dir.display()
        )
    })?;
    let is_dir = (SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT) == SFlag::S_IFDIR;
    validate_turns_dir_attrs(
        &dir,
        is_dir,
        false,
        stat.st_uid,
        u32::from(stat.st_mode),
        my_uid,
    )?;
    if meta.dev() != stat.st_dev as u64 || meta.ino() != stat.st_ino {
        return Err(format!(
            "macos provider records directory {} changed during open; could not be confirmed stopped",
            dir.display()
        ));
    }
    Ok(Some(fd))
}

fn write_bytes_atomic_at(
    dirfd: BorrowedFd<'_>,
    target_name: &str,
    bytes: &[u8],
) -> std::result::Result<(), String> {
    let tmp_name = format!(".tmp-macos-provider-{}", Uuid::new_v4().simple());
    let mode = Mode::from_bits_truncate(0o600);
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let fd = openat(dirfd, tmp_name.as_str(), flags, mode).map_err(|errno| {
        format!("cannot create temporary macOS provider file {tmp_name} ({errno})")
    })?;
    let mut file = std::fs::File::from(fd);
    let result = file
        .write_all(bytes)
        .map_err(|error| format!("cannot write temporary macOS provider file {tmp_name}: {error}"))
        .and_then(|()| {
            fchmod(file.as_fd(), mode).map_err(|errno| {
                format!("cannot chmod temporary macOS provider file {tmp_name} ({errno})")
            })
        })
        .and_then(|()| {
            file.sync_all().map_err(|error| {
                format!("cannot sync temporary macOS provider file {tmp_name}: {error}")
            })
        })
        .and_then(|()| {
            renameat(dirfd, tmp_name.as_str(), dirfd, target_name).map_err(|errno| {
                format!("cannot persist macOS provider file {target_name} ({errno})")
            })
        });
    if result.is_err() {
        let _ = unlinkat(dirfd, tmp_name.as_str(), UnlinkatFlags::NoRemoveDir);
    }
    result
}

fn write_boot_uuid_at(dirfd: BorrowedFd<'_>, boot: Uuid) -> std::result::Result<(), String> {
    write_bytes_atomic_at(dirfd, BOOT_UUID_FILENAME, boot.to_string().as_bytes())
}

// #1633: refresh <home>/turns/.macos-boot-uuid at the end of startup recovery before any new turn can be admitted on this boot.
pub(crate) fn refresh_boot_uuid(
    home: &Path,
    current_boot: Option<Uuid>,
) -> std::result::Result<(), String> {
    let Some(boot) = current_boot.filter(|id| !id.is_nil()) else {
        return Ok(());
    };
    let dirfd = open_verified_turns_dir(home, true)?
        .ok_or_else(|| "macos provider records directory unavailable".to_string())?;
    write_boot_uuid_at(dirfd.as_fd(), boot)
}

fn write_record_atomic(
    home: &Path,
    record: &MacosProviderRecord,
) -> std::result::Result<(), String> {
    #[cfg(test)]
    if FAIL_RECORD_WRITE_FOR_INVOCATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&record.invocation_id)
    {
        return Err("injected macOS provider record write failure".to_string());
    }
    let dirfd = open_verified_turns_dir(home, true)?
        .ok_or_else(|| "macos provider records directory unavailable".to_string())?;
    let bytes = serde_json::to_vec(record)
        .map_err(|error| format!("cannot serialize macOS provider record: {error}"))?;
    if let Some(boot) = record.boot_session_uuid.filter(|id| !id.is_nil()) {
        write_boot_uuid_at(dirfd.as_fd(), boot)?;
    }
    let target = record_filename(record.invocation_id);
    write_bytes_atomic_at(dirfd.as_fd(), &target, &bytes)
}

fn read_regular_file_at(
    dirfd: BorrowedFd<'_>,
    filename: &str,
    max_bytes: usize,
) -> std::result::Result<Option<Vec<u8>>, String> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let fd = match openat(dirfd, filename, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(None),
        Err(errno) => {
            return Err(format!(
                "macos provider file {filename} could not be opened ({errno}); could not be confirmed stopped"
            ));
        }
    };
    let file = std::fs::File::from(fd);
    let stat = fstat(file.as_fd()).map_err(|errno| {
        format!(
            "macos provider file {filename} could not be inspected ({errno}); could not be confirmed stopped"
        )
    })?;
    if (SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT) != SFlag::S_IFREG {
        return Err(format!(
            "macos provider file {filename} is not a regular file; could not be confirmed stopped"
        ));
    }
    let my_uid = nix::unistd::geteuid().as_raw();
    if stat.st_uid != my_uid {
        return Err(format!(
            "macos provider file {filename} is owned by uid {}, expected {my_uid}; could not be confirmed stopped",
            stat.st_uid
        ));
    }
    let mut bytes = Vec::new();
    if let Err(error) = file
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
    {
        return Err(format!(
            "macos provider file {filename} read failed ({error}); could not be confirmed stopped"
        ));
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "macos provider file {filename} exceeded {max_bytes} bytes; could not be confirmed stopped"
        ));
    }
    Ok(Some(bytes))
}

fn read_record_at(
    dirfd: BorrowedFd<'_>,
    filename: &str,
) -> std::result::Result<Option<MacosProviderRecord>, String> {
    let Some(bytes) = read_regular_file_at(dirfd, filename, RECORD_MAX_BYTES)? else {
        return Ok(None);
    };
    let record: MacosProviderRecord = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "macos provider record {filename} is corrupt ({error}); could not be confirmed stopped"
        )
    })?;
    if record.version != RECORD_VERSION
        || record.ownership_namespace.is_empty()
        || record.pid <= 1
        || record.pgid <= 1
        || record.started_micros == 0
    {
        return Err(format!(
            "macos provider record {filename} has invalid identity fields; could not be confirmed stopped"
        ));
    }
    Ok(Some(record))
}

fn read_boot_uuid_at(dirfd: BorrowedFd<'_>) -> Option<Uuid> {
    let bytes = read_regular_file_at(dirfd, BOOT_UUID_FILENAME, BOOT_UUID_MAX_BYTES)
        .ok()
        .flatten()?;
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    Uuid::parse_str(text).ok().filter(|id| !id.is_nil())
}

fn list_record_filenames(stream: &mut DirectoryStream) -> std::result::Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in stream.names() {
        let c_name = entry.map_err(|errno| {
            format!(
                "cannot read macOS provider records directory ({errno}); could not be confirmed stopped"
            )
        })?;
        let raw = c_name.as_bytes();
        if raw == b"." || raw == b".." {
            continue;
        }
        if raw.ends_with(RECORD_SUFFIX.as_bytes()) && !raw.starts_with(b".") {
            let name = c_name.into_string().map_err(|_| {
                "non-utf8 macOS provider record filename; could not be confirmed stopped"
                    .to_string()
            })?;
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn unlink_record_at(home: &Path, dirfd: BorrowedFd<'_>, filename: &str) {
    let path = turns_dir(home).join(filename);
    if identity::check_not_old_harness(home).is_err()
        || identity::check_not_old_harness(&path).is_err()
    {
        return;
    }
    if let Err(errno) = unlinkat(dirfd, filename, UnlinkatFlags::NoRemoveDir)
        && errno != Errno::ENOENT
    {
        tracing::warn!(%filename, %errno, "could not remove stale macOS provider record");
    }
}

fn is_shell_wrapper(token: &str) -> bool {
    matches!(
        token,
        "/bin/sh" | "sh" | "/bin/bash" | "bash" | "/bin/zsh" | "zsh" | "/usr/bin/env" | "env"
    )
}

fn split_identifying_tokens(record: &MacosProviderRecord) -> (Vec<&str>, Vec<&str>) {
    let wrapped = record.exec_path.as_deref() == Some("/usr/bin/sandbox-exec")
        || record.argv.first().map(String::as_str) == Some("/usr/bin/sandbox-exec");
    let mut specific = Vec::new();
    let mut fallback = Vec::new();
    if let Some(exec_path) = record.exec_path.as_deref()
        && !exec_path.is_empty()
        && exec_path != "/usr/bin/sandbox-exec"
    {
        if is_shell_wrapper(exec_path) {
            fallback.push(exec_path);
        } else {
            specific.push(exec_path);
        }
    }
    let mut skip_next = false;
    for arg in &record.argv {
        if skip_next {
            skip_next = false;
            continue;
        }
        if wrapped {
            if arg == "/usr/bin/sandbox-exec" {
                continue;
            }
            if arg == "-f" || arg == "-p" {
                skip_next = true;
                continue;
            }
        }
        if arg.is_empty() || arg.starts_with('-') {
            continue;
        }
        if is_shell_wrapper(arg) {
            fallback.push(arg.as_str());
        } else {
            specific.push(arg.as_str());
        }
    }
    (specific, fallback)
}

fn identifying_tokens(record: &MacosProviderRecord) -> Vec<&str> {
    let (specific, fallback) = split_identifying_tokens(record);
    if specific.is_empty() {
        fallback
    } else {
        specific
    }
}

fn verify_procargs2_identity(
    record: &MacosProviderRecord,
    domain: &StartupProcessDomain,
    raw: &[u8],
) -> ProcargsMatch {
    if let Some(env) = libproc_macos::procargs_environment(raw)
        && !env.is_empty()
        && let Ok(obs) = parse_startup_stamp_observation(&env)
    {
        if obs.namespace.token_count > 1
            || obs
                .namespace
                .values
                .iter()
                .any(|value| value != &domain.namespace)
        {
            return ProcargsMatch::ForeignEnv;
        }
        if obs.namespace.token_count == 1
            && (obs
                .invocation
                .canonical_values
                .contains(&record.invocation_id)
                || obs.session.canonical_values.contains(&record.session_id))
        {
            return ProcargsMatch::ConfirmedEnv;
        }
    }
    if let Some((cur_exec, cur_argv)) = parse_procargs2_argv(raw) {
        let tokens = identifying_tokens(record);
        if tokens.iter().any(|token| {
            let needle = token.as_bytes();
            cur_exec == needle || cur_argv.contains(&needle)
        }) {
            return ProcargsMatch::ConfirmedArgv;
        }
    }
    ProcargsMatch::Unproven
}

fn inspect_recorded_pid(record: &MacosProviderRecord, domain: &StartupProcessDomain) -> PidState {
    let before = match libproc_macos::process_snapshot(record.pid) {
        Ok(snapshot) => snapshot,
        Err(code) if libproc_macos::exited(code) => return PidState::Gone,
        Err(code) if code == libc::EPERM => {
            // #1633: proc_pidinfo returns EPERM for another user's recycled pid; sysctl KERN_PROC_PID still exposes start time.
            return match libproc_macos::process_table_start_micros(record.pid) {
                Ok(started) if started != record.started_micros => PidState::Gone,
                Err(table_code) if libproc_macos::exited(table_code) => PidState::Gone,
                _ => PidState::Live(format!(
                    "macos provider pid {} (invocation {}) could not be confirmed stopped (EPERM)",
                    record.pid, record.invocation_id
                )),
            };
        }
        Err(code) => {
            return PidState::Live(format!(
                "macos provider pid {} (invocation {}) could not be confirmed stopped (proc_pidinfo errno {code})",
                record.pid, record.invocation_id
            ));
        }
    };
    if before.started_micros != record.started_micros || before.zombie {
        return PidState::Gone;
    }
    let raw = match read_procargs2(record.pid) {
        Ok(raw) => raw,
        Err(code) if libproc_macos::exited(code) => {
            return match libproc_macos::process_snapshot(record.pid) {
                Ok(after) if after.started_micros != record.started_micros || after.zombie => {
                    PidState::Gone
                }
                Err(after_code) if libproc_macos::exited(after_code) => PidState::Gone,
                _ => PidState::Exiting,
            };
        }
        Err(code) if code == libc::EINVAL => return PidState::Exiting,
        Err(code) => {
            return match libproc_macos::process_snapshot(record.pid) {
                Ok(after) if after.started_micros != record.started_micros || after.zombie => {
                    PidState::Gone
                }
                Err(after_code) if libproc_macos::exited(after_code) => PidState::Gone,
                _ => PidState::Live(format!(
                    "macos provider pid {} (invocation {}) could not be confirmed stopped (KERN_PROCARGS2 errno {code})",
                    record.pid, record.invocation_id
                )),
            };
        }
    };
    let after = match libproc_macos::process_snapshot(record.pid) {
        Ok(snapshot) => snapshot,
        Err(code) if libproc_macos::exited(code) => return PidState::Gone,
        Err(code) => {
            return PidState::Live(format!(
                "macos provider pid {} (invocation {}) could not be confirmed stopped (recheck errno {code})",
                record.pid, record.invocation_id
            ));
        }
    };
    if after.started_micros != record.started_micros || after.zombie {
        return PidState::Gone;
    }
    let detail = if record.ownership_namespace.as_bytes() != domain.namespace.as_slice() {
        "foreign daemon home record with live process"
    } else {
        match verify_procargs2_identity(record, domain, &raw) {
            ProcargsMatch::ConfirmedEnv => "verified by start_time + env",
            ProcargsMatch::ForeignEnv => "foreign daemon namespace with matching incarnation",
            ProcargsMatch::ConfirmedArgv => "verified by start_time + argv",
            ProcargsMatch::Unproven => "matching start_time with unproven argv/env",
        }
    };
    PidState::Live(format!(
        "macos provider pid {} (invocation {}) is still live ({detail}); could not be confirmed stopped",
        record.pid, record.invocation_id
    ))
}

// #1633: KERN_PROCARGS2 returns EINVAL while a process is tearing down in P_WEXIT; re-check snapshot briefly before failing closed.
fn wait_if_exiting_pid(record: &MacosProviderRecord) -> std::result::Result<(), String> {
    let deadline = Instant::now() + P_WEXIT_RECHECK_GRACE;
    loop {
        match libproc_macos::process_snapshot(record.pid) {
            Ok(snapshot) if snapshot.started_micros != record.started_micros || snapshot.zombie => {
                return Ok(());
            }
            Err(code) if libproc_macos::exited(code) => return Ok(()),
            Ok(_) if Instant::now() < deadline => {
                std::thread::sleep(P_WEXIT_RECHECK_POLL);
            }
            Ok(_) => {
                return Err(format!(
                    "macos provider pid {} (invocation {}) stayed live with EINVAL on KERN_PROCARGS2; could not be confirmed stopped",
                    record.pid, record.invocation_id
                ));
            }
            Err(code) => {
                return Err(format!(
                    "macos provider pid {} (invocation {}) could not be confirmed stopped after EINVAL (errno {code})",
                    record.pid, record.invocation_id
                ));
            }
        }
    }
}

fn find_live_pgid_survivor(
    record: &MacosProviderRecord,
) -> std::result::Result<Option<i32>, String> {
    let Some(pids) = libproc_macos::list_pids() else {
        return Err(format!(
            "macos process inventory unavailable for process group {} (invocation {}); could not be confirmed stopped",
            record.pgid, record.invocation_id
        ));
    };
    let my_uid = nix::unistd::geteuid().as_raw();
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    for pid in pids {
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let owner = match libproc_macos::credentials(pid) {
            Ok(owner) => owner,
            Err(code) if libproc_macos::exited(code) => continue,
            Err(code) => {
                return Err(format!(
                    "macos credentials read failed for pid {pid} while checking process group {}; could not be confirmed stopped (errno {code})",
                    record.pgid
                ));
            }
        };
        if owner.uid != my_uid || owner.zombie {
            continue;
        }
        match libproc_macos::process_snapshot(pid) {
            Ok(snap) if !snap.zombie && snap.pgid == record.pgid => {
                return Ok(Some(pid));
            }
            Ok(_) => {}
            Err(code) if libproc_macos::exited(code) => {}
            Err(code) => {
                return Err(format!(
                    "macos snapshot read failed for pid {pid} while checking process group {}; could not be confirmed stopped (errno {code})",
                    record.pgid
                ));
            }
        }
    }
    Ok(None)
}

// #1633: even when a leader pid/pgid has been recycled to a newer start_time, verify no same-UID stand-in or provider child survived.
fn find_surviving_same_uid_provider_child(
    record: &MacosProviderRecord,
    domain: &StartupProcessDomain,
    leader_started: u64,
) -> std::result::Result<Option<i32>, String> {
    let Some(pids) = libproc_macos::list_pids() else {
        return Err(format!(
            "macos process inventory unavailable after leader recycle for pgid {} (invocation {}); could not be confirmed stopped",
            record.pgid, record.invocation_id
        ));
    };
    let my_uid = nix::unistd::geteuid().as_raw();
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let (specific_tokens, _) = split_identifying_tokens(record);
    for pid in pids {
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let owner = match libproc_macos::credentials(pid) {
            Ok(owner) => owner,
            Err(code) if libproc_macos::exited(code) => continue,
            Err(code) => {
                return Err(format!(
                    "macos credentials read failed for pid {pid} after leader recycle for pgid {}; could not be confirmed stopped (errno {code})",
                    record.pgid
                ));
            }
        };
        if owner.uid != my_uid || owner.zombie {
            continue;
        }
        let snap = match libproc_macos::process_snapshot(pid) {
            Ok(snap) if snap.zombie => continue,
            Ok(snap) => snap,
            Err(code) if libproc_macos::exited(code) => continue,
            Err(code) => {
                return Err(format!(
                    "macos snapshot read failed for pid {pid} after leader recycle for pgid {}; could not be confirmed stopped (errno {code})",
                    record.pgid
                ));
            }
        };
        if snap.started_micros < record.started_micros {
            continue;
        }
        if snap.pgid == record.pgid && snap.started_micros < leader_started {
            return Ok(Some(pid));
        }
        if snap.ppid == record.pid && snap.started_micros < leader_started {
            return Ok(Some(pid));
        }
        let raw = match read_procargs2(pid) {
            Ok(raw) => raw,
            Err(code) if libproc_macos::exited(code) => continue,
            Err(code) if code == libc::EINVAL || code == libc::EPERM => {
                if snap.pgid == record.pgid && pid != record.pgid && snap.ppid != record.pgid {
                    return Ok(Some(pid));
                }
                continue;
            }
            Err(code) => {
                if snap.pgid == record.pgid {
                    return Err(format!(
                        "macos KERN_PROCARGS2 read failed for pid {pid} in pgid {}; could not be confirmed stopped (errno {code})",
                        record.pgid
                    ));
                }
                continue;
            }
        };
        let mut belongs_to_other_invocation = false;
        if let Some(env) = libproc_macos::procargs_environment(&raw)
            && !env.is_empty()
            && let Ok(obs) = parse_startup_stamp_observation(&env)
        {
            let foreign_ns = obs.namespace.token_count > 1
                || obs
                    .namespace
                    .values
                    .iter()
                    .any(|value| value != &domain.namespace);
            if foreign_ns {
                belongs_to_other_invocation = true;
            } else if obs.namespace.token_count == 1 {
                if obs
                    .invocation
                    .canonical_values
                    .contains(&record.invocation_id)
                {
                    return Ok(Some(pid));
                }
                if snap.pgid == record.pgid
                    && obs.session.canonical_values.contains(&record.session_id)
                {
                    return Ok(Some(pid));
                }
                if !obs.invocation.canonical_values.is_empty() {
                    belongs_to_other_invocation = true;
                }
            }
        }
        if !belongs_to_other_invocation
            && !specific_tokens.is_empty()
            && let Some((cur_exec, cur_argv)) = parse_procargs2_argv(&raw)
        {
            let argv_hit = specific_tokens.iter().any(|token| {
                let needle = token.as_bytes();
                cur_exec == needle || cur_argv.contains(&needle)
            });
            if argv_hit
                && (snap.pgid == record.pgid
                    || (snap.ppid == 1 && snap.started_micros < leader_started))
            {
                return Ok(Some(pid));
            }
        }
    }
    Ok(None)
}

fn probe_pgid_live(pgid: i32) -> PgidProbe {
    match nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None) {
        Err(Errno::ESRCH) => PgidProbe::Gone,
        Ok(()) => PgidProbe::AliveSameUid,
        Err(Errno::EPERM) => PgidProbe::Eperm,
        Err(errno) => PgidProbe::Error(errno as i32),
    }
}

fn probe_leader_live(pgid: i32) -> LeaderProbe {
    match libproc_macos::process_snapshot(pgid) {
        Ok(snap) if snap.zombie => LeaderProbe::Zombie,
        Ok(snap) => LeaderProbe::SameUid {
            pgid: snap.pgid,
            started_micros: snap.started_micros,
        },
        Err(code) if libproc_macos::exited(code) => LeaderProbe::Gone,
        Err(code) if code == libc::EPERM => match libproc_macos::process_table_start_micros(pgid) {
            Ok(started_micros) => LeaderProbe::OtherUid { started_micros },
            Err(table_code) if libproc_macos::exited(table_code) => LeaderProbe::Gone,
            Err(table_code) => LeaderProbe::Unproven(table_code),
        },
        Err(code) => LeaderProbe::Unproven(code),
    }
}

// #1633: require positive proof (ESRCH, or record.pid == record.pgid with leader recycled to a newer start_time and zero surviving same-UID provider children); never clear EPERM by filtering other-UID members.
fn evaluate_pgid_clear(
    record: &MacosProviderRecord,
    probe_pgid: &mut impl FnMut(i32) -> PgidProbe,
    probe_leader: &mut impl FnMut(i32) -> LeaderProbe,
    find_post_recycle_survivor: &mut impl FnMut(u64) -> std::result::Result<Option<i32>, String>,
    find_live_member: &mut impl FnMut() -> std::result::Result<Option<i32>, String>,
) -> std::result::Result<PgidDecision, String> {
    let was_eperm = match probe_pgid(record.pgid) {
        PgidProbe::Gone => return Ok(PgidDecision::Clear),
        PgidProbe::AliveSameUid => false,
        PgidProbe::Eperm => true,
        PgidProbe::Error(errno) => {
            return Err(format!(
                "macos provider process group {} (invocation {}) probe failed (errno {errno}); could not be confirmed stopped",
                record.pgid, record.invocation_id
            ));
        }
    };

    if record.pid == record.pgid {
        let recycled_started = match probe_leader(record.pgid) {
            LeaderProbe::SameUid {
                pgid,
                started_micros,
            } if pgid == record.pgid && started_micros > record.started_micros => {
                Some(started_micros)
            }
            LeaderProbe::OtherUid { started_micros } if started_micros > record.started_micros => {
                Some(started_micros)
            }
            _ => None,
        };
        if let Some(leader_started) = recycled_started {
            return match find_post_recycle_survivor(leader_started)? {
                None => Ok(PgidDecision::Clear),
                Some(survivor) => Ok(PgidDecision::StillLive(format!(
                    "macos provider process group {} (invocation {}) still has surviving provider child pid {survivor} after leader recycle; could not be confirmed stopped",
                    record.pgid, record.invocation_id
                ))),
            };
        }
    }

    if was_eperm {
        return Ok(PgidDecision::StillLive(format!(
            "macos provider process group {} (invocation {}) probe returned EPERM without recycled-leader proof; could not be confirmed stopped",
            record.pgid, record.invocation_id
        )));
    }

    match find_live_member()? {
        Some(survivor) => Ok(PgidDecision::StillLive(format!(
            "macos provider process group {} (invocation {}) still has live member pid {survivor}; could not be confirmed stopped",
            record.pgid, record.invocation_id
        ))),
        None => Ok(PgidDecision::StillLive(format!(
            "macos provider process group {} (invocation {}) is still present without ESRCH or recycled-leader proof; could not be confirmed stopped",
            record.pgid, record.invocation_id
        ))),
    }
}

fn check_pgid_clear_with(
    record: &MacosProviderRecord,
    grace: Duration,
    poll: Duration,
    mut probe_pgid: impl FnMut(i32) -> PgidProbe,
    mut probe_leader: impl FnMut(i32) -> LeaderProbe,
    mut find_post_recycle_survivor: impl FnMut(u64) -> std::result::Result<Option<i32>, String>,
    mut find_live_member: impl FnMut() -> std::result::Result<Option<i32>, String>,
) -> std::result::Result<(), String> {
    let deadline = Instant::now() + grace;
    loop {
        match evaluate_pgid_clear(
            record,
            &mut probe_pgid,
            &mut probe_leader,
            &mut find_post_recycle_survivor,
            &mut find_live_member,
        )? {
            PgidDecision::Clear => return Ok(()),
            PgidDecision::StillLive(_) if Instant::now() < deadline => {
                std::thread::sleep(poll);
            }
            PgidDecision::StillLive(reason) => return Err(reason),
        }
    }
}

fn check_pgid_clear(
    record: &MacosProviderRecord,
    domain: &StartupProcessDomain,
) -> std::result::Result<(), String> {
    check_pgid_clear_with(
        record,
        P_WEXIT_RECHECK_GRACE,
        P_WEXIT_RECHECK_POLL,
        probe_pgid_live,
        probe_leader_live,
        |leader_started| find_surviving_same_uid_provider_child(record, domain, leader_started),
        || find_live_pgid_survivor(record),
    )
}

fn check_record_liveness(
    record: &MacosProviderRecord,
    domain: &StartupProcessDomain,
) -> std::result::Result<(), String> {
    if let (Some(recorded_boot), Some(current_boot)) = (
        record.boot_session_uuid,
        rsid_core::os_boot::macos_boot_session_uuid(),
    ) && !recorded_boot.is_nil()
        && !current_boot.is_nil()
        && recorded_boot != current_boot
    {
        return Ok(());
    }
    match inspect_recorded_pid(record, domain) {
        PidState::Gone => {}
        PidState::Exiting => wait_if_exiting_pid(record)?,
        PidState::Live(reason) => return Err(reason),
    }
    check_pgid_clear(record, domain)
}

fn prune_session_records(home: &Path, socket: &Path, session_id: Uuid, keep_invocation: Uuid) {
    let Ok(Some(dirfd)) = open_verified_turns_dir(home, false) else {
        return;
    };
    let Ok(mut stream) = DirectoryStream::from_fd(dirfd) else {
        return;
    };
    let Ok(names) = list_record_filenames(&mut stream) else {
        return;
    };
    let domain = StartupProcessDomain::for_socket(socket);
    for name in names {
        let Ok(Some(record)) = read_record_at(stream.as_fd(), &name) else {
            continue;
        };
        if record.session_id == session_id
            && record.invocation_id != keep_invocation
            && check_record_liveness(&record, &domain).is_ok()
        {
            unlink_record_at(home, stream.as_fd(), &name);
        }
    }
}

fn resolve_unrecorded_target_pgid(
    observed_pid: Option<i32>,
    observed_pgid: Option<i32>,
) -> Option<i32> {
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let self_pgid = nix::unistd::getpgrp().as_raw();
    // #1633: fall back to getpgid or the unreaped leader pid if process_snapshot returns ESRCH on a zombie whose process group still has live descendants.
    observed_pgid
        .or_else(|| {
            observed_pid.and_then(|pid| {
                libproc_macos::process_snapshot(pid)
                    .ok()
                    .map(|snap| snap.pgid)
                    .or_else(|| {
                        nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid)))
                            .ok()
                            .map(nix::unistd::Pid::as_raw)
                    })
                    .or(Some(pid))
            })
        })
        .filter(|&pgid| pgid > 1 && pgid != self_pgid && pgid != self_pid)
}

fn pgid_is_esrch(target_pgid: Option<i32>) -> bool {
    let Some(pgid) = target_pgid else {
        return true;
    };
    matches!(
        nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None),
        Err(Errno::ESRCH)
    )
}

async fn terminate_and_reap_unrecorded_spawn_with(
    process: &mut SpawnedProcess,
    kill_guard: &mut ProcessTerminateGuard,
    observed_pid: Option<i32>,
    target_pgid: Option<i32>,
    stop_timeout: Duration,
    pgid_grace: Duration,
) -> std::result::Result<(), String> {
    // #1633: signal any non-leader process group while the direct child is still unreaped and owns it.
    if let Some(pgid) = target_pgid
        && observed_pid != Some(pgid)
    {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    let kill_result = tokio::time::timeout(stop_timeout, process.kill()).await;
    let mut errors = Vec::new();
    match kill_result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => errors.push(format!("process kill failed: {error}")),
        Err(_) => errors.push("process kill timed out".to_string()),
    }
    if process.is_alive() {
        errors.push("spawned provider child remained alive after kill".to_string());
    }
    // #1633: confirm the owned process group clears (ESRCH) before returning so no descendant survives.
    if let Some(pgid) = target_pgid {
        let deadline = Instant::now() + pgid_grace;
        loop {
            match nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None) {
                Err(Errno::ESRCH) => break,
                _ if Instant::now() < deadline => {
                    tokio::time::sleep(P_WEXIT_RECHECK_POLL).await;
                }
                other => {
                    errors.push(format!(
                        "spawned provider process group {pgid} did not clear ({other:?})"
                    ));
                    break;
                }
            }
        }
    }
    if errors.is_empty() {
        kill_guard.disarm();
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

// #9635: RAII helper ensuring pre-kill cleanup (session token revocation) runs before
// #9635: `terminate_and_reap_unrecorded_spawn_with` or `kill_guard` signals the spawned child.
struct BeforeStopGuard<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> BeforeStopGuard<F> {
    fn disarm(&mut self) {
        self.0.take();
    }

    fn run_now(&mut self) {
        if let Some(callback) = self.0.take() {
            callback();
        }
    }
}

impl<F: FnOnce()> Drop for BeforeStopGuard<F> {
    fn drop(&mut self) {
        self.run_now();
    }
}

// #1633: fail closed if macOS provider identity cannot be captured and persisted; stop and reap, or quarantine custody until both child reap and target_pgid ESRCH are confirmed.
#[allow(clippy::too_many_arguments)]
async fn record_spawned_with_timeouts<Q: QuarantineCustody>(
    home: &Path,
    socket: &Path,
    session_id: Uuid,
    invocation_id: Uuid,
    launched: rsid_core::error::Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)>,
    quarantine: impl FnOnce() -> Q,
    stop_timeout: Duration,
    pgid_grace: Duration,
    poller_kill_timeout: Duration,
    poll_interval: Duration,
) -> rsid_core::error::Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)> {
    record_spawned_with_timeouts_and_before_stop(
        home,
        socket,
        session_id,
        invocation_id,
        launched,
        || (),
        quarantine,
        stop_timeout,
        pgid_grace,
        poller_kill_timeout,
        poll_interval,
    )
    .await
}

// #9635: Core macOS post-spawn recorder that invokes `before_stop` before signalling or
// #9635: drop-killing the spawned provider on persistence failure or cancellation.
#[allow(clippy::too_many_arguments)]
async fn record_spawned_with_timeouts_and_before_stop<Q: QuarantineCustody>(
    home: &Path,
    socket: &Path,
    session_id: Uuid,
    invocation_id: Uuid,
    launched: rsid_core::error::Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)>,
    before_stop: impl FnOnce(),
    quarantine: impl FnOnce() -> Q,
    stop_timeout: Duration,
    pgid_grace: Duration,
    poller_kill_timeout: Duration,
    poll_interval: Duration,
) -> rsid_core::error::Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)> {
    let mut before_stop = BeforeStopGuard(Some(before_stop));
    let (mut process, events) = match launched {
        Ok(pair) => pair,
        Err(error) => {
            before_stop.run_now();
            return Err(error);
        }
    };
    if process.is_in_process() {
        before_stop.disarm();
        return Ok((process, events));
    }
    let mut kill_guard = process.terminate_on_drop();
    // #9635: Bind `before_stop` after `kill_guard` so drop-order revokes before `kill_guard` kills.
    let mut before_stop = before_stop;
    let raw_pid = spawned_pid(&process);
    let observed_pid = raw_pid
        .and_then(|raw| i32::try_from(raw).ok())
        .filter(|&pid| pid > 1);
    let mut observed_pgid = None;
    let persisted: std::result::Result<(), String> = tokio::task::block_in_place(|| {
        let pid = observed_pid
            .ok_or_else(|| format!("spawned macOS provider exposed invalid pid {raw_pid:?}"))?;
        let record = capture_record(socket, session_id, invocation_id, pid)
            .ok_or_else(|| format!("could not capture macOS provider identity for pid {pid}"))?;
        observed_pgid = Some(record.pgid);
        write_record_atomic(home, &record)
    });
    match persisted {
        Ok(()) => {
            before_stop.disarm();
            kill_guard.disarm();
            tokio::task::block_in_place(|| {
                prune_session_records(home, socket, session_id, invocation_id);
            });
            Ok((process, events))
        }
        Err(detail) => {
            before_stop.run_now();
            let target_pgid = resolve_unrecorded_target_pgid(observed_pid, observed_pgid);
            tracing::error!(
                %session_id,
                %invocation_id,
                pid = ?observed_pid,
                pgid = ?target_pgid,
                %detail,
                "macOS provider identity recording failed; terminating and reaping spawned child"
            );
            drop(events);
            let stop_result = terminate_and_reap_unrecorded_spawn_with(
                &mut process,
                &mut kill_guard,
                observed_pid,
                target_pgid,
                stop_timeout,
                pgid_grace,
            )
            .await;
            let message = match stop_result {
                Ok(()) => format!(
                    "macos_provider_record_failed: {detail}; spawned provider was terminated and reaped"
                ),
                Err(stop_detail) => {
                    // #1633: hold TurnSlot and sandbox custody in quarantine until both direct child reap and target_pgid ESRCH are confirmed.
                    let custody = quarantine();
                    tokio::spawn(async move {
                        // #1633: bind process before kill_guard so drop/abort fires kill_guard before releasing the stop handle.
                        let custody = custody;
                        let mut process = process;
                        let mut kill_guard = kill_guard;
                        let mut target_pgid = target_pgid;
                        loop {
                            if process.is_alive() {
                                if target_pgid.is_none() {
                                    target_pgid =
                                        resolve_unrecorded_target_pgid(observed_pid, None);
                                }
                                if let Some(pgid) = target_pgid
                                    && observed_pid != Some(pgid)
                                {
                                    let _ = nix::sys::signal::killpg(
                                        nix::unistd::Pid::from_raw(pgid),
                                        nix::sys::signal::Signal::SIGKILL,
                                    );
                                }
                                let _ =
                                    tokio::time::timeout(poller_kill_timeout, process.kill()).await;
                            }
                            if !process.is_alive() && pgid_is_esrch(target_pgid) {
                                break;
                            }
                            tokio::time::sleep(poll_interval).await;
                        }
                        kill_guard.disarm();
                        tracing::info!(
                            %session_id,
                            %invocation_id,
                            pgid = ?target_pgid,
                            "unrecorded macOS provider reached ESRCH; releasing quarantine custody"
                        );
                        custody.release_after_reap();
                    });
                    format!(
                        "macos_provider_record_failed: {detail}; failed to confirm provider stop (quarantined): {stop_detail}"
                    )
                }
            };
            Err(DaemonError::Process(message))
        }
    }
}

async fn record_spawned_at<Q: QuarantineCustody>(
    home: &Path,
    socket: &Path,
    session_id: Uuid,
    invocation_id: Uuid,
    launched: rsid_core::error::Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)>,
    quarantine: impl FnOnce() -> Q,
) -> rsid_core::error::Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)> {
    record_spawned_with_timeouts(
        home,
        socket,
        session_id,
        invocation_id,
        launched,
        quarantine,
        UNRECORDED_STOP_TIMEOUT,
        UNRECORDED_PGID_GRACE,
        UNRECORDED_QUARANTINE_KILL_TIMEOUT,
        UNRECORDED_QUARANTINE_POLL,
    )
    .await
}

pub(crate) async fn record_spawned<Q: QuarantineCustody>(
    daemon: &Daemon,
    session_id: Uuid,
    invocation_id: Uuid,
    launched: rsid_core::error::Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)>,
    before_stop: impl FnOnce(),
    quarantine: impl FnOnce() -> Q,
) -> rsid_core::error::Result<(SpawnedProcess, mpsc::Receiver<StreamEvent>)> {
    record_spawned_with_timeouts_and_before_stop(
        &daemon.home,
        &daemon.listen_path,
        session_id,
        invocation_id,
        launched,
        before_stop,
        quarantine,
        UNRECORDED_STOP_TIMEOUT,
        UNRECORDED_PGID_GRACE,
        UNRECORDED_QUARANTINE_KILL_TIMEOUT,
        UNRECORDED_QUARANTINE_POLL,
    )
    .await
}

pub(crate) async fn confirm_invocation_clear(
    home: PathBuf,
    socket: PathBuf,
    invocation_id: Uuid,
) -> std::result::Result<usize, String> {
    tokio::task::spawn_blocking(move || {
        let Some(dirfd) = open_verified_turns_dir(&home, false)? else {
            return Ok(0);
        };
        let filename = record_filename(invocation_id);
        let Some(record) = read_record_at(dirfd.as_fd(), &filename)? else {
            return Ok(0);
        };
        if record.invocation_id != invocation_id {
            return Err(format!(
                "macos provider record {filename} invocation mismatch; could not be confirmed stopped"
            ));
        }
        let domain = StartupProcessDomain::for_socket(&socket);
        check_record_liveness(&record, &domain)?;
        Ok(0)
    })
    .await
    .map_err(|error| format!("macos invocation liveness check failed: {error}"))?
}

pub(crate) async fn confirm_session_clear(
    home: PathBuf,
    socket: PathBuf,
    session_id: Uuid,
) -> std::result::Result<usize, String> {
    tokio::task::spawn_blocking(move || {
        let Some(dirfd) = open_verified_turns_dir(&home, false)? else {
            return Ok(0);
        };
        let mut stream = DirectoryStream::from_fd(dirfd).map_err(|errno| {
            format!(
                "cannot iterate macOS provider records directory ({errno}); could not be confirmed stopped"
            )
        })?;
        let names = list_record_filenames(&mut stream)?;
        let domain = StartupProcessDomain::for_socket(&socket);
        for name in names {
            let Some(record) = read_record_at(stream.as_fd(), &name)? else {
                continue;
            };
            if record.session_id == session_id {
                check_record_liveness(&record, &domain)?;
            }
        }
        Ok(0)
    })
    .await
    .map_err(|error| format!("macos session liveness check failed: {error}"))?
}

pub(crate) fn hold_startup_cohort_error(
    error: &DaemonError,
    left: &[(Session, Vec<Uuid>, bool, bool)],
    candidate_invocations: &HashSet<Uuid>,
    preserved: &mut HashSet<Uuid>,
    preserved_reasons: &mut HashMap<Uuid, String>,
    preserved_sessions: &mut HashMap<Uuid, PreservedStartupSession>,
) -> bool {
    let DaemonError::StartupProviderInventory(detail) = error else {
        return false;
    };
    if !detail.contains("provider_cohort_recovery_held:") {
        return false;
    }
    if left.is_empty() && candidate_invocations.is_empty() {
        return false;
    }
    let reason =
        format!("macos startup cohort proof held ({detail}); could not be confirmed stopped");
    tracing::warn!(%reason, "preserving macOS startup candidates after cohort hold");
    for &inv in candidate_invocations {
        preserved.insert(inv);
        preserved_reasons
            .entry(inv)
            .or_insert_with(|| reason.clone());
    }
    for (session, invs, _, _) in left {
        if invs.is_empty() {
            let session_id = session.id;
            eprintln!(
                "seedd start-up: preserved session={session_id} invocation=none ({reason}); re-check with InterruptSession once cleared"
            );
            preserved_sessions
                .entry(session_id)
                .or_insert_with(|| PreservedStartupSession {
                    session_id,
                    invocation_id: None,
                    reason: reason.clone(),
                });
        }
    }
    true
}

// #1633: never let a stale <home>/turns boot marker override store_boot_changed == false on the same boot.
fn boot_uuid_changed(
    dir_boot: Option<Uuid>,
    current_boot: Option<Uuid>,
    store_boot_changed: bool,
) -> bool {
    let Some(current) = current_boot.filter(|id| !id.is_nil()) else {
        return false;
    };
    match dir_boot.filter(|id| !id.is_nil()) {
        Some(recorded) => store_boot_changed && recorded != current,
        None => store_boot_changed,
    }
}

fn preserve_all_startup_candidates(
    left: &[(Session, Vec<Uuid>, bool, bool)],
    all_invocations: &HashSet<Uuid>,
    reason: &str,
    preserved: &mut HashSet<Uuid>,
    preserved_reasons: &mut HashMap<Uuid, String>,
    preserved_sessions: &mut HashMap<Uuid, PreservedStartupSession>,
) {
    for &inv in all_invocations {
        preserved.insert(inv);
        preserved_reasons
            .entry(inv)
            .or_insert_with(|| reason.to_string());
    }
    for (session, invs, _, _) in left {
        if !matches!(
            session.status,
            SessionStatus::Starting | SessionStatus::Running
        ) || !invs.is_empty()
        {
            continue;
        }
        let session_id = session.id;
        if preserved_sessions.contains_key(&session_id) {
            continue;
        }
        eprintln!(
            "seedd start-up: preserved session={session_id} invocation=none ({reason}); re-check with InterruptSession once cleared"
        );
        preserved_sessions.insert(
            session_id,
            PreservedStartupSession {
                session_id,
                invocation_id: None,
                reason: reason.to_string(),
            },
        );
    }
}

// #1633: bind startup verification to each active invocation (covering Starting, Running, and unresolved invocations) without letting prior-turn records mask missing current records.
#[allow(clippy::too_many_arguments)]
fn finish_startup_checks_with_boot(
    home: &Path,
    socket: &Path,
    left: &[(Session, Vec<Uuid>, bool, bool)],
    candidate_invocations: &HashSet<Uuid>,
    current_boot: Option<Uuid>,
    store_boot_changed: bool,
    preserved: &mut HashSet<Uuid>,
    preserved_reasons: &mut HashMap<Uuid, String>,
    preserved_sessions: &mut HashMap<Uuid, PreservedStartupSession>,
) {
    let left_sessions: HashSet<Uuid> = left.iter().map(|(session, _, _, _)| session.id).collect();
    let mut all_invocations = candidate_invocations.clone();
    let mut expected_session_by_invocation: HashMap<Uuid, Uuid> = HashMap::new();
    for (session, invs, _, _) in left {
        for &inv in invs {
            all_invocations.insert(inv);
            expected_session_by_invocation.insert(inv, session.id);
        }
    }

    let domain = StartupProcessDomain::for_socket(socket);
    let mut recorded_invocations: HashMap<Uuid, Uuid> = HashMap::new();
    let mut dir_boot: Option<Uuid> = None;

    match open_verified_turns_dir(home, false) {
        Ok(Some(dirfd)) => {
            let mut stream = match DirectoryStream::from_fd(dirfd) {
                Ok(stream) => stream,
                Err(errno) => {
                    let reason = format!(
                        "cannot iterate macOS provider records directory ({errno}); could not be confirmed stopped"
                    );
                    tracing::warn!(%reason, "preserving macOS startup candidates after turns dir scan error");
                    preserve_all_startup_candidates(
                        left,
                        &all_invocations,
                        &reason,
                        preserved,
                        preserved_reasons,
                        preserved_sessions,
                    );
                    return;
                }
            };
            dir_boot = read_boot_uuid_at(stream.as_fd());
            let names = match list_record_filenames(&mut stream) {
                Ok(names) => names,
                Err(reason) => {
                    tracing::warn!(%reason, "preserving macOS startup candidates after turns dir listing error");
                    preserve_all_startup_candidates(
                        left,
                        &all_invocations,
                        &reason,
                        preserved,
                        preserved_reasons,
                        preserved_sessions,
                    );
                    return;
                }
            };
            for name in names {
                match read_record_at(stream.as_fd(), &name) {
                    Ok(Some(record)) => {
                        if name == record_filename(record.invocation_id) {
                            recorded_invocations.insert(record.invocation_id, record.session_id);
                        }
                        if !all_invocations.contains(&record.invocation_id)
                            && !left_sessions.contains(&record.session_id)
                            && check_record_liveness(&record, &domain).is_ok()
                        {
                            unlink_record_at(home, stream.as_fd(), &name);
                        }
                    }
                    Ok(None) | Err(_) => {}
                }
            }
        }
        Ok(None) => {}
        Err(reason) => {
            tracing::warn!(%reason, "preserving macOS startup candidates after turns dir verification failure");
            preserve_all_startup_candidates(
                left,
                &all_invocations,
                &reason,
                preserved,
                preserved_reasons,
                preserved_sessions,
            );
            return;
        }
    }

    let boot_changed = boot_uuid_changed(dir_boot, current_boot, store_boot_changed);

    for &inv in &all_invocations {
        if preserved.contains(&inv) {
            continue;
        }
        match recorded_invocations.get(&inv) {
            Some(&rec_session_id) => {
                if let Some(&expected_sid) = expected_session_by_invocation.get(&inv)
                    && rec_session_id != expected_sid
                {
                    let reason = format!(
                        "macos provider identity record session mismatch for active invocation {inv}; could not be confirmed stopped"
                    );
                    tracing::warn!(%inv, expected = %expected_sid, recorded = %rec_session_id, %reason, "preserving active invocation with mismatched macOS provider record");
                    preserved.insert(inv);
                    preserved_reasons.entry(inv).or_insert(reason);
                }
            }
            None if !boot_changed => {
                let reason = format!(
                    "macos provider identity record missing for active invocation {inv}; could not be confirmed stopped"
                );
                tracing::warn!(%inv, %reason, "preserving active invocation with missing macOS provider record");
                preserved.insert(inv);
                preserved_reasons.entry(inv).or_insert(reason);
            }
            None => {}
        }
    }

    for (session, invs, _, _) in left {
        if !matches!(
            session.status,
            SessionStatus::Starting | SessionStatus::Running
        ) || !invs.is_empty()
        {
            continue;
        }
        let session_id = session.id;
        if preserved_sessions.contains_key(&session_id) || boot_changed {
            continue;
        }
        let reason = format!(
            "macos provider identity record missing for active session {session_id} ({:?}); could not be confirmed stopped",
            session.status
        );
        tracing::warn!(%session_id, status = ?session.status, %reason, "preserving active session with missing macOS provider record");
        eprintln!(
            "seedd start-up: preserved session={session_id} invocation=none ({reason}); re-check with InterruptSession once cleared"
        );
        preserved_sessions.insert(
            session_id,
            PreservedStartupSession {
                session_id,
                invocation_id: None,
                reason,
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_startup_checks(
    home: &Path,
    socket: &Path,
    left: &[(Session, Vec<Uuid>, bool, bool)],
    candidate_invocations: &HashSet<Uuid>,
    current_boot: Option<Uuid>,
    store_boot_changed: bool,
    preserved: &mut HashSet<Uuid>,
    preserved_reasons: &mut HashMap<Uuid, String>,
    preserved_sessions: &mut HashMap<Uuid, PreservedStartupSession>,
) {
    finish_startup_checks_with_boot(
        home,
        socket,
        left,
        candidate_invocations,
        current_boot,
        store_boot_changed,
        preserved,
        preserved_reasons,
        preserved_sessions,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::{SessionKind, SessionProvider};
    use rsid_providers::claude::{ClaudeProcess, LaunchConfig};
    use rsid_providers::starting_session::build_starting_session;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    struct GroupChildGuard {
        child: Option<std::process::Child>,
        pgid: i32,
    }

    impl GroupChildGuard {
        fn spawn_sleep() -> Self {
            let mut cmd = std::process::Command::new("/bin/sleep");
            cmd.arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // SAFETY: setpgid(0, 0) is async-signal-safe and gives the child its own process group.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = cmd.spawn().expect("spawn sleep group leader");
            let pgid = i32::try_from(child.id()).expect("pid fits i32");
            Self {
                child: Some(child),
                pgid,
            }
        }

        fn kill_and_reap(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(self.pgid),
                    nix::sys::signal::Signal::SIGKILL,
                );
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for GroupChildGuard {
        fn drop(&mut self) {
            self.kill_and_reap();
        }
    }

    struct PgidCleanupGuard(Option<i32>);

    impl Drop for PgidCleanupGuard {
        fn drop(&mut self) {
            if let Some(pgid) = self.0.take()
                && pgid > 1
            {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(pgid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
    }

    fn test_session(id: Uuid, status: SessionStatus) -> Session {
        let config = LaunchConfig::for_query("test-1633");
        let mut session = build_starting_session(
            &config,
            id,
            SessionProvider::Claude,
            Path::new("/private/tmp"),
            None,
            SessionKind::Standard,
            None,
            0,
            None,
            None,
            None,
        );
        session.status = status;
        session
    }

    fn dead_record(
        socket: &Path,
        session_id: Uuid,
        invocation_id: Uuid,
        boot_session_uuid: Option<Uuid>,
    ) -> MacosProviderRecord {
        MacosProviderRecord {
            version: RECORD_VERSION,
            session_id,
            invocation_id,
            ownership_namespace: identity::process_ownership_namespace_for_socket(socket),
            boot_session_uuid,
            pid: 99_999_991,
            pgid: 99_999_991,
            started_micros: 1,
            exec_path: Some("/bin/sh".to_string()),
            argv: vec!["/bin/sh".to_string(), "/nonexistent/claude".to_string()],
        }
    }

    fn fail_next_record_write_for_invocation(invocation_id: Uuid) {
        FAIL_RECORD_WRITE_FOR_INVOCATION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(invocation_id);
    }

    struct TestCustodyToken(Option<tokio::sync::oneshot::Sender<bool>>);

    impl QuarantineCustody for TestCustodyToken {
        fn release_after_reap(mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(true);
            }
        }
    }

    impl Drop for TestCustodyToken {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(false);
            }
        }
    }

    fn spawn_shell_with_grandchild_using_stop(
        grandchild_pid_file: &Path,
        script: &str,
        armed_stop: bool,
    ) -> (SpawnedProcess, mpsc::Receiver<StreamEvent>, i32, i32) {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .arg("sh")
            .arg(grandchild_pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        rsid_core::process_control::configure_tokio_process_group(
            &mut cmd,
            rsid_core::process_control::ProcessContainment::Group,
        )
        .expect("configure process group");
        let child = cmd.spawn().expect("spawn shell with grandchild");
        let child_pid = i32::try_from(child.id().expect("child pid")).expect("pid fits i32");
        let stop = rsid_core::process_control::WorkerStopHandle::new(
            armed_stop.then_some(child_pid as u32),
            None,
        );
        let spawned = SpawnedProcess::Claude(ClaudeProcess::direct(child, stop));
        let (_tx, rx) = mpsc::channel(1);

        let deadline = Instant::now() + Duration::from_secs(5);
        let grandchild_pid = loop {
            if let Ok(text) = std::fs::read_to_string(grandchild_pid_file)
                && let Ok(pid) = text.trim().parse::<i32>()
                && pid > 1
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for grandchild pid file"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let gc_snap = libproc_macos::process_snapshot(grandchild_pid)
            .expect("grandchild should be alive before record_spawned");
        assert_eq!(
            gc_snap.pgid, child_pid,
            "grandchild must inherit the shell's process group"
        );
        (spawned, rx, child_pid, grandchild_pid)
    }

    fn spawn_shell_with_grandchild(
        grandchild_pid_file: &Path,
    ) -> (SpawnedProcess, mpsc::Receiver<StreamEvent>, i32, i32) {
        let (spawned, rx, child_pid, grandchild_pid) = spawn_shell_with_grandchild_using_stop(
            grandchild_pid_file,
            "sleep 60 & printf '%s\\n' \"$!\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait",
            true,
        );
        assert!(
            libproc_macos::process_snapshot(child_pid).is_ok(),
            "direct child should be alive before record_spawned"
        );
        (spawned, rx, child_pid, grandchild_pid)
    }

    // #9737: a provider that ends at once is an unreaped zombie when it is
    // recorded. Its identity is still its own, so the launch must succeed and
    // keep what the provider said.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn record_spawned_keeps_a_provider_that_already_exited() {
        let base = tempfile::Builder::new()
            .prefix("seedd-t-exited-")
            .tempdir_in("/private/tmp")
            .expect("tempdir");
        let home = base.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        rsid_core::process_control::configure_tokio_process_group(
            &mut cmd,
            rsid_core::process_control::ProcessContainment::Group,
        )
        .expect("configure process group");
        let child = cmd.spawn().expect("spawn provider");
        let pid = i32::try_from(child.id().expect("child pid")).expect("pid fits i32");
        // Wait for the exit without reaping it, as the launch path does.
        let deadline = Instant::now() + Duration::from_secs(10);
        while libproc_macos::process_snapshot(pid).is_ok() {
            assert!(Instant::now() < deadline, "provider did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        let stop = rsid_core::process_control::WorkerStopHandle::new(Some(pid as u32), None);
        let spawned = SpawnedProcess::Claude(ClaudeProcess::direct(child, stop));
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(StreamEvent {
            event_type: "result".to_string(),
            data: serde_json::json!({}),
        })
        .expect("queue the provider's output");
        let invocation = Uuid::new_v4();

        let (_process, mut events) = record_spawned_at(
            &home,
            &home.join("seed.sock"),
            Uuid::new_v4(),
            invocation,
            Ok((spawned, rx)),
            || (),
        )
        .await
        .expect("a provider that already exited is still recorded");

        assert_eq!(events.try_recv().expect("output kept").event_type, "result");
        let raw = std::fs::read(home.join(TURNS_DIR_NAME).join(record_filename(invocation)))
            .expect("provider record");
        let record: MacosProviderRecord = serde_json::from_slice(&raw).expect("record");
        assert_eq!((record.pid, record.pgid), (pid, pid));
        assert!(record.started_micros > 0);
    }

    // #1633: Item 1 regression proving forced record_spawned failures terminate and reap both the direct child and its process group without quarantining when ESRCH is confirmed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn record_spawned_failure_terminates_and_reaps_child_and_group_1633() {
        let base = tempfile::Builder::new()
            .prefix("seedd-t-m8b-1-")
            .tempdir_in("/private/tmp")
            .expect("tempdir");

        // #1633: Case A - planted non-dir file at <home>/turns.
        {
            let home = base.path().join("nondir-home");
            std::fs::create_dir_all(&home).expect("home");
            std::fs::write(home.join(TURNS_DIR_NAME), b"not-a-dir").expect("plant non-dir");
            let socket = home.join("seed.sock");
            let grandchild_file = base.path().join("gc-nondir.pid");
            let (spawned, rx, child_pid, grandchild_pid) =
                spawn_shell_with_grandchild(&grandchild_file);
            let mut cleanup = PgidCleanupGuard(Some(child_pid));
            let inv = Uuid::new_v4();
            let mut quarantined = false;
            let result = record_spawned_at(
                &home,
                &socket,
                Uuid::new_v4(),
                inv,
                Ok((spawned, rx)),
                || {
                    quarantined = true;
                },
            )
            .await;
            assert!(
                result.is_err(),
                "record_spawned must fail when <home>/turns is a file"
            );
            assert!(
                !quarantined,
                "confirmed ESRCH stop must stay an ordinary spawn error without quarantine"
            );
            assert!(
                matches!(
                    libproc_macos::process_snapshot(child_pid),
                    Err(code) if libproc_macos::exited(code)
                ),
                "direct child pid {child_pid} must be terminated and reaped"
            );
            assert!(
                matches!(
                    libproc_macos::process_snapshot(grandchild_pid),
                    Err(code) if libproc_macos::exited(code)
                ),
                "grandchild pid {grandchild_pid} must be terminated"
            );
            assert_eq!(
                nix::sys::signal::killpg(nix::unistd::Pid::from_raw(child_pid), None),
                Err(Errno::ESRCH),
                "process group {child_pid} must be completely gone"
            );
            cleanup.0 = None;
        }

        // #1633: Case B - symlinked <home>/turns pointing to a real 0700 target directory.
        {
            let home = base.path().join("symlink-home");
            let target = base.path().join("symlink-target");
            std::fs::create_dir_all(&home).expect("home");
            std::fs::create_dir_all(&target).expect("target");
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))
                .expect("chmod target");
            symlink(&target, home.join(TURNS_DIR_NAME)).expect("symlink turns");
            let socket = home.join("seed.sock");
            let grandchild_file = base.path().join("gc-symlink.pid");
            let (spawned, rx, child_pid, grandchild_pid) =
                spawn_shell_with_grandchild(&grandchild_file);
            let mut cleanup = PgidCleanupGuard(Some(child_pid));
            let inv = Uuid::new_v4();
            let mut quarantined = false;
            let result = record_spawned_at(
                &home,
                &socket,
                Uuid::new_v4(),
                inv,
                Ok((spawned, rx)),
                || {
                    quarantined = true;
                },
            )
            .await;
            assert!(
                result.is_err(),
                "record_spawned must fail when <home>/turns is a symlink"
            );
            assert!(
                !quarantined,
                "confirmed ESRCH stop must stay an ordinary spawn error without quarantine"
            );
            assert_eq!(
                std::fs::read_dir(&target).expect("read target").count(),
                0,
                "nothing may be written through a symlinked <home>/turns"
            );
            assert!(
                matches!(
                    libproc_macos::process_snapshot(child_pid),
                    Err(code) if libproc_macos::exited(code)
                ),
                "direct child pid {child_pid} must be terminated and reaped"
            );
            assert!(
                matches!(
                    libproc_macos::process_snapshot(grandchild_pid),
                    Err(code) if libproc_macos::exited(code)
                ),
                "grandchild pid {grandchild_pid} must be terminated"
            );
            assert_eq!(
                nix::sys::signal::killpg(nix::unistd::Pid::from_raw(child_pid), None),
                Err(Errno::ESRCH),
                "process group {child_pid} must be completely gone"
            );
            cleanup.0 = None;
        }

        // #1633: Case C - injected write failure on a valid 0700 <home>/turns.
        {
            let home = base.path().join("inject-home");
            std::fs::create_dir_all(&home).expect("home");
            let socket = home.join("seed.sock");
            let grandchild_file = base.path().join("gc-inject.pid");
            let (spawned, rx, child_pid, grandchild_pid) =
                spawn_shell_with_grandchild(&grandchild_file);
            let mut cleanup = PgidCleanupGuard(Some(child_pid));
            let inv = Uuid::new_v4();
            fail_next_record_write_for_invocation(inv);
            let mut quarantined = false;
            let result = record_spawned_at(
                &home,
                &socket,
                Uuid::new_v4(),
                inv,
                Ok((spawned, rx)),
                || {
                    quarantined = true;
                },
            )
            .await;
            assert!(
                result.is_err(),
                "record_spawned must fail when record write fails"
            );
            assert!(
                !quarantined,
                "confirmed ESRCH stop must stay an ordinary spawn error without quarantine"
            );
            assert!(
                !home
                    .join(TURNS_DIR_NAME)
                    .join(record_filename(inv))
                    .exists(),
                "no record file should exist after failed write"
            );
            assert!(
                matches!(
                    libproc_macos::process_snapshot(child_pid),
                    Err(code) if libproc_macos::exited(code)
                ),
                "direct child pid {child_pid} must be terminated and reaped"
            );
            assert!(
                matches!(
                    libproc_macos::process_snapshot(grandchild_pid),
                    Err(code) if libproc_macos::exited(code)
                ),
                "grandchild pid {grandchild_pid} must be terminated"
            );
            assert_eq!(
                nix::sys::signal::killpg(nix::unistd::Pid::from_raw(child_pid), None),
                Err(Errno::ESRCH),
                "process group {child_pid} must be completely gone"
            );
            cleanup.0 = None;
        }
    }

    // #1633: M8c item 2 regression proving an unconfirmed stop on record_spawned failure enters quarantine and holds custody until both child reap and target_pgid ESRCH.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn record_spawned_unconfirmed_stop_quarantines_until_esrch_1633() {
        let base = tempfile::Builder::new()
            .prefix("seedd-t-m8c-2-")
            .tempdir_in("/private/tmp")
            .expect("tempdir");

        // #1633: Case A - direct child and grandchild both survive stop timeout; custody stays locked across child reap until grandchild also reaches ESRCH.
        {
            let home = base.path().join("quarantine-both");
            std::fs::create_dir_all(&home).expect("home");
            let socket = home.join("seed.sock");
            let grandchild_file = base.path().join("gc-quarantine-a.pid");
            let (spawned, rx, child_pid, grandchild_pid) = spawn_shell_with_grandchild_using_stop(
                &grandchild_file,
                "sleep 60 & printf '%s\\n' \"$!\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait",
                false,
            );
            let mut cleanup = PgidCleanupGuard(Some(child_pid));
            let inv = Uuid::new_v4();
            fail_next_record_write_for_invocation(inv);
            let (q_tx, mut q_rx) = tokio::sync::oneshot::channel();
            let mut q_tx = Some(q_tx);
            let mut quarantined = false;
            let Err(err) = record_spawned_with_timeouts(
                &home,
                &socket,
                Uuid::new_v4(),
                inv,
                Ok((spawned, rx)),
                || {
                    quarantined = true;
                    TestCustodyToken(q_tx.take())
                },
                Duration::from_millis(120),
                Duration::from_millis(120),
                Duration::from_millis(100),
                Duration::from_millis(20),
            )
            .await
            else {
                panic!("unconfirmed stop must return a quarantined spawn error");
            };
            assert!(
                quarantined,
                "unconfirmed stop must take quarantine custody instead of dropping it"
            );
            assert!(
                err.to_string().contains("quarantined"),
                "expected quarantined error detail, got: {err}"
            );

            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                q_rx.try_recv().is_err(),
                "custody must stay locked while direct child and pgid are still alive"
            );

            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(child_pid),
                nix::sys::signal::Signal::SIGKILL,
            )
            .expect("kill direct child");
            let reap_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if matches!(
                    libproc_macos::process_snapshot(child_pid),
                    Err(code) if libproc_macos::exited(code)
                ) {
                    break;
                }
                assert!(
                    Instant::now() < reap_deadline,
                    "background poller must reap exited direct child pid {child_pid}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(
                nix::sys::signal::killpg(nix::unistd::Pid::from_raw(child_pid), None),
                Ok(()),
                "grandchild should still keep target_pgid alive"
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                q_rx.try_recv().is_err(),
                "custody must remain locked after direct child reap while target_pgid has not reached ESRCH"
            );

            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(grandchild_pid),
                nix::sys::signal::Signal::SIGKILL,
            )
            .expect("kill grandchild");
            let reaped = tokio::time::timeout(Duration::from_secs(5), q_rx)
                .await
                .expect("quarantine poller must release custody after ESRCH")
                .expect("custody channel must deliver result");
            assert!(reaped, "quarantine poller must call release_after_reap");
            assert_eq!(
                nix::sys::signal::killpg(nix::unistd::Pid::from_raw(child_pid), None),
                Err(Errno::ESRCH),
                "target_pgid must be ESRCH once custody is released"
            );
            cleanup.0 = None;
        }

        // #1633: Case B - direct child exits and reaps during initial stop, while surviving grandchild keeps target_pgid non-ESRCH past grace.
        {
            let home = base.path().join("quarantine-pgid-only");
            std::fs::create_dir_all(&home).expect("home");
            let socket = home.join("seed.sock");
            let grandchild_file = base.path().join("gc-quarantine-b.pid");
            let (spawned, rx, child_pid, grandchild_pid) = spawn_shell_with_grandchild_using_stop(
                &grandchild_file,
                "sleep 60 & printf '%s\\n' \"$!\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; exit 0",
                false,
            );
            let mut cleanup = PgidCleanupGuard(Some(child_pid));
            let zombie_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if matches!(
                    libproc_macos::process_snapshot(child_pid),
                    Ok(snap) if snap.zombie
                ) || matches!(
                    libproc_macos::process_snapshot(child_pid),
                    Err(code) if libproc_macos::exited(code)
                ) {
                    break;
                }
                assert!(
                    Instant::now() < zombie_deadline,
                    "timed out waiting for direct child pid {child_pid} to exit"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let inv = Uuid::new_v4();
            fail_next_record_write_for_invocation(inv);
            let (q_tx, mut q_rx) = tokio::sync::oneshot::channel();
            let mut q_tx = Some(q_tx);
            let mut quarantined = false;
            let Err(err) = record_spawned_with_timeouts(
                &home,
                &socket,
                Uuid::new_v4(),
                inv,
                Ok((spawned, rx)),
                || {
                    quarantined = true;
                    TestCustodyToken(q_tx.take())
                },
                Duration::from_millis(200),
                Duration::from_millis(120),
                Duration::from_millis(100),
                Duration::from_millis(20),
            )
            .await
            else {
                panic!("non-ESRCH target_pgid must return a quarantined spawn error");
            };
            assert!(
                quarantined,
                "non-ESRCH target_pgid after child reap must enter quarantine"
            );
            assert!(
                err.to_string().contains("quarantined"),
                "expected quarantined error detail, got: {err}"
            );
            assert!(
                matches!(
                    libproc_macos::process_snapshot(child_pid),
                    Err(code) if libproc_macos::exited(code)
                ),
                "direct child pid {child_pid} should already be reaped"
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                q_rx.try_recv().is_err(),
                "custody must stay locked while surviving grandchild keeps target_pgid non-ESRCH"
            );

            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(grandchild_pid),
                nix::sys::signal::Signal::SIGKILL,
            )
            .expect("kill grandchild");
            let reaped = tokio::time::timeout(Duration::from_secs(5), q_rx)
                .await
                .expect("quarantine poller must release custody after target_pgid ESRCH")
                .expect("custody channel must deliver result");
            assert!(reaped, "quarantine poller must call release_after_reap");
            assert_eq!(
                nix::sys::signal::killpg(nix::unistd::Pid::from_raw(child_pid), None),
                Err(Errno::ESRCH),
                "target_pgid must be ESRCH once custody is released"
            );
            cleanup.0 = None;
        }
    }

    // #1633: Item 2 regression proving startup checks cover Starting, bind strictly to the current invocation, honor boot UUID changes, and preserve operator exit via confirm_*_clear.
    #[tokio::test]
    async fn startup_checks_cover_starting_and_bind_to_current_invocation_1633() {
        let base = tempfile::Builder::new()
            .prefix("seedd-t-m8b-2-")
            .tempdir_in("/private/tmp")
            .expect("tempdir");
        let home = base.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let socket = home.join("seed.sock");
        let current_boot = Uuid::new_v4();
        let old_boot = Uuid::new_v4();
        let sid = Uuid::new_v4();
        let prior_inv = Uuid::new_v4();
        let current_inv = Uuid::new_v4();

        // #1633: plant a valid dead record for prior_inv (turn 1) of the SAME session on the current boot.
        let prior_record = dead_record(&socket, sid, prior_inv, Some(current_boot));
        write_record_atomic(&home, &prior_record).expect("write prior turn record");

        // #1633: Case 1 - Starting row with active current_inv missing its own record must NOT be skipped or masked by prior_inv.
        let starting_row = test_session(sid, SessionStatus::Starting);
        let left = vec![(starting_row, vec![current_inv], false, false)];
        let candidates = HashSet::from([current_inv]);
        let mut preserved = HashSet::new();
        let mut reasons = HashMap::new();
        let mut preserved_sessions = HashMap::new();
        finish_startup_checks_with_boot(
            &home,
            &socket,
            &left,
            &candidates,
            Some(current_boot),
            false,
            &mut preserved,
            &mut reasons,
            &mut preserved_sessions,
        );
        assert!(
            preserved.contains(&current_inv),
            "Starting invocation missing its own record must be preserved even when prior_inv has a record"
        );
        assert!(
            reasons
                .get(&current_inv)
                .is_some_and(|r| r.contains("could not be confirmed stopped")),
            "{reasons:?}"
        );

        // #1633: Case 2 - Running row with active current_inv missing its own record is NOT masked by prior_inv.
        let running_row = test_session(sid, SessionStatus::Running);
        let left = vec![(running_row, vec![current_inv], true, true)];
        let mut preserved = HashSet::new();
        let mut reasons = HashMap::new();
        let mut preserved_sessions = HashMap::new();
        finish_startup_checks_with_boot(
            &home,
            &socket,
            &left,
            &candidates,
            Some(current_boot),
            true,
            &mut preserved,
            &mut reasons,
            &mut preserved_sessions,
        );
        assert!(
            preserved.contains(&current_inv),
            "same-boot .macos-boot-uuid must preserve missing current_inv and veto stale store boot flag"
        );

        // #1633: Case 3 - Completed row with unresolved active continuation invocation (Warning 2) is also preserved fail-closed.
        let completed_row = test_session(sid, SessionStatus::Completed);
        let left = vec![(completed_row, vec![current_inv], true, true)];
        let mut preserved = HashSet::new();
        let mut reasons = HashMap::new();
        let mut preserved_sessions = HashMap::new();
        finish_startup_checks_with_boot(
            &home,
            &socket,
            &left,
            &candidates,
            Some(current_boot),
            false,
            &mut preserved,
            &mut reasons,
            &mut preserved_sessions,
        );
        assert!(
            preserved.contains(&current_inv),
            "unresolved active invocation on Completed row must be preserved when missing a record"
        );

        // #1633: Case 4 - Starting row with empty invs is preserved in preserved_sessions.
        let uninvoked_sid = Uuid::new_v4();
        let uninvoked_starting = test_session(uninvoked_sid, SessionStatus::Starting);
        let left = vec![(uninvoked_starting, Vec::new(), false, false)];
        let mut preserved = HashSet::new();
        let mut reasons = HashMap::new();
        let mut preserved_sessions = HashMap::new();
        finish_startup_checks_with_boot(
            &home,
            &socket,
            &left,
            &HashSet::new(),
            Some(current_boot),
            false,
            &mut preserved,
            &mut reasons,
            &mut preserved_sessions,
        );
        assert!(
            preserved_sessions.contains_key(&uninvoked_sid),
            "Starting row with no invocation id must be preserved fail-closed on same boot"
        );

        // #1633: Case 5 - Record with mismatched session_id fails closed.
        let wrong_sid_inv = Uuid::new_v4();
        let wrong_record = dead_record(&socket, Uuid::new_v4(), wrong_sid_inv, Some(current_boot));
        write_record_atomic(&home, &wrong_record).expect("write mismatched record");
        let row = test_session(sid, SessionStatus::Starting);
        let left = vec![(row, vec![wrong_sid_inv], false, false)];
        let mut preserved = HashSet::new();
        let mut reasons = HashMap::new();
        let mut preserved_sessions = HashMap::new();
        finish_startup_checks_with_boot(
            &home,
            &socket,
            &left,
            &HashSet::from([wrong_sid_inv]),
            Some(current_boot),
            false,
            &mut preserved,
            &mut reasons,
            &mut preserved_sessions,
        );
        assert!(
            preserved.contains(&wrong_sid_inv),
            "record whose session_id disagrees with the active session must fail closed"
        );

        // #1633: Case 6 - Explicit operator exit path (confirm_invocation_clear + confirm_session_clear used by try_recover_preserved_session) clears when no live process exists.
        assert_eq!(
            confirm_invocation_clear(home.clone(), socket.clone(), current_inv).await,
            Ok(0)
        );
        assert_eq!(
            confirm_session_clear(home.clone(), socket.clone(), sid).await,
            Ok(0)
        );

        // #1633: Direct truth-table verification for boot_uuid_changed.
        assert!(!boot_uuid_changed(
            Some(old_boot),
            Some(current_boot),
            false
        ));
        assert!(boot_uuid_changed(Some(old_boot), Some(current_boot), true));
        assert!(!boot_uuid_changed(
            Some(current_boot),
            Some(current_boot),
            true
        ));
        assert!(!boot_uuid_changed(
            Some(current_boot),
            Some(current_boot),
            false
        ));
        assert!(!boot_uuid_changed(None, Some(current_boot), false));
        assert!(boot_uuid_changed(None, Some(current_boot), true));
        assert!(!boot_uuid_changed(Some(old_boot), None, true));
        assert!(!boot_uuid_changed(Some(old_boot), Some(Uuid::nil()), true));

        // #1633: Case 7 - Same boot with a stale <home>/turns boot marker and store_boot_changed == false must leave active invocations PRESERVED.
        let prior_old_boot = dead_record(&socket, sid, prior_inv, Some(old_boot));
        write_record_atomic(&home, &prior_old_boot).expect("rewrite old boot uuid");
        let starting_row = test_session(sid, SessionStatus::Starting);
        let uninvoked_stale_sid = Uuid::new_v4();
        let uninvoked_stale = test_session(uninvoked_stale_sid, SessionStatus::Starting);
        let left = vec![
            (starting_row, vec![current_inv], false, false),
            (uninvoked_stale, Vec::new(), false, false),
        ];
        let mut preserved = HashSet::new();
        let mut reasons = HashMap::new();
        let mut preserved_sessions = HashMap::new();
        finish_startup_checks_with_boot(
            &home,
            &socket,
            &left,
            &candidates,
            Some(current_boot),
            false,
            &mut preserved,
            &mut reasons,
            &mut preserved_sessions,
        );
        assert!(
            preserved.contains(&current_inv),
            "stale <home>/turns boot marker must not override store_boot_changed == false"
        );
        assert!(
            preserved_sessions.contains_key(&uninvoked_stale_sid),
            "stale <home>/turns boot marker with store_boot_changed == false must keep uninvoked Starting row preserved"
        );

        // #1633: Case 8 - Only when BOTH store_boot_changed == true AND dir marker differs may missing records settle across a reboot.
        let starting_row = test_session(sid, SessionStatus::Starting);
        let left = vec![(starting_row, vec![current_inv], false, false)];
        let mut preserved = HashSet::new();
        let mut reasons = HashMap::new();
        let mut preserved_sessions = HashMap::new();
        finish_startup_checks_with_boot(
            &home,
            &socket,
            &left,
            &candidates,
            Some(current_boot),
            true,
            &mut preserved,
            &mut reasons,
            &mut preserved_sessions,
        );
        assert!(
            preserved.is_empty() && preserved_sessions.is_empty(),
            "provable OS boot change (store_boot_changed == true and stale dir marker) must allow settling missing records"
        );

        // #1633: Case 9 - refresh_boot_uuid updates <home>/turns/.macos-boot-uuid before any new turn can be admitted, preventing later same-boot restarts from clearing missing records.
        refresh_boot_uuid(&home, Some(current_boot)).expect("refresh boot uuid");
        let dirfd = open_verified_turns_dir(&home, false)
            .expect("open turns dir")
            .expect("turns dir exists");
        assert_eq!(read_boot_uuid_at(dirfd.as_fd()), Some(current_boot));
        let starting_row = test_session(sid, SessionStatus::Starting);
        let left = vec![(starting_row, vec![current_inv], false, false)];
        let mut preserved = HashSet::new();
        let mut reasons = HashMap::new();
        let mut preserved_sessions = HashMap::new();
        finish_startup_checks_with_boot(
            &home,
            &socket,
            &left,
            &candidates,
            Some(current_boot),
            true,
            &mut preserved,
            &mut reasons,
            &mut preserved_sessions,
        );
        assert!(
            preserved.contains(&current_inv),
            "refreshed current-boot marker must preserve missing invocation even if store_boot_changed is true"
        );

        // #1633: refresh_boot_uuid creates 0700 <home>/turns on a fresh home and refuses symlinks.
        let fresh_home = base.path().join("fresh-refresh-home");
        std::fs::create_dir_all(&fresh_home).expect("fresh home");
        refresh_boot_uuid(&fresh_home, Some(current_boot)).expect("refresh on fresh home");
        let fresh_meta =
            std::fs::symlink_metadata(fresh_home.join(TURNS_DIR_NAME)).expect("fresh turns meta");
        assert_eq!(fresh_meta.mode() & 0o7777, 0o700);
        let fresh_fd = open_verified_turns_dir(&fresh_home, false)
            .expect("open fresh turns")
            .expect("fresh turns exists");
        assert_eq!(read_boot_uuid_at(fresh_fd.as_fd()), Some(current_boot));

        let bad_home = base.path().join("bad-refresh-home");
        std::fs::create_dir_all(&bad_home).expect("bad home");
        symlink(
            fresh_home.join(TURNS_DIR_NAME),
            bad_home.join(TURNS_DIR_NAME),
        )
        .expect("symlink turns");
        assert!(
            refresh_boot_uuid(&bad_home, Some(current_boot)).is_err(),
            "refresh_boot_uuid must refuse a symlinked <home>/turns"
        );
    }

    // #1633: Item 3 regression proving recycled-leader shortcut requires record.pid == record.pgid and newer start_time, and EPERM never clears without positive proof.
    #[test]
    fn pgid_clear_enforces_leader_match_and_eperm_positive_proof_1633() {
        let socket = PathBuf::from("/private/tmp/seedd-t-m8b-3/seed.sock");
        let domain = StartupProcessDomain::for_socket(&socket);

        // #1633: Case 1 - Real non-leader provider whose group leader is still alive with a different start_time must fail closed.
        let mut leader = GroupChildGuard::spawn_sleep();
        let leader_snap = libproc_macos::process_snapshot(leader.pgid).expect("leader snapshot");
        assert_eq!(leader_snap.pgid, leader.pgid);
        let non_leader_record = MacosProviderRecord {
            version: RECORD_VERSION,
            session_id: Uuid::new_v4(),
            invocation_id: Uuid::new_v4(),
            ownership_namespace: identity::process_ownership_namespace_for_socket(&socket),
            boot_session_uuid: rsid_core::os_boot::macos_boot_session_uuid(),
            pid: 99_999_992,
            pgid: leader.pgid,
            started_micros: leader_snap.started_micros.saturating_add(10),
            exec_path: Some("/bin/sh".to_string()),
            argv: vec!["/bin/sh".to_string(), "/nonexistent/claude".to_string()],
        };
        let err = check_pgid_clear_with(
            &non_leader_record,
            Duration::from_millis(20),
            Duration::from_millis(5),
            probe_pgid_live,
            probe_leader_live,
            |s| find_surviving_same_uid_provider_child(&non_leader_record, &domain, s),
            || find_live_pgid_survivor(&non_leader_record),
        )
        .expect_err("non-leader provider must fail closed while its process group survives");
        assert!(err.contains("could not be confirmed stopped"), "{err}");

        // #1633: Even with a newer leader start_time, non-leader record must never use the recycled-leader shortcut.
        let decision = evaluate_pgid_clear(
            &non_leader_record,
            &mut |_| PgidProbe::AliveSameUid,
            &mut |_| LeaderProbe::SameUid {
                pgid: non_leader_record.pgid,
                started_micros: non_leader_record.started_micros + 500,
            },
            &mut |_| Ok(None),
            &mut || Ok(Some(leader.pgid)),
        )
        .expect("evaluate non-leader");
        assert!(
            matches!(decision, PgidDecision::StillLive(_)),
            "non-leader must not take recycled-leader shortcut: {decision:?}"
        );

        // #1633: Once the live group actually exits (ESRCH), non-leader clears positively.
        leader.kill_and_reap();
        check_pgid_clear(&non_leader_record, &domain)
            .expect("non-leader should clear once killpg returns ESRCH");

        // #1633: Case 2 - EPERM probes must never clear without positive recycled-leader proof.
        let leader_record = MacosProviderRecord {
            pid: 4242,
            pgid: 4242,
            started_micros: 10_000,
            ..non_leader_record.clone()
        };

        // #1633: EPERM on non-leader -> StillLive even if same-UID scan finds nothing.
        let res = evaluate_pgid_clear(
            &non_leader_record,
            &mut |_| PgidProbe::Eperm,
            &mut |_| LeaderProbe::OtherUid {
                started_micros: non_leader_record.started_micros + 500,
            },
            &mut |_| Ok(None),
            &mut || Ok(None),
        )
        .expect("eperm non-leader");
        assert!(matches!(res, PgidDecision::StillLive(_)), "{res:?}");

        // #1633: EPERM on leader when leader is gone / unproven / not newer -> StillLive.
        for bad_leader in [
            LeaderProbe::Gone,
            LeaderProbe::Zombie,
            LeaderProbe::Unproven(libc::EIO),
            LeaderProbe::OtherUid {
                started_micros: 10_000,
            },
            LeaderProbe::OtherUid {
                started_micros: 9_999,
            },
        ] {
            let res = evaluate_pgid_clear(
                &leader_record,
                &mut |_| PgidProbe::Eperm,
                &mut |_| bad_leader,
                &mut |_| Ok(None),
                &mut || Ok(None),
            )
            .expect("eperm without newer recycled leader");
            assert!(
                matches!(res, PgidDecision::StillLive(_)),
                "expected StillLive for {bad_leader:?}, got {res:?}"
            );
        }

        // #1633: EPERM on leader recycled to newer start_time, BUT with a surviving same-UID provider child -> StillLive.
        let res = evaluate_pgid_clear(
            &leader_record,
            &mut |_| PgidProbe::Eperm,
            &mut |_| LeaderProbe::OtherUid {
                started_micros: 10_500,
            },
            &mut |_| Ok(Some(7777)),
            &mut || Ok(None),
        )
        .expect("eperm with surviving child");
        assert!(matches!(res, PgidDecision::StillLive(_)), "{res:?}");

        // #1633: EPERM on leader recycled to newer start_time AND zero surviving same-UID children -> Clear.
        let res = evaluate_pgid_clear(
            &leader_record,
            &mut |_| PgidProbe::Eperm,
            &mut |_| LeaderProbe::OtherUid {
                started_micros: 10_500,
            },
            &mut |_| Ok(None),
            &mut || Ok(None),
        )
        .expect("eperm with positive recycled-leader proof");
        assert_eq!(res, PgidDecision::Clear);

        // #1633: ESRCH always clears positively.
        let res = evaluate_pgid_clear(
            &non_leader_record,
            &mut |_| PgidProbe::Gone,
            &mut |_| LeaderProbe::Gone,
            &mut |_| Ok(Some(7777)),
            &mut || Ok(Some(8888)),
        )
        .expect("esrch clear");
        assert_eq!(res, PgidDecision::Clear);

        // #1633: Real live scan after recycled leader detects a surviving stand-in script in pgid and ignores an unrelated /bin/sleep decoy.
        let base = tempfile::Builder::new()
            .prefix("seedd-t-m8b-3-")
            .tempdir_in("/private/tmp")
            .expect("tempdir");
        let stand_in = base.path().join("stand-in-provider.sh");
        std::fs::write(&stand_in, "#!/bin/sh\nsleep 60\n").expect("write stand-in script");
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stand-in script");
        let mut cmd = std::process::Command::new(&stand_in);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: setpgid(0, 0) is async-signal-safe and isolates the helper in its own process group.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn stand-in helper");
        let stand_in_pid = i32::try_from(child.id()).expect("pid fits i32");
        let mut stand_in_guard = GroupChildGuard {
            child: Some(child),
            pgid: stand_in_pid,
        };
        let stand_in_snap = libproc_macos::process_snapshot(stand_in_pid).expect("stand-in snap");
        let matching_record = MacosProviderRecord {
            pid: stand_in_pid,
            pgid: stand_in_pid,
            started_micros: stand_in_snap.started_micros.saturating_sub(1),
            exec_path: Some("/bin/sh".to_string()),
            argv: vec!["/bin/sh".to_string(), stand_in.display().to_string()],
            ..leader_record.clone()
        };
        assert_eq!(
            find_surviving_same_uid_provider_child(
                &matching_record,
                &domain,
                stand_in_snap.started_micros,
            )
            .expect("scan live stand-in"),
            Some(stand_in_pid),
            "surviving same-UID stand-in matching record argv must block recycled-leader clearance"
        );
        stand_in_guard.kill_and_reap();

        let mut decoy = GroupChildGuard::spawn_sleep();
        let decoy_snap = libproc_macos::process_snapshot(decoy.pgid).expect("decoy snap");
        let recycled_to_decoy = MacosProviderRecord {
            pid: decoy.pgid,
            pgid: decoy.pgid,
            started_micros: decoy_snap.started_micros.saturating_sub(1),
            exec_path: Some("/bin/sh".to_string()),
            argv: vec!["/bin/sh".to_string(), stand_in.display().to_string()],
            ..leader_record
        };
        assert_eq!(
            find_surviving_same_uid_provider_child(
                &recycled_to_decoy,
                &domain,
                decoy_snap.started_micros,
            )
            .expect("scan decoy"),
            None,
            "unrelated /bin/sleep decoy must not be mistaken for a surviving provider child"
        );
        decoy.kill_and_reap();
    }

    // #1633: Item 4 regression proving <home>/turns refuses symlinks, non-dirs, non-0700 modes, foreign owners, and symlinked record files across write/scan/prune.
    #[tokio::test]
    async fn turns_dir_hardening_refuses_symlink_bad_mode_nondir_and_foreign_uid_1633() {
        let base = tempfile::Builder::new()
            .prefix("seedd-t-m8b-4-")
            .tempdir_in("/private/tmp")
            .expect("tempdir");
        let sid = Uuid::new_v4();
        let inv = Uuid::new_v4();
        let boot = Uuid::new_v4();

        // #1633: Foreign UID check on validate_turns_dir_attrs.
        let my_uid = nix::unistd::geteuid().as_raw();
        let foreign_uid = my_uid.wrapping_add(1);
        assert!(
            validate_turns_dir_attrs(
                Path::new("/tmp/turns"),
                true,
                false,
                foreign_uid,
                0o700,
                my_uid
            )
            .is_err(),
            "foreign-owned <home>/turns must be refused"
        );
        assert!(
            validate_turns_dir_attrs(Path::new("/tmp/turns"), true, false, my_uid, 0o755, my_uid)
                .is_err(),
            "mode 0755 <home>/turns must be refused"
        );
        assert!(
            validate_turns_dir_attrs(Path::new("/tmp/turns"), true, true, my_uid, 0o700, my_uid)
                .is_err(),
            "symlinked <home>/turns must be refused"
        );
        assert!(
            validate_turns_dir_attrs(Path::new("/tmp/turns"), false, false, my_uid, 0o700, my_uid)
                .is_err(),
            "non-dir <home>/turns must be refused"
        );

        // #1633: Symlinked <home>/turns pointing to a real 0700 dir with a planted dead record.
        let sym_home = base.path().join("sym-home");
        let sym_socket = sym_home.join("seed.sock");
        let target = base.path().join("real-target");
        std::fs::create_dir_all(&sym_home).expect("sym_home");
        std::fs::create_dir_all(&target).expect("target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))
            .expect("chmod target");
        let dead = dead_record(&sym_socket, sid, inv, Some(boot));
        let planted_in_target = target.join(record_filename(inv));
        std::fs::write(
            &planted_in_target,
            serde_json::to_vec(&dead).expect("serialize"),
        )
        .expect("plant record in target");
        symlink(&target, sym_home.join(TURNS_DIR_NAME)).expect("symlink turns");

        assert!(write_record_atomic(&sym_home, &dead).is_err());
        assert!(
            confirm_invocation_clear(sym_home.clone(), sym_socket.clone(), inv)
                .await
                .is_err()
        );
        assert!(
            confirm_session_clear(sym_home.clone(), sym_socket.clone(), sid)
                .await
                .is_err()
        );
        prune_session_records(&sym_home, &sym_socket, sid, Uuid::new_v4());
        assert!(
            planted_in_target.exists(),
            "prune_session_records must never unlink through a symlinked <home>/turns"
        );
        let row = test_session(sid, SessionStatus::Starting);
        let left = vec![(row, vec![inv], false, false)];
        let mut preserved = HashSet::new();
        let mut reasons = HashMap::new();
        let mut preserved_sessions = HashMap::new();
        finish_startup_checks_with_boot(
            &sym_home,
            &sym_socket,
            &left,
            &HashSet::from([inv]),
            Some(boot),
            false,
            &mut preserved,
            &mut reasons,
            &mut preserved_sessions,
        );
        assert!(
            preserved.contains(&inv),
            "startup checks must preserve active invocations when <home>/turns is a symlink"
        );

        // #1633: Non-0700 real directory at <home>/turns.
        let perm_home = base.path().join("perm-home");
        let perm_socket = perm_home.join("seed.sock");
        let perm_turns = perm_home.join(TURNS_DIR_NAME);
        std::fs::create_dir_all(&perm_turns).expect("perm_turns");
        std::fs::set_permissions(&perm_turns, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 0755");
        let perm_dead = dead_record(&perm_socket, sid, inv, Some(boot));
        let planted_perm = perm_turns.join(record_filename(inv));
        std::fs::write(
            &planted_perm,
            serde_json::to_vec(&perm_dead).expect("serialize"),
        )
        .expect("plant perm record");
        assert!(write_record_atomic(&perm_home, &perm_dead).is_err());
        assert!(
            confirm_invocation_clear(perm_home.clone(), perm_socket.clone(), inv)
                .await
                .is_err()
        );
        assert!(
            confirm_session_clear(perm_home.clone(), perm_socket.clone(), sid)
                .await
                .is_err()
        );
        prune_session_records(&perm_home, &perm_socket, sid, Uuid::new_v4());
        assert!(
            planted_perm.exists(),
            "prune_session_records must refuse a non-0700 <home>/turns"
        );

        // #1633: Valid 0700 real directory works end-to-end and refuses symlinked record files inside it.
        let ok_home = base.path().join("ok-home");
        let ok_socket = ok_home.join("seed.sock");
        std::fs::create_dir_all(&ok_home).expect("ok_home");
        let ok_dead = dead_record(&ok_socket, sid, inv, Some(boot));
        write_record_atomic(&ok_home, &ok_dead).expect("write valid record");
        let ok_turns_meta = std::fs::symlink_metadata(ok_home.join(TURNS_DIR_NAME)).expect("meta");
        assert_eq!(ok_turns_meta.mode() & 0o7777, 0o700);
        let ok_file_meta =
            std::fs::symlink_metadata(ok_home.join(TURNS_DIR_NAME).join(record_filename(inv)))
                .expect("record meta");
        assert_eq!(ok_file_meta.mode() & 0o7777, 0o600);
        assert_eq!(
            confirm_invocation_clear(ok_home.clone(), ok_socket.clone(), inv).await,
            Ok(0)
        );
        assert_eq!(
            confirm_session_clear(ok_home.clone(), ok_socket.clone(), sid).await,
            Ok(0)
        );

        // #1633: Symlinked record file inside a valid 0700 <home>/turns is refused by openat(O_NOFOLLOW).
        let link_inv = Uuid::new_v4();
        symlink(
            &planted_in_target,
            ok_home.join(TURNS_DIR_NAME).join(record_filename(link_inv)),
        )
        .expect("symlink record file");
        assert!(
            confirm_invocation_clear(ok_home.clone(), ok_socket.clone(), link_inv)
                .await
                .is_err()
        );
        assert!(
            confirm_session_clear(ok_home.clone(), ok_socket.clone(), sid)
                .await
                .is_err()
        );
        std::fs::remove_file(ok_home.join(TURNS_DIR_NAME).join(record_filename(link_inv)))
            .expect("remove symlink record");

        // #1633: Prune unlinks the dead record inside the valid 0700 dir.
        prune_session_records(&ok_home, &ok_socket, sid, Uuid::new_v4());
        assert!(
            !ok_home
                .join(TURNS_DIR_NAME)
                .join(record_filename(inv))
                .exists(),
            "prune_session_records should unlink dead record via unlinkat"
        );
    }
}
