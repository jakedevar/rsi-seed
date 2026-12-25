//! Undo and redo (`u`, `CTRL-R`, `U`, `g-`, `g+`, counts), ported from
//! neovim's `undo.c` (#6585 S7).
//!
//! The engine keeps its own linear history instead of tui-textarea's (which
//! records every primitive edit and keeps 50). It is built from the buffer
//! itself: at each command boundary the lines are compared with the copy
//! taken at the previous boundary, and a difference becomes one entry (the
//! changed rows before and after). So one normal-mode command is one step,
//! an insert session together with the command that started it (`ciwfoo<Esc>`,
//! `ohi<Esc>`) is one step, and a cursor key in insert mode splits the session
//! (neovim's `stop_arrow` / `u_sync`). Edits made outside the engine (a paste
//! from the app, the file viewer reloading) become a step of their own.
//!
//! Entries keep neovim's `uh_cursor`: the cursor where the change began.
//! An undo or redo puts the cursor back there, the way neovim's
//! `u_undoredo` does.
//!
//! The history is linear (PM decision 4 on #6585): a new change drops the
//! redo list, so `g-` / `g+` walk the same steps as `u` / `CTRL-R`.

use super::edit_ops::replace_rows;
use super::marks::LineShift;
use super::motions::move_cursor_to;
use super::range::{OpRange, char_len, clamp_normal_cursor};
use crate::textarea_cursor::CursorPos;
use ratatui_textarea::TextArea;

/// neovim's default 'undolevels'.
pub const UNDO_LEVELS: usize = 1000;

/// One undoable change: rows `start..start + after.len()` hold `after`, and
/// held `before` until the change.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UndoEntry {
    start: usize,
    before: Vec<String>,
    after: Vec<String>,
    /// Where the change began (neovim's `uh_cursor`).
    cursor: (usize, usize),
}

/// The line `U` restores (neovim's `b_u_line_ptr` / `_lnum` / `_colnr`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct SavedLine {
    row: usize,
    text: String,
    col: usize,
}

/// An insert session not yet closed into an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Session {
    /// Where the session's first edit happened, once it has one.
    cursor: Option<(usize, usize)>,
}

/// The engine's undo history for one buffer.
#[derive(Debug, Clone, Default)]
pub struct UndoHistory {
    /// The buffer as of the last boundary; `None` until first seen.
    synced: Option<Vec<String>>,
    entries: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    session: Option<Session>,
    /// Where the running command's change starts, noted by the operators
    /// (`db` and `ciw` start before the cursor; neovim's `oap->start`).
    change_start: Option<(usize, usize)>,
    line: Option<SavedLine>,
    /// Changes filed since the marks last moved for them (#6585 S11).
    shifts: Vec<LineShift>,
    /// `amend` files only what changed since the last step for the marks.
    mute_shifts: bool,
    /// The rows the last undo or redo put back.
    last_step: Option<(usize, usize)>,
}

impl UndoHistory {
    /// Steps `u` can take back.
    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.entries.len()
    }

    /// Steps `CTRL-R` can redo.
    #[must_use]
    pub fn redo_depth(&self) -> usize {
        self.redo.len()
    }

    /// A normal-mode key is about to run. Closes an insert session that
    /// ended without [`Self::close_session`] and files edits made outside
    /// the engine as their own step. Returns the cursor before the key.
    pub(super) fn begin_command(&mut self, textarea: &TextArea<'static>) -> (usize, usize) {
        if self.synced.is_none() {
            self.synced = Some(textarea.lines().to_vec());
        } else if self.session.is_some() {
            self.close_session(textarea);
        } else {
            self.commit(textarea, None, false);
        }
        self.change_start = None;
        textarea.cursor_pos()
    }

    /// The normal-mode key ran. A changed buffer is one step, begun at the
    /// operator's start or else at `cursor_before`; a key that entered
    /// insert mode opens a session the step will also cover.
    pub(super) fn end_command(
        &mut self,
        textarea: &TextArea<'static>,
        cursor_before: (usize, usize),
        entered_insert: bool,
    ) {
        let start = self.change_start.take().unwrap_or(cursor_before);
        if entered_insert {
            let changed = self.synced.as_deref() != Some(textarea.lines());
            self.session = Some(Session {
                cursor: changed.then_some(start),
            });
        } else {
            self.commit(textarea, Some(start), false);
        }
    }

    /// Note where the running command's change starts (the operator range
    /// start; the first one noted wins).
    pub(super) fn note_change_start(&mut self, pos: (usize, usize)) {
        self.change_start.get_or_insert(pos);
    }

    /// Note a visual-mode change over `range`: it starts at the selection
    /// start, or at column 0 of the first line for `V`.
    pub(super) fn note_visual_start(&mut self, range: &OpRange) {
        self.note_change_start(match *range {
            OpRange::Chars { start, .. } => (start.row, start.col),
            OpRange::Lines { first, .. } => (first, 0),
        });
    }

    /// An insert-mode key is about to edit: start tracking the buffer and
    /// the session if nothing has yet.
    pub fn before_insert_key(&mut self, textarea: &TextArea<'static>) {
        if self.synced.is_none() {
            self.synced = Some(textarea.lines().to_vec());
        }
        self.session.get_or_insert(Session { cursor: None });
    }

    /// An insert-mode key ran with the cursor at `cursor_before`: the first
    /// key that changed the text sets where the session began.
    pub fn after_insert_key(
        &mut self,
        textarea: &TextArea<'static>,
        cursor_before: (usize, usize),
    ) {
        if let Some(session) = self.session.as_mut()
            && session.cursor.is_none()
            && self.synced.as_deref() != Some(textarea.lines())
        {
            session.cursor = Some(cursor_before);
        }
    }

    /// A cursor key in insert mode: what was typed so far is one step, and
    /// typing after it starts another (`:h ins-special-special`).
    pub fn split_session(&mut self, textarea: &TextArea<'static>) {
        if self.session.is_some() {
            self.close_session(textarea);
            self.session = Some(Session { cursor: None });
        }
    }

    /// Insert mode ended: the session (and the command that opened it)
    /// becomes one step.
    pub fn close_session(&mut self, textarea: &TextArea<'static>) {
        let session = self.session.take();
        if self.synced.is_none() {
            self.synced = Some(textarea.lines().to_vec());
            return;
        }
        self.commit(textarea, session.and_then(|s| s.cursor), true);
    }

    /// Fold an edit the owner made right after a command (a one-line form
    /// field joining a pasted line break) into that command's step.
    pub fn amend(&mut self, textarea: &TextArea<'static>) {
        if self.session.is_some() {
            return;
        }
        let Some(last) = self.entries.pop() else {
            self.commit(textarea, None, false);
            return;
        };
        let Some(synced) = self.synced.as_mut() else {
            self.entries.push(last);
            return;
        };
        if synced.as_slice() == textarea.lines() {
            self.entries.push(last);
            return;
        }
        let line = self.line.clone();
        // The marks move for what changed since the last step only.
        self.commit(textarea, None, false);
        if let (Some(extra), Some(synced)) = (self.entries.pop(), self.synced.as_mut()) {
            synced.splice(extra.start..extra.start + extra.after.len(), extra.before);
        }
        let Some(synced) = self.synced.as_mut() else {
            self.entries.push(last);
            return;
        };
        self.mute_shifts = true;
        // Back to the buffer before the last step, then file both as one.
        synced.splice(last.start..last.start + last.after.len(), last.before);
        self.commit(textarea, Some(last.cursor), false);
        self.line = line;
        self.mute_shifts = false;
    }

    /// The changes filed since the last call, for the marks (#6585 S11).
    pub(super) fn take_shifts(&mut self) -> Vec<LineShift> {
        std::mem::take(&mut self.shifts)
    }

    /// The rows the last undo or redo put back (start, count), for the
    /// `'[` and `']` marks.
    pub(super) fn take_last_step(&mut self) -> Option<(usize, usize)> {
        self.last_step.take()
    }

    /// Forget everything (the owner put a new buffer in place).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// File the difference between the synced copy and the buffer as one
    /// step begun at `cursor` (or the first changed character), and update
    /// the line `U` restores. `insert` marks an insert session.
    fn commit(
        &mut self,
        textarea: &TextArea<'static>,
        cursor: Option<(usize, usize)>,
        insert: bool,
    ) {
        let Some(synced) = self.synced.as_mut() else {
            self.synced = Some(textarea.lines().to_vec());
            return;
        };
        let now = textarea.lines();
        if synced.as_slice() == now {
            return;
        }
        let prefix = synced.iter().zip(now).take_while(|(a, b)| a == b).count();
        let room = synced.len().min(now.len()) - prefix;
        let suffix = synced
            .iter()
            .rev()
            .zip(now.iter().rev())
            .take(room)
            .take_while(|(a, b)| a == b)
            .count();
        let before = synced[prefix..synced.len() - suffix].to_vec();
        let after = now[prefix..now.len() - suffix].to_vec();
        if !self.mute_shifts {
            // How far a pure insert or delete could sit higher among
            // identical lines (the marks take the cursor's place there).
            let (lines, k): (&[String], usize) = if after.is_empty() {
                (synced.as_slice(), before.len())
            } else {
                (now, after.len())
            };
            let slide = if before.is_empty() || after.is_empty() {
                (1..=prefix)
                    .take_while(|s| lines[prefix - s] == lines[prefix - s + k])
                    .count()
            } else {
                0
            };
            self.shifts.push(LineShift {
                start: prefix,
                before: before.clone(),
                after: after.clone(),
                slide,
                insert,
            });
        }
        let synced = self.synced.as_mut().expect("synced");
        synced.splice(prefix..synced.len() - suffix, after.iter().cloned());
        let cursor = cursor.unwrap_or_else(|| {
            let col = match (before.first(), after.first()) {
                (Some(old), Some(new)) => old
                    .chars()
                    .zip(new.chars())
                    .take_while(|(a, b)| a == b)
                    .count(),
                _ => 0,
            };
            (prefix, col)
        });
        let entry = UndoEntry {
            start: prefix,
            before,
            after,
            cursor,
        };
        self.save_line(&entry, insert);
        self.entries.push(entry);
        if self.entries.len() > UNDO_LEVELS {
            self.entries.remove(0);
        }
        self.redo.clear();
    }

    /// neovim's `u_saveline` / `u_clearline`: a change to one line keeps
    /// that line's old text for `U` (unless it is the line already kept); a
    /// whole-line delete, or an insert session that adds or removes lines,
    /// leaves nothing for `U`. Other changes leave it as it was.
    fn save_line(&mut self, entry: &UndoEntry, insert: bool) {
        match (entry.before.as_slice(), entry.after.len()) {
            ([old], 1) => {
                if self
                    .line
                    .as_ref()
                    .is_none_or(|line| line.row != entry.start)
                {
                    self.line = Some(SavedLine {
                        row: entry.start,
                        text: old.clone(),
                        col: if entry.cursor.0 == entry.start {
                            entry.cursor.1
                        } else {
                            0
                        },
                    });
                }
            }
            (before, after) if before.len() != after && (insert || after == 0) => {
                self.line = None;
            }
            _ => {}
        }
    }

    /// `[count]u` (`undo == true`) or `[count]CTRL-R`: false when there was
    /// nothing to undo or redo. `curswant` is the column to keep when the
    /// cursor lands on another line than the change began on.
    pub(super) fn step(
        &mut self,
        textarea: &mut TextArea<'static>,
        undo: bool,
        count: usize,
        curswant: Option<usize>,
    ) -> bool {
        // Whatever happened since the last boundary is a step first.
        self.begin_command(textarea);
        let mut done = false;
        for _ in 0..count.max(1) {
            let (from, to) = if undo {
                (&mut self.entries, &mut self.redo)
            } else {
                (&mut self.redo, &mut self.entries)
            };
            let Some(entry) = from.pop() else {
                break;
            };
            let (old, new) = if undo {
                (&entry.after, &entry.before)
            } else {
                (&entry.before, &entry.after)
            };
            self.shifts.push(LineShift {
                start: entry.start,
                before: old.clone(),
                after: new.clone(),
                slide: 0,
                insert: false,
            });
            self.last_step = Some((entry.start, new.len()));
            u_undoredo(
                textarea,
                entry.start,
                old.len(),
                new,
                entry.cursor,
                curswant,
            );
            to.push(entry);
            done = true;
        }
        self.synced = Some(textarea.lines().to_vec());
        done
    }

    /// `U`: put back the kept line, keeping the text it replaces so the
    /// next `U` redoes it (neovim's `u_undoline`). The swap is itself a
    /// change `u` takes back. False when no line is kept.
    pub(super) fn undo_line(&mut self, textarea: &mut TextArea<'static>) -> bool {
        let Some(line) = self.line.as_mut() else {
            return false;
        };
        if line.row >= textarea.lines().len() {
            return false;
        }
        let current = textarea.lines()[line.row].clone();
        let (row, col) = textarea.cursor_pos();
        replace_rows(
            textarea,
            line.row,
            line.row,
            std::slice::from_ref(&line.text),
        );
        line.text = current;
        let target = line.col;
        if row == line.row {
            line.col = col;
        }
        move_cursor_to(textarea, line.row, target);
        clamp_normal_cursor(textarea);
        true
    }
}

/// Replace the `old_len` rows from `start` with `new`, and place the cursor
/// as neovim's `u_undoredo` does: on `uh_cursor` when its line is inside
/// the change, else on the first line that differs; then on `uh_cursor`'s
/// column if the cursor is on its line, else on `curswant` ('nostartofline').
fn u_undoredo(
    textarea: &mut TextArea<'static>,
    start: usize,
    old_len: usize,
    new: &[String],
    uh_cursor: (usize, usize),
    curswant: Option<usize>,
) {
    let fallback_col = curswant.unwrap_or_else(|| textarea.cursor_pos().1);
    // neovim's line numbers: `top` is the line above the change.
    let top = start;
    let uh_lnum = uh_cursor.0 + 1;
    let mut row = if uh_lnum >= top && uh_lnum <= top + new.len() + 1 {
        uh_cursor.0
    } else {
        let lines = textarea.lines();
        let same = new
            .iter()
            .take(old_len)
            .enumerate()
            .take_while(|(i, line)| lines.get(start + i) == Some(line))
            .count();
        if same == new.len() { top } else { top + same }
    };
    replace_lines(textarea, start, old_len, new);
    let len = textarea.lines().len();
    row = row.min(len - 1);
    if uh_cursor.0 + 1 == row && row > 0 {
        row -= 1;
    }
    let col = if uh_cursor.0 == row {
        uh_cursor.1
    } else {
        fallback_col
    };
    let col = col.min(char_len(textarea.lines(), row).saturating_sub(1));
    move_cursor_to(textarea, row, col);
}

/// Replace rows `start..start + old_len` with `new` (either may be empty).
/// The rows are widened by a neighbouring line when one side is empty, so
/// the edit is one in-place text replacement.
fn replace_lines(textarea: &mut TextArea<'static>, start: usize, old_len: usize, new: &[String]) {
    let lines = textarea.lines();
    let n = lines.len();
    if old_len > 0 && !new.is_empty() {
        replace_rows(textarea, start, start + old_len - 1, new);
        return;
    }
    if old_len == 0 && new.is_empty() {
        return;
    }
    if start > 0 {
        let mut wide = vec![lines[start - 1].clone()];
        wide.extend_from_slice(new);
        replace_rows(textarea, start - 1, start + old_len - 1, &wide);
    } else if start + old_len < n {
        let mut wide = new.to_vec();
        wide.push(lines[start + old_len].clone());
        replace_rows(textarea, start, start + old_len, &wide);
    } else {
        // The change is the whole buffer, which keeps one line.
        let new = if new.is_empty() {
            vec![String::new()]
        } else {
            new.to_vec()
        };
        replace_rows(textarea, 0, n - 1, &new);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(text: &str) -> TextArea<'static> {
        TextArea::new(text.split('\n').map(str::to_string).collect())
    }

    #[test]
    fn replace_lines_adds_and_removes_whole_rows() {
        for (text, start, old_len, new, expected) in [
            ("a\nb\nc", 1, 1, &[][..], "a\nc"),
            ("a\nb\nc", 0, 1, &[][..], "b\nc"),
            ("a\nb\nc", 2, 1, &[][..], "a\nb"),
            ("a\nc", 1, 0, &["b".to_string()][..], "a\nb\nc"),
            ("b\nc", 0, 0, &["a".to_string()][..], "a\nb\nc"),
            ("a\nb", 2, 0, &["c".to_string()][..], "a\nb\nc"),
            ("a\nb", 0, 2, &["x".to_string()][..], "x"),
            ("a\nb", 0, 2, &[][..], ""),
        ] {
            let mut ta = area(text);
            replace_lines(&mut ta, start, old_len, new);
            assert_eq!(
                ta.lines().join("\n"),
                expected,
                "{text:?} {start} {old_len}"
            );
        }
    }

    #[test]
    fn a_command_files_one_step_and_undo_redo_walk_it() {
        let mut ta = area("one\ntwo\nthree");
        let mut undo = UndoHistory::default();
        let before = undo.begin_command(&ta);
        move_cursor_to(&mut ta, 1, 0);
        replace_rows(&mut ta, 1, 1, &["TWO".to_string()]);
        undo.end_command(&ta, before, false);
        assert_eq!((undo.undo_depth(), undo.redo_depth()), (1, 0));
        assert!(undo.step(&mut ta, true, 1, None));
        assert_eq!(ta.lines(), ["one", "two", "three"]);
        assert!(!undo.step(&mut ta, true, 1, None), "nothing older");
        assert!(undo.step(&mut ta, false, 1, None));
        assert_eq!(ta.lines(), ["one", "TWO", "three"]);
        assert_eq!((undo.undo_depth(), undo.redo_depth()), (1, 0));
    }

    #[test]
    fn the_history_keeps_undolevels_steps() {
        let mut ta = area("");
        let mut undo = UndoHistory::default();
        for n in 0..=UNDO_LEVELS {
            let before = undo.begin_command(&ta);
            ta.insert_str(n.to_string());
            undo.end_command(&ta, before, false);
        }
        assert_eq!(undo.undo_depth(), UNDO_LEVELS);
    }

    #[test]
    fn amend_folds_an_owner_edit_into_the_last_step() {
        let mut ta = area("ab");
        let mut undo = UndoHistory::default();
        let before = undo.begin_command(&ta);
        ta.insert_str("x\ny");
        undo.end_command(&ta, before, false);
        // The owner joins the line break the command made.
        replace_lines(&mut ta, 0, 2, &["xyab".to_string()]);
        undo.amend(&ta);
        assert_eq!(undo.undo_depth(), 1);
        assert!(undo.step(&mut ta, true, 1, None));
        assert_eq!(ta.lines(), ["ab"]);
    }

    #[test]
    fn capital_u_swaps_the_saved_line() {
        let mut ta = area("abc");
        let mut undo = UndoHistory::default();
        assert!(!undo.undo_line(&mut ta), "nothing saved yet");
        let before = undo.begin_command(&ta);
        replace_rows(&mut ta, 0, 0, &["ab".to_string()]);
        undo.end_command(&ta, before, false);
        assert!(undo.undo_line(&mut ta));
        assert_eq!(ta.lines(), ["abc"]);
        assert!(undo.undo_line(&mut ta));
        assert_eq!(ta.lines(), ["ab"]);
    }
}
