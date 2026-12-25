//! Vim emulation for tui_textarea::TextArea.
//!
//! Submodules handle distinct vim concerns:
//! - `state`     — VimState struct and mode tracking
//! - `normal`    — Normal mode key dispatch
//! - `visual`    — Visual mode selection and actions
//! - `operators` — Operator-pending mode (d, c, y, etc.)
//! - `motions`   — Cursor movement primitives and char search
//! - `kernel`    — Motion/Range kernel: every motion resolved to a target
//! - `range`     — Charwise/linewise operator ranges and d/c/y over them
//! - `targets`   — Pure motion targets (ge, sentences, paragraphs, f/t)
//! - `objects`   — Text objects (iw aw is ip i" i( it ...): spans, words, quotes
//! - `objects_pairs` — Bracket and tag text objects
//! - `objects_prose` — Sentence and paragraph text objects
//! - `caps`      — Per-surface capability set (`VimCaps`)
//! - `conflicts` — Vim keys omitted because an RSI binding pre-empts them
//! - `registers` — Register file (`"a`-`"z`, `"0`-`"9`, `"-`, `"_`, `"+`) and clipboard
//! - `put`       — p, P, gp, gP and visual p / P
//! - `repeat`    — Dot repeat (`.`) and the end of insert mode
//! - `join`      — J and gJ
//! - `edit_ops`  — Case (g~ gu gU g? ~) and shift (> <) operators
//! - `addsub`    — CTRL-A and CTRL-X
//! - `visual_edit` — Visual J gJ u U ~ g? > < CTRL-A CTRL-X
//! - `undo`      — Undo and redo (u, CTRL-R, U, g-, g+)
//! - `pattern`   — Neovim search patterns translated to the regex crate
//! - `search`    — / ? n N * # g* g# gn gN, counts and offsets
//! - `cmdline`   — The `/` `?` `:` command line and its history
//! - `substitute` — `:s`, `:&`, `:&&`, `:~`, `:noh`, `:N`, `&` and `g&`
//! - `insert`    — Insert and Replace mode keys, `CTRL-O`, `gi` / `gI` support
//! - `marks`     — Marks (`m` `'` `` ` ``), the automatic marks and their adjustment
//! - `macros`    — Macro recording and playback (`q`, `@`)
//! - `visual_block` — Blockwise visual mode (`CTRL-Q`) and blockwise registers
//! - `matrix`    — The per-surface capability matrix rendered into the docs

mod addsub;
mod caps;
mod cmdline;
mod conflicts;
mod edit_ops;
mod insert;
mod join;
mod kernel;
mod macros;
mod marks;
mod matrix;
mod motions;
mod normal;
mod objects;
mod objects_pairs;
mod objects_prose;
mod operators;
mod pattern;
mod put;
mod range;
mod registers;
mod repeat;
mod search;
mod state;
mod substitute;
mod targets;
mod undo;
mod visual;
mod visual_block;
mod visual_edit;
mod visual_select;

// Re-export public API
pub use caps::{CMDLINE_SURFACES, VimCap, VimCaps};
pub use cmdline::{CmdLine, CmdLineKind, open_literal_search, paste_into_cmdline};
pub use conflicts::{VIM_CONFLICTS, VimConflict, VimSurface};
pub use insert::{InsertOutcome, in_replace_mode, insert_key, insert_pending, resume_after_ctrl_o};
pub use macros::{MAX_MACRO_KEYS, MacroKey, MacroState};
pub use marks::{MarkKey, Marks};
pub use matrix::{MATRIX_HEADERS, OMITTED_KEYS_HEADERS, capability_matrix, omitted_keys_table};
pub use normal::{FileEditorCtx, handle_vim_normal};
pub use registers::{
    ClipboardBackend, NoClipboard, RegKind, Register, SystemClipboard, clear_registers,
    read_register, set_clipboard_backend, write_clipboard,
};
pub use repeat::finish_insert;
pub use search::{hlsearch_pattern, reset_search_state, search_again, search_matches};
pub use state::{
    ChangeRecord, ChangeRecording, CharSearch, CharSearchDir, InsertPiece, LastVisual, Resel,
    VimAction, VimState, VisualMode, VisualRedo,
};
pub use undo::{UNDO_LEVELS, UndoHistory};
pub use visual_block::{BlockInsert, BlockInsertKind};
pub use visual_select::{RenderSelection, visual_selection};
// Re-export bracket/cursor helpers for file viewer integration.
pub use motions::{
    find_matching_bracket_pos, is_bracket, move_cursor_to, move_vertical_with_curswant,
};

#[cfg(test)]
mod conflicts_tests;
#[cfg(test)]
mod insert_tests;
#[cfg(test)]
mod marks_tests;
#[cfg(test)]
mod ops_tests;
#[cfg(test)]
mod repeat_tests;
#[cfg(test)]
mod search_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod undo_tests;
#[cfg(test)]
mod visual_block_tests;
#[cfg(test)]
mod visual_tests;
