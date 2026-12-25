// #7665: the one confined read of a session's stored output, shared by recall and read_output.

use super::recall::answer;
use crate::types::ToolResult;
use rsi_common::spill;
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(super) const MAX_HANDLE_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpillAccess {
    Foreign,
    Unavailable,
    Unsafe,
}

pub(super) struct StoredOutput {
    pub bytes: Vec<u8>,
    pub meta: Option<String>,
}

fn valid_component(part: &str) -> bool {
    !part.is_empty()
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub(crate) fn split_handle(handle: &str) -> Option<(&str, &str)> {
    handle
        .split_once('/')
        .filter(|(key, seq)| valid_component(key) && valid_component(seq))
        .filter(|_| handle.len() <= MAX_HANDLE_BYTES)
}

struct SpillDir {
    #[cfg(unix)]
    dir: rsi_common::asset_fs::AssetDir,
    #[cfg(not(unix))]
    path: PathBuf,
}

fn verified_spill_path(parent: &Path, child: &Path) -> io::Result<PathBuf> {
    let path = parent.join(child);
    if fs::symlink_metadata(&path)?.file_type().is_symlink() || path.canonicalize()? != path {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(path)
}

impl SpillDir {
    fn open(root: &Path, key: &str) -> io::Result<Self> {
        let root = std::path::absolute(root)?;
        let root = match (root.parent(), root.file_name()) {
            (Some(parent), Some(name)) => {
                verified_spill_path(&parent.canonicalize()?, Path::new(name))?
            }
            _ => root.canonicalize()?,
        };
        let key = Path::new(key);
        let path = verified_spill_path(&root, key)?;
        #[cfg(unix)]
        {
            Ok(Self {
                dir: rsi_common::asset_fs::AssetDir::open(&path)?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self { path })
        }
    }

    fn read_file(&self, name: &Path) -> io::Result<File> {
        #[cfg(unix)]
        {
            self.dir.read_file(name)
        }
        #[cfg(not(unix))]
        {
            let path = verified_spill_path(&self.path, name)?;
            if !fs::symlink_metadata(&path)?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let file = File::open(path)?;
            if !file.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Ok(file)
        }
    }

    fn read_output(&self, seq: &str, owner: Option<Uuid>) -> io::Result<StoredOutput> {
        let sidecar: Option<Value> = match self.read_file(Path::new(&format!("{seq}.json"))) {
            Ok(file) => serde_json::from_reader(io::BufReader::new(file)).ok(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(owner) = owner
            && sidecar
                .as_ref()
                .and_then(|meta| meta.get("session_id"))
                .and_then(Value::as_str)
                .and_then(|id| id.parse::<Uuid>().ok())
                != Some(owner)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut bytes = Vec::new();
        self.read_file(Path::new(&format!("{seq}.out")))?
            .read_to_end(&mut bytes)?;
        Ok(StoredOutput {
            bytes,
            meta: sidecar.as_ref().and_then(stored_meta),
        })
    }
}

fn stored_meta(sidecar: &Value) -> Option<String> {
    let tool = sidecar.get("tool")?.as_str()?;
    let created = sidecar.get("created_at")?.as_str()?;
    Some(format!("{tool}, stored {created}"))
}

pub(super) fn read_own_output(
    root: &Path,
    key: &str,
    seq: &str,
    session_id: Option<Uuid>,
) -> Result<StoredOutput, SpillAccess> {
    let Some(session_id) = session_id else {
        return Err(SpillAccess::Foreign);
    };
    let full_key = session_id.to_string();
    let legacy = key == spill::session_key(&full_key);
    if key != full_key && !legacy {
        return Err(SpillAccess::Foreign);
    }
    SpillDir::open(root, key)
        .and_then(|dir| dir.read_output(seq, legacy.then_some(session_id)))
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => SpillAccess::Unavailable,
            _ => SpillAccess::Unsafe,
        })
}

pub(super) fn refusal(tool: &str, what: &str, access: SpillAccess) -> ToolResult {
    match access {
        SpillAccess::Foreign => answer(
            "refused",
            what,
            &format!(
                "{tool} reads only this session's own history and stored outputs; this handle \
                 belongs to another session."
            ),
        ),
        SpillAccess::Unavailable => answer(
            "unavailable",
            what,
            "This stored output is no longer available (expired or reclaimed). Read the file or \
             run the command again if you still need it.",
        ),
        SpillAccess::Unsafe => answer(
            "refused",
            what,
            "This stored output could not be safely opened for this session.",
        ),
    }
}

#[cfg(test)]
#[path = "spill_access_tests.rs"]
mod tests;
