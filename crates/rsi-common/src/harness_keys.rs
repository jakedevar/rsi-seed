//! The only Harness credential information returned over the operator socket.
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

/// The one request whose parameters carry a key.
pub const SET_METHOD: &str = "SetHarnessKey";

#[derive(Serialize, Deserialize)]
pub struct KeyStatus {
    pub route: String,
    pub slot: String,
    pub is_set: bool,
    pub set_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub filename: String,
    pub max_key_bytes: usize,
    pub max_store_bytes: usize,
}

pub static POLICY: LazyLock<Policy> = LazyLock::new(|| {
    let p: Policy = serde_json::from_str(include_str!("../data/harness_keys.json"))
        .expect("embedded Harness key policy");
    // The worker fence reserves this prefix for files directly under the daemon home.
    assert!(p.filename.starts_with("daemon.") && !p.filename.contains(['/', '\0']));
    assert!(
        p.max_key_bytes > 0
            && p.max_key_bytes < p.max_store_bytes
            && p.max_store_bytes < usize::MAX
    );
    p
});

pub fn valid_key(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= POLICY.max_key_bytes
        && text.bytes().all(|b| b.is_ascii_graphic())
}

/// Keep key-bearing memory out of core dumps. The process stays dumpable: a
/// fenced launch reaches the exec helper through the daemon's `/proc` link,
/// which another process cannot open for a non-dumpable one.
///
/// Returns whether memory mappings are left out of a dump. A confined process
/// may not write `/proc`, and then only the size limit holds. The upgrade gate's
/// candidate is one: it has no key, as the gate copies the database only, and
/// refusing to start there would block every upgrade.
#[cfg(unix)]
pub fn disable_core_dumps() -> std::io::Result<bool> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let maximum = getrlimit(Resource::Core).maximum;
    setrlimit(
        Resource::Core,
        Rlimit {
            current: Some(0),
            maximum,
        },
    )?;
    // A piped core handler may ignore the size limit, so Linux also dumps no mapping.
    #[cfg(target_os = "linux")]
    {
        use std::io::ErrorKind::{NotFound, PermissionDenied, ReadOnlyFilesystem};
        match std::fs::write("/proc/self/coredump_filter", "0") {
            Ok(()) => (),
            Err(e) if matches!(e.kind(), NotFound | PermissionDenied | ReadOnlyFilesystem) => {
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_diagnostic_of_a_key_request_hides_the_key_9680() {
        let request = crate::rpc::RpcRequest::new(
            super::SET_METHOD,
            serde_json::json!({"route":"openrouter","key":"made-up-9680"}),
        );
        let text = format!("{request:?}");
        assert!(text.contains(super::SET_METHOD) && !text.contains("made-up-9680"));
    }
}
