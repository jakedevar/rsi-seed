//! Plain-file facts a worktree fingerprint reads beyond the git directory's
//! own files (hub #7353): the object stores `objects/info/alternates` resolves
//! to and the config files an `[include]` / `[includeIf]` section pulls in.
//! Either one can change what a startup custody proof would conclude while the
//! files the fingerprint already reads stay byte-identical (a symlink retarget
//! of an alternate's directory, an edited included config). Pure reads, no Git
//! process; `None` means a fact could not be read, which disqualifies a cached
//! proof.

use std::path::{Path, PathBuf};

/// Git follows at most this many include levels and alternates levels.
const MAX_INCLUDE_DEPTH: usize = 10;
const MAX_ALTERNATES_DEPTH: usize = 5;
/// A fingerprint that would need more files than this is not trusted.
const MAX_FILES: usize = 64;

/// One alternate object directory: the path as git resolves it and its
/// canonical form (`None` when it does not exist).
pub type AlternateTarget = (PathBuf, Option<PathBuf>);

/// One included config file and its bytes (`None` when absent).
pub type IncludedConfig = (PathBuf, Option<Vec<u8>>);

/// The largest worker-named file a fingerprint reads (a config, an include,
/// `HEAD`, an alternates list, a replace ref). Git's own files of these kinds
/// are a few KiB at most.
pub const SMALL_FILE_CAP: u64 = 64 * 1024;
/// `packed-refs` of the hub's common directory lists every ref of the
/// repository (hundreds of KiB on the hub), so it gets a larger cap.
pub const PACKED_REFS_CAP: u64 = 32 * 1024 * 1024;

/// Read the regular file at `path`, at most `cap` bytes, without ever blocking
/// on or streaming from something else (hub #7380; the reader moved to
/// `rsid_core::bounded_read` for #7394 so the hub-pin proof shares it). The
/// path is named by a worker-writable file (an `[include]`, an alternates line,
/// a symlinked `HEAD`), so it can be `/dev/zero`, a FIFO, a directory or a
/// sparse file of terabytes. Anything other than a regular file within the cap
/// is an `InvalidData` error, which every caller treats as unreadable: the
/// cached proof is not trusted and a fresh probe runs. `NotFound` /
/// `NotADirectory` pass through.
pub use crate::bounded_read::read_regular_bounded as read_bounded;

fn read_optional(path: &Path) -> Option<Option<Vec<u8>>> {
    match read_bounded(path, SMALL_FILE_CAP) {
        Ok(bytes) => Some(Some(bytes)),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(None)
        }
        Err(_) => None,
    }
}

/// The alternate object directories of the store at `objects`, resolved as git
/// resolves them (a relative line against the store, the alternates of an
/// alternate in turn) and canonicalized, so a retargeted symlink changes the
/// answer even when no file content does.
pub fn alternates_targets(objects: &Path) -> Option<Vec<AlternateTarget>> {
    let mut targets: Vec<AlternateTarget> = Vec::new();
    let mut pending = vec![(objects.to_path_buf(), 0_usize)];
    while let Some((store, depth)) = pending.pop() {
        let Some(bytes) = read_optional(&store.join("info/alternates"))? else {
            continue;
        };
        for line in String::from_utf8_lossy(&bytes).lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let resolved = store.join(line);
            if targets.iter().any(|(seen, _)| *seen == resolved) {
                continue;
            }
            let canonical = match std::fs::canonicalize(&resolved) {
                Ok(path) => Some(path),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    None
                }
                Err(_) => return None,
            };
            if targets.len() >= MAX_FILES {
                return None;
            }
            if depth + 1 < MAX_ALTERNATES_DEPTH {
                pending.push((resolved.clone(), depth + 1));
            }
            targets.push((resolved, canonical));
        }
    }
    targets.sort();
    Some(targets)
}

/// The `path` values of every `[include]` and `[includeIf "..."]` section.
fn include_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut in_include = false;
    for raw in text.lines() {
        let mut line = raw.trim();
        if let Some(header) = line.strip_prefix('[') {
            let name_end = header
                .find(|c: char| c.is_whitespace() || c == '"' || c == ']')
                .unwrap_or(header.len());
            let name = &header[..name_end];
            in_include =
                name.eq_ignore_ascii_case("include") || name.eq_ignore_ascii_case("includeif");
            // The subsection is quoted and may hold `]`: skip to its end.
            let mut rest = header[name_end..].trim_start();
            if let Some(quoted) = rest.strip_prefix('"') {
                let mut escaped = false;
                let end = quoted.char_indices().find(|&(_, c)| {
                    let close = c == '"' && !escaped;
                    escaped = c == '\\' && !escaped;
                    close
                });
                rest = end.map_or("", |(index, _)| &quoted[index + 1..]);
            }
            line = rest.split_once(']').map_or("", |(_, tail)| tail.trim());
        }
        if !in_include {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("path") {
            continue;
        }
        let value = value.trim();
        let value = if let Some(quoted) = value.strip_prefix('"') {
            quoted.split('"').next().unwrap_or("")
        } else {
            value.split(['#', ';']).next().unwrap_or("").trim()
        };
        if !value.is_empty() {
            paths.push(value.to_owned());
        }
    }
    paths
}

/// Every config file the `roots` pull in through `include.path` and
/// `includeIf.<condition>.path`, transitively, with its bytes. An `includeIf`
/// is followed whatever its condition says: the condition depends on the
/// environment, and a file that is read only sometimes still has to be
/// unchanged for a cached proof to hold.
pub fn config_includes(roots: &[PathBuf]) -> Option<Vec<IncludedConfig>> {
    let mut included: Vec<IncludedConfig> = Vec::new();
    let mut pending: Vec<(PathBuf, usize)> = roots.iter().map(|root| (root.clone(), 0)).collect();
    while let Some((file, depth)) = pending.pop() {
        let Some(bytes) = read_optional(&file)? else {
            continue;
        };
        if depth >= MAX_INCLUDE_DEPTH {
            continue;
        }
        for value in include_paths(&String::from_utf8_lossy(&bytes)) {
            let path = if let Some(home) = value.strip_prefix("~/") {
                PathBuf::from(rsi_common::identity::env_var_os("HOME")?).join(home)
            } else {
                let path = PathBuf::from(&value);
                if path.is_absolute() {
                    path
                } else {
                    file.parent().unwrap_or_else(|| Path::new(".")).join(path)
                }
            };
            if included.iter().any(|(seen, _)| *seen == path) {
                continue;
            }
            if included.len() >= MAX_FILES {
                return None;
            }
            let contents = read_optional(&path)?;
            if contents.is_some() {
                pending.push((path.clone(), depth + 1));
            }
            included.push((path, contents));
        }
    }
    included.sort();
    Some(included)
}

#[cfg(test)]
mod tests {
    use super::include_paths;

    #[test]
    fn include_paths_reads_include_and_include_if_sections_only() {
        let text = "[core]\n\tpath = ignored\n[include]\n\tpath = a.cfg\n\
                    [includeIf \"gitdir:/x]y/\"]\n\tpath = \"b c.cfg\" # note\n\
                    [include] path = d.cfg\n[user]\n\tpath = ignored\n";
        assert_eq!(include_paths(text), ["a.cfg", "b c.cfg", "d.cfg"]);
    }
}

#[cfg(test)]
mod bounded_read_tests {
    use super::{SMALL_FILE_CAP, config_includes, read_bounded};
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// Run `f` on a thread and fail, rather than hang, when it does not
    /// return within a generous limit.
    fn promptly<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(f());
        });
        receiver
            .recv_timeout(Duration::from_secs(20))
            .expect("the bounded read returns promptly")
    }

    fn include_of(dir: &Path, target: &Path) -> Option<Vec<super::IncludedConfig>> {
        let config = dir.join("config");
        std::fs::write(
            &config,
            format!("[include]\n\tpath = {}\n", target.display()),
        )
        .unwrap();
        promptly(move || config_includes(&[config]))
    }

    #[test]
    fn bounded_read_accepts_regular_files_and_refuses_oversize_and_directories() {
        let temp = tempfile::tempdir().unwrap();
        let small = temp.path().join("small");
        std::fs::write(&small, b"ok").unwrap();
        assert_eq!(read_bounded(&small, SMALL_FILE_CAP).unwrap(), b"ok");
        assert_eq!(
            read_bounded(&temp.path().join("absent"), SMALL_FILE_CAP)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        // A sparse file costs no disk but would cost its whole length in memory.
        let sparse = temp.path().join("sparse");
        std::fs::File::create(&sparse)
            .unwrap()
            .set_len(1 << 40)
            .unwrap();
        assert_eq!(
            read_bounded(&sparse, SMALL_FILE_CAP).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            read_bounded(temp.path(), SMALL_FILE_CAP)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(include_of(temp.path(), &sparse), None);
        assert_eq!(include_of(temp.path(), temp.path()), None);
        let included = include_of(temp.path(), &small).unwrap();
        assert_eq!(included, [(small, Some(b"ok".to_vec()))]);
    }

    #[cfg(unix)]
    #[test]
    fn include_of_dev_zero_is_unreadable_promptly_7380() {
        let temp = tempfile::tempdir().unwrap();
        let zero = PathBuf::from("/dev/zero");
        let kind = promptly(move || read_bounded(&zero, SMALL_FILE_CAP).unwrap_err().kind());
        assert_eq!(kind, ErrorKind::InvalidData);
        assert_eq!(include_of(temp.path(), Path::new("/dev/zero")), None);
    }

    #[cfg(unix)]
    #[test]
    fn include_of_fifo_is_unreadable_promptly_7380() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("fifo");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let named = fifo.clone();
        let kind = promptly(move || read_bounded(&named, SMALL_FILE_CAP).unwrap_err().kind());
        assert_eq!(kind, ErrorKind::InvalidData);
        assert_eq!(include_of(temp.path(), &fifo), None);
    }
}
