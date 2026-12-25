//! #9190: per-hold kernel cost of the thread holding the Store lock, taken at acquire and read only on a long hold.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Counters {
    major_faults: u64,
    blocks_read: u64,
    cpu_us: u64,
    run_delay_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct ThreadMark {
    thread: u64,
    counters: Option<Counters>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldUsage {
    SameThread {
        major_faults: u64,
        blocks_read: u64,
        cpu_ms: u64,
        run_delay_ms: Option<u64>,
    },
    OtherThread,
    Unavailable,
}

impl HoldUsage {
    pub fn name(self) -> &'static str {
        match self {
            Self::SameThread { .. } => "same_thread",
            Self::OtherThread => "released_on_other_thread",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn major_faults(self) -> Option<u64> {
        match self {
            Self::SameThread { major_faults, .. } => Some(major_faults),
            _ => None,
        }
    }

    pub fn blocks_read(self) -> Option<u64> {
        match self {
            Self::SameThread { blocks_read, .. } => Some(blocks_read),
            _ => None,
        }
    }

    pub fn cpu_ms(self) -> Option<u64> {
        match self {
            Self::SameThread { cpu_ms, .. } => Some(cpu_ms),
            _ => None,
        }
    }

    pub fn run_delay_ms(self) -> Option<u64> {
        match self {
            Self::SameThread { run_delay_ms, .. } => run_delay_ms,
            _ => None,
        }
    }
}

fn current_thread() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static TOKEN: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    TOKEN.try_with(|token| *token).unwrap_or(0)
}

impl ThreadMark {
    pub fn now() -> Self {
        Self {
            thread: current_thread(),
            counters: read_counters(),
        }
    }

    pub fn usage_since(&self) -> HoldUsage {
        let thread = current_thread();
        if self.thread == 0 || thread == 0 || thread != self.thread {
            return HoldUsage::OtherThread;
        }
        let (Some(start), Some(end)) = (self.counters, read_counters()) else {
            return HoldUsage::Unavailable;
        };
        HoldUsage::SameThread {
            major_faults: end.major_faults.saturating_sub(start.major_faults),
            blocks_read: end.blocks_read.saturating_sub(start.blocks_read),
            cpu_ms: end.cpu_us.saturating_sub(start.cpu_us) / 1_000,
            run_delay_ms: end
                .run_delay_ns
                .zip(start.run_delay_ns)
                .map(|(end, start)| end.saturating_sub(start) / 1_000_000),
        }
    }
}

#[cfg(target_os = "linux")]
fn read_counters() -> Option<Counters> {
    use nix::sys::resource::{UsageWho, getrusage};
    use nix::sys::time::TimeValLike;
    let usage = getrusage(UsageWho::RUSAGE_THREAD).ok()?;
    let cpu_us = usage.user_time().num_microseconds() + usage.system_time().num_microseconds();
    Some(Counters {
        major_faults: u64::try_from(usage.major_page_faults()).unwrap_or(0),
        blocks_read: u64::try_from(usage.block_reads()).unwrap_or(0),
        cpu_us: u64::try_from(cpu_us).unwrap_or(0),
        run_delay_ns: run_delay_ns(),
    })
}

#[cfg(not(target_os = "linux"))]
fn read_counters() -> Option<Counters> {
    None
}

#[cfg(target_os = "linux")]
fn run_delay_ns() -> Option<u64> {
    use std::cell::RefCell;
    use std::fs::File;
    use std::os::unix::fs::FileExt;
    thread_local! {
        static SCHEDSTAT: RefCell<Option<Option<File>>> = const { RefCell::new(None) };
    }
    SCHEDSTAT
        .try_with(|slot| {
            let mut slot = slot.borrow_mut();
            let file = slot
                .get_or_insert_with(|| File::open("/proc/thread-self/schedstat").ok())
                .as_ref()?;
            let mut buf = [0u8; 96];
            let read = file.read_at(&mut buf, 0).ok()?;
            parse_run_delay_ns(&buf[..read])
        })
        .ok()
        .flatten()
}

#[cfg(target_os = "linux")]
fn parse_run_delay_ns(line: &[u8]) -> Option<u64> {
    std::str::from_utf8(line)
        .ok()?
        .split_ascii_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn schedstat_second_field_is_the_run_queue_delay() {
        assert_eq!(
            parse_run_delay_ns(b"123456789 7000000 42\n"),
            Some(7_000_000)
        );
        assert_eq!(parse_run_delay_ns(b"1\n"), None);
        assert_eq!(parse_run_delay_ns(b""), None);
    }

    #[test]
    fn a_release_on_the_taking_thread_carries_numbers_when_the_platform_has_them() {
        let mark = ThreadMark::now();
        let usage = mark.usage_since();
        if cfg!(target_os = "linux") {
            assert!(matches!(usage, HoldUsage::SameThread { .. }), "{usage:?}");
        } else {
            assert_eq!(usage, HoldUsage::Unavailable);
        }
    }

    #[test]
    fn a_release_on_another_thread_says_so_and_carries_no_numbers() {
        let mark = ThreadMark::now();
        let usage = std::thread::spawn(move || mark.usage_since())
            .join()
            .unwrap();
        assert_eq!(usage, HoldUsage::OtherThread);
        assert_eq!(usage.name(), "released_on_other_thread");
        assert_eq!(usage.major_faults(), None);
        assert_eq!(usage.blocks_read(), None);
        assert_eq!(usage.cpu_ms(), None);
        assert_eq!(usage.run_delay_ms(), None);
    }
}
