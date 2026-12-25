//! VimState struct and supporting types for vim emulation.

use crossterm::event::KeyEvent;

/// Vim editing state for a text area. Shared between input bar and overlay.
#[derive(Debug, Clone)]
pub struct VimState {
    /// Pending operator ('d', 'c', or 'y') awaiting a motion/textobject.
    pub pending_operator: Option<char>,
    /// Accumulated count prefix (e.g., "3" in "3dw"). None = no count = 1.
    pub pending_count: Option<usize>,
    /// Count typed before a pending operator (the "2" in "2d3w"); multiplied
    /// with the motion's own count when the motion arrives.
    pub pending_op_count: Option<usize>,
    /// Visual mode state. None = not in visual mode.
    pub visual: Option<VisualMode>,
    /// Anchor position for visual selection (logical row, col).
    pub visual_anchor: Option<(usize, usize)>,
    /// Last f/t/F/T target for ; and , repeat.
    pub last_char_search: Option<CharSearch>,
    /// Recorded last change for dot repeat.
    pub last_change: Option<ChangeRecord>,
    /// Keys captured during the most recent change (for dot repeat recording).
    pub recording_change: Option<ChangeRecording>,
    /// Waiting for second key after 'g' prefix.
    pub pending_g: bool,
    /// Waiting for replacement char after 'r'.
    pub pending_replace: bool,
    /// Waiting for text object type after 'i' or 'a' in operator-pending mode.
    pub pending_textobj_prefix: Option<char>,
    /// Waiting for char search target after f/t/F/T.
    pub pending_char_search_dir: Option<CharSearchDir>,
    /// True when replaying a dot-repeat (suppresses new recording).
    pub replaying: bool,
    /// Desired column for vertical movement (vim's curswant).
    /// Set on j/k, preserved across empty lines, cleared on any horizontal motion.
    pub desired_col: Option<usize>,
    /// Register named with `"x` for the next yank, delete or put (#6585 S4).
    pub pending_register: Option<char>,
    /// Waiting for the register name after `"`.
    pub pending_register_prefix: bool,
    /// Indent style of the surface the last key came from (`>` / `<` use
    /// its width and tabs, #6585 S6). Set by `handle_vim_normal`.
    pub indent_style: crate::types::IndentStyle,
    /// The undo history: one step per change (#6585 S7).
    pub undo: super::undo::UndoHistory,
    /// The `/` `?` `:` command line being typed (#6585 S8).
    pub cmdline: Option<super::cmdline::CmdLine>,
    /// The last message a command gave (`E486: Pattern not found`, `search
    /// hit BOTTOM`, a substitute count), for the surface to show.
    pub message: Option<String>,
    /// A `:` command the engine does not run, for the surface (`:w`).
    pub pending_ex: Option<String>,
    /// The last visual selection, for `gv` and the `'<` `'>` marks (#6585 S9).
    pub last_visual: Option<LastVisual>,
    /// The size of the last visual operation, for `1v` (#6585 S9).
    pub resel: Option<Resel>,
    /// The running insert or Replace session: where it started, the
    /// replaced characters, a half-typed `CTRL-R` / `CTRL-Q` (#6585 S10).
    /// Created by the first insert-mode key; `None` in normal mode.
    pub insert: Option<super::insert::InsertSession>,
    /// The insert mode the next session runs in is Replace (`R`).
    pub replace_next: bool,
    /// `CTRL-O` in insert mode: one normal-mode command runs, then insert
    /// mode resumes (neovim's `restart_edit`).
    pub ctrl_o: Option<super::insert::CtrlO>,
    /// Where insert mode was last left, before Esc stepped back (the `'^`
    /// mark), for `gi`.
    pub insert_exit: Option<(usize, usize)>,
    /// The marks: `'a`-`'z`, `''`, `'[` `']` `'.` (#6585 S11).
    /// Boxed: the 26 named marks would grow every surface (and `App`) by
    /// most of a kilobyte.
    pub marks: Box<super::marks::Marks>,
    /// Waiting for the mark name after `m`, `'` or `` ` ``.
    pub pending_mark: Option<super::marks::MarkKey>,
    /// Waiting for the register name after `q` or `@`.
    pub pending_macro: Option<super::macros::MacroKey>,
    /// Macro recording and the keys of a running macro.
    pub macros: Box<super::macros::MacroState>,
    /// A blockwise `I` `A` `c` `C` waiting for insert mode to end, when the
    /// typed text goes into every line of the block (#6585 S12). Boxed like
    /// the marks, to keep every surface small.
    pub block_insert: Option<Box<super::visual_block::BlockInsert>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualMode {
    Char,
    Line,
    /// Blockwise (`CTRL-Q`; `CTRL-V` is the clipboard paste, #6585 S12).
    Block,
}

/// A visual selection as it was left (neovim's `b_visual`): `gv` selects it
/// again, and its first and last lines are the `'<` and `'>` marks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastVisual {
    pub mode: VisualMode,
    pub anchor: (usize, usize),
    pub cursor: (usize, usize),
    /// The selection ran to the line ends (`$` set the wanted column).
    pub to_eol: bool,
}

/// The size of the last visual operation (neovim's `resel_VIsual_*`): `1v`
/// selects that size again from the cursor, `2v` twice that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resel {
    pub mode: VisualMode,
    pub lines: usize,
    /// Characters on a one-line selection, the last column on a longer one;
    /// `None` when it ran to the line ends.
    pub cols: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharSearch {
    pub direction: CharSearchDir,
    pub ch: char,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharSearchDir {
    ForwardTo,    // f
    ForwardTill,  // t
    BackwardTo,   // F
    BackwardTill, // T
}

impl CharSearchDir {
    pub fn reverse(self) -> Self {
        match self {
            Self::ForwardTo => Self::BackwardTo,
            Self::ForwardTill => Self::BackwardTill,
            Self::BackwardTo => Self::ForwardTo,
            Self::BackwardTill => Self::ForwardTill,
        }
    }
}

/// A recorded change that dot (`.`) replays: neovim's redo buffer
/// (`getchar.c` `start_redo`), split into its parts (#6585 S5).
#[derive(Debug, Clone, Default)]
pub struct ChangeRecord {
    /// Register named with `"x` for the change. A numbered one (`"1`-`"8`)
    /// steps up on each `.` (`:h redo-register`).
    pub register: Option<char>,
    /// The command's count: the product of the counts before and after the
    /// operator (`2d3w` records 6). A count typed before `.` replaces it.
    pub count: Option<usize>,
    /// Command keys without the register or the counts (`d` `w`, `c` `i` `w`).
    pub keys: Vec<KeyEvent>,
    /// What was typed in insert mode, for a change that entered it.
    pub insert: Option<Vec<InsertPiece>>,
    /// Size of the selection a visual-mode change acted on; `.` acts on the
    /// same size from the cursor (neovim's `redo_VIsual`).
    pub visual: Option<VisualRedo>,
}

/// One step of an insert-mode session, replayed by `.` in order: the typed
/// keys themselves (Backspace, Ctrl-W and Enter included), not a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertPiece {
    /// A key the textarea's insert bindings handled.
    Key(KeyEvent),
    /// A cursor step a surface made itself (auto-pair stepping back between
    /// a pair), not an arrow key typed by the operator.
    Move(ratatui_textarea::CursorMove),
    /// Text a surface put in without keys (paste, completion): `back`
    /// characters before the cursor are replaced by `text`.
    Replace { back: usize, text: String },
}

/// The size of a visual selection, as neovim's `redo_VIsual` keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualRedo {
    pub mode: VisualMode,
    /// Lines the selection covered.
    pub lines: usize,
    /// Charwise: on one line, the characters selected; on several, the end
    /// column on the last line.
    pub cols: usize,
}

/// In-progress change recording.
#[derive(Debug, Clone, Default)]
pub struct ChangeRecording {
    pub register: Option<char>,
    pub count: Option<usize>,
    pub keys: Vec<KeyEvent>,
    /// Insert-mode pieces typed since the change entered insert mode.
    pub insert: Vec<InsertPiece>,
    /// True once the change entered insert mode.
    pub inserting: bool,
    pub visual: Option<VisualRedo>,
}

impl ChangeRecording {
    fn into_record(self) -> ChangeRecord {
        ChangeRecord {
            register: self.register,
            count: self.count,
            keys: self.keys,
            insert: self.inserting.then_some(self.insert),
            visual: self.visual,
        }
    }
}

impl Default for VimState {
    #[allow(clippy::derivable_impls)]
    fn default() -> Self {
        Self {
            pending_operator: None,
            pending_count: None,
            pending_op_count: None,
            visual: None,
            visual_anchor: None,
            last_char_search: None,
            last_change: None,
            recording_change: None,
            pending_g: false,
            pending_replace: false,
            pending_textobj_prefix: None,
            pending_char_search_dir: None,
            replaying: false,
            desired_col: None,
            pending_register: None,
            pending_register_prefix: false,
            indent_style: crate::types::IndentStyle::default(),
            undo: super::undo::UndoHistory::default(),
            cmdline: None,
            message: None,
            pending_ex: None,
            last_visual: None,
            resel: None,
            insert: None,
            replace_next: false,
            ctrl_o: None,
            insert_exit: None,
            marks: Box::default(),
            pending_mark: None,
            pending_macro: None,
            macros: Box::default(),
            block_insert: None,
        }
    }
}

impl VimState {
    /// Reset transient state (called on Esc, overlay close, input bar unfocus).
    pub fn reset_transient(&mut self) {
        self.pending_operator = None;
        self.pending_count = None;
        self.pending_op_count = None;
        self.visual = None;
        self.visual_anchor = None;
        self.recording_change = None;
        self.pending_g = false;
        self.pending_replace = false;
        self.pending_textobj_prefix = None;
        self.pending_char_search_dir = None;
        self.desired_col = None;
        self.pending_register = None;
        self.pending_register_prefix = false;
        self.cmdline = None;
        self.insert = None;
        self.replace_next = false;
        self.ctrl_o = None;
        self.pending_mark = None;
        self.pending_macro = None;
        self.block_insert = None;
    }

    /// Forget the marks (the owner put a new buffer in place).
    pub fn reset_marks(&mut self) {
        self.marks = Box::default();
        self.insert_exit = None;
        self.last_visual = None;
        self.resel = None;
    }

    /// A command failed. neovim beeps and flushes the typeahead, so the
    /// rest of a running macro is dropped (#6585 S11).
    pub(super) fn beep(&mut self) {
        self.macros.flush();
    }

    /// Take the message the last command gave, if any.
    pub fn take_message(&mut self) -> Option<String> {
        self.message.take()
    }

    /// Take a `:` command the engine left for the surface to run.
    pub fn take_pending_ex(&mut self) -> Option<String> {
        self.pending_ex.take()
    }

    /// No command is half-typed: no pending operator, count, prefix, char
    /// search target or visual selection. A plain key typed now starts a new
    /// command instead of completing one (so `f?` still searches for `?`).
    pub fn is_idle(&self) -> bool {
        self.visual.is_none() && !self.awaits_key()
    }

    /// A command is half-typed and waits for its next key (`f`, `d`, `m`,
    /// `"`, a count ...). Unlike [`Self::is_idle`], visual mode alone is not
    /// one: a surface's own keys still work while selecting.
    pub fn awaits_key(&self) -> bool {
        self.pending_operator.is_some()
            || self.pending_count.is_some()
            || self.pending_op_count.is_some()
            || self.pending_g
            || self.pending_replace
            || self.pending_textobj_prefix.is_some()
            || self.pending_char_search_dir.is_some()
            || self.pending_register.is_some()
            || self.pending_register_prefix
            || self.cmdline.is_some()
            || self.pending_mark.is_some()
            || self.pending_macro.is_some()
    }

    /// Start recording a change for dot repeat with the command's count. A
    /// pending `"x` is part of the change, so `"add` then `.` deletes into
    /// `"a` again.
    pub(super) fn start_recording(&mut self, key: KeyEvent, count: Option<usize>) {
        if self.replaying {
            return;
        }
        self.recording_change = Some(ChangeRecording {
            register: self.pending_register,
            count,
            keys: vec![key],
            ..ChangeRecording::default()
        });
    }

    /// Set the recorded count once the motion's count is known (`2d3w` = 6).
    pub(super) fn record_count(&mut self, count: Option<usize>) {
        if let (false, Some(rec)) = (self.replaying, self.recording_change.as_mut()) {
            rec.count = count;
        }
    }

    /// Append a key to the current change recording.
    pub(super) fn record_key(&mut self, key: KeyEvent) {
        if self.replaying {
            return;
        }
        if let Some(ref mut rec) = self.recording_change {
            rec.keys.push(key);
        }
    }

    /// Finalize a non-insert change (operator completed without entering insert).
    pub(super) fn finalize_change(&mut self) {
        if self.replaying {
            return;
        }
        if let Some(rec) = self.recording_change.take() {
            self.last_change = Some(rec.into_record());
        }
    }

    /// Call when insert mode starts. The keys typed from here on are part
    /// of the change that entered it; an insert no command started (a field
    /// that opens in insert mode, a paste) records as `i`.
    pub fn begin_insert(&mut self) {
        if self.replaying {
            return;
        }
        let rec = self
            .recording_change
            .get_or_insert_with(|| ChangeRecording {
                keys: vec![KeyEvent::from(crossterm::event::KeyCode::Char('i'))],
                ..ChangeRecording::default()
            });
        rec.inserting = true;
        rec.insert.clear();
    }

    /// Insert mode starts from insert command `command` (`i a o O ...`)
    /// that a surface ran itself rather than through the engine.
    pub fn begin_insert_as(&mut self, command: char) {
        if self.replaying {
            return;
        }
        self.recording_change = Some(ChangeRecording {
            keys: vec![KeyEvent::from(crossterm::event::KeyCode::Char(command))],
            ..ChangeRecording::default()
        });
        self.begin_insert();
    }

    /// Record a key the textarea's insert bindings handle.
    pub fn record_insert_key(&mut self, key: KeyEvent) {
        self.record_insert_piece(InsertPiece::Key(key));
    }

    /// Record text a surface puts in without keys (paste, completion),
    /// replacing `back` characters before the cursor.
    pub fn record_insert_replace(&mut self, back: usize, text: &str) {
        self.record_insert_piece(InsertPiece::Replace {
            back,
            text: text.to_string(),
        });
    }

    /// Record a cursor step a surface makes itself (auto-pair).
    pub fn record_insert_move(&mut self, step: ratatui_textarea::CursorMove) {
        self.record_insert_piece(InsertPiece::Move(step));
    }

    fn record_insert_piece(&mut self, piece: InsertPiece) {
        if self.replaying {
            return;
        }
        if let Some(rec) = self.recording_change.as_mut().filter(|r| r.inserting) {
            rec.insert.push(piece);
        }
    }

    /// An arrow key moved the cursor in insert mode. As in neovim
    /// (`edit.c` `start_arrow` / `stop_arrow`), what was typed so far is
    /// the change `.` repeats (without its count), and the next typed key
    /// starts a new change as a plain `i`. The Replace-mode stack is
    /// dropped: `<BS>` no longer restores what was overtyped before.
    pub fn insert_cursor_moved(&mut self) {
        if self.replaying {
            return;
        }
        if self.recording_change.as_ref().is_some_and(|r| r.inserting) {
            let _ = self.take_insert_recording();
        }
        if let Some(session) = self.insert.as_mut() {
            session.arrow_moved();
        }
    }

    /// Start recording a fresh `i` change: the first key typed after an
    /// arrow key or a `CTRL-O` command (neovim's `stop_arrow`).
    pub(super) fn restart_insert_recording(&mut self) {
        if self.replaying {
            return;
        }
        self.recording_change = Some(ChangeRecording {
            keys: vec![KeyEvent::from(crossterm::event::KeyCode::Char('i'))],
            inserting: true,
            ..ChangeRecording::default()
        });
    }

    /// Take the recording of the change that is ending insert mode. Its
    /// typed pieces become the last inserted text (`".`, `CTRL-A`).
    pub(super) fn take_insert_recording(&mut self) -> Option<ChangeRecord> {
        if self.replaying {
            return None;
        }
        let rec = self.recording_change.take().filter(|r| r.inserting)?;
        let record = rec.into_record();
        super::registers::set_last_insert(record.insert.clone().unwrap_or_default());
        self.last_change = Some(record.clone());
        Some(record)
    }
}

/// Result of processing a key in vim normal mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimAction {
    /// Key was consumed; no mode change.
    Consumed,
    /// Key caused a transition to insert mode (caller should set mode + update suggestions).
    EnteredInsert,
    /// Key was not recognized by the shared handler (caller should handle or ignore).
    Unhandled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_count_is_transient_state() {
        let mut state = VimState::default();
        assert!(state.is_idle());
        state.pending_op_count = Some(3);
        assert!(!state.is_idle());
        state.reset_transient();
        assert_eq!(state.pending_op_count, None);
        assert!(state.is_idle());
    }
}
