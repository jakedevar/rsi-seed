//! Vim keys omitted because an RSI binding pre-empts them (#6585).
//!
//! One row per omitted key: the editing surfaces where the conflict holds and
//! the RSI binding that wins there. Rows with a [`VimCap`] switch that engine
//! feature off on those surfaces ([`super::VimCaps::for_surface`]); rows
//! without one document a neovim key the engine does not implement on that
//! surface yet, or one its owner takes before the engine in one state only
//! (an empty draft, the Issue editor among the forms: #1380). Seeded from
//! the slice-1 research (#6585, section 4); each
//! slice appends its rows. The manual renders the table as the generated
//! region `vim-omitted-keys` of `docs/keybindings.md` (`omitted_keys_table`),
//! and every row is driven through its surface's real key handler: the
//! engine half in `conflicts_tests.rs`, the RSI half in
//! `crates/rsi/src/vim_conflict_tests.rs`, which fails for a row without a
//! probe (#6585 S13).

use super::caps::VimCap;

/// An editing surface that runs the vim engine (research section 1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VimSurface {
    /// Session input bar and the Global-manager conversation pane.
    SessionInputBar,
    /// New-session and continue prompt overlays.
    PromptOverlay,
    /// The input modal (`Ctrl-G` from the input bar).
    InputModal,
    /// The file viewer / editor.
    FileViewer,
    /// Create-entity form, Issue editor and project form.
    Form,
    /// The prompt creator.
    PromptCreator,
    /// The question modal answer box.
    QuestionModal,
}

impl VimSurface {
    /// The surface as the manual names it (the matrix headers use the same names).
    pub const fn label(self) -> &'static str {
        match self {
            VimSurface::SessionInputBar => "Input bar",
            VimSurface::PromptOverlay => "Prompt overlay",
            VimSurface::InputModal => "Input modal",
            VimSurface::FileViewer => "File viewer",
            VimSurface::Form => "Forms",
            VimSurface::PromptCreator => "Prompt creator",
            VimSurface::QuestionModal => "Question modal",
        }
    }

    pub const ALL: &'static [VimSurface] = &[
        VimSurface::SessionInputBar,
        VimSurface::PromptOverlay,
        VimSurface::InputModal,
        VimSurface::FileViewer,
        VimSurface::Form,
        VimSurface::PromptCreator,
        VimSurface::QuestionModal,
    ];
}

/// A vim key that RSI leaves out on some surfaces.
#[derive(Debug, Clone, Copy)]
pub struct VimConflict {
    /// The neovim key or chord, as neovim's documentation writes it.
    pub key: &'static str,
    /// What the key does in neovim.
    pub vim_meaning: &'static str,
    /// The surfaces where RSI's binding pre-empts it.
    pub surfaces: &'static [VimSurface],
    /// The RSI binding that wins.
    pub rsi_binding: &'static str,
    /// The engine capability switched off there. `None` in two cases: the
    /// engine does not implement the key on any surface yet; or it does, and
    /// the surface's owner takes the key before the engine in one state only
    /// (an empty draft, the Issue editor's `?` at rest in normal mode), so no
    /// capability is switched off (#1380).
    pub cap: Option<VimCap>,
}

impl VimConflict {
    pub const fn applies_to(&self, surface: VimSurface) -> bool {
        let mut i = 0;
        while i < self.surfaces.len() {
            if self.surfaces[i] as u8 == surface as u8 {
                return true;
            }
            i += 1;
        }
        false
    }
}

const INPUT_BAR: &[VimSurface] = &[VimSurface::SessionInputBar];

pub const VIM_CONFLICTS: &[VimConflict] = &[
    VimConflict {
        key: "X",
        vim_meaning: "delete [count] characters before the cursor",
        surfaces: INPUT_BAR,
        rsi_binding: "X: INTERRUPT NOW (press twice to hard-interrupt the session)",
        cap: Some(VimCap::DeleteCharBefore),
    },
    VimConflict {
        key: "p / P / \"{reg} (empty draft)",
        vim_meaning: "put a register; name the register for the next command",
        surfaces: INPUT_BAR,
        rsi_binding: "an empty draft passes every normal-mode key to the session view: \
                      p: preview the session prompt; P: pin the session (Ctrl-V still \
                      pastes the clipboard)",
        cap: None,
    },
    VimConflict {
        key: "U / g- / g+ (empty draft)",
        vim_meaning: "undo the latest changes on one line; step back / forward in time",
        surfaces: INPUT_BAR,
        rsi_binding: "an empty draft passes every normal-mode key to the session view: \
                      U: unarchive the session; g: the global g prefix (u and CTRL-R \
                      still undo and redo the draft)",
        cap: None,
    },
    VimConflict {
        key: "]p / [p",
        vim_meaning: "put with the indent adjusted to the cursor line",
        surfaces: INPUT_BAR,
        rsi_binding: "] / [ prefix: next / previous attention jump (]a [a ]u [u ]g [g)",
        cap: None,
    },
    VimConflict {
        key: "CTRL-V",
        vim_meaning: "visual block mode; insert the next character literally",
        surfaces: VimSurface::ALL,
        rsi_binding: "Ctrl-V: paste the clipboard where the surface's owner takes the paste \
                      key (the paste table is checked before every other handler): the \
                      input bar, every overlay, the file viewer, and the prompt editor in \
                      Standard editing. In the prompt editor in vim mode and in an Issue's \
                      text field no owner takes it and the key goes on to the surface: vim \
                      insert mode inserts the next key literally, vim normal mode has no \
                      command for it, vim visual mode ignores it, and Standard editing \
                      does nothing with it. CTRL-Q starts blockwise visual mode and, in \
                      insert mode, inserts literally, where Ctrl-Q does not close the surface",
        cap: None,
    },
    VimConflict {
        key: "CTRL-A",
        vim_meaning: "increment the number under the cursor",
        surfaces: INPUT_BAR,
        rsi_binding: "Ctrl-A: AI command",
        cap: Some(VimCap::Increment),
    },
    VimConflict {
        key: "CTRL-O / CTRL-I / <Tab>",
        vim_meaning: "jump back / forward in the jumplist",
        surfaces: INPUT_BAR,
        rsi_binding: "Ctrl-O / Ctrl-I: session jumplist",
        cap: None,
    },
    VimConflict {
        key: "CTRL-G",
        vim_meaning: "show file information",
        surfaces: INPUT_BAR,
        rsi_binding: "Ctrl-G: open the input modal",
        cap: None,
    },
    VimConflict {
        key: "CTRL-Y",
        vim_meaning: "scroll the window one line up",
        surfaces: INPUT_BAR,
        rsi_binding: "Ctrl-Y: compile the prompt",
        cap: None,
    },
    VimConflict {
        key: "CTRL-E",
        vim_meaning: "scroll the window one line down",
        surfaces: &[VimSurface::PromptOverlay],
        rsi_binding: "Ctrl-E: cycle the reasoning effort",
        cap: None,
    },
    VimConflict {
        key: "CTRL-D / CTRL-U / CTRL-F / CTRL-B",
        vim_meaning: "scroll half a page / a page, moving the cursor",
        surfaces: &[VimSurface::SessionInputBar, VimSurface::FileViewer],
        rsi_binding: "Ctrl-D / Ctrl-U / Ctrl-F / Ctrl-B: scroll the transcript or the viewer",
        cap: None,
    },
    VimConflict {
        key: "CTRL-W",
        vim_meaning: "window commands",
        surfaces: INPUT_BAR,
        rsi_binding: "Ctrl-W {h,j,k,l}: pane focus in the navigation layer",
        cap: None,
    },
    VimConflict {
        key: "ZZ / ZQ",
        vim_meaning: "write and quit / quit without writing",
        surfaces: INPUT_BAR,
        rsi_binding: "ZZ / ZQ: quit rsi",
        cap: None,
    },
    VimConflict {
        key: "/",
        vim_meaning: "search forward",
        surfaces: INPUT_BAR,
        rsi_binding: "/: filter sessions",
        cap: Some(VimCap::Search),
    },
    VimConflict {
        key: "?",
        vim_meaning: "search backward",
        surfaces: &[VimSurface::SessionInputBar, VimSurface::PromptOverlay],
        rsi_binding: "?: contextual help",
        cap: Some(VimCap::SearchBackward),
    },
    VimConflict {
        key: "? (Issue editor)",
        vim_meaning: "search backward",
        surfaces: &[VimSurface::Form],
        rsi_binding: "the Issue editor takes ? for contextual help while its text field is at \
                      rest in normal mode (nothing half-typed, no selection, not after \
                      CTRL-O), on a field that is not text, and while a write is pending; \
                      otherwise its text field has the key (in every other form ? opens the \
                      backward search line)",
        cap: None,
    },
    VimConflict {
        key: "n / N",
        vim_meaning: "repeat the last search",
        surfaces: INPUT_BAR,
        rsi_binding: "n / N: next / previous session-filter match",
        cap: Some(VimCap::SearchRepeat),
    },
    VimConflict {
        key: ":",
        vim_meaning: "command-line mode (:s, :&, :noh, ranges; visual : on '<,'>)",
        surfaces: INPUT_BAR,
        rsi_binding: ":: the RSI command line",
        cap: Some(VimCap::CmdLine),
    },
    VimConflict {
        key: "> / <",
        vim_meaning: "indent / dedent operators",
        surfaces: INPUT_BAR,
        rsi_binding: "> / <: next / previous tab",
        cap: Some(VimCap::Shift),
    },
    VimConflict {
        key: "H / L",
        vim_meaning: "cursor to the top / bottom of the window",
        surfaces: INPUT_BAR,
        rsi_binding: "H: ascend the hierarchy; L: open the selection",
        cap: None,
    },
    VimConflict {
        key: "- / <CR> / <BS>",
        vim_meaning: "line up / line down to the first non-blank; character left",
        surfaces: INPUT_BAR,
        rsi_binding: "-: ascend; Enter: open the selection; Backspace: ascend or go back",
        cap: None,
    },
    VimConflict {
        key: "m{a-z} / '{mark} / `{mark} / q / @ (empty draft)",
        vim_meaning: "set and jump to marks; record and run macros",
        surfaces: INPUT_BAR,
        rsi_binding: "an empty draft passes every normal-mode key to the session view: \
                      mp / mo move the session to its parent / to the top (with a draft \
                      they set marks; the q that ends a recording stays in the draft)",
        cap: None,
    },
    VimConflict {
        key: "zt / zz / zb / zo / zc / za / zM / zR / zs",
        vim_meaning: "scroll relative to the cursor; folds",
        surfaces: INPUT_BAR,
        rsi_binding: "z prefix: transcript toggles and folds",
        cap: None,
    },
    VimConflict {
        key: "q",
        vim_meaning: "record a macro (@ still runs one recorded elsewhere or yanked)",
        surfaces: &[
            VimSurface::FileViewer,
            VimSurface::PromptCreator,
            VimSurface::QuestionModal,
        ],
        rsi_binding: "q: close the file viewer, the prompt editor or the question modal",
        cap: Some(VimCap::MacroRecord),
    },
    VimConflict {
        key: "CTRL-C (visual mode)",
        vim_meaning: "leave visual mode",
        surfaces: VimSurface::ALL,
        rsi_binding: "Ctrl-C: the exit hint, checked before every surface (Esc leaves \
                      visual mode)",
        cap: None,
    },
    VimConflict {
        key: "<Space>",
        vim_meaning: "cursor right (like l)",
        surfaces: &[VimSurface::SessionInputBar, VimSurface::FileViewer],
        rsi_binding: "Space: leader key",
        cap: None,
    },
    VimConflict {
        key: "<Up> / <Down>",
        vim_meaning: "cursor up / down",
        surfaces: INPUT_BAR,
        rsi_binding: "Up / Down: scroll the transcript",
        cap: None,
    },
    // Insert and Replace mode (#6585 S10).
    VimConflict {
        key: "R",
        vim_meaning: "Replace mode",
        surfaces: INPUT_BAR,
        rsi_binding: "R: rotate the session's context",
        cap: Some(VimCap::ReplaceMode),
    },
    VimConflict {
        key: "CTRL-Q (insert mode)",
        vim_meaning: "insert the next key literally, or a character by number",
        surfaces: CTRL_Q_CLOSES,
        rsi_binding: "Ctrl-Q: close the prompt, modal or prompt editor without submitting \
                      (a form gives the key to its owner)",
        cap: Some(VimCap::InsertLiteral),
    },
    // Visual block (#6585 S12).
    VimConflict {
        key: "CTRL-Q (normal and visual mode)",
        vim_meaning: "blockwise visual mode (neovim's CTRL-V; CTRL-Q is its alias)",
        surfaces: CTRL_Q_CLOSES,
        rsi_binding: "Ctrl-Q: close the prompt, modal or prompt editor without submitting \
                      (a form gives the key to its owner)",
        cap: Some(VimCap::VisualBlock),
    },
    VimConflict {
        key: "CTRL-A (insert mode)",
        vim_meaning: "insert the last inserted text again",
        surfaces: INSERT_AI,
        rsi_binding: "Ctrl-A: AI command",
        cap: None,
    },
    VimConflict {
        key: "CTRL-Y (insert mode)",
        vim_meaning: "insert the character above the cursor",
        surfaces: INSERT_AI,
        rsi_binding: "Ctrl-Y: compile the prompt",
        cap: None,
    },
    VimConflict {
        key: "CTRL-E (insert mode)",
        vim_meaning: "insert the character below the cursor",
        surfaces: &[VimSurface::PromptOverlay],
        rsi_binding: "Ctrl-E: cycle the reasoning effort (new-session prompts)",
        cap: None,
    },
    VimConflict {
        key: "CTRL-T (insert mode)",
        vim_meaning: "indent the line by one 'shiftwidth'",
        surfaces: &[VimSurface::PromptOverlay],
        rsi_binding: "Ctrl-T: launch in a new tab",
        cap: None,
    },
    VimConflict {
        key: "CTRL-O (insert mode)",
        vim_meaning: "run one normal-mode command, then keep inserting",
        surfaces: &[VimSurface::PromptOverlay, VimSurface::FileViewer],
        rsi_binding: "Ctrl-O: flip a new-session prompt to its settings side; in the file \
                      viewer, jump back in the session jumplist",
        cap: None,
    },
    VimConflict {
        key: "CTRL-H (insert mode)",
        vim_meaning: "delete the character before the cursor",
        surfaces: &[VimSurface::FileViewer],
        rsi_binding: "Ctrl-H / Ctrl-L: pane focus or session-list zone, checked before the \
                      viewer (<BS> still deletes)",
        cap: None,
    },
    VimConflict {
        key: "CTRL-L in insert mode (Issue editor)",
        vim_meaning: "insert the character CTRL-L itself",
        surfaces: &[VimSurface::Form],
        rsi_binding: "the Issue editor takes Ctrl-L before its text field: on a stale draft it \
                      is the form's reload of the latest Issue; on any other draft it does \
                      nothing while the field is in insert mode, and no character is typed",
        cap: None,
    },
    VimConflict {
        key: "CTRL-I / <Tab> in insert mode (Issue editor)",
        vim_meaning: "insert a <Tab>",
        surfaces: &[VimSurface::Form],
        rsi_binding: "Tab: the next field of the form; a Ctrl-I that arrives as its own key \
                      types nothing and moves neither the field focus nor the session \
                      jumplist",
        cap: None,
    },
    VimConflict {
        key: "CTRL-L in insert mode (prompt editor)",
        vim_meaning: "insert the character CTRL-L itself",
        surfaces: &[VimSurface::PromptCreator],
        rsi_binding: "the prompt editor gives Ctrl-L to its text while that is in insert mode: \
                      no character is typed and the pane focus does not move (at rest in \
                      normal mode Ctrl-L focuses the pane to the right)",
        cap: None,
    },
    VimConflict {
        key: "CTRL-I in insert mode (prompt editor)",
        vim_meaning: "insert a <Tab>",
        surfaces: &[VimSurface::PromptCreator],
        rsi_binding: "a Ctrl-I that arrives as its own key types nothing and does not move the \
                      session jumplist (Tab indents to the next tab stop; at rest in normal \
                      mode Ctrl-I jumps forward in the session jumplist)",
        cap: None,
    },
    VimConflict {
        key: "CTRL-D (insert mode)",
        vim_meaning: "remove one 'shiftwidth' of indent",
        surfaces: &[VimSurface::Form],
        rsi_binding: "Ctrl-D: discard the create-entity draft and close the form",
        cap: None,
    },
    VimConflict {
        key: "CTRL-J / CTRL-M (insert mode)",
        vim_meaning: "begin a new line",
        surfaces: &[VimSurface::PromptOverlay],
        rsi_binding: "Ctrl-J / Ctrl-K: focus the next / previous stacked input prompt; \
                      Ctrl-M: the model dropdown (Enter still breaks the line)",
        cap: None,
    },
    VimConflict {
        key: "CTRL-C (insert mode)",
        vim_meaning: "leave insert mode without repeating a count",
        surfaces: VimSurface::ALL,
        rsi_binding: "Ctrl-C: the exit hint, checked before every surface (Esc leaves \
                      insert mode)",
        cap: None,
    },
];

/// Surfaces where Ctrl-Q closes the surface (or belongs to the form owner).
const CTRL_Q_CLOSES: &[VimSurface] = &[
    VimSurface::PromptOverlay,
    VimSurface::InputModal,
    VimSurface::Form,
    VimSurface::PromptCreator,
];

/// Surfaces whose AI and compile chords own insert-mode `CTRL-A` / `CTRL-Y`.
const INSERT_AI: &[VimSurface] = &[
    VimSurface::SessionInputBar,
    VimSurface::PromptOverlay,
    VimSurface::InputModal,
];

#[cfg(test)]
mod tests {
    use super::super::{VimCap, VimCaps};
    use super::*;

    /// The conflict registry is well formed and drives the capability sets.
    #[test]
    fn registry_drives_caps() {
        for row in VIM_CONFLICTS {
            assert!(!row.key.is_empty() && !row.vim_meaning.is_empty());
            assert!(!row.rsi_binding.is_empty() && !row.surfaces.is_empty());
            if let Some(cap) = row.cap {
                for &surface in VimSurface::ALL {
                    // A row switches its cap off; a surface that draws the
                    // command line keeps every cap no row takes.
                    let has = VimCaps::for_surface(surface).has(cap);
                    if row.applies_to(surface) {
                        assert!(!has, "{} on {surface:?}", row.key);
                    } else if super::super::caps::CMDLINE_SURFACES.contains(&surface) {
                        assert!(has, "{} on {surface:?}", row.key);
                    }
                }
            }
        }
        let x = VIM_CONFLICTS.iter().find(|r| r.key == "X").expect("X row");
        assert_eq!(x.cap, Some(VimCap::DeleteCharBefore));
        assert_eq!(x.surfaces, &[VimSurface::SessionInputBar]);
        assert!(x.rsi_binding.starts_with("X: INTERRUPT NOW"));
        for &cap in VimCap::ALL {
            assert!(VimCaps::ALL.has(cap));
            assert!(VimCaps::default().has(cap));
        }
    }
}
