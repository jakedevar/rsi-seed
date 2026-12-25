//! Process-enumeration primitives shared by sessions and launchd jobs (#1021 C1).

/// Why the process table could not prove "no owned children" (#3378). Every
/// variant is an *unknown*, never an empty table: the result boundary treats it
/// as "cannot finalize" so a worker with a live child is not abandoned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeUnknown {
    /// The process list itself could not be read (`/proc` unreadable,
    /// `proc_listallpids` failed or stayed saturated).
    EnumerationFailed,
    /// The list was read but at least one candidate row was unreadable or
    /// malformed, so that process could be an owned child.
    RowUnreadable,
    /// The platform has no process-table reader (constructed only where
    /// `process_table` has no Linux or macOS implementation).
    #[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
    Unsupported,
    /// The blocking probe task did not complete.
    ProbeTaskFailed,
}

impl ProbeUnknown {
    pub fn code(self) -> &'static str {
        match self {
            Self::EnumerationFailed => "process_table_enumeration_failed",
            Self::RowUnreadable => "process_table_row_unreadable",
            Self::Unsupported => "process_table_unsupported",
            Self::ProbeTaskFailed => "process_probe_task_failed",
        }
    }
}

/// Spare slots over the pid-count estimate, for processes started between the
/// estimate and the listing.
#[cfg(any(target_os = "macos", test, feature = "test-seam"))]
const PID_LIST_HEADROOM: usize = 64;

/// Listings tried, each with twice the buffer of the last, before a still-full
/// buffer is an enumeration failure.
#[cfg(any(target_os = "macos", test, feature = "test-seam"))]
pub const PID_LIST_ATTEMPTS: usize = 4;

/// Every pid `list` reports. `list` fills the buffer it is given and returns
/// how many entries it wrote (`None` when the call failed). A count that fills
/// the buffer may have dropped pids, so the listing reruns with a doubled
/// buffer; still full after `PID_LIST_ATTEMPTS`, or a failed call, is
/// `EnumerationFailed`, never a partial list read as complete (hub #3398).
#[cfg(any(target_os = "macos", test, feature = "test-seam"))]
pub fn list_all_pids_with(
    estimate: usize,
    mut list: impl FnMut(&mut [i32]) -> Option<usize>,
) -> Result<Vec<i32>, ProbeUnknown> {
    let mut capacity = estimate.saturating_add(PID_LIST_HEADROOM);
    for _ in 0..PID_LIST_ATTEMPTS {
        let mut pids = vec![0; capacity];
        let count = list(&mut pids).ok_or(ProbeUnknown::EnumerationFailed)?;
        if count < pids.len() {
            pids.truncate(count);
            return Ok(pids);
        }
        capacity = capacity.saturating_mul(2);
    }
    Err(ProbeUnknown::EnumerationFailed)
}

/// `struct proc_bsdshortinfo` from `<sys/proc_info.h>` (libc does not bind
/// it). The kernel fills every field; the walk reads pid, ppid, status and
/// comm.
#[cfg(any(target_os = "macos", test, feature = "test-seam"))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)]
pub struct ProcBsdShortInfo {
    pub pbsi_pid: u32,
    pub pbsi_ppid: u32,
    pub pbsi_pgid: u32,
    pub pbsi_status: u32,
    pub pbsi_comm: [u8; 16],
    pub pbsi_flags: u32,
    pub pbsi_uid: u32,
    pub pbsi_gid: u32,
    pub pbsi_ruid: u32,
    pub pbsi_rgid: u32,
    pub pbsi_svuid: u32,
    pub pbsi_svgid: u32,
    pub pbsi_rfu: u32,
}

#[cfg(any(target_os = "macos", test, feature = "test-seam"))]
const _: () = assert!(std::mem::size_of::<ProcBsdShortInfo>() == 64);

/// `proc_pidinfo(PROC_PIDT_SHORTBSDINFO)` for `pid`; a short read is an error
/// with no OS code.
#[cfg(target_os = "macos")]
pub fn read_bsd_short_info(pid: nix::libc::c_int) -> std::io::Result<ProcBsdShortInfo> {
    use nix::libc;
    /// `PROC_PIDT_SHORTBSDINFO` from `<sys/proc_info.h>`.
    const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;
    let mut info = ProcBsdShortInfo::default();
    let size = libc::c_int::try_from(std::mem::size_of::<ProcBsdShortInfo>())
        .map_err(std::io::Error::other)?;
    // SAFETY: `info` is a properly sized and aligned `proc_bsdshortinfo` that
    // outlives the call; proc_pidinfo writes at most `size` bytes into it.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDT_SHORTBSDINFO,
            0,
            (&mut info as *mut ProcBsdShortInfo).cast(),
            size,
        )
    };
    if written == size {
        Ok(info)
    } else if written <= 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Err(std::io::Error::other("short proc_bsdshortinfo read"))
    }
}
