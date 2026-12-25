//! #7512: project instruction files (`AGENTS.md`, `CLAUDE.md`) for Harness sessions.
//!
//! The Claude and Codex CLIs read a repository's instruction files themselves. The Harness
//! loop has no CLI, so it loads them here, the same way:
//!
//! - **At launch** the files on the way from the repository root (the first ancestor of the
//!   working directory holding `.git`) down to the working directory are appended to the
//!   system prompt, root first, at most [`ROOT_CHAIN_MAX_BYTES`] in all. The system prompt is
//!   composed again on every turn and the files are read again with it, like a CLI that starts
//!   once per turn; within a turn the front never changes.
//! - **Nested files** (below the working directory) are added at the end of the conversation
//!   the first time the session reads or writes a file in their directory: appended to that
//!   read's result, or, for a write, returned in place of the write, which is not applied, so
//!   the model sees the file before anything it writes there. The front of the conversation is
//!   never edited, so the provider's cached prefix stays valid.
//! - **A reset keeps them.** Each file is rendered as one tagged block; the blocks a session
//!   has seen are recovered from its history at the start of every turn, and after a
//!   compaction any block no longer in the history is appended to the compaction summary
//!   (newest first, at most [`KEPT_MAX_BYTES`]), which a continued session rebuilds too.
//!   Recovery reads only system messages and tool results, and keeps a block only when the
//!   file on disk renders the same block today (#7535): a tool result can contain any text,
//!   so a planted block can neither hide a real file nor reach the summary.
//!
//! Reads are bounded and symlink-safe, the same rule as
//! `rsi_common::harness_eval_profile::load` (#7525): a file is read only when
//! `symlink_metadata` says it is a regular file, it is opened without following a symlink
//! (`rsi_common::asset_fs::open_regular_file_nofollow`, #7535), and never past its cap. A symlinked
//! instruction file is never followed; the common `CLAUDE.md -> AGENTS.md` alias is therefore
//! counted once, through its target. Two regular files with the same text are counted once.
//!
//! [`InstructionMode`] is the experiment arm (none, root file, root with nested files); a
//! bench session in a task container gets [`InstructionMode::None`].

use crate::compaction::CompactionRecord;
use crate::stream::StreamEvent;
use crate::types::{ChatMessage, MessageRole, ToolContentBlock};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};

pub use rsi_common::harness_eval_profile::InstructionMode;

/// The file names read in each directory, in this order.
pub const FILE_NAMES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
/// The most text the launch chain (root to working directory) adds, in bytes.
pub const ROOT_CHAIN_MAX_BYTES: usize = 32 * 1024;
/// The most text one nested file adds, in bytes.
pub const NESTED_FILE_MAX_BYTES: usize = 32 * 1024;
/// The most block text one compaction adds back to its summary (#7535): the launch chain's
/// budget plus room for the tags and note of the newest file, so one maximal nested file
/// always fits.
pub const KEPT_MAX_BYTES: usize = ROOT_CHAIN_MAX_BYTES + 4 * 1024;
/// Subtype of the `system` stream event a load reports (a visible System row).
pub const LOADED_EVENT_SUBTYPE: &str = "project_instructions";

const OPEN_PREFIX: &str = "<project_instructions path=\"";
const CLOSE_TAG: &str = "</project_instructions>";
const ROOT_INTRO: &str = "The repository's instruction files follow (AGENTS.md, CLAUDE.md), \
from the repository root to the working directory. Follow them. A file in a deeper directory \
is added when you first read or write in that directory; where two files disagree, the deeper \
one governs its directory.";
const KEPT_INTRO: &str = "Instruction files this session loaded earlier, kept across the reset:";

/// One loaded file: its path relative to the repository root and its rendered block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedFile {
    pub path: String,
    pub bytes: u64,
    pub truncated: bool,
    pub block: String,
}

/// What the loop does with one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallInstructions {
    None,
    // #7966: a read; [`ProjectInstructions::read_note`] words what to append once its step ran.
    Append(Vec<LoadedFile>),
    /// A write into a directory whose instructions the model has not seen: do not run it;
    /// this text is its (error) result.
    DeferWrite(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Touch {
    Read,
    Write,
}

/// The instruction files of one Harness run.
#[derive(Debug)]
pub struct ProjectInstructions {
    mode: InstructionMode,
    /// Canonical repository root and working directory; `None` when the working directory
    /// cannot be resolved (nothing is loaded then).
    root: Option<PathBuf>,
    working_dir: Option<PathBuf>,
    /// `(path relative to the root, rendered block)` of every file this session has seen,
    /// oldest first.
    loaded: Vec<(String, String)>,
    /// Directories already examined this run.
    examined: HashMap<PathBuf, Vec<LoadedFile>>,
    /// Paths first loaded by an earlier call of the current batch.
    batch_loaded: BTreeSet<String>,
    /// Files loaded since the last [`Self::take_loaded_event`].
    pending_report: Vec<LoadedFile>,
}

impl ProjectInstructions {
    /// Start a run: recover the files `history` already shows, then append the launch chain
    /// to its leading system message (inserting one when there is none); a message that
    /// already holds the same chain is left as it is.
    pub fn start(
        mode: InstructionMode,
        working_dir: &Path,
        history: &mut Vec<ChatMessage>,
    ) -> Self {
        let working_dir = working_dir.canonicalize().ok();
        let root = working_dir.as_deref().map(repository_root);
        let mut run = Self {
            mode,
            root,
            working_dir,
            loaded: Vec::new(),
            examined: HashMap::new(),
            batch_loaded: BTreeSet::new(),
            pending_report: Vec::new(),
        };
        // #7535: a block in the history is only a candidate. Any tool result or summary can
        // repeat text, so a block counts as loaded only when the file on disk renders the
        // same block today.
        for (path, block) in recover(history) {
            if run.expected_block(&path).as_deref() == Some(block.as_str()) {
                run.mark_loaded(path, block);
            }
        }
        if mode == InstructionMode::None {
            return run;
        }
        let chain = run.launch_chain();
        if chain.is_empty() {
            return run;
        }
        let blocks: Vec<&str> = chain.iter().map(|file| file.block.as_str()).collect();
        let addition = format!("{ROOT_INTRO}\n\n{}", blocks.join("\n\n"));
        match history.first_mut() {
            Some(first) if first.role == MessageRole::System => {
                if !first.content.contains(&addition) {
                    first.content = if first.content.is_empty() {
                        addition
                    } else {
                        format!("{}\n\n{addition}", first.content)
                    };
                }
            }
            _ => history.insert(0, ChatMessage::system(addition)),
        }
        for file in chain {
            run.mark_loaded(file.path.clone(), file.block.clone());
            run.pending_report.push(file);
        }
        run
    }

    /// The `system` stream event naming the files loaded since the last call (none: `None`).
    /// It is persisted as a System row, which history rebuilds ignore.
    pub fn take_loaded_event(&mut self, trigger: &str) -> Option<StreamEvent> {
        if self.pending_report.is_empty() {
            return None;
        }
        let files = std::mem::take(&mut self.pending_report);
        let named: Vec<String> = files
            .iter()
            .map(|file| {
                let cut = if file.truncated { ", truncated" } else { "" };
                format!("{} ({} bytes{cut})", file.path, file.bytes)
            })
            .collect();
        Some(StreamEvent {
            event_type: "system".into(),
            data: json!({
                "subtype": LOADED_EVENT_SUBTYPE,
                "content": format!(
                    "[harness] project instructions loaded ({}, {trigger}): {}",
                    self.mode.as_str(),
                    named.join(", ")
                ),
                "data": {
                    "mode": self.mode.as_str(),
                    "trigger": trigger,
                    "files": files.iter().map(|file| json!({
                        "path": file.path,
                        "bytes": file.bytes,
                        "truncated": file.truncated,
                    })).collect::<Vec<_>>(),
                },
            }),
        })
    }

    /// Start one tool batch: files loaded by its calls count as seen only from the next batch
    /// for writes, so a write never runs beside the read that first shows its directory's file.
    pub fn begin_batch(&mut self) {
        self.batch_loaded.clear();
    }

    /// What to do with one call of the current batch. Files it loads are marked seen.
    pub fn on_call(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        history: &[ChatMessage],
    ) -> CallInstructions {
        if self.mode != InstructionMode::Nested {
            return CallInstructions::None;
        }
        let Some(touch) = touch_kind(name) else {
            return CallInstructions::None;
        };
        let mut fresh = Vec::new();
        let mut shown_this_batch = BTreeSet::new();
        for requested in touched_paths(name, args) {
            for dir in self.nested_dirs(&requested) {
                for file in self.examine(&dir) {
                    if self.batch_loaded.contains(&file.path) {
                        shown_this_batch.insert(file.path.clone());
                    } else if !self.is_loaded(&file.path)
                        && !fresh.iter().any(|seen: &LoadedFile| seen.path == file.path)
                    {
                        if read_in_history(history, &file.block) {
                            self.mark_loaded(file.path, file.block);
                        } else {
                            fresh.push(file);
                        }
                    }
                }
            }
        }
        for file in &fresh {
            self.mark_loaded(file.path.clone(), file.block.clone());
            self.batch_loaded.insert(file.path.clone());
        }
        self.pending_report.extend(fresh.iter().cloned());
        let blocks: Vec<&str> = fresh.iter().map(|file| file.block.as_str()).collect();
        match touch {
            Touch::Read if fresh.is_empty() => CallInstructions::None,
            Touch::Read => CallInstructions::Append(fresh),
            Touch::Write if fresh.is_empty() && shown_this_batch.is_empty() => {
                CallInstructions::None
            }
            Touch::Write => {
                let mut text = String::from(
                    "Error: not applied. This directory has instruction files you had not seen; \
                     nothing was written. Read them, then send the call again if it still \
                     follows them.",
                );
                if !shown_this_batch.is_empty() {
                    let earlier: Vec<&str> = shown_this_batch.iter().map(String::as_str).collect();
                    text.push_str(&format!(
                        "\nShown with an earlier result of this step: {}.",
                        earlier.join(", ")
                    ));
                }
                if !blocks.is_empty() {
                    text.push_str("\n\n");
                    text.push_str(&blocks.join("\n\n"));
                }
                CallInstructions::DeferWrite(text)
            }
        }
    }

    // #7966: `reads` are the step's successful `(arguments, output)` pairs; a file one shows is not appended again.
    pub fn read_note(&mut self, files: Vec<LoadedFile>, reads: &[(&str, &str)]) -> Option<String> {
        let (shown, unseen): (Vec<_>, Vec<_>) = files.into_iter().partition(|file| {
            reads.iter().any(|(arguments, output)| {
                names_instruction_file(arguments) && shows_file(output, &file.block)
            })
        });
        self.pending_report
            .retain(|file| !shown.iter().any(|seen| seen.path == file.path));
        if unseen.is_empty() {
            return None;
        }
        let blocks: Vec<&str> = unseen.iter().map(|file| file.block.as_str()).collect();
        Some(format!(
            "[harness] Instruction files for this directory, shown on first access. Follow \
             them for work here.\n\n{}",
            blocks.join("\n\n")
        ))
    }

    /// After a compaction: append every block this session saw that the rewritten history
    /// no longer holds to the compaction summary, in the live history and in `record` (which
    /// is persisted, so a continued session rebuilds the same marker).
    ///
    /// #7535: at most [`KEPT_MAX_BYTES`] of blocks are added, newest first. A file that does
    /// not fit is forgotten, so the next read or write in its directory shows it again.
    pub fn reinstate(&mut self, history: &mut Vec<ChatMessage>, record: &mut CompactionRecord) {
        let texts: Vec<String> = history.iter().map(text_of).collect();
        let missing: Vec<usize> = (0..self.loaded.len())
            .filter(|&index| {
                let block = &self.loaded[index].1;
                !texts.iter().any(|text| text.contains(block.as_str()))
                    && !read_in_history(history, block)
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        let mut budget = KEPT_MAX_BYTES;
        let mut kept = BTreeSet::new();
        for &index in missing.iter().rev() {
            let size = self.loaded[index].1.len();
            if size <= budget {
                budget -= size;
                kept.insert(index);
            }
        }
        let blocks: Vec<String> = kept
            .iter()
            .map(|&index| self.loaded[index].1.clone())
            .collect();
        let forget: BTreeSet<usize> = missing
            .into_iter()
            .filter(|index| !kept.contains(index))
            .collect();
        let mut index = 0;
        self.loaded.retain(|_| {
            index += 1;
            !forget.contains(&(index - 1))
        });
        if blocks.is_empty() {
            return;
        }
        let addition = format!("{KEPT_INTRO}\n\n{}", blocks.join("\n\n"));
        crate::compaction::append_to_summary(history, record, &addition);
    }

    /// The paths of every file this session has seen, relative to the repository root.
    #[must_use]
    pub fn loaded_paths(&self) -> Vec<&str> {
        let mut paths: Vec<&str> = self.loaded.iter().map(|(path, _)| path.as_str()).collect();
        paths.sort_unstable();
        paths
    }

    fn is_loaded(&self, path: &str) -> bool {
        self.loaded.iter().any(|(known, _)| known == path)
    }

    /// Record `path` as seen, as the newest file.
    fn mark_loaded(&mut self, path: String, block: String) {
        self.loaded.retain(|(known, _)| *known != path);
        self.loaded.push((path, block));
    }

    /// The block this run renders for `path` (relative to the root) from the file on disk
    /// today; `None` when `path` is not an instruction file in a real directory of the
    /// repository (a `..`, absolute or symlinked component, or another file name).
    fn expected_block(&mut self, path: &str) -> Option<String> {
        let root = self.root.clone()?;
        let relative = Path::new(path);
        if !relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return None;
        }
        let name = relative.file_name()?.to_str()?;
        if !FILE_NAMES.contains(&name) {
            return None;
        }
        let dir = root.join(relative.parent()?);
        if dir.canonicalize().ok()? != dir {
            return None;
        }
        self.examine(&dir)
            .into_iter()
            .find(|file| file.path == path)
            .map(|file| file.block)
    }

    /// The files from the root down to the working directory, inside the chain budget.
    fn launch_chain(&self) -> Vec<LoadedFile> {
        let (Some(root), Some(working_dir)) = (self.root.as_deref(), self.working_dir.as_deref())
        else {
            return Vec::new();
        };
        let mut dirs: Vec<&Path> = working_dir
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
            .collect();
        dirs.reverse();
        let mut budget = ROOT_CHAIN_MAX_BYTES;
        let mut chain = Vec::new();
        for dir in dirs {
            chain.extend(dir_files(root, dir, &mut budget, true));
        }
        chain
    }

    /// Directories below the working directory, outermost first, down to the directory of
    /// `requested` (a path as the tool resolves it).
    fn nested_dirs(&self, requested: &str) -> Vec<PathBuf> {
        let Some(working_dir) = self.working_dir.as_deref() else {
            return Vec::new();
        };
        let Ok(target) = crate::paths::resolve_sandboxed_path(working_dir, requested) else {
            return Vec::new();
        };
        let Some(parent) = target.parent() else {
            return Vec::new();
        };
        let mut dirs: Vec<PathBuf> = parent
            .ancestors()
            .take_while(|dir| *dir != working_dir && dir.starts_with(working_dir))
            .map(Path::to_path_buf)
            .collect();
        dirs.reverse();
        dirs
    }

    /// The instruction files of a directory below the working directory, each read to at
    /// most [`NESTED_FILE_MAX_BYTES`]; read once per run.
    fn examine(&mut self, dir: &Path) -> Vec<LoadedFile> {
        let Some(root) = self.root.as_deref() else {
            return Vec::new();
        };
        self.examined
            .entry(dir.to_path_buf())
            .or_insert_with(|| {
                let mut cap = NESTED_FILE_MAX_BYTES;
                dir_files(root, dir, &mut cap, false)
            })
            .clone()
    }
}

/// The instruction files of `dir`, read within `budget` bytes. With `shared` each file
/// spends the budget (the launch chain); otherwise every file gets the whole budget.
fn dir_files(root: &Path, dir: &Path, budget: &mut usize, shared: bool) -> Vec<LoadedFile> {
    let mut files: Vec<LoadedFile> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    for name in FILE_NAMES {
        let path = dir.join(name);
        let Some((text, bytes, truncated)) = read_bounded(&path, *budget) else {
            continue;
        };
        if texts.contains(&text) {
            continue;
        }
        if shared {
            *budget = budget.saturating_sub(text.len());
        }
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        files.push(LoadedFile {
            block: render_block(&relative, &text, bytes, truncated),
            path: relative,
            bytes,
            truncated,
        });
        texts.push(text);
    }
    files
}

/// The repository root of a canonical working directory: the first ancestor holding a
/// `.git` entry, or the working directory itself when none does (a bare directory never
/// adopts files from an unrelated parent). Like git, the walk never climbs into a directory
/// named in `GIT_CEILING_DIRECTORIES` (job units set it so fixtures stay hermetic).
fn repository_root(working_dir: &Path) -> PathBuf {
    let ceilings: Vec<PathBuf> = rsi_common::identity::env_var_os("GIT_CEILING_DIRECTORIES")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    for dir in working_dir.ancestors() {
        if std::fs::symlink_metadata(dir.join(".git")).is_ok() {
            return dir.to_path_buf();
        }
        if dir
            .parent()
            .is_some_and(|parent| ceilings.iter().any(|ceiling| ceiling == parent))
        {
            break;
        }
    }
    working_dir.to_path_buf()
}

/// Read a regular, non-symlink file to at most `cap` bytes: `(text, file bytes, truncated)`.
/// A missing file, a symlink, a non-file, an unreadable or an empty file is `None`.
fn read_bounded(path: &Path, cap: usize) -> Option<(String, u64, bool)> {
    if !std::fs::symlink_metadata(path).ok()?.file_type().is_file() || cap == 0 {
        return None;
    }
    // #7535: a file swapped for a symlink after the check above is refused by the open, and
    // the size comes from the opened handle.
    let file = rsi_common::asset_fs::open_regular_file_nofollow(path).ok()?;
    let meta = file.metadata().ok()?;
    let mut buffer = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    file.take(limit).read_to_end(&mut buffer).ok()?;
    let truncated = buffer.len() > cap;
    buffer.truncate(cap);
    let text = match String::from_utf8(buffer) {
        Ok(text) => text,
        Err(error) => {
            let valid = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            if truncated && bytes.len().saturating_sub(valid) < 4 {
                bytes.truncate(valid);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
    };
    if text.trim().is_empty() {
        return None;
    }
    let bytes = meta
        .len()
        .max(u64::try_from(text.len()).unwrap_or(u64::MAX));
    Some((text, bytes, truncated))
}

/// One file as the model sees it. The file's own text cannot open or close a block.
fn render_block(path: &str, text: &str, bytes: u64, truncated: bool) -> String {
    let body = escape_tags(text);
    let note = if truncated {
        format!("\n[truncated: the first part of a {bytes}-byte file]")
    } else {
        String::new()
    };
    format!(
        "{OPEN_PREFIX}{path}\">\n{}{note}\n{CLOSE_TAG}",
        body.trim_end()
    )
}

fn escape_tags(text: &str) -> String {
    text.replace("</project_instructions", "&lt;/project_instructions")
        .replace("<project_instructions", "&lt;project_instructions")
}

// #7966: a result counts as a read of an instruction file only when its call named one.
fn names_instruction_file(arguments: &str) -> bool {
    FILE_NAMES.iter().any(|name| arguments.contains(name))
}

fn read_in_history(history: &[ChatMessage], block: &str) -> bool {
    let naming: BTreeSet<&str> = history
        .iter()
        .flat_map(|message| &message.tool_calls)
        .filter(|call| names_instruction_file(&call.arguments))
        .map(|call| call.id.as_str())
        .collect();
    history.iter().any(|message| {
        !message.is_error
            && message
                .tool_call_id
                .as_deref()
                .is_some_and(|id| naming.contains(id))
            && message.role == MessageRole::Tool
            && shows_file(&message.visible_tool_text(), block)
    })
}

// #7966: the whole file, as a shell prints it or as `read_file` numbers its lines.
fn shows_file(output: &str, block: &str) -> bool {
    let inner = block.split_once('\n').map_or("", |(_, rest)| rest);
    let inner = inner.strip_suffix(CLOSE_TAG).unwrap_or(inner).trim_end();
    let body = match inner.rsplit_once("\n[truncated: ") {
        Some((body, note)) if note.ends_with("-byte file]") => body,
        _ => inner,
    };
    let body = body.replace('\r', "");
    if body.is_empty() {
        return false;
    }
    let plain = output.replace('\r', "");
    let unnumbered: Vec<&str> = plain.split('\n').map(strip_line_number).collect();
    [escape_tags(&plain), escape_tags(&unnumbered.join("\n"))]
        .iter()
        .any(|text| text.contains(&body))
}

fn strip_line_number(line: &str) -> &str {
    match line.split_once('\t') {
        Some((number, rest))
            if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            rest
        }
        _ => line,
    }
}

/// The text of a message as the model sees it (typed tool blocks decoded).
fn text_of(message: &ChatMessage) -> String {
    if message.role == MessageRole::Tool {
        message.visible_tool_text()
    } else {
        message.content.clone()
    }
}

/// Every `(path, block)` the history's system messages and tool results show, in history
/// order. User and assistant text is never read. These are candidates only (#7535): a tool
/// result or a summary can repeat any text, so [`ProjectInstructions::start`] keeps a block
/// only when the file on disk renders the same block.
fn recover(history: &[ChatMessage]) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for message in history {
        if !matches!(message.role, MessageRole::System | MessageRole::Tool) {
            continue;
        }
        let text = text_of(message);
        let mut rest = text.as_str();
        while let Some(start) = rest.find(OPEN_PREFIX) {
            let candidate = &rest[start..];
            let Some(end) = candidate.find(CLOSE_TAG) else {
                break;
            };
            let block = &candidate[..end + CLOSE_TAG.len()];
            let path = candidate[OPEN_PREFIX.len()..]
                .split('"')
                .next()
                .unwrap_or_default();
            if !path.is_empty() {
                found.push((path.to_string(), block.to_string()));
            }
            rest = &candidate[end + CLOSE_TAG.len()..];
        }
    }
    found
}

fn touch_kind(name: &str) -> Option<Touch> {
    match name {
        "read_file" => Some(Touch::Read),
        "write_file" | "file_edit" | "apply_patch" => Some(Touch::Write),
        _ => None,
    }
}

/// The file paths one read or write call names.
fn touched_paths(name: &str, args: &serde_json::Value) -> Vec<String> {
    if name != "apply_patch" {
        return args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(|path| vec![path.to_string()])
            .unwrap_or_default();
    }
    let patch = args
        .as_str()
        .or_else(|| args.get("patch").and_then(serde_json::Value::as_str))
        .unwrap_or_default();
    patch
        .lines()
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            [
                "*** Add File: ",
                "*** Update File: ",
                "*** Delete File: ",
                "*** Move to: ",
            ]
            .iter()
            .find_map(|prefix| line.strip_prefix(prefix))
            .map(|path| path.trim().to_string())
        })
        .filter(|path| !path.is_empty())
        .collect()
}

/// Append `text` to a tool result, keeping typed blocks typed.
pub fn append_to_result(message: &mut ChatMessage, text: &str) {
    if message.has_typed_tool_blocks() {
        let mut blocks = message.tool_blocks();
        blocks.push(ToolContentBlock::Text {
            text: text.to_string(),
        });
        let id = message.tool_call_id.clone().unwrap_or_default();
        *message = ChatMessage::tool_result_blocks(id, blocks, message.is_error);
    } else {
        message.content.push_str("\n\n");
        message.content.push_str(text);
    }
}

#[cfg(test)]
#[path = "instruction_files_tests.rs"]
mod tests;
