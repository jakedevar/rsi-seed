//! Project-declared MCP servers: read-only discovery and approval by exact
//! definition (#7516).
//!
//! `.mcp.json` and `.codex/config.toml` in a project root are read as
//! candidates only: nothing here starts a process. The operator approves one
//! candidate for one project, and the approval stores the fingerprint of that
//! exact definition. A Harness session starts a declared server only when its
//! own worktree declares the approved fingerprint; an edited definition is a
//! new candidate and stays stopped until it is approved again. Values of
//! variables and headers are never read out of the files.
//!
//! Approvals are one JSON document under the `mcp.project_approvals` setting.
//! The three RPC methods are operator-only and absent from every agent catalog.

use crate::error::{DaemonError, Result};
use crate::mcp_tool_approval::{self, ApprovalKey};
use crate::store::Store;
use crate::vault::VaultHandle;
use chrono::{DateTime, Utc};
use rsi_common::mcp::{McpCredentialState, McpServerDefinition};
use rsi_common::mcp_project::{
    ApproveProjectMcpServerParams, ForgetProjectMcpServerParams, ForgetProjectMcpServerResult,
    ListProjectMcpServersParams, ListProjectMcpServersResult, MAX_PROJECT_MCP_APPROVALS,
    MAX_PROJECT_MCP_FILE_BYTES, MAX_PROJECT_MCP_SERVERS_PER_FILE, MAX_PROJECT_MCP_URL_BYTES,
    METHOD_APPROVE, METHOD_FORGET, METHOD_LIST, METHOD_PRUNE, METHOD_RESET, METHOD_REVOKE,
    OPERATOR_METHODS, ProjectMcpDefinition, ProjectMcpRoot, ProjectMcpServerSummary,
    ProjectMcpSource, ProjectMcpState, PruneProjectMcpApprovalsParams,
    PruneProjectMcpApprovalsResult, REFUSAL_APPROVAL_REVOKED, REFUSAL_DEFINITION_CHANGED,
    REFUSAL_UNSUPPORTED, ResetProjectMcpApprovalsParams, ResetProjectMcpApprovalsResult,
    RevokeProjectMcpServerParams, RevokeProjectMcpServerResult, project_mcp_credential_id,
    valid_project_mcp_fingerprint, valid_project_mcp_name,
};
use rsi_common::types::Project;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

type SharedStore = Arc<rsid_core::store_lock::Mutex<Store>>;
type Parsed<T> = std::result::Result<T, &'static str>;

const APPROVALS_KEY: &str = "mcp.project_approvals";
const MALFORMED_APPROVALS_KEY: &str = "mcp.project_approvals.malformed";
const MALFORMED_APPROVALS_MESSAGE: &str = "stored mcp project approvals are malformed; ResetProjectMcpApprovals keeps the value and starts an empty book";
pub const OPERATOR_ONLY_REFUSAL: &str = "mcp_project_operator_only";
/// Most held servers one launch event names.
const MAX_HELD_SERVERS_IN_EVENT: usize = 16;
const FINGERPRINT_PREFIX_CHARS: usize = 12;

#[must_use]
pub fn is_operator_method(method: &str) -> bool {
    OPERATOR_METHODS.contains(&method)
}

/// One server a declaration file names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub name: String,
    pub source: ProjectMcpSource,
    pub definition: ProjectMcpDefinition,
    pub fingerprint: String,
    /// The command, the working directory or an argument names a path inside
    /// a root the scan protects: files a session of the project can change.
    pub inside_root: bool,
    /// #1383: declared as the older HTTP+SSE transport, which the Streamable HTTP client does not speak.
    pub legacy_sse: bool,
}

/// Why a definition that points inside the project is never started: its
/// fingerprint binds the text, not the bytes of a file a session can rewrite.
const INSIDE_PROJECT_REASON: &str = "the command, working directory or an argument points inside the project, whose files a session can change";
const LEGACY_SSE_REASON: &str = "the server is declared with the older HTTP+SSE transport (type sse); only Streamable HTTP is supported";

impl Candidate {
    /// Why this version cannot start the candidate, or `None` when it can.
    #[must_use]
    pub fn unsupported_reason(&self) -> Option<&'static str> {
        self.definition
            .unsupported_reason()
            .or(self.inside_root.then_some(INSIDE_PROJECT_REASON))
            .or(self.legacy_sse.then_some(LEGACY_SSE_REASON))
    }

    fn launch_definition(&self) -> std::result::Result<McpServerDefinition, &'static str> {
        if self.inside_root || self.legacy_sse {
            return Err("unsupported");
        }
        self.definition
            .launch_definition(&self.name)
            .map_err(|_| "unsupported")
    }
}

/// What one root declares, and what the scan could not use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RootScan {
    pub candidates: Vec<Candidate>,
    pub problems: Vec<String>,
}

// #8337: pin the root once and open each component relative to the previous handle, never following.
#[cfg(unix)]
fn open_declaration_file(root: &Path, source: ProjectMcpSource) -> Parsed<Option<std::fs::File>> {
    open_declaration_file_between(root, source, &mut |_| {})
}

#[cfg(unix)]
fn open_declaration_file_between(
    root: &Path,
    source: ProjectMcpSource,
    between: &mut dyn FnMut(usize),
) -> Parsed<Option<std::fs::File>> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;
    use std::os::fd::OwnedFd;

    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let leaf_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut directory: OwnedFd = match rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(_) => return Err("could not be read"),
    };
    let relative = Path::new(source.file());
    let leaf = relative.file_name().ok_or("could not be read")?;
    let parents: Vec<_> = relative
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .collect();
    for (opened, part) in parents.iter().map(|part| part.as_os_str()).enumerate() {
        between(opened);
        directory = match rustix::fs::openat(&directory, part, dir_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                let is_link = matches!(
                    rustix::fs::statat(&directory, part, AtFlags::SYMLINK_NOFOLLOW),
                    Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
                );
                return Err(if is_link {
                    "is reached through a link"
                } else {
                    "could not be read"
                });
            }
            Err(_) => return Err("could not be read"),
        };
    }
    between(parents.len());
    match rustix::fs::openat(&directory, leaf, leaf_flags, Mode::empty()) {
        Ok(fd) => Ok(Some(std::fs::File::from(fd))),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::MLINK) => Err("is a link"),
        Err(_) => Err("could not be read"),
    }
}

// #8337: hold each directory handle without delete sharing until the leaf is open and judge the leaf on its own handle.
#[cfg(windows)]
fn open_declaration_file(root: &Path, source: ProjectMcpSource) -> Parsed<Option<std::fs::File>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;

    let open = |path: &Path| -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    };
    let is_reparse = |file: &std::fs::File| -> std::io::Result<bool> {
        Ok(file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    };
    let mut held = Vec::new();
    let mut path = root.to_path_buf();
    let relative = Path::new(source.file());
    let parents = relative.parent().into_iter().flat_map(Path::components);
    for part in parents {
        path.push(part);
        match open(&path) {
            Ok(handle) => {
                if is_reparse(&handle).map_err(|_| "could not be read")? {
                    return Err("is reached through a link");
                }
                held.push(handle);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("could not be read"),
        }
    }
    path.push(relative.file_name().ok_or("could not be read")?);
    match open(&path) {
        Ok(file) => {
            if is_reparse(&file).map_err(|_| "could not be read")? {
                return Err("is a link");
            }
            Ok(Some(file))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("could not be read"),
    }
}

pub(crate) fn read_declaration(root: &Path, source: ProjectMcpSource) -> Parsed<Option<String>> {
    let Some(file) = open_declaration_file(root, source)? else {
        return Ok(None);
    };
    let metadata = file.metadata().map_err(|_| "could not be read")?;
    if !metadata.is_file() {
        return Err("is not a regular file");
    }
    if metadata.len() > MAX_PROJECT_MCP_FILE_BYTES {
        return Err("is larger than 256 KiB");
    }
    let mut bytes = Vec::new();
    file.take(MAX_PROJECT_MCP_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "could not be read")?;
    if bytes.len() as u64 > MAX_PROJECT_MCP_FILE_BYTES {
        return Err("is larger than 256 KiB");
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| "is not UTF-8")
}

fn declared_servers(source: ProjectMcpSource, text: &str) -> Parsed<Map<String, Value>> {
    let (document, table): (Value, &str) = match source {
        ProjectMcpSource::McpJson => (
            serde_json::from_str(text).map_err(|_| "is not valid JSON")?,
            "mcpServers",
        ),
        ProjectMcpSource::CodexConfig => (
            toml::from_str(text).map_err(|_| "is not valid TOML")?,
            "mcp_servers",
        ),
    };
    match document.get(table) {
        None => Ok(Map::new()),
        Some(Value::Object(servers)) => Ok(servers.clone()),
        Some(_) => Err("does not hold a table of servers"),
    }
}

/// The keys of a table of variables or headers. The values are never read.
fn names(entry: &Map<String, Value>, key: &str) -> Parsed<Vec<String>> {
    match entry.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(table)) => Ok(table.keys().cloned().collect()),
        Some(_) => Err("a variable or header table is not a table"),
    }
}

fn strings(entry: &Map<String, Value>, key: &str) -> Parsed<Vec<String>> {
    let Some(value) = entry.get(key).filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value.as_array().ok_or("a list is not a list of text")?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or("a list is not a list of text")
        })
        .collect()
}

fn text(entry: &Map<String, Value>, key: &str) -> Parsed<Option<String>> {
    match entry.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err("a text field is not text"),
    }
}

fn sorted_unique(mut names: Vec<String>) -> Vec<String> {
    names.sort_unstable();
    names.dedup();
    names
}

fn remote_definition(entry: &Map<String, Value>, url: String) -> Parsed<ProjectMcpDefinition> {
    if url.len() > MAX_PROJECT_MCP_URL_BYTES {
        return Err("the address is too long");
    }
    let mut header_names = names(entry, "headers")?;
    header_names.extend(names(entry, "http_headers")?);
    header_names.extend(names(entry, "env_http_headers")?);
    if text(entry, "bearer_token_env_var")?.is_some() {
        header_names.push("authorization".into());
    }
    let header_names = header_names
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    Ok(ProjectMcpDefinition::Remote {
        url,
        header_names: sorted_unique(header_names),
    })
}

fn stdio_definition(entry: &Map<String, Value>) -> Parsed<ProjectMcpDefinition> {
    let command = text(entry, "command")?.ok_or("neither a command nor a url")?;
    let mut env_names = names(entry, "env")?;
    env_names.extend(strings(entry, "env_vars")?);
    Ok(ProjectMcpDefinition::Stdio {
        command,
        args: strings(entry, "args")?,
        env_names: sorted_unique(env_names),
        cwd: text(entry, "cwd")?,
    })
}

/// One entry of either file. `None` when the file itself turns the server off.
fn definition(entry: &Value) -> Parsed<Option<(ProjectMcpDefinition, bool)>> {
    let entry = entry.as_object().ok_or("the entry is not a table")?;
    let off = entry.get("enabled") == Some(&Value::Bool(false))
        || entry.get("disabled") == Some(&Value::Bool(true));
    if off {
        return Ok(None);
    }
    let legacy_sse = text(entry, "type")?.is_some_and(|kind| kind.eq_ignore_ascii_case("sse"));
    match text(entry, "url")? {
        Some(url) => Ok(Some((remote_definition(entry, url)?, legacy_sse))),
        None => Ok(Some((stdio_definition(entry)?, false))),
    }
}

/// #1383: a server relabelled `type sse` is not the definition that was approved.
fn declared_fingerprint(definition: &ProjectMcpDefinition, legacy_sse: bool) -> String {
    let fingerprint = definition.fingerprint();
    if !legacy_sse {
        return fingerprint;
    }
    let tagged = format!("rsi-mcp-project-v1:sse:{fingerprint}");
    (Sha256::digest(tagged.as_bytes()).iter())
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn scan_file(root: &Path, source: ProjectMcpSource, scan: &mut RootScan) {
    let file = source.file();
    let servers = match read_declaration(root, source) {
        Ok(Some(text)) => declared_servers(source, &text),
        Ok(None) => return,
        Err(problem) => Err(problem),
    };
    let servers = match servers {
        Ok(servers) => servers,
        Err(problem) => {
            scan.problems.push(format!("{file} {problem}"));
            return;
        }
    };
    let (mut kept, mut bad_names, mut bad_entries) = (0usize, 0usize, 0usize);
    for (name, entry) in &servers {
        if !valid_project_mcp_name(name) {
            bad_names += 1;
            continue;
        }
        let (definition, legacy_sse) = match definition(entry) {
            Ok(Some(declared)) => declared,
            Ok(None) => continue,
            Err(_) => {
                bad_entries += 1;
                continue;
            }
        };
        if kept == MAX_PROJECT_MCP_SERVERS_PER_FILE {
            scan.problems.push(format!(
                "{file} declares more than {MAX_PROJECT_MCP_SERVERS_PER_FILE} servers; the rest are ignored"
            ));
            break;
        }
        kept += 1;
        scan.candidates.push(Candidate {
            name: name.clone(),
            source,
            fingerprint: declared_fingerprint(&definition, legacy_sse),
            definition,
            inside_root: false,
            legacy_sse,
        });
    }
    if bad_names > 0 {
        scan.problems.push(format!(
            "{file} declares {bad_names} server name(s) that are not 1 to 64 ASCII letters, digits, _ or -"
        ));
    }
    if bad_entries > 0 {
        scan.problems.push(format!(
            "{file} declares {bad_entries} server(s) with a definition that cannot be read"
        ));
    }
}

/// Every path the text of a definition can name, as the server would resolve
/// it: the command, the working directory, and every argument (and the part
/// after its first `=`), each taken against the working directory the server
/// starts in (`/` when none is declared). A relative argument is a path too.
fn declared_paths(definition: &ProjectMcpDefinition) -> Vec<PathBuf> {
    let ProjectMcpDefinition::Stdio {
        command, args, cwd, ..
    } = definition
    else {
        return Vec::new();
    };
    let base = Path::new(cwd.as_deref().unwrap_or("/"));
    let mut texts = vec![command.as_str()];
    texts.extend(cwd.as_deref());
    for argument in args {
        texts.push(argument.as_str());
        texts.extend(argument.split_once('=').map(|(_, value)| value));
    }
    texts.into_iter().map(|text| base.join(text)).collect()
}

/// `path` with its `.` and `..` components resolved as text. Nothing is read,
/// so it also answers for a path that does not exist yet.
fn resolved_as_written(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    resolved
}

/// One step of [`resolved_through_links`]: `so_far` once its links are
/// followed, `so_far` itself when nothing exists there yet, and `None` when
/// something exists there that cannot be resolved (a link to nothing, a link
/// loop, no permission).
fn followed(so_far: PathBuf) -> Option<PathBuf> {
    match std::fs::canonicalize(&so_far) {
        Ok(real) => Some(real),
        Err(_) if std::fs::symlink_metadata(&so_far).is_ok() => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(so_far),
        Err(_) => None,
    }
}

/// Where `path` leads on this host: links are followed component by
/// component as far as the path exists, `..` steps back from where a link
/// led, and the part that does not exist yet is appended as written. `None`
/// when a part that exists cannot be resolved.
fn resolved_through_links(path: &Path) -> Option<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            other => {
                resolved.push(other);
                resolved = followed(resolved)?;
            }
        }
    }
    Some(resolved)
}

/// Whether `path` is one of `roots` or lies under one: as written, or where
/// it leads once links are followed. A path that cannot be resolved counts as
/// inside, so the check fails closed.
fn lies_inside(path: &Path, roots: &ProtectedRoots) -> bool {
    if roots.holds(&resolved_as_written(path)) {
        return true;
    }
    resolved_through_links(path).is_none_or(|resolved| roots.holds(&resolved))
}

// #8338: a root is followed as far as it resolves; what does not exist yet stays as written.
fn resolved_root(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    let mut following = true;
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            other => {
                resolved.push(other);
                if following {
                    match followed(resolved.clone()) {
                        Some(next) => resolved = next,
                        None => following = false,
                    }
                }
            }
        }
    }
    resolved
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

// #8390: protected roots are absolute so raw relative names cannot match unrelated paths.
#[derive(Debug, Default)]
struct ProtectedRoots {
    paths: Vec<PathBuf>,
    identities: Vec<(u64, u64)>,
    unresolved: bool,
}

impl ProtectedRoots {
    fn new(protected: &[PathBuf]) -> Self {
        let mut roots = Self::default();
        for root in protected.iter().filter(|root| !root.as_os_str().is_empty()) {
            let absolute;
            let root = if root.is_absolute() {
                root
            } else {
                let Ok(path) = std::path::absolute(root) else {
                    roots.unresolved = true;
                    break;
                };
                absolute = path;
                &absolute
            };
            for form in [resolved_as_written(root), resolved_root(root)] {
                if form.as_os_str().is_empty() || roots.paths.contains(&form) {
                    continue;
                }
                if let Some(identity) = file_identity(&form) {
                    roots.identities.push(identity);
                }
                roots.paths.push(form);
            }
        }
        roots.identities.sort_unstable();
        roots.identities.dedup();
        roots
    }

    fn holds(&self, candidate: &Path) -> bool {
        self.paths.iter().any(|root| candidate.starts_with(root))
            || (!self.identities.is_empty()
                && candidate
                    .ancestors()
                    .filter_map(file_identity)
                    .any(|identity| self.identities.contains(&identity)))
    }
}

/// Whether `text` holds the path `needle`, ending where a file name ends:
/// `/a/proj` is in `-I/a/proj/x` and in `/lib:/a/proj`, and is not in
/// `/a/proj-tools/x`. A needle of several components may start anywhere
/// (`-Ia/proj/x`); a single name must also start where a file name starts, or
/// every word that ends in it would match.
fn holds_path(text: &str, needle: &str) -> bool {
    let in_a_name =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.');
    text.match_indices(needle).any(|(at, found)| {
        let before = text[..at].chars().next_back();
        let after = text[at + found.len()..].chars().next();
        let starts_a_path = needle.contains('/') || !before.is_some_and(in_a_name);
        starts_a_path && !after.is_some_and(in_a_name)
    })
}

/// Whether the text of the definition mentions a protected root anywhere: as
/// an absolute path, or as the server would write it from the directory it
/// starts in. No rule for splitting arguments finds every path (`-I/root/x`, a
/// `:` list, a quoted script), so the roots themselves are looked for.
fn mentions_root(definition: &ProjectMcpDefinition, roots: &[PathBuf]) -> bool {
    let ProjectMcpDefinition::Stdio {
        command, args, cwd, ..
    } = definition
    else {
        return false;
    };
    let base = Path::new(cwd.as_deref().unwrap_or("/"));
    let needles: Vec<String> = roots
        .iter()
        .flat_map(|root| [Some(root.as_path()), root.strip_prefix(base).ok()])
        .flatten()
        .map(|path| path.to_string_lossy().into_owned())
        .filter(|needle| needle.len() > 1)
        .collect();
    std::iter::once(command)
        .chain(args)
        .chain(cwd)
        .any(|text| needles.iter().any(|needle| holds_path(text, needle)))
}

/// Whether the definition names a path inside a protected root. Each root is
/// compared as given and with its own links resolved.
fn points_inside(definition: &ProjectMcpDefinition, protected: &ProtectedRoots) -> bool {
    protected.unresolved
        || mentions_root(definition, &protected.paths)
        || declared_paths(definition)
            .iter()
            .any(|path| lies_inside(path, protected))
}

/// Read what `root` declares. Read-only: no process starts and nothing is
/// written. A name both files declare identically is one candidate. A
/// definition that points inside `root` is marked: it cannot be started.
#[must_use]
pub fn scan_root(root: &Path) -> RootScan {
    scan_protecting(root, &[root.to_path_buf()])
}

/// What `root` declares, with no candidate marked yet.
fn scan_unmarked(root: &Path) -> RootScan {
    let mut scan = RootScan::default();
    for source in ProjectMcpSource::ALL {
        scan_file(root, source, &mut scan);
    }
    scan.candidates
        .sort_by(|a, b| (a.name.as_str(), a.source).cmp(&(b.name.as_str(), b.source)));
    scan.candidates.dedup_by(|later, earlier| {
        later.name == earlier.name && later.fingerprint == earlier.fingerprint
    });
    scan
}

/// [`scan_root`], marking a definition that points inside any of `protected`.
fn scan_protecting(root: &Path, protected: &[PathBuf]) -> RootScan {
    let mut scan = scan_unmarked(root);
    let protected = ProtectedRoots::new(protected);
    for candidate in &mut scan.candidates {
        candidate.inside_root = points_inside(&candidate.definition, &protected);
    }
    scan
}

// #7647: sandboxes and every registered project root; the home project is left out.
fn agent_writable_roots(store: &Store) -> Result<Vec<PathBuf>> {
    let mut roots = vec![crate::config::sandbox_base_from_env()];
    roots.extend(
        store
            .load_projects()?
            .into_iter()
            .filter(|project| !Project::is_home_id(project.id))
            .filter_map(|project| project.path),
    );
    Ok(roots)
}

// #8400: the first `projects` row `load_projects` cannot decode, as `<id> <column>`.
fn unreadable_project_row(store: &Store) -> String {
    let rows = store
        .conn
        .prepare("SELECT id, created_at, updated_at FROM projects ORDER BY name ASC")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()
        });
    let Ok(rows) = rows else {
        return "projects table unreadable".into();
    };
    for (id, created_at, updated_at) in rows {
        if Uuid::parse_str(&id).is_err() {
            return format!("{id} id");
        }
        if crate::store::parse_timestamp(&created_at).is_err() {
            return format!("{id} created_at");
        }
        if crate::store::parse_timestamp(&updated_at).is_err() {
            return format!("{id} updated_at");
        }
    }
    "unknown".into()
}

/// Scan `root` off the async thread, protecting it and every root in `also`.
async fn scan_off_thread(root: PathBuf, mut also: Vec<PathBuf>) -> RootScan {
    also.push(root.clone());
    tokio::task::spawn_blocking(move || scan_protecting(&root, &also))
        .await
        .unwrap_or_else(|_| RootScan {
            candidates: Vec::new(),
            problems: vec!["the scan did not finish".into()],
        })
}

/// The operator's decision for one server name of one project. One entry per
/// project and name: a new approval replaces it, a revocation marks it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Approval {
    project_id: Uuid,
    name: String,
    fingerprint: String,
    source: ProjectMcpSource,
    approved_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revoked_at: Option<DateTime<Utc>>,
}

impl Approval {
    fn is_for(&self, project_id: Uuid, name: &str) -> bool {
        self.project_id == project_id && self.name == name
    }

    fn credential_id(&self) -> String {
        project_mcp_credential_id(self.project_id, &self.name, &self.fingerprint)
    }
}

/// A replaced definition's credential would be reachable through no approval,
/// so it is cleared (the vault keeps its tombstone).
fn clear_replaced_credential(vault: &VaultHandle, credential_id: &str) {
    if clear_stored_credential(vault, credential_id).is_err() {
        tracing::warn!(
            credential_id,
            "could not clear the credential of a replaced project MCP definition"
        );
    }
}

fn clear_stored_credential(vault: &VaultHandle, credential_id: &str) -> Result<bool> {
    if vault.mcp_metadata(credential_id).state != McpCredentialState::Vault {
        return Ok(false);
    }
    vault
        .clear_mcp(credential_id)
        .map(|_| true)
        .map_err(|_| DaemonError::Store("could not clear the project mcp credential".into()))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ApprovalBook {
    #[serde(default)]
    approvals: Vec<Approval>,
}

impl ApprovalBook {
    fn load(store: &Store) -> Result<Self> {
        let Some(raw) = store.get_daemon_setting(APPROVALS_KEY)? else {
            return Ok(Self::default());
        };
        Self::parse(&raw)
    }

    fn parse(raw: &str) -> Result<Self> {
        serde_json::from_str(raw)
            .map_err(|_| DaemonError::Store(MALFORMED_APPROVALS_MESSAGE.into()))
    }

    fn save(&self, store: &Store) -> Result<()> {
        store.set_daemon_setting(APPROVALS_KEY, &serde_json::to_string(self)?)
    }

    fn live(&self, project_id: Uuid, name: &str) -> Option<&Approval> {
        self.approvals
            .iter()
            .find(|approval| approval.is_for(project_id, name) && approval.revoked_at.is_none())
    }

    fn approves(&self, project_id: Uuid, name: &str, fingerprint: &str) -> bool {
        self.live(project_id, name)
            .is_some_and(|approval| approval.fingerprint == fingerprint)
    }
}

/// Whether `id` is the credential id of a recorded approval, so the MCP secret
/// methods may set, rotate or clear it. A revoked approval keeps its entry, so
/// its credential can still be cleared.
#[must_use]
pub fn owns_credential(store: &Store, id: &str) -> bool {
    if !id.starts_with("proj-") {
        return false;
    }
    ApprovalBook::load(store).is_ok_and(|book| {
        book.approvals
            .iter()
            .any(|approval| approval.credential_id() == id)
    })
}

pub(crate) fn live_credential(store: &Store, id: &str) -> Result<bool> {
    if !id.starts_with("proj-") || rsi_common::mcp::validate_mcp_server_id(id).is_err() {
        return Ok(false);
    }
    Ok(ApprovalBook::load(store)?
        .approvals
        .iter()
        .any(|approval| approval.revoked_at.is_none() && approval.credential_id() == id))
}

/// Every project whose root the scan reads. The built-in home project is left
/// out: its root is the operator's home directory, whose `.codex/config.toml`
/// is the operator's own configuration, not a repository's declaration.
fn scannable_projects(store: &Store, only: Option<Uuid>) -> Result<Vec<Project>> {
    let projects: Vec<Project> = store
        .load_projects()?
        .into_iter()
        .filter(|project| !Project::is_home_id(project.id))
        .filter(|project| only.is_none_or(|id| project.id == id))
        .collect();
    if only.is_some() && projects.is_empty() {
        return Err(DaemonError::InvalidParam("project not found".into()));
    }
    Ok(projects)
}

fn summary(
    project: &Project,
    candidate: Candidate,
    book: &ApprovalBook,
    vault: &VaultHandle,
) -> ProjectMcpServerSummary {
    let unsupported_reason = candidate.unsupported_reason();
    let live = book.live(project.id, &candidate.name);
    let approved = live.filter(|approval| approval.fingerprint == candidate.fingerprint);
    let state = match (unsupported_reason, approved, live) {
        (Some(_), _, _) => ProjectMcpState::Unsupported,
        (None, Some(_), _) => ProjectMcpState::Approved,
        (None, None, Some(_)) => ProjectMcpState::Changed,
        (None, None, None) => ProjectMcpState::Pending,
    };
    let approved_at = approved
        .filter(|_| state == ProjectMcpState::Approved)
        .map(|approval| approval.approved_at);
    let credential_id =
        project_mcp_credential_id(project.id, &candidate.name, &candidate.fingerprint);
    ProjectMcpServerSummary {
        project_id: project.id,
        project_name: project.name.clone(),
        name: candidate.name,
        source: candidate.source,
        definition: candidate.definition,
        fingerprint: candidate.fingerprint,
        state,
        unsupported_reason: unsupported_reason.map(str::to_owned),
        approved_at,
        credential: vault.mcp_metadata(&credential_id),
    }
}

async fn list(
    store: &SharedStore,
    vault: &VaultHandle,
    request: ListProjectMcpServersParams,
) -> Result<ListProjectMcpServersResult> {
    let (projects, book, shared) = {
        let store = store.lock().await;
        (
            scannable_projects(&store, request.project_id)?,
            ApprovalBook::load(&store)?,
            agent_writable_roots(&store)?,
        )
    };
    let scanned = tokio::task::spawn_blocking(move || {
        projects
            .into_iter()
            .map(|project| {
                let scan = project.path.as_deref().map(|root| {
                    let mut protected = shared.clone();
                    protected.push(root.to_path_buf());
                    scan_protecting(root, &protected)
                });
                (project, scan)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| DaemonError::Store("the project mcp scan did not finish".into()))?;
    let mut result = ListProjectMcpServersResult::default();
    for (project, scan) in scanned {
        let scan = scan.unwrap_or_else(|| RootScan {
            candidates: Vec::new(),
            problems: vec!["the project has no path".into()],
        });
        result.roots.push(ProjectMcpRoot {
            project_id: project.id,
            project_name: project.name.clone(),
            path: project
                .path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            declared: scan.candidates.len(),
            problems: scan.problems,
        });
        result.servers.extend(
            scan.candidates
                .into_iter()
                .map(|candidate| summary(&project, candidate, &book, vault)),
        );
    }
    Ok(result)
}

async fn approve(
    store: &SharedStore,
    vault: &VaultHandle,
    request: ApproveProjectMcpServerParams,
) -> Result<ProjectMcpServerSummary> {
    if !valid_project_mcp_name(&request.name)
        || !valid_project_mcp_fingerprint(&request.fingerprint)
    {
        return Err(DaemonError::InvalidParam(
            "invalid project mcp server name or fingerprint".into(),
        ));
    }
    let (project, shared) = {
        let store = store.lock().await;
        (
            scannable_projects(&store, Some(request.project_id))?.remove(0),
            agent_writable_roots(&store)?,
        )
    };
    let root = project
        .path
        .clone()
        .ok_or_else(|| DaemonError::InvalidParam("the project has no path".into()))?;
    let candidate = scan_off_thread(root, shared)
        .await
        .candidates
        .into_iter()
        .find(|candidate| {
            candidate.name == request.name && candidate.fingerprint == request.fingerprint
        })
        .ok_or_else(|| {
            DaemonError::InvalidParam(format!(
                "{REFUSAL_DEFINITION_CHANGED}: the project no longer declares this server with the fingerprint shown; list the project's servers again"
            ))
        })?;
    if let Some(reason) = candidate.unsupported_reason() {
        return Err(DaemonError::InvalidParam(format!(
            "{REFUSAL_UNSUPPORTED}: {reason}"
        )));
    }
    let (book, replaced) = {
        let store = store.lock().await;
        let mut book = ApprovalBook::load(&store)?;
        let replaced: Vec<String> = book
            .approvals
            .iter()
            .filter(|approval| approval.is_for(request.project_id, &request.name))
            .filter(|approval| approval.fingerprint != request.fingerprint)
            .map(Approval::credential_id)
            .collect();
        book.approvals
            .retain(|approval| !approval.is_for(request.project_id, &request.name));
        if book.approvals.len() >= MAX_PROJECT_MCP_APPROVALS {
            return Err(DaemonError::InvalidParam(
                "the project mcp approval limit is full".into(),
            ));
        }
        book.approvals.push(Approval {
            project_id: request.project_id,
            name: request.name.clone(),
            fingerprint: request.fingerprint.clone(),
            source: candidate.source,
            approved_at: Utc::now(),
            revoked_at: None,
        });
        let credential_id =
            project_mcp_credential_id(request.project_id, &request.name, &request.fingerprint);
        mcp_tool_approval::reset_revision(&store, &ApprovalKey::project(&credential_id))?;
        book.save(&store)?;
        (book, replaced)
    };
    for credential_id in replaced {
        clear_replaced_credential(vault, &credential_id);
    }
    let fingerprint_prefix = &request.fingerprint[..FINGERPRINT_PREFIX_CHARS];
    tracing::info!(
        project_id = %request.project_id,
        server = %request.name,
        fingerprint = %fingerprint_prefix,
        "project MCP server approved"
    );
    Ok(summary(&project, candidate, &book, vault))
}

async fn revoke(
    store: &SharedStore,
    request: RevokeProjectMcpServerParams,
) -> Result<RevokeProjectMcpServerResult> {
    let revoked_at = Utc::now();
    let store = store.lock().await;
    let mut book = ApprovalBook::load(&store)?;
    let approval = book
        .approvals
        .iter_mut()
        .find(|approval| {
            approval.is_for(request.project_id, &request.name) && approval.revoked_at.is_none()
        })
        .ok_or_else(|| {
            DaemonError::InvalidParam("the project mcp server has no approval".into())
        })?;
    approval.revoked_at = Some(revoked_at);
    book.save(&store)?;
    tracing::info!(
        project_id = %request.project_id,
        server = %request.name,
        "project MCP server approval revoked"
    );
    Ok(RevokeProjectMcpServerResult {
        project_id: request.project_id,
        name: request.name,
        revoked_at,
    })
}

/// #7646: the credential is cleared before the entry goes, so a refused clear keeps the entry.
async fn forget(
    store: &SharedStore,
    vault: &VaultHandle,
    request: ForgetProjectMcpServerParams,
) -> Result<ForgetProjectMcpServerResult> {
    let store = store.lock().await;
    let mut book = ApprovalBook::load(&store)?;
    let position = book
        .approvals
        .iter()
        .position(|approval| approval.is_for(request.project_id, &request.name))
        .ok_or_else(|| {
            DaemonError::InvalidParam("the project mcp server has no approval record".into())
        })?;
    if book.approvals[position].revoked_at.is_none() {
        return Err(DaemonError::InvalidParam(
            "the project mcp approval is live; revoke it before forgetting it".into(),
        ));
    }
    let credential_cleared =
        clear_stored_credential(vault, &book.approvals[position].credential_id())?;
    book.approvals.remove(position);
    book.save(&store)?;
    tracing::info!(
        project_id = %request.project_id,
        server = %request.name,
        credential_cleared,
        "project MCP server approval forgotten"
    );
    Ok(ForgetProjectMcpServerResult {
        project_id: request.project_id,
        name: request.name,
        credential_cleared,
    })
}

/// #7646: an entry whose credential cannot be cleared stays for the next prune.
async fn prune(store: &SharedStore, vault: &VaultHandle) -> Result<PruneProjectMcpApprovalsResult> {
    let store = store.lock().await;
    let mut book = ApprovalBook::load(&store)?;
    let existing: std::collections::HashSet<Uuid> = store
        .load_projects()?
        .into_iter()
        .map(|project| project.id)
        .collect();
    let (orphans, kept): (Vec<Approval>, Vec<Approval>) = std::mem::take(&mut book.approvals)
        .into_iter()
        .partition(|approval| !existing.contains(&approval.project_id));
    book.approvals = kept;
    let mut result = PruneProjectMcpApprovalsResult::default();
    for approval in orphans {
        match clear_stored_credential(vault, &approval.credential_id()) {
            Ok(cleared) => {
                result.removed += 1;
                result.credentials_cleared += usize::from(cleared);
            }
            Err(_) => book.approvals.push(approval),
        }
    }
    if result.removed > 0 {
        book.save(&store)?;
        tracing::info!(
            removed = result.removed,
            "project MCP approvals of deleted projects pruned"
        );
    }
    result.remaining = book.approvals.len();
    Ok(result)
}

/// #7646: the bad value is kept before the book is emptied; a readable book is refused.
async fn reset(store: &SharedStore) -> Result<ResetProjectMcpApprovalsResult> {
    let store = store.lock().await;
    let raw = store.get_daemon_setting(APPROVALS_KEY)?.ok_or_else(|| {
        DaemonError::InvalidParam("there are no project mcp approvals to reset".into())
    })?;
    if ApprovalBook::parse(&raw).is_ok() {
        return Err(DaemonError::InvalidParam(
            "the project mcp approvals are readable; forget or revoke entries instead".into(),
        ));
    }
    store.set_daemon_setting(MALFORMED_APPROVALS_KEY, &raw)?;
    ApprovalBook::default().save(&store)?;
    tracing::warn!("unreadable project MCP approvals reset; the value was kept for diagnosis");
    Ok(ResetProjectMcpApprovalsResult {
        preserved_in: MALFORMED_APPROVALS_KEY.to_owned(),
    })
}

fn parse<T: for<'de> Deserialize<'de>>(method: &str, params: &Value) -> Result<T> {
    serde_json::from_value(params.clone()).map_err(|_| {
        DaemonError::InvalidParam(format!(
            "invalid {method} params; see rsi_common::mcp_project for the request shape"
        ))
    })
}

fn parse_or_empty<T: for<'de> Deserialize<'de> + Default>(
    method: &str,
    params: &Value,
) -> Result<T> {
    if params.is_null() {
        return Ok(T::default());
    }
    parse(method, params)
}

/// Dispatch one operator-only project MCP RPC. The store lock is held only
/// around store reads and writes, never while a project root is read.
///
/// # Errors
///
/// Returns `PolicyDenied` for attributed callers, `InvalidParam` for invalid
/// requests, an unknown project, a changed or unsupported definition or a
/// missing approval, and `Store` for persistence failures.
pub async fn handle(
    store: &SharedStore,
    vault: &VaultHandle,
    method: &str,
    session_token_present: bool,
    params: &Value,
) -> Result<Value> {
    if session_token_present {
        return Err(DaemonError::PolicyDenied(format!(
            "{OPERATOR_ONLY_REFUSAL}: `{method}` is operator-only and is not available to session-attributed callers"
        )));
    }
    let value = match method {
        METHOD_LIST if params.is_null() => {
            serde_json::to_value(list(store, vault, ListProjectMcpServersParams::default()).await?)
        }
        METHOD_LIST => serde_json::to_value(list(store, vault, parse(method, params)?).await?),
        METHOD_APPROVE => {
            serde_json::to_value(approve(store, vault, parse(method, params)?).await?)
        }
        METHOD_REVOKE => serde_json::to_value(revoke(store, parse(method, params)?).await?),
        METHOD_FORGET => serde_json::to_value(forget(store, vault, parse(method, params)?).await?),
        METHOD_PRUNE => {
            let _: PruneProjectMcpApprovalsParams = parse_or_empty(method, params)?;
            serde_json::to_value(prune(store, vault).await?)
        }
        METHOD_RESET => {
            let _: ResetProjectMcpApprovalsParams = parse_or_empty(method, params)?;
            serde_json::to_value(reset(store).await?)
        }
        other => {
            return Err(DaemonError::InvalidParam(format!(
                "unknown project mcp method `{other}`"
            )));
        }
    };
    value.map_err(DaemonError::from)
}

/// Rechecked before every tool call of a project server, so an edited
/// definition or a withdrawn approval stops a server that is already running.
#[derive(Clone)]
pub struct LiveGuard {
    store: SharedStore,
    root: PathBuf,
    project_id: Uuid,
    name: String,
    fingerprint: String,
}

impl LiveGuard {
    /// Why the server may no longer be used, or `None` while the session's
    /// root still declares the approved definition, that definition still
    /// names nothing inside the project (a link made after the launch counts)
    /// and the approval is live. The bridge asks before every call, so before
    /// it restarts a server that died.
    // #8341: protected roots are read fresh per call; unreadable roots refuse.
    pub async fn refusal(&self) -> Option<&'static str> {
        let (root, name, fingerprint) = (
            self.root.clone(),
            self.name.clone(),
            self.fingerprint.clone(),
        );
        let (roots, approved) = {
            let store = self.store.lock().await;
            let approved = ApprovalBook::load(&store)
                .is_ok_and(|book| book.approves(self.project_id, &self.name, &self.fingerprint));
            (agent_writable_roots(&store).ok(), approved)
        };
        let Some(mut protected) = roots else {
            return Some(REFUSAL_UNSUPPORTED);
        };
        // Whether the root still declares the definition and, if so, whether
        // it now points inside a protected root. Only that one is resolved.
        let points_inside_now = tokio::task::spawn_blocking(move || {
            protected.push(root.clone());
            let declared = scan_unmarked(&root)
                .candidates
                .into_iter()
                .find(|candidate| candidate.name == name && candidate.fingerprint == fingerprint)?;
            Some(points_inside(
                &declared.definition,
                &ProtectedRoots::new(&protected),
            ))
        })
        .await
        .unwrap_or(None);
        match points_inside_now {
            None => return Some(REFUSAL_DEFINITION_CHANGED),
            Some(true) => return Some(REFUSAL_UNSUPPORTED),
            Some(false) => {}
        }
        (!approved).then_some(REFUSAL_APPROVAL_REVOKED)
    }
}

/// One approved project server a Harness session starts.
pub struct ApprovedProjectServer {
    /// `id` is the declared name; it prefixes the server's tool names.
    pub definition: McpServerDefinition,
    /// The vault id whose value fills the declared variables.
    pub credential_id: String,
    pub guard: LiveGuard,
}

impl ApprovedProjectServer {
    // #7517: where the tool definitions of this approval are recorded.
    #[must_use]
    pub fn approval_key(&self) -> ApprovalKey {
        ApprovalKey::project(&self.credential_id)
    }
}

/// The project servers one session starts, and what it reports about the rest.
#[derive(Default)]
pub struct LaunchPlan {
    pub servers: Vec<ApprovedProjectServer>,
    pub events: Vec<(&'static str, Value)>,
}

/// Why an approved-looking candidate is held, checked in the order an
/// operator would fix it.
fn held_reason(
    candidate: &Candidate,
    project_id: Uuid,
    book: &ApprovalBook,
    operator_ids: &std::collections::BTreeMap<String, McpServerDefinition>,
) -> Option<&'static str> {
    if book.approves(project_id, &candidate.name, &candidate.fingerprint) {
        return operator_ids
            .contains_key(&candidate.name)
            .then_some("name_conflict");
    }
    if book.live(project_id, &candidate.name).is_some() {
        return Some("changed");
    }
    Some("unapproved")
}

/// Decide which servers declared by `working_dir` start for a session of
/// `project_id`: only those whose exact definition the operator approved for
/// that project. Everything else is named in one `mcp_project_servers_pending`
/// event, which carries no command, argument or variable name. A session
/// without a project, or of the home project, starts none.
pub async fn launch_plan(
    store: &SharedStore,
    project_id: Option<Uuid>,
    working_dir: &Path,
) -> LaunchPlan {
    let mut plan = LaunchPlan::default();
    let Some(project_id) = project_id.filter(|id| !Project::is_home_id(*id)) else {
        return plan;
    };
    let (protected, book, operator_ids) = {
        let guard = store.lock().await;
        let mut protected = match agent_writable_roots(&guard) {
            Ok(protected) => protected,
            Err(error) => {
                // #8400: names the row and column, never a stored path.
                tracing::warn!(
                    %project_id,
                    unreadable_row = %unreadable_project_row(&guard),
                    %error,
                    "project mcp inventory unreadable; starting no project mcp server"
                );
                plan.events
                    .push(("mcp_project_inventory_unreadable", json!({})));
                return plan;
            }
        };
        protected.extend(
            guard
                .get_project(project_id)
                .ok()
                .flatten()
                .and_then(|project| project.path),
        );
        (
            protected,
            ApprovalBook::load(&guard),
            crate::mcp_config::load_enabled_definitions_lossy(&guard).0,
        )
    };
    // #7647: a definition may point into no place an agent writes (sandboxes, projects).
    let scan = scan_off_thread(working_dir.to_path_buf(), protected).await;
    if scan.candidates.is_empty() {
        return plan;
    }
    let Ok(book) = book else {
        plan.events
            .push(("mcp_project_approvals_unreadable", json!({})));
        return plan;
    };
    let mut held = Vec::new();
    for candidate in scan.candidates {
        let launch = match held_reason(&candidate, project_id, &book, &operator_ids) {
            Some(reason) => Err(reason),
            None => candidate.launch_definition(),
        };
        let definition = match launch {
            Ok(definition) => definition,
            Err(reason) => {
                held.push(json!({
                    "server_id": candidate.name,
                    "reason": reason,
                    "source": candidate.source.file(),
                    "fingerprint": &candidate.fingerprint[..FINGERPRINT_PREFIX_CHARS],
                }));
                continue;
            }
        };
        plan.servers.push(ApprovedProjectServer {
            definition,
            credential_id: project_mcp_credential_id(
                project_id,
                &candidate.name,
                &candidate.fingerprint,
            ),
            guard: LiveGuard {
                store: Arc::clone(store),
                root: working_dir.to_path_buf(),
                project_id,
                name: candidate.name,
                fingerprint: candidate.fingerprint,
            },
        });
    }
    if !held.is_empty() {
        let count = held.len();
        held.truncate(MAX_HELD_SERVERS_IN_EVENT);
        plan.events.push((
            "mcp_project_servers_pending",
            json!({"count": count, "servers": held}),
        ));
    }
    plan
}

pub(crate) async fn approved_connector_sources(
    store: &SharedStore,
    project_id: Option<Uuid>,
    working_dir: &Path,
) -> Vec<(String, ProjectMcpSource)> {
    let Some(project_id) = project_id.filter(|id| !Project::is_home_id(*id)) else {
        return Vec::new();
    };
    let (protected, book, operator_ids) = {
        let guard = store.lock().await;
        let Ok(mut protected) = agent_writable_roots(&guard) else {
            return Vec::new();
        };
        protected.extend(
            guard
                .get_project(project_id)
                .ok()
                .flatten()
                .and_then(|project| project.path),
        );
        (
            protected,
            ApprovalBook::load(&guard),
            crate::mcp_config::load_enabled_definitions_lossy(&guard).0,
        )
    };
    let scan = scan_off_thread(working_dir.to_path_buf(), protected).await;
    let Ok(book) = book else {
        return Vec::new();
    };
    let mut approved = Vec::new();
    for candidate in scan.candidates {
        if held_reason(&candidate, project_id, &book, &operator_ids).is_none()
            && candidate.launch_definition().is_ok()
        {
            approved.push((candidate.name, candidate.source));
        }
    }
    approved
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "mcp_project_tests.rs"]
mod tests;
