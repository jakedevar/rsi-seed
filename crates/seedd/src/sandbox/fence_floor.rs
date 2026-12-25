// #1624: runtime host fence-floor capability judgment, shared by seedd and direct unit tests without applying a profile.

use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::worker_fs_isolation::{
    REASON_UNSUPPORTED, WorkerFsIsolationMode, WorkerIsolationStatus,
};
use rsid_core::error::{DaemonError, Result};
use serde_json::json;

const UNIX_CONNECT_ABI: i64 = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RuntimeSandboxStatus {
    pub mode: WorkerFsIsolationMode,
    pub landlock_abi: Option<i64>,
    pub seatbelt_supported: bool,
    pub seatbelt_already_confined: bool,
    pub seatbelt_available: bool,
}

impl RuntimeSandboxStatus {
    #[must_use]
    pub(crate) fn from_worker_status(status: &WorkerIsolationStatus) -> Self {
        #[cfg(target_os = "macos")]
        let (seatbelt_supported, seatbelt_already_confined, seatbelt_available) = {
            let already_confined = rsi_worker_fence::seatbelt::already_confined();
            let available = !already_confined
                && rsi_worker_fence::seatbelt::available()
                && std::path::Path::new("/usr/bin/sandbox-exec").is_file();
            (true, already_confined, available)
        };
        #[cfg(not(target_os = "macos"))]
        let (seatbelt_supported, seatbelt_already_confined, seatbelt_available) =
            (false, false, false);
        Self {
            mode: status.mode,
            landlock_abi: status.landlock_abi,
            seatbelt_supported,
            seatbelt_already_confined,
            seatbelt_available,
        }
    }
}

fn unsupported(detail: impl Into<String>) -> DaemonError {
    let detail = detail.into();
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{REASON_UNSUPPORTED}: {detail}"),
        data: json!({ "code": REASON_UNSUPPORTED, "detail": detail }),
    }
}

// #1624: recognize unconfined macOS Seatbelt as an enforcing worker fence while failing closed when already confined or unavailable.
pub(crate) fn fence_floor(status: RuntimeSandboxStatus) -> Result<()> {
    if status.mode != WorkerFsIsolationMode::Enforce {
        return Ok(());
    }
    if status.seatbelt_supported {
        if status.seatbelt_already_confined {
            return Err(unsupported(
                "worker_fs_isolation is enforce on macOS and this process already runs under a Seatbelt profile; macOS forbids nested Seatbelt profiles",
            ));
        }
        if !status.seatbelt_available {
            return Err(unsupported(
                "worker_fs_isolation is enforce on macOS and Seatbelt is unavailable on this host",
            ));
        }
        return Ok(());
    }
    if status
        .landlock_abi
        .is_some_and(|abi| abi >= UNIX_CONNECT_ABI)
    {
        return Ok(());
    }
    Err(unsupported(format!(
        "worker_fs_isolation is enforce and this kernel's Landlock ABI is {}; this daemon fences only from ABI {UNIX_CONNECT_ABI}, where a fenced worker cannot reach the user bus",
        status
            .landlock_abi
            .map_or_else(|| "unavailable".to_string(), |abi| abi.to_string())
    )))
}
