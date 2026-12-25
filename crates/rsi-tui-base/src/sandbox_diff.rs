//! The Sandbox Diff view's reader: what one session changed in its sandbox,
//! and the commands that bring a checked branch back to the project checkout.
//!
//! The agent writes the sandbox, so its config, attributes, hooks, refs and
//! file names are untrusted. No git process is started with the sandbox as
//! its repository. Every git call but one runs in a scratch repository this
//! module makes and removes: its own config, no attributes file, no hooks. It
//! borrows the sandbox's objects, a private copy of its index and its working
//! tree. The one other call asks the project checkout for its `HEAD`.
//!
//! Nothing here writes to the sandbox or to the project.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rsi_common::identity::old_harness::Property;
use uuid::Uuid;

/// Whose sandbox to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxDiffRequest {
    pub session_id: Uuid,
    /// The session row's `sandbox_root`.
    pub sandbox_root: Option<PathBuf>,
    /// The session row's `working_dir`: the project checkout.
    pub working_dir: PathBuf,
}

/// The bounds of one read.
#[derive(Debug, Clone)]
pub struct ReadLimits {
    /// The git program.
    pub program: PathBuf,
    /// The longest one git call may run before it is killed.
    pub call_timeout: Duration,
    /// The longest the whole read may run.
    pub total_timeout: Duration,
    /// Bytes kept of each diff.
    pub max_diff_bytes: usize,
    /// Lines kept of each diff.
    pub max_diff_lines: usize,
    /// Bytes kept of the status and of the commit list.
    pub max_list_bytes: usize,
    /// The largest index file that is copied.
    pub max_index_bytes: u64,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            program: PathBuf::from("git"),
            call_timeout: Duration::from_secs(4),
            total_timeout: Duration::from_secs(12),
            max_diff_bytes: 256 * 1024,
            max_diff_lines: 4000,
            max_list_bytes: 64 * 1024,
            max_index_bytes: 64 * 1024 * 1024,
        }
    }
}

/// The most commits listed.
pub const MAX_COMMITS_LISTED: usize = 50;
/// The commits listed when the start cannot be told.
pub const COMMITS_WITHOUT_A_START: usize = 10;
/// The most status rows listed.
pub const MAX_STATUS_ROWS: usize = 200;

/// One part of the view: its rows, and a line that explains what is missing
/// or where the rows were cut.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Part {
    pub rows: Vec<String>,
    pub note: Option<String>,
}

impl Part {
    fn explained(note: impl Into<String>) -> Self {
        Self {
            rows: Vec::new(),
            note: Some(note.into()),
        }
    }
}

/// The commands the operator copies. Built only from the session id, the two
/// paths of the session row and the commit id the view read from the
/// sandbox's `HEAD`. That id, checked as 40 or 64 lowercase hex, is the only
/// text from the sandbox in them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BringBack {
    /// Why no command is offered. The commands are then empty.
    pub refusal: Option<String>,
    /// The commit every command names: the sandbox's `HEAD` as this read
    /// found it. A commit made after the read is not brought in.
    pub pinned: String,
    pub inspect: String,
    pub bring_in: String,
    pub cherry_pick: String,
}

impl BringBack {
    fn none(why: &str) -> Self {
        Self {
            refusal: Some(format!("No command is offered: {why}.")),
            ..Self::default()
        }
    }
}

/// Why no command is offered when the read ended before it had a commit.
const NO_COMMIT_READ: &str =
    "no commit was read from the sandbox, and each command names the commit it brings";

/// What the view shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxReading {
    /// Why nothing of the sandbox is shown. The parts are then empty.
    pub refusal: Option<String>,
    /// The sandbox's `HEAD`, a full commit id.
    pub head: Option<String>,
    /// The branch line, in plain words.
    pub branch: String,
    /// Whether the sandbox is on `seed/<session id>`.
    pub branch_expected: bool,
    /// `status --short`.
    pub status: Part,
    /// The heading of the commit list.
    pub commits_heading: String,
    /// The session's commits, newest first.
    pub commits: Part,
    /// The diff of the session's commits.
    pub committed_diff: Part,
    /// The diff of the uncommitted changes.
    pub uncommitted_diff: Part,
    /// How the project checkout stands to the sandbox, in plain words.
    pub project: String,
    /// Whether the project checkout has commits the sandbox lacks.
    pub project_moved_on: bool,
    pub bring_back: BringBack,
}

/// The sandbox branch of a session: `refs/heads/seed/<session id>`.
#[must_use]
pub fn expected_ref(session_id: Uuid) -> String {
    format!(
        "refs/heads/{}/{session_id}",
        rsi_common::identity::BRANCH_PREFIX
    )
}

/// Text read from the sandbox as it may be drawn: a tab becomes four
/// blanks, and every other control character, bidirectional override and
/// line separator is spelled out, so it cannot move the cursor, hide text or
/// start a line.
#[must_use]
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        push_visible(&mut out, character);
    }
    out
}

fn push_visible(out: &mut String, character: char) {
    let code = u32::from(character);
    match character {
        '\t' => out.push_str("    "),
        '\u{7f}' => out.push_str("^?"),
        _ if code < 0x20 => {
            out.push('^');
            out.push(char::from_u32(code + 0x40).unwrap_or('?'));
        }
        _ if character.is_control() || reorders_or_breaks(character) => {
            out.push_str(&format!("<U+{code:04X}>"));
        }
        _ => out.push(character),
    }
}

const fn reorders_or_breaks(character: char) -> bool {
    matches!(
        character,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// `path` as one word of a POSIX shell command, in single quotes.
///
/// # Errors
/// The path is not absolute, is not UTF-8 or holds a control character
/// (a newline or NUL among them): no command is written for it.
pub fn shell_quote(what: &str, path: &Path) -> Result<String, String> {
    let Some(text) = path.to_str() else {
        return Err(format!(
            "{what} is not valid UTF-8, so it cannot be written as a command"
        ));
    };
    if !path.is_absolute() {
        return Err(format!(
            "{what} `{}` is not an absolute path",
            visible(text)
        ));
    }
    if text.chars().any(char::is_control) {
        return Err(format!(
            "{what} `{}` holds a control character (a newline, NUL or another), so it cannot be written as a safe command",
            visible(text)
        ));
    }
    Ok(format!("'{}'", text.replace('\'', "'\\''")))
}

/// What the operator's fetch starts in the sandbox, in place of
/// `git-upload-pack`. That program reads the sandbox's config, which the agent
/// writes. Git's upload-pack runs no hook and no program the config names,
/// with one exception: a promisor remote's `uploadpack` program, when an
/// object is missing and lazy fetching is on. Upload-pack turns lazy fetching
/// off for itself, but `GIT_NO_LAZY_FETCH=0` in the operator's environment
/// turns it on again. This option keeps it off whatever the environment says.
/// A git older than 2.45.0 does not know the option and stops.
const UPLOAD_PACK: &str = "git --no-lazy-fetch upload-pack";

/// The Bring-Back commands for one session. Each fetches the session's
/// branch and then names `head`, the commit the view read, so a commit the
/// session makes later is fetched and left alone.
#[must_use]
pub fn bring_back_commands(
    session_id: Uuid,
    working_dir: &Path,
    sandbox_root: &Path,
    head: &str,
) -> BringBack {
    if !is_object_id(head) {
        return BringBack::none("the commit to bring is not a full commit id");
    }
    let quoted = shell_quote("The project checkout", working_dir).and_then(|project| {
        shell_quote("The sandbox", sandbox_root).map(|sandbox| (project, sandbox))
    });
    let (project, sandbox) = match quoted {
        Ok(pair) => pair,
        Err(why) => return BringBack::none(&why),
    };
    let fetch = format!(
        "git -C {project} fetch --upload-pack='{UPLOAD_PACK}' {sandbox} {}",
        expected_ref(session_id)
    );
    BringBack {
        refusal: None,
        pinned: head.to_string(),
        inspect: format!("{fetch} && git -C {project} diff HEAD..{head}"),
        bring_in: format!("{fetch} && git -C {project} merge --ff-only {head}"),
        cherry_pick: format!("{fetch} && git -C {project} cherry-pick HEAD..{head}"),
    }
}

/// Reads the sandbox of `request` beside this host's old-harness property.
#[must_use]
pub fn read_sandbox(request: &SandboxDiffRequest, limits: &ReadLimits) -> SandboxReading {
    read_sandbox_beside(
        request,
        limits,
        rsi_common::identity::old_harness_property(),
    )
}

/// [`read_sandbox`] beside a stated old-harness `property`. No program is
/// started in, and no scratch is made in, a path the property holds.
#[must_use]
pub fn read_sandbox_beside(
    request: &SandboxDiffRequest,
    limits: &ReadLimits,
    property: &Property,
) -> SandboxReading {
    let Some(root) = request.sandbox_root.as_deref() else {
        return refused(format!(
            "This session has no sandbox: it runs in {} itself, so there is nothing to bring back.",
            shown(&request.working_dir)
        ));
    };
    let mut reading = SandboxReading {
        bring_back: BringBack::none(NO_COMMIT_READ),
        ..SandboxReading::default()
    };
    match read_into(&mut reading, request, root, limits, property) {
        Ok(()) => reading,
        Err(why) => SandboxReading {
            refusal: Some(why),
            bring_back: BringBack::none(NO_COMMIT_READ),
            ..SandboxReading::default()
        },
    }
}

fn refused(why: String) -> SandboxReading {
    SandboxReading {
        refusal: Some(why),
        bring_back: BringBack::none("there is no sandbox to fetch from"),
        ..SandboxReading::default()
    }
}

fn shown(path: &Path) -> String {
    visible(&path.to_string_lossy())
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Whether `text` is a full object id as git writes one.
fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64)
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn read_into(
    reading: &mut SandboxReading,
    request: &SandboxDiffRequest,
    root: &Path,
    limits: &ReadLimits,
    property: &Property,
) -> Result<(), String> {
    let git_dir = checked_git_dir(root, property)?;
    let head = read_head(&git_dir).map_err(|why| {
        format!("The sandbox's HEAD could not be read: {why}. Nothing else was read.")
    })?;
    let expected = expected_ref(request.session_id);
    reading.branch_expected = head.branch.as_deref() == Some(expected.as_str());
    reading.branch = branch_line(&head, &expected);
    let Some(id) = head.id else {
        reading.status =
            Part::explained("The branch has no commit yet, so there is nothing to compare.");
        reading.bring_back =
            BringBack::none("the branch has no commit yet, so there is nothing to bring back");
        return Ok(());
    };
    reading.head = Some(id.clone());
    let scratch = Scratch::make(&id, property).map_err(|why| {
        format!("The terminal could not make its scratch repository ({why}). No git was started.")
    })?;
    let reader = Reader {
        limits,
        scratch: &scratch,
        objects: git_dir.join("objects"),
        root: root.to_path_buf(),
        deadline: Instant::now() + limits.total_timeout,
        property,
    };
    reader.require_commit(&id)?;
    reading.bring_back = bring_back_commands(request.session_id, &request.working_dir, root, &id);
    let index = scratch.copy_index(&git_dir, limits.max_index_bytes);
    let project = reader.project(&request.working_dir, root);
    let start = reader.start(&project, &id);
    reader.fill_project(reading, &project, &start, &id, &request.working_dir);
    reader.fill_commits(reading, &start, &id);
    reader.fill_uncommitted(reading, &index);
    Ok(())
}

/// The sandbox's `.git`, when the sandbox is a directory this view may read
/// and keeps its git state in a directory of its own.
fn checked_git_dir(root: &Path, property: &Property) -> Result<PathBuf, String> {
    if !root.is_absolute() {
        return Err(format!(
            "The sandbox path {} is not absolute, so it is not read.",
            shown(root)
        ));
    }
    if let Some(owner) = property.overlaps(root) {
        return Err(format!(
            "The sandbox {} belongs to the old harness ({}); the seed starts no program there.",
            shown(root),
            shown(&owner)
        ));
    }
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "The sandbox {} is not a directory, so it is not read.",
                shown(root)
            ));
        }
        Err(_) => {
            return Err(format!(
                "The sandbox {} is not on disk: it was removed or never made.",
                shown(root)
            ));
        }
    }
    let git_dir = root.join(".git");
    match std::fs::symlink_metadata(&git_dir) {
        Ok(meta) if meta.is_dir() => Ok(git_dir),
        Ok(_) => Err(format!(
            "{} does not keep its git state in a directory of its own (.git is not a directory), so it is not read.",
            shown(root)
        )),
        Err(_) => Err(format!(
            "{} is not a git repository: it has no .git directory.",
            shown(root)
        )),
    }
}

fn branch_line(head: &Head, expected: &str) -> String {
    let expected_branch = expected.strip_prefix("refs/heads/").unwrap_or(expected);
    let warning = format!(
        "The commands below fetch {expected_branch}, which may not hold the commit read here; a command then stops and changes nothing in the checkout."
    );
    let Some(branch) = head.branch.as_deref() else {
        return format!("detached HEAD, not on the expected branch {expected_branch}. {warning}");
    };
    let name = visible(branch.strip_prefix("refs/heads/").unwrap_or(branch));
    if branch == expected {
        return format!("{name} (the expected branch of this session)");
    }
    format!("{name}, NOT the expected branch {expected_branch}. {warning}")
}

/// What the sandbox's `HEAD` names.
struct Head {
    /// The full name of the ref `HEAD` points at; `None` when detached.
    branch: Option<String>,
    /// The commit id, or `None` for a branch without a commit.
    id: Option<String>,
}

const SMALL_REF_BYTES: u64 = 1024;
const PACKED_REFS_BYTES: u64 = 8 * 1024 * 1024;

fn read_head(git_dir: &Path) -> Result<Head, String> {
    let text = read_text(&git_dir.join("HEAD"), SMALL_REF_BYTES)?;
    let text = text.trim();
    if is_object_id(text) {
        return Ok(Head {
            branch: None,
            id: Some(text.to_string()),
        });
    }
    let Some(name) = text.strip_prefix("ref:").map(str::trim) else {
        return Err("it is neither a branch nor a commit id".into());
    };
    if !is_plain_ref_name(name) {
        return Err("it names a ref this view does not follow".into());
    }
    Ok(Head {
        branch: Some(name.to_string()),
        id: resolve_ref(git_dir, name)?,
    })
}

/// A ref name that is a path below the git directory and nothing else.
fn is_plain_ref_name(name: &str) -> bool {
    name.starts_with("refs/")
        && name.len() <= 512
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn resolve_ref(git_dir: &Path, name: &str) -> Result<Option<String>, String> {
    let loose = git_dir.join(name);
    if directories_lead_to(git_dir, name)? && std::fs::symlink_metadata(&loose).is_ok() {
        return loose_ref(&loose).map(Some);
    }
    let packed = git_dir.join("packed-refs");
    if std::fs::symlink_metadata(&packed).is_err() {
        return Ok(None);
    }
    let text = read_text(&packed, PACKED_REFS_BYTES)?;
    Ok(text.lines().find_map(|line| {
        let (id, packed_name) = line.split_once(' ')?;
        (packed_name == name && is_object_id(id)).then(|| id.to_string())
    }))
}

fn loose_ref(loose: &Path) -> Result<String, String> {
    let text = read_text(loose, SMALL_REF_BYTES)?;
    let text = text.trim();
    if !is_object_id(text) {
        return Err("its branch does not hold a commit id".into());
    }
    Ok(text.to_string())
}

/// Whether every directory between the git directory and the loose file of
/// the ref `name` is on disk. A link or another file where one of them
/// should be is refused: the agent could point it anywhere, and the file
/// below it would be read from there.
fn directories_lead_to(git_dir: &Path, name: &str) -> Result<bool, String> {
    let mut parts: Vec<&str> = name.split('/').collect();
    parts.pop();
    let mut dir = git_dir.to_path_buf();
    for part in parts {
        dir.push(part);
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "{} is not a directory of its own (a link or another file stands there), so the branch below it is not read",
                    shown(&dir)
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(format!("{}: {error}", shown(&dir))),
        }
    }
    Ok(true)
}

fn read_text(path: &Path, cap: u64) -> Result<String, String> {
    let bytes = read_plain_file(path, cap)?;
    String::from_utf8(bytes).map_err(|_| format!("{} is not text", shown(path)))
}

/// At most `cap` bytes of a regular file. A symlink, a FIFO, a device or a
/// larger file is refused; on unix the open cannot follow a link or block.
fn read_plain_file(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    let name = shown(path);
    let before = std::fs::symlink_metadata(path).map_err(|error| format!("{name}: {error}"))?;
    if !before.is_file() {
        return Err(format!("{name} is not a regular file"));
    }
    let file = open_plain(path).map_err(|error| format!("{name}: {error}"))?;
    let opened = file
        .metadata()
        .map_err(|error| format!("{name}: {error}"))?;
    if !opened.is_file() {
        return Err(format!("{name} is not a regular file"));
    }
    if opened.len() > cap {
        return Err(format!("{name} is larger than {cap} bytes"));
    }
    let mut bytes = Vec::new();
    file.take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{name}: {error}"))?;
    if bytes.len() as u64 > cap {
        return Err(format!("{name} is larger than {cap} bytes"));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn open_plain(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn open_plain(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// The seed's build record at a sandbox's root. No terminal crate reaches
/// its constant: it is `BUILD_ENV_RECORD` in
/// crates/rsid-store/src/sandbox/execution_scratch.rs, line 27.
const BUILD_ENV_RECORD: &str = ".rsi-build-env.json";

/// The scratch repository's `info/exclude`: the two root entries the seed
/// itself keeps in a sandbox, in the lines the allocator writes into the
/// sandbox's own `info/exclude` (`exclude_build_env_record_against`, line 479
/// of the file above). The sandbox's file is the agent's to write, so it is
/// never read or copied.
fn own_exclude() -> String {
    format!(
        "/{BUILD_ENV_RECORD}\n/{}/\n",
        rsi_common::identity::SESSION_TEMP_DIR_NAME
    )
}

/// The scratch repository of one read, removed when the read ends.
struct Scratch {
    dir: PathBuf,
    property: Property,
}

impl Scratch {
    fn make(head: &str, property: &Property) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("seed-diff-{}", Uuid::new_v4()));
        let absolute = std::path::absolute(&dir).map_err(|error| error.to_string())?;
        if let Some(owner) = property.overlaps(&absolute) {
            return Err(format!(
                "the temporary directory {} belongs to the old harness ({})",
                shown(&absolute),
                shown(&owner)
            ));
        }
        make_private_dir(&absolute).map_err(|error| error.to_string())?;
        let scratch = Self {
            dir: absolute,
            property: property.clone(),
        };
        scratch.fill(head).map_err(|error| error.to_string())?;
        Ok(scratch)
    }

    /// Writes the scratch repository's files. Its config sets `sparseCheckout`,
    /// which reads a sparse sandbox as git reads it: a path the copied index
    /// marks skip-worktree is compared when it is on disk, and stays unlisted
    /// when it is not. The sandbox's own setting and patterns are never read.
    fn fill(&self, head: &str) -> std::io::Result<()> {
        for name in ["refs", "objects", "work", "home", "info"] {
            std::fs::create_dir(self.dir.join(name))?;
        }
        std::fs::write(self.dir.join("info").join("exclude"), own_exclude())?;
        std::fs::write(self.dir.join("HEAD"), format!("{head}\n"))?;
        std::fs::write(self.dir.join("global-config"), "")?;
        let (version, extension) = match head.len() {
            64 => (1, "[extensions]\n\tobjectFormat = sha256\n"),
            _ => (0, ""),
        };
        std::fs::write(
            self.dir.join("config"),
            format!(
                "[core]\n\trepositoryformatversion = {version}\n\tbare = false\n\tfsmonitor = false\n\tuntrackedCache = false\n\tlogAllRefUpdates = false\n\tsparseCheckout = true\n{extension}[gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n[diff]\n\tautoRefreshIndex = false\n"
            ),
        )
    }

    /// Copies the sandbox's index into the scratch, so git never opens the
    /// sandbox's own index file.
    fn copy_index(&self, git_dir: &Path, cap: u64) -> Result<(), String> {
        let source = git_dir.join("index");
        if std::fs::symlink_metadata(&source).is_err() {
            return Ok(());
        }
        let bytes = read_plain_file(&source, cap)?;
        std::fs::write(self.index(), bytes).map_err(|error| error.to_string())
    }

    fn index(&self) -> PathBuf {
        self.dir.join("index")
    }

    fn empty_tree(&self) -> PathBuf {
        self.dir.join("work")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = rsi_common::identity::remove_dir_all_beside(&self.dir, &self.property);
    }
}

#[cfg(unix)]
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

/// What one git call gave.
struct Answer {
    stdout: Vec<u8>,
    /// More than the cap was written; the child was killed.
    cut: bool,
    /// The exit code; `None` when the child was killed.
    code: Option<i32>,
    stderr: String,
}

/// Why a git call gave nothing.
enum Failure {
    NotStarted(String),
    TimedOut(Duration),
    OutOfTime,
}

impl Failure {
    fn words(&self, limits: &ReadLimits) -> String {
        match self {
            Self::NotStarted(error) => format!("git could not be started ({error})"),
            Self::TimedOut(after) => format!(
                "git did not answer within {} s and was stopped",
                after.as_secs_f32()
            ),
            Self::OutOfTime => format!(
                "the view's time limit of {} s had passed",
                limits.total_timeout.as_secs_f32()
            ),
        }
    }
}

/// The project checkout, as far as it could be read.
struct Project {
    /// Its `HEAD` commit and its object directory.
    head: Result<(String, PathBuf), String>,
}

/// Where the session's commits start.
enum Start {
    /// The newest commit the sandbox shares with the project checkout.
    At(String),
    Unknown(String),
}

struct Reader<'a> {
    limits: &'a ReadLimits,
    scratch: &'a Scratch,
    objects: PathBuf,
    root: PathBuf,
    deadline: Instant,
    property: &'a Property,
}

/// The options every git call carries, before its subcommand.
const EVERY_CALL: [&str; 4] = [
    "--no-pager",
    "--no-optional-locks",
    "-c",
    "core.fsmonitor=false",
];

impl Reader<'_> {
    /// The environment a child may have, without any `GIT_` variable.
    fn base_env(&self) -> Vec<(OsString, OsString)> {
        rsi_common::identity::old_harness::env_for_child(self.property)
            .into_iter()
            .filter(|(name, _)| {
                !name
                    .to_string_lossy()
                    .to_ascii_uppercase()
                    .starts_with("GIT_")
            })
            .collect()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.limits.program);
        command
            .env_clear()
            .envs(self.base_env())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_PAGER", "cat")
            .env("LC_ALL", "C")
            .args(EVERY_CALL)
            .arg("-c")
            .arg(config_path(
                "core.hooksPath",
                &self.scratch.dir.join("no-hooks"),
            ));
        command
    }

    /// A git command in the scratch repository, over the sandbox's objects.
    /// `tree` is its working tree and its directory.
    fn scratch_command(&self, tree: &Path, more_objects: Option<&Path>) -> Command {
        let mut command = self.command();
        command
            .current_dir(tree)
            .env("GIT_DIR", &self.scratch.dir)
            .env("GIT_WORK_TREE", tree)
            .env("GIT_OBJECT_DIRECTORY", &self.objects)
            .env("GIT_INDEX_FILE", self.scratch.index())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.scratch.dir.join("global-config"))
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("HOME", self.scratch.dir.join("home"))
            .env("XDG_CONFIG_HOME", self.scratch.dir.join("home"))
            .arg("-c")
            .arg(config_path(
                "core.attributesFile",
                &self.scratch.dir.join("no-attributes"),
            ));
        if let Some(objects) = more_objects {
            command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects);
        }
        command
    }

    fn run(&self, command: &mut Command, cap: usize) -> Result<Answer, Failure> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::OutOfTime);
        }
        run_bounded(command, cap, left.min(self.limits.call_timeout))
    }

    /// The text of a call that must succeed, or why it did not.
    fn text(&self, command: &mut Command, cap: usize) -> Result<String, String> {
        let answer = self
            .run(command, cap)
            .map_err(|failure| failure.words(self.limits))?;
        if answer.cut {
            return Err(format!("git wrote more than {cap} bytes"));
        }
        if answer.code != Some(0) {
            return Err(format!("git said: {}", last_line(&answer.stderr)));
        }
        Ok(String::from_utf8_lossy(&answer.stdout).into_owned())
    }

    /// The whole lines of a list, and whether it was cut at `cap` bytes.
    fn list(&self, command: &mut Command, cap: usize) -> Result<(String, bool), String> {
        let answer = self
            .run(command, cap)
            .map_err(|failure| failure.words(self.limits))?;
        if !answer.cut && answer.code != Some(0) {
            return Err(format!("git said: {}", last_line(&answer.stderr)));
        }
        let mut bytes = answer.stdout.as_slice();
        if answer.cut {
            let whole = bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |at| at + 1);
            bytes = &bytes[..whole];
        }
        Ok((String::from_utf8_lossy(bytes).into_owned(), answer.cut))
    }

    fn require_commit(&self, id: &str) -> Result<(), String> {
        let mut command = self.scratch_command(&self.scratch.empty_tree(), None);
        command.args(["cat-file", "-t", id]);
        let kind = self.text(&mut command, 64).map_err(|why| {
            format!(
                "The sandbox's HEAD {} could not be read as a commit: {why}. Nothing else was read.",
                short(id)
            )
        })?;
        if kind.trim() != "commit" {
            return Err(format!(
                "The sandbox's HEAD {} is not a commit. Nothing else was read.",
                short(id)
            ));
        }
        Ok(())
    }

    /// The project checkout's `HEAD` and object directory, asked of the
    /// project itself. Not asked when the checkout lies in the sandbox or in
    /// the old harness's property.
    fn project(&self, working_dir: &Path, root: &Path) -> Project {
        Project {
            head: self.project_head(working_dir, root),
        }
    }

    fn project_head(&self, working_dir: &Path, root: &Path) -> Result<(String, PathBuf), String> {
        if !working_dir.is_absolute() {
            return Err(format!("its path {} is not absolute", shown(working_dir)));
        }
        if working_dir.starts_with(root) {
            return Err("it lies inside the sandbox".into());
        }
        if let Some(owner) = self.property.overlaps(working_dir) {
            return Err(format!("it belongs to the old harness ({})", shown(&owner)));
        }
        if !working_dir.is_dir() {
            return Err("it is not on disk".into());
        }
        let mut command = self.command();
        command.current_dir(working_dir).args([
            "rev-parse",
            "--git-path",
            "objects",
            "HEAD^{commit}",
        ]);
        let text = self.text(&mut command, 8 * 1024)?;
        let mut lines = text.lines();
        let (Some(objects), Some(head)) = (lines.next(), lines.next()) else {
            return Err("git gave no HEAD for it".into());
        };
        if !is_object_id(head) {
            return Err("its HEAD is not a commit".into());
        }
        Ok((head.to_string(), working_dir.join(objects)))
    }

    fn start(&self, project: &Project, head: &str) -> Start {
        let (project_head, objects) = match &project.head {
            Ok(pair) => pair,
            Err(why) => {
                return Start::Unknown(format!("the project checkout could not be asked: {why}"));
            }
        };
        if project_head.len() != head.len() {
            return Start::Unknown(
                "the project and the sandbox use different object formats".into(),
            );
        }
        let mut command = self.scratch_command(&self.scratch.empty_tree(), Some(objects));
        command.args(["merge-base", project_head.as_str(), head]);
        match self.run(&mut command, 256) {
            Err(failure) => Start::Unknown(failure.words(self.limits)),
            Ok(answer) => {
                let text = String::from_utf8_lossy(&answer.stdout);
                let id = text.trim();
                if answer.code != Some(0) || !is_object_id(id) {
                    return Start::Unknown(
                        "the sandbox shares no commit with the project checkout".into(),
                    );
                }
                Start::At(id.to_string())
            }
        }
    }

    fn fill_project(
        &self,
        reading: &mut SandboxReading,
        project: &Project,
        start: &Start,
        head: &str,
        working_dir: &Path,
    ) {
        let place = shown(working_dir);
        let (Ok((project_head, _)), Start::At(start)) = (&project.head, start) else {
            reading.project = format!(
                "How {place} stands to the sandbox is not known. Run the inspect command first."
            );
            return;
        };
        if project_head == head {
            reading.project = format!(
                "{place} is already at the sandbox's commit {}: there is nothing to bring in.",
                short(head)
            );
            return;
        }
        if start == project_head {
            reading.project = format!(
                "{place} is at {}, the commit the session started from: the bring-in command fast-forwards it.",
                short(project_head)
            );
            return;
        }
        reading.project_moved_on = true;
        reading.project = format!(
            "{place} has moved on to {} since the session started at {}: a fast-forward is refused. Use the cherry-pick command, or merge by hand.",
            short(project_head),
            short(start)
        );
    }

    fn fill_commits(&self, reading: &mut SandboxReading, start: &Start, head: &str) {
        let (range, most, explained) = match start {
            Start::At(start) if start == head => {
                reading.commits_heading = format!(
                    "Commits ahead of the start {} (the newest commit shared with the project checkout): none",
                    short(start)
                );
                reading.committed_diff = Part::explained("The session has made no commit.");
                return;
            }
            Start::At(start) => {
                reading.commits_heading = format!(
                    "Commits ahead of the start {} (the newest commit shared with the project checkout)",
                    short(start)
                );
                (format!("{start}..{head}"), MAX_COMMITS_LISTED, None)
            }
            Start::Unknown(why) => {
                reading.commits_heading = format!("Last {COMMITS_WITHOUT_A_START} commits");
                (
                    head.to_string(),
                    COMMITS_WITHOUT_A_START,
                    Some(format!(
                        "The session's starting commit cannot be told ({why}), so these are the newest commits of the branch, not only the session's."
                    )),
                )
            }
        };
        reading.commits = self.commit_list(&range, most, explained);
        let Start::At(start) = start else {
            reading.committed_diff = Part::explained(
                "The diff of the session's commits is not shown: its starting commit cannot be told.",
            );
            return;
        };
        let mut command = self.scratch_command(&self.scratch.empty_tree(), None);
        command.args(DIFF).args([start.as_str(), head, "--"]);
        reading.committed_diff = self.diff(&mut command);
    }

    fn commit_list(&self, range: &str, most: usize, note: Option<String>) -> Part {
        let mut command = self.scratch_command(&self.scratch.empty_tree(), None);
        command.args([
            "log",
            "--no-show-signature",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-decorate",
            "--no-notes",
            "--format=%H%x09%s",
        ]);
        command.arg(format!("--max-count={}", most + 1));
        command.args([range, "--"]);
        let (text, cut) = match self.list(&mut command, self.limits.max_list_bytes) {
            Ok(list) => list,
            Err(why) => return Part::explained(format!("The commits are not shown: {why}.")),
        };
        let mut rows: Vec<String> = text.lines().filter_map(commit_row).collect();
        let more = cut || rows.len() > most;
        rows.truncate(most);
        let note = match (more, note) {
            (_, Some(note)) => Some(note),
            (true, None) => Some(format!("Only the newest {most} commits are listed.")),
            (false, None) => None,
        };
        Part { rows, note }
    }

    fn fill_uncommitted(&self, reading: &mut SandboxReading, index: &Result<(), String>) {
        if let Err(why) = index {
            let note = format!(
                "Uncommitted changes are not shown: the sandbox's index could not be copied ({why})."
            );
            reading.status = Part::explained(note.clone());
            reading.uncommitted_diff = Part::explained(note);
            return;
        }
        reading.status = self.status();
        let mut command = self.scratch_command(&self.root, None);
        command.args(DIFF).args(["HEAD", "--"]);
        reading.uncommitted_diff = self.diff(&mut command);
    }

    fn status(&self) -> Part {
        let mut command = self.scratch_command(&self.root, None);
        command.args([
            "status",
            "--short",
            "--ignore-submodules=all",
            "--untracked-files=all",
            "--no-column",
            "--no-renames",
        ]);
        let (text, cut) = match self.list(&mut command, self.limits.max_list_bytes) {
            Ok(list) => list,
            Err(why) => {
                return Part::explained(format!("Uncommitted changes are not shown: {why}."));
            }
        };
        let mut rows: Vec<String> = text.lines().map(visible).collect();
        if rows.is_empty() && !cut {
            return Part::explained(
                "Nothing is uncommitted: the working tree matches the last commit.",
            );
        }
        let note = (cut || rows.len() > MAX_STATUS_ROWS).then(|| {
            format!(
                "Only the first {} rows are listed.",
                rows.len().min(MAX_STATUS_ROWS)
            )
        });
        rows.truncate(MAX_STATUS_ROWS);
        Part { rows, note }
    }

    fn diff(&self, command: &mut Command) -> Part {
        let answer = match self.run(command, self.limits.max_diff_bytes) {
            Ok(answer) => answer,
            Err(failure) => {
                return Part::explained(format!(
                    "The diff is not shown: {}.",
                    failure.words(self.limits)
                ));
            }
        };
        if !answer.cut && answer.code != Some(0) {
            return Part::explained(format!(
                "The diff is not shown: git said: {}.",
                last_line(&answer.stderr)
            ));
        }
        cut_diff(&answer, self.limits)
    }
}

/// The options of both diffs.
const DIFF: [&str; 7] = [
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--no-renames",
    "--ignore-submodules=all",
    "--submodule=short",
];

fn config_path(key: &str, path: &Path) -> OsString {
    let mut value = OsString::from(format!("{key}="));
    value.push(path);
    value
}

fn last_line(stderr: &str) -> String {
    let line = stderr.lines().rev().find(|line| !line.trim().is_empty());
    visible(line.unwrap_or("nothing").trim())
}

fn commit_row(line: &str) -> Option<String> {
    let (id, subject) = line.split_once('\t')?;
    if !is_object_id(id) {
        return None;
    }
    let subject: String = visible(subject).chars().take(200).collect();
    Some(format!("{} {subject}", short(id)))
}

/// The rows of a diff, cut at the byte cap and at the line cap, with the
/// line that says where.
fn cut_diff(answer: &Answer, limits: &ReadLimits) -> Part {
    let mut bytes = answer.stdout.as_slice();
    let mut note = None;
    if answer.cut {
        bytes = &bytes[..bytes.len().min(limits.max_diff_bytes)];
        let whole_lines = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1);
        bytes = &bytes[..whole_lines];
        note = Some(format!(
            "--- cut at {} bytes: the diff is longer and the rest is not shown ---",
            limits.max_diff_bytes
        ));
    }
    let text = String::from_utf8_lossy(bytes);
    let mut rows: Vec<String> = text.lines().map(visible).collect();
    if rows.len() > limits.max_diff_lines {
        rows.truncate(limits.max_diff_lines);
        note = Some(format!(
            "--- cut at {} lines: the diff is longer and the rest is not shown ---",
            limits.max_diff_lines
        ));
    }
    if rows.is_empty() && note.is_none() {
        note = Some("No difference.".into());
    }
    Part { rows, note }
}

/// One stream of a child: at most `cap` bytes, and whether more came.
struct Stream {
    stdout: bool,
    bytes: Vec<u8>,
    more: bool,
}

/// Reads a stream to its end. Past the cap the standard output is dropped,
/// which ends a child that keeps writing; the error output is read on and
/// discarded, so the child never waits on it.
fn read_stream(source: impl Read, cap: usize, stdout: bool, to: &mpsc::Sender<Stream>) {
    let mut bytes = Vec::new();
    let mut limited = source.take(cap as u64 + 1);
    let _ = limited.read_to_end(&mut bytes);
    let more = bytes.len() > cap;
    bytes.truncate(cap);
    if more && !stdout {
        let _ = std::io::copy(&mut limited.into_inner(), &mut std::io::sink());
    }
    let _ = to.send(Stream {
        stdout,
        bytes,
        more,
    });
}

const STDERR_BYTES: usize = 8 * 1024;

/// Runs `command` with no input, keeps at most `cap` bytes of its output and
/// kills it when it runs longer than `timeout` or writes more than `cap`.
fn run_bounded(command: &mut Command, cap: usize, timeout: Duration) -> Result<Answer, Failure> {
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| Failure::NotStarted(error.to_string()))?;
    let (to, from) = mpsc::channel();
    let mut waiting = 0;
    if let Some(stdout) = child.stdout.take() {
        let to = to.clone();
        std::thread::spawn(move || read_stream(stdout, cap, true, &to));
        waiting += 1;
    }
    if let Some(stderr) = child.stderr.take() {
        let to = to.clone();
        std::thread::spawn(move || read_stream(stderr, STDERR_BYTES, false, &to));
        waiting += 1;
    }
    drop(to);
    let deadline = started + timeout;
    let mut answer = Answer {
        stdout: Vec::new(),
        cut: false,
        code: None,
        stderr: String::new(),
    };
    while waiting > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(stream) = from.recv_timeout(left) else {
            stop(&mut child);
            return Err(Failure::TimedOut(timeout));
        };
        waiting -= 1;
        if !stream.stdout {
            answer.stderr = String::from_utf8_lossy(&stream.bytes).into_owned();
            continue;
        }
        answer.cut = stream.more;
        answer.stdout = stream.bytes;
        if answer.cut {
            stop(&mut child);
            return Ok(answer);
        }
    }
    match wait_until(&mut child, deadline) {
        Some(code) => {
            answer.code = code;
            Ok(answer)
        }
        None => {
            stop(&mut child);
            Err(Failure::TimedOut(timeout))
        }
    }
}

/// The exit code of `child` once it ends, or `None` when it has not ended by
/// `deadline`. The inner `None` is a child ended by a signal.
fn wait_until(child: &mut Child, deadline: Instant) -> Option<Option<i32>> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            _ => return None,
        }
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// How one row of the view is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Heading,
    Text,
    /// An explanation: what is missing, refused or cut.
    Note,
    FileHeader,
    Hunk,
    Added,
    Removed,
    Command,
    SelectedCommand,
}

/// One row of the view, before wrapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewRow {
    pub kind: RowKind,
    pub text: String,
}

fn row(kind: RowKind, text: impl Into<String>) -> ViewRow {
    ViewRow {
        kind,
        text: text.into(),
    }
}

/// The open Sandbox Diff view.
#[derive(Debug)]
pub struct SandboxDiffView {
    pub request: SandboxDiffRequest,
    /// Which opening this is. A result of another opening is dropped.
    pub opening: u64,
    /// `None` while the sandbox is being read.
    pub reading: Option<SandboxReading>,
    /// The first wrapped row drawn.
    pub scroll: usize,
    /// The largest useful `scroll`, set when the view is drawn.
    pub max_scroll: std::sync::atomic::AtomicUsize,
    /// The selected Bring-Back command.
    pub selected: usize,
    /// Set by a key that selects a command, and unset by a key that scrolls.
    /// While it is set every draw, which alone knows where the rows wrap,
    /// moves `scroll` so that the selected command is on the screen: the
    /// draw after the key, and a draw at another size after it.
    pub show_selected: bool,
}

/// The line the view shows while its sandbox is read.
pub const READING_LINE: &str = "Reading the sandbox...";

impl SandboxDiffView {
    #[must_use]
    pub fn reading(request: SandboxDiffRequest, opening: u64) -> Self {
        Self {
            request,
            opening,
            reading: None,
            scroll: 0,
            max_scroll: std::sync::atomic::AtomicUsize::new(0),
            selected: 0,
            show_selected: false,
        }
    }

    /// Says that the sandbox is being read again, for the opening `opening`.
    /// The selected command, the scroll and whether the view shows the
    /// selected command are kept for the result.
    pub fn read_again(&mut self, opening: u64) {
        self.opening = opening;
        self.reading = None;
    }

    /// Takes the result of a read. The selected command stays selected when
    /// the result still offers it; otherwise the first command is selected.
    /// The scroll is left as it was, and the draw bounds it; a view that
    /// shows its selected command goes on showing it.
    pub fn take(&mut self, reading: SandboxReading) {
        self.reading = Some(reading);
        if self.selected < self.commands().len() {
            return;
        }
        self.selected = 0;
    }

    /// The Bring-Back commands on offer, each with its name.
    #[must_use]
    pub fn commands(&self) -> Vec<(&'static str, &str)> {
        let Some(reading) = &self.reading else {
            return Vec::new();
        };
        let offer = &reading.bring_back;
        if offer.refusal.is_some() {
            return Vec::new();
        }
        let mut commands = vec![
            ("inspect", offer.inspect.as_str()),
            ("bring in", offer.bring_in.as_str()),
        ];
        if reading.project_moved_on {
            commands.push(("cherry-pick", offer.cherry_pick.as_str()));
        }
        commands
    }

    /// The selected command and its name.
    #[must_use]
    pub fn selected_command(&self) -> Option<(&'static str, &str)> {
        self.commands().get(self.selected).copied()
    }

    /// Selects the next command, the first after the last, and asks the
    /// draws from now on to show it.
    pub fn select_next(&mut self) {
        self.select_after(1);
    }

    /// Selects the previous command, the last before the first, and asks the
    /// draws from now on to show it.
    pub fn select_previous(&mut self) {
        let count = self.commands().len();
        self.select_after(count.saturating_sub(1));
    }

    fn select_after(&mut self, steps: usize) {
        let count = self.commands().len();
        if count == 0 {
            return;
        }
        self.selected = (self.selected + steps) % count;
        self.show_selected = true;
    }

    /// Scrolls by `rows` wrapped rows. While the sandbox is being read there
    /// is nothing to scroll, and the place is kept for the result.
    pub fn scroll_by(&mut self, rows: isize) {
        if self.reading.is_none() {
            return;
        }
        self.show_selected = false;
        let most = self.max_scroll.load(std::sync::atomic::Ordering::Relaxed);
        self.scroll = self.scroll.saturating_add_signed(rows).min(most);
    }

    /// Scrolls to the first row, under the rule of `scroll_by`.
    pub fn scroll_to_top(&mut self) {
        if self.reading.is_none() {
            return;
        }
        self.show_selected = false;
        self.scroll = 0;
    }

    /// The first wrapped row to draw. The renderer calls it at every draw
    /// with what only it knows: `most`, the largest useful scroll, `height`,
    /// the wrapped rows the body shows, and `selected`, the first wrapped row
    /// of the selected command and how many rows it has.
    ///
    /// The scroll moves only while the view shows its selected command: from
    /// a key that selects until a key that scrolls. It then moves by as
    /// little as puts the whole command on the screen, so a draw that finds
    /// it there moves nothing, and a draw at another size brings it back. A
    /// command with more rows than the body starts on the top row. While the
    /// sandbox is being read the stored scroll is not touched.
    pub fn settle_scroll(
        &mut self,
        most: usize,
        height: usize,
        selected: Option<(usize, usize)>,
    ) -> usize {
        let shown = self.scroll.min(most);
        if self.reading.is_none() {
            return shown;
        }
        self.scroll = shown;
        let Some((first, count)) = selected.filter(|_| self.show_selected) else {
            return shown;
        };
        self.scroll = scroll_that_shows(shown, first, count, height).min(most);
        self.scroll
    }

    /// Every row of the view, top to bottom.
    #[must_use]
    pub fn rows(&self) -> Vec<ViewRow> {
        let mut rows = vec![row(RowKind::Heading, "Sandbox")];
        let place = self
            .request
            .sandbox_root
            .as_deref()
            .map_or_else(|| "none".to_string(), shown);
        rows.push(row(RowKind::Text, format!("  {place}")));
        let Some(reading) = &self.reading else {
            rows.push(row(RowKind::Note, format!("  {READING_LINE}")));
            return rows;
        };
        if let Some(why) = &reading.refusal {
            rows.push(row(RowKind::Note, format!("  {why}")));
            self.push_bring_back(&mut rows, reading);
            return rows;
        }
        rows.push(row(RowKind::Heading, "Branch"));
        let kind = match reading.branch_expected {
            true => RowKind::Text,
            false => RowKind::Note,
        };
        rows.push(row(kind, format!("  {}", reading.branch)));
        rows.push(row(RowKind::Heading, "Uncommitted (status --short)"));
        push_part(&mut rows, &reading.status, |_| RowKind::Text);
        if !reading.commits_heading.is_empty() {
            rows.push(row(RowKind::Heading, reading.commits_heading.clone()));
            push_part(&mut rows, &reading.commits, |_| RowKind::Text);
        }
        self.push_bring_back(&mut rows, reading);
        if reading.head.is_none() {
            return rows;
        }
        rows.push(row(RowKind::Heading, "Diff: the session's commits"));
        push_part(&mut rows, &reading.committed_diff, diff_kind);
        rows.push(row(
            RowKind::Heading,
            "Diff: uncommitted changes (untracked files are listed above, not shown here)",
        ));
        push_part(&mut rows, &reading.uncommitted_diff, diff_kind);
        rows
    }

    fn push_bring_back(&self, rows: &mut Vec<ViewRow>, reading: &SandboxReading) {
        if self.request.working_dir.as_os_str().is_empty() {
            return;
        }
        rows.push(row(
            RowKind::Heading,
            format!("Bring back into {}", shown(&self.request.working_dir)),
        ));
        if !reading.project.is_empty() {
            rows.push(row(RowKind::Text, format!("  {}", reading.project)));
        }
        if let Some(why) = &reading.bring_back.refusal {
            rows.push(row(RowKind::Note, format!("  {why}")));
            return;
        }
        rows.push(row(
            RowKind::Text,
            format!(
                "  Each command brings exactly commit {}, the sandbox's HEAD when this view read it. Commits made after this read are not brought in: press r to read again first.",
                short(&reading.bring_back.pinned)
            ),
        ));
        for (index, (name, command)) in self.commands().into_iter().enumerate() {
            let (kind, mark) = match index == self.selected {
                true => (RowKind::SelectedCommand, '>'),
                false => (RowKind::Command, ' '),
            };
            rows.push(row(kind, format!("{mark} {name}: {command}")));
        }
        rows.push(row(
            RowKind::Text,
            "  Tab and Shift-Tab select a command and y copies it. Nothing runs from this view.",
        ));
    }
}

/// The scroll nearest to `scroll` that shows the wrapped rows from `first` to
/// `first + count` in a body of `height` rows. Rows that do not all fit start
/// on the top row.
fn scroll_that_shows(scroll: usize, first: usize, count: usize, height: usize) -> usize {
    if count >= height || first < scroll {
        return first;
    }
    let end = first + count;
    if end > scroll + height {
        return end - height;
    }
    scroll
}

fn push_part(rows: &mut Vec<ViewRow>, part: &Part, kind: impl Fn(&str) -> RowKind) {
    for text in &part.rows {
        rows.push(row(kind(text), format!("  {text}")));
    }
    if let Some(note) = &part.note {
        rows.push(row(RowKind::Note, format!("  {note}")));
    }
}

fn diff_kind(line: &str) -> RowKind {
    if line.starts_with("diff --git") || line.starts_with("+++") || line.starts_with("---") {
        return RowKind::FileHeader;
    }
    match line.as_bytes().first() {
        Some(b'@') => RowKind::Hunk,
        Some(b'+') => RowKind::Added,
        Some(b'-') => RowKind::Removed,
        _ => RowKind::Text,
    }
}

#[cfg(test)]
mod tests;
