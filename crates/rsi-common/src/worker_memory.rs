//! Fresh-install limits for the aggregate systemd worker slice.

pub const MEMORY_MIN_MIB: u64 = 256;
pub const MEMORY_MAX_MIB: u64 = 1024 * 1024;
pub const FALLBACK_HIGH_MIB: u64 = 6 * 1024;
pub const FALLBACK_MAX_MIB: u64 = 8 * 1024;
// #9632: maximum valid cgroup v2 cpu.weight for the aggregate worker slice.
pub const MAX_CPU_WEIGHT: u64 = 10_000;

/// Derive valid aggregate slice limits from Linux MemTotal, expressed in KiB.
pub fn limits_from_mem_total_kib(mem_total_kib: u64) -> (u64, u64) {
    let total_mib = mem_total_kib / 1024;
    let high = (total_mib.saturating_mul(55) / 100).clamp(MEMORY_MIN_MIB, MEMORY_MAX_MIB - 1);
    let max = (total_mib.saturating_mul(70) / 100)
        .clamp(MEMORY_MIN_MIB, MEMORY_MAX_MIB)
        .max(high + 1);
    (high, max)
}

/// Read host memory once for a new default; retain bounded limits if unavailable.
pub fn default_limits_mib() -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
            if let Some(total_kib) = meminfo.lines().find_map(|line| {
                line.strip_prefix("MemTotal:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            }) {
                return limits_from_mem_total_kib(total_kib);
            }
        }
    }
    (FALLBACK_HIGH_MIB, FALLBACK_MAX_MIB)
}

// #9632: validate aggregate worker-slice limits and compute the four expected cgroup v2 files and values.
pub fn expected_worker_slice_files(
    high_mib: u64,
    max_mib: u64,
    swap_max_mib: u64,
    cpu_weight: u64,
) -> Result<[(&'static str, u64); 4], &'static str> {
    const MIB: u64 = 1024 * 1024;
    if !(MEMORY_MIN_MIB..=MEMORY_MAX_MIB).contains(&high_mib)
        || !(MEMORY_MIN_MIB..=MEMORY_MAX_MIB).contains(&max_mib)
        || high_mib >= max_mib
        || swap_max_mib > MEMORY_MAX_MIB
        || !(1..=MAX_CPU_WEIGHT).contains(&cpu_weight)
    {
        return Err("worker scope memory limits are invalid");
    }
    Ok([
        ("memory.high", high_mib * MIB),
        ("memory.max", max_mib * MIB),
        ("memory.swap.max", swap_max_mib * MIB),
        ("cpu.weight", cpu_weight),
    ])
}

// #9632: resolve this user's systemd manager cgroup directory from a /proc/self/cgroup reading.
pub fn user_manager_cgroup_root(
    cgroup: &str,
    uid: u32,
) -> Result<std::path::PathBuf, &'static str> {
    let own = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or("cgroup v2 placement is required")?;
    let components: Vec<&str> = own
        .split('/')
        .filter(|component| !component.is_empty())
        .collect();
    let manager = format!("user@{uid}.service");
    let Some(index) = components
        .iter()
        .position(|component| *component == manager)
    else {
        return Err("daemon is not in the expected systemd user manager cgroup");
    };
    if components.first() != Some(&"user.slice") || index < 2 {
        return Err("daemon user manager cgroup is outside user.slice");
    }
    let mut path = std::path::PathBuf::from("/sys/fs/cgroup");
    for component in &components[..=index] {
        path.push(component);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn aggregate_limits_follow_host_memory_and_clamp() {
        assert_eq!(limits_from_mem_total_kib(16 * 1024 * 1024), (9011, 11468));
        assert_eq!(limits_from_mem_total_kib(0), (256, 257));
        assert_eq!(limits_from_mem_total_kib(u64::MAX), (1_048_575, 1_048_576));
    }

    #[test]
    fn expected_worker_slice_files_validates_bounds_and_computes_values() {
        assert_eq!(
            expected_worker_slice_files(512, 1024, 0, 50),
            Ok([
                ("memory.high", 536_870_912),
                ("memory.max", 1_073_741_824),
                ("memory.swap.max", 0),
                ("cpu.weight", 50),
            ])
        );
        assert_eq!(
            expected_worker_slice_files(MEMORY_MIN_MIB, MEMORY_MIN_MIB + 1, MEMORY_MAX_MIB, 1),
            Ok([
                ("memory.high", MEMORY_MIN_MIB * 1024 * 1024),
                ("memory.max", (MEMORY_MIN_MIB + 1) * 1024 * 1024),
                ("memory.swap.max", MEMORY_MAX_MIB * 1024 * 1024),
                ("cpu.weight", 1),
            ])
        );
        assert_eq!(
            expected_worker_slice_files(MEMORY_MAX_MIB - 1, MEMORY_MAX_MIB, 0, MAX_CPU_WEIGHT),
            Ok([
                ("memory.high", (MEMORY_MAX_MIB - 1) * 1024 * 1024),
                ("memory.max", MEMORY_MAX_MIB * 1024 * 1024),
                ("memory.swap.max", 0),
                ("cpu.weight", MAX_CPU_WEIGHT),
            ])
        );

        let err = Err("worker scope memory limits are invalid");
        assert_eq!(
            expected_worker_slice_files(MEMORY_MIN_MIB - 1, 1024, 0, 20),
            err
        );
        assert_eq!(
            expected_worker_slice_files(MEMORY_MAX_MIB + 1, MEMORY_MAX_MIB + 2, 0, 20),
            err
        );
        assert_eq!(
            expected_worker_slice_files(512, MEMORY_MIN_MIB - 1, 0, 20),
            err
        );
        assert_eq!(
            expected_worker_slice_files(512, MEMORY_MAX_MIB + 1, 0, 20),
            err
        );
        assert_eq!(expected_worker_slice_files(512, 512, 0, 20), err);
        assert_eq!(expected_worker_slice_files(1024, 512, 0, 20), err);
        assert_eq!(
            expected_worker_slice_files(512, 1024, MEMORY_MAX_MIB + 1, 20),
            err
        );
        assert_eq!(expected_worker_slice_files(512, 1024, 0, 0), err);
        assert_eq!(
            expected_worker_slice_files(512, 1024, 0, MAX_CPU_WEIGHT + 1),
            err
        );
    }

    #[test]
    fn user_manager_cgroup_root_parses_valid_and_rejects_malformed_cgroups() {
        let valid = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/seed-a.scope\n";
        assert_eq!(
            user_manager_cgroup_root(valid, 1000),
            Ok(PathBuf::from(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service"
            ))
        );
        let hybrid =
            "1:memory:/user.slice\n0::/user.slice/user-1000.slice/user@1000.service/init.scope\n";
        assert_eq!(
            user_manager_cgroup_root(hybrid, 1000),
            Ok(PathBuf::from(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service"
            ))
        );

        assert_eq!(
            user_manager_cgroup_root("1:memory:/user.slice\n", 1000),
            Err("cgroup v2 placement is required")
        );
        assert_eq!(
            user_manager_cgroup_root("", 1000),
            Err("cgroup v2 placement is required")
        );
        assert_eq!(
            user_manager_cgroup_root(valid, 1001),
            Err("daemon is not in the expected systemd user manager cgroup")
        );
        assert_eq!(
            user_manager_cgroup_root("0::/user.slice/user-1000.slice/init.scope\n", 1000),
            Err("daemon is not in the expected systemd user manager cgroup")
        );
        assert_eq!(
            user_manager_cgroup_root(
                "0::/system.slice/user-1000.slice/user@1000.service/init.scope\n",
                1000
            ),
            Err("daemon user manager cgroup is outside user.slice")
        );
        assert_eq!(
            user_manager_cgroup_root("0::/user.slice/user@1000.service/init.scope\n", 1000),
            Err("daemon user manager cgroup is outside user.slice")
        );
    }
}
