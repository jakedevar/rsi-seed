use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Origin of indexed content: memory files on disk or session transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MemorySource {
    /// Markdown files in ~/.flywheel/memory/
    Memory,
    /// Extracted text from session conversation events
    Sessions,
}

impl MemorySource {
    pub fn as_str(&self) -> &'static str {
        match self {
            MemorySource::Memory => "memory",
            MemorySource::Sessions => "sessions",
        }
    }
}

impl std::fmt::Display for MemorySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configuration for the memory subsystem.
/// Populated from environment variables and/or config file, with sane defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryConfig {
    /// Whether the memory system is enabled
    pub enabled: bool,
    /// Root directory for memory files (default: ~/.flywheel/memory/)
    pub memory_dir: PathBuf,
    /// Path to the memory SQLite database (default: ~/.flywheel/memory.sqlite)
    pub db_path: PathBuf,
    /// Which sources to index
    pub sources: Vec<MemorySource>,
    /// Embedding provider ("ollama", "openai", "auto", "none")
    pub embedding_provider: String,
    /// Embedding model name (provider-specific)
    pub embedding_model: String,
    /// Base URL for embedding API (Ollama: http://localhost:11434)
    pub embedding_url: Option<String>,
    /// API key for remote embedding providers
    pub embedding_api_key: Option<String>,
    /// Chunking settings
    pub chunk_tokens: u32,
    pub chunk_overlap: u32,
    /// Search settings
    pub max_results: u32,
    pub min_score: f64,
    /// Hybrid search weights
    pub vector_weight: f64,
    pub text_weight: f64,
    /// Candidate multiplier for hybrid search
    pub candidate_multiplier: u32,
    /// MMR re-ranking
    pub mmr_enabled: bool,
    pub mmr_lambda: f64,
    /// Temporal decay
    pub temporal_decay_enabled: bool,
    pub temporal_decay_half_life_days: u32,
    /// Sync settings
    pub sync_on_session_start: bool,
    pub sync_on_search: bool,
    pub watch_enabled: bool,
    pub watch_debounce_ms: u64,
    /// Embedding cache
    pub cache_enabled: bool,
    pub cache_max_entries: u32,
    /// Whether observation extraction is enabled on session completion.
    pub observation_extraction_enabled: bool,
    /// Maximum session text characters to send to the extraction LLM.
    pub observation_max_input_chars: usize,
    /// Minimum number of conversation events before extraction triggers.
    pub observation_min_events: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        use rsi_common::identity;
        let base = identity::home();
        Self {
            enabled: true,
            memory_dir: base.join("memory"),
            db_path: base.join("memory.sqlite"),
            sources: vec![MemorySource::Memory],
            embedding_provider: "auto".to_string(),
            embedding_model: "qwen3-embedding:0.6b".to_string(),
            embedding_url: None,
            embedding_api_key: None,
            chunk_tokens: 400,
            chunk_overlap: 80,
            max_results: 6,
            min_score: 0.35,
            vector_weight: 0.7,
            text_weight: 0.3,
            candidate_multiplier: 4,
            mmr_enabled: false,
            mmr_lambda: 0.7,
            temporal_decay_enabled: false,
            temporal_decay_half_life_days: 30,
            sync_on_session_start: true,
            sync_on_search: true,
            watch_enabled: true,
            watch_debounce_ms: 1500,
            cache_enabled: true,
            cache_max_entries: 10_000,
            observation_extraction_enabled: true,
            observation_max_input_chars: 16_000,
            observation_min_events: 4,
        }
    }
}

/// Default of the operator knob `topology_bulk_fanout_min_openrouter`: a
/// layer with this many same-kind session nodes must run on `OpenRouter`.
pub const DEFAULT_BULK_FANOUT_MIN_OPENROUTER: u32 = 4;

/// Knob range; `0` disables the fan-out rule.
pub const BULK_FANOUT_MIN_OPENROUTER_MAX: u32 = 64;

/// Default of the operator knob `governor_check_slots` (#2430).
pub const DEFAULT_GOVERNOR_CHECK_SLOTS: u32 = 2;

fn default_check_slots() -> u32 {
    DEFAULT_GOVERNOR_CHECK_SLOTS
}

/// Operator policy. Defaults equal the values cargo-slot shipped with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovernorPolicy {
    pub build_slots: u32,
    pub lander_slots: u32,
    /// Slots of the fast `cargo check` lane (#2430), a pool of its own.
    #[serde(default = "default_check_slots")]
    pub check_slots: u32,
    /// Maximum 1-minute load; `0` means 1.25 x logical cores.
    pub max_load: u32,
    pub min_free_disk_gb: u64,
    #[serde(default = "default_root_min_free_gb")]
    pub root_min_free_gb: u64,
    pub min_avail_mem_gb: u64,
    pub max_workers_slice_gb: u64,
}

impl GovernorPolicy {
    /// The values cargo-slot shipped with: a 32-core Linux hub.
    pub const LINUX_DEFAULT: Self = Self {
        build_slots: 4,
        lander_slots: 5,
        check_slots: DEFAULT_GOVERNOR_CHECK_SLOTS,
        max_load: 0,
        min_free_disk_gb: 30,
        root_min_free_gb: default_root_min_free_gb(),
        min_avail_mem_gb: 16,
        max_workers_slice_gb: 30,
    };

    /// A 16 GB, 12-core Mac Mini satellite (#2937). One rsid cargo unit
    /// (two rustc workers plus a link of the 120 MB binary) peaks around
    /// 4-6 GB, so two concurrent units already use most of the machine and a
    /// third swaps: 2 build slots, 1 lander and 1 check slot. Memory is
    /// "available" as vm_stat reports it (free + inactive + speculative
    /// pages, no purgeable double count), and a new unit needs 4 GB of it
    /// (the Linux 16 GB floor would hold every start on this machine). The
    /// load cap stays 1.25 x cores; there is no workers cgroup slice here.
    pub const MACOS_16GB_DEFAULT: Self = Self {
        build_slots: 2,
        lander_slots: 1,
        check_slots: 1,
        max_load: 0,
        min_free_disk_gb: 30,
        root_min_free_gb: default_root_min_free_gb(),
        min_avail_mem_gb: 4,
        max_workers_slice_gb: 30,
    };

    /// The default for the host this daemon runs on.
    #[must_use]
    pub const fn platform_default() -> Self {
        if cfg!(target_os = "macos") {
            Self::MACOS_16GB_DEFAULT
        } else {
            Self::LINUX_DEFAULT
        }
    }
}

const fn default_root_min_free_gb() -> u64 {
    80
}

impl Default for GovernorPolicy {
    fn default() -> Self {
        Self::platform_default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskFloorPolicy {
    split_root: Option<(u64, u64)>,
    build_min_gb: u64,
}

impl DiskFloorPolicy {
    pub fn new(
        root_min_gb: u64,
        build_min_gb: u64,
        root_id: Option<u64>,
        build_id: Option<u64>,
    ) -> Self {
        let split_root = root_id
            .zip(build_id)
            .filter(|(root, build)| root != build && *build != u64::MAX)
            .map(|(root, _)| (root, root_min_gb));
        Self {
            split_root,
            build_min_gb,
        }
    }

    pub fn floor_for(self, filesystem_id: Option<u64>) -> u64 {
        self.split_root
            .filter(|(root, _)| Some(*root) == filesystem_id)
            .map_or(self.build_min_gb, |(_, floor)| floor)
    }

    pub fn floor_for_path(self, path: &Path) -> u64 {
        self.floor_for(
            rsi_common::disk_filesystem::sample(path)
                .ok()
                .map(|disk| disk.filesystem_id),
        )
    }

    pub fn enabled(self) -> bool {
        self.build_min_gb != 0 || self.split_root.is_some_and(|(_, floor)| floor != 0)
    }
}

impl GovernorPolicy {
    pub fn path_disk_floors(&self) -> DiskFloorPolicy {
        let build = rsid_core::build_volume::root();
        let (root_id, build_id) = build.as_deref().map_or((None, None), |path| {
            let root = rsi_common::disk_filesystem::sample(Path::new("/")).ok();
            let build = rsi_common::disk_filesystem::sample_existing_directory(path).ok();
            (
                root.map(|disk| disk.filesystem_id),
                build.map(|disk| disk.filesystem_id),
            )
        });
        DiskFloorPolicy::new(
            self.root_min_free_gb,
            self.min_free_disk_gb,
            root_id,
            build_id,
        )
    }
}

// The live governor slot, memory and disk-floor settings, mirrored for
// daemon-side job admission (#2951, #4082), which has no
// RuntimeConfig at its call site (`agent_jobs::submit_with_hold`,
// `start_queued_jobs`). Same custody as `thermal_guard::set_ceiling_c`: the
// store publishes on every accepted write and on the startup apply.
static LIVE_BUILD_SLOTS: AtomicU32 = AtomicU32::new(GovernorPolicy::platform_default().build_slots);
static LIVE_MIN_AVAIL_MEM_GB: AtomicU64 =
    AtomicU64::new(GovernorPolicy::platform_default().min_avail_mem_gb);
static LIVE_MIN_FREE_DISK_GB: AtomicU64 =
    AtomicU64::new(GovernorPolicy::platform_default().min_free_disk_gb);
static LIVE_ROOT_MIN_FREE_GB: AtomicU64 = AtomicU64::new(default_root_min_free_gb());

impl GovernorPolicy {
    /// Publish the operator's slot, memory and disk admission settings for
    /// [`Self::live_job_gate`].
    pub fn publish_live_job_gate(&self) {
        LIVE_BUILD_SLOTS.store(self.build_slots, Ordering::Relaxed);
        LIVE_MIN_AVAIL_MEM_GB.store(self.min_avail_mem_gb, Ordering::Relaxed);
        LIVE_MIN_FREE_DISK_GB.store(self.min_free_disk_gb, Ordering::Relaxed);
        LIVE_ROOT_MIN_FREE_GB.store(self.root_min_free_gb, Ordering::Relaxed);
    }

    /// The platform default with the live slot, memory and disk settings
    /// consumed by daemon-side job admission applied.
    #[must_use]
    pub fn live_job_gate() -> Self {
        Self {
            build_slots: LIVE_BUILD_SLOTS.load(Ordering::Relaxed),
            min_avail_mem_gb: LIVE_MIN_AVAIL_MEM_GB.load(Ordering::Relaxed),
            min_free_disk_gb: LIVE_MIN_FREE_DISK_GB.load(Ordering::Relaxed),
            root_min_free_gb: LIVE_ROOT_MIN_FREE_GB.load(Ordering::Relaxed),
            ..Self::platform_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GovernorPolicy;

    #[test]
    fn governor_disk_floor_defaults_preserve_the_build_floor_on_each_platform() {
        for policy in [
            GovernorPolicy::LINUX_DEFAULT,
            GovernorPolicy::MACOS_16GB_DEFAULT,
        ] {
            assert_eq!((policy.root_min_free_gb, policy.min_free_disk_gb), (80, 30));
        }
    }

    #[test]
    fn governor_accepts_a_saved_policy_with_only_the_build_floor() {
        let saved = serde_json::json!({
            "build_slots": 4,
            "lander_slots": 5,
            "max_load": 0,
            "min_free_disk_gb": 55,
            "min_avail_mem_gb": 16,
            "max_workers_slice_gb": 30
        });
        let policy: GovernorPolicy = serde_json::from_value(saved).unwrap();
        assert_eq!((policy.root_min_free_gb, policy.min_free_disk_gb), (80, 55));
    }
}
