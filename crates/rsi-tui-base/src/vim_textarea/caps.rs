//! Per-surface vim capability set (#6585). A surface whose RSI binding
//! pre-empts a vim key leaves that key's bit off, so the engine reports the
//! key `Unhandled` and the surface's own binding keeps it. The bits a surface
//! loses are derived from the [`VIM_CONFLICTS`] table, so the documented
//! omissions and the engine's behaviour cannot drift apart.

use super::conflicts::{VIM_CONFLICTS, VimSurface};

/// One engine feature that a surface may switch off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VimCap {
    /// `X`: delete [count] characters before the cursor.
    DeleteCharBefore = 0,
    /// `>` / `<`: the shift operators (#6585 S6).
    Shift = 1,
    /// `CTRL-A`: increment the number under the cursor (#6585 S6).
    Increment = 2,
    /// `/`: search forward (#6585 S8).
    Search = 3,
    /// `?`: search backward.
    SearchBackward = 4,
    /// `n` / `N`: repeat the last search.
    SearchRepeat = 5,
    /// `:`: the engine's command line (`:s`, `:&`, `:noh`, `:N`).
    CmdLine = 6,
    /// `R`: Replace mode (#6585 S10).
    ReplaceMode = 7,
    /// Insert-mode `CTRL-Q`: insert the next key literally (`CTRL-V` is
    /// the clipboard paste everywhere).
    InsertLiteral = 8,
    /// `q`: record a macro (#6585 S11).
    MacroRecord = 9,
    /// `CTRL-Q`: blockwise visual mode (#6585 S12; `CTRL-V` is the
    /// clipboard paste everywhere).
    VisualBlock = 10,
}

impl VimCap {
    pub const ALL: &'static [VimCap] = &[
        VimCap::DeleteCharBefore,
        VimCap::Shift,
        VimCap::Increment,
        VimCap::Search,
        VimCap::SearchBackward,
        VimCap::SearchRepeat,
        VimCap::CmdLine,
        VimCap::ReplaceMode,
        VimCap::InsertLiteral,
        VimCap::MacroRecord,
        VimCap::VisualBlock,
    ];

    const fn bit(self) -> u32 {
        1u32 << (self as u8)
    }
}

/// The surfaces that draw the engine's `/`, `?` and `:` line, give it every
/// key while it is open, highlight its matches ('hlsearch') and show its
/// messages (#6585 S8, #6673). Elsewhere those three keys stay off; the search
/// keys that need no line (`n` `N` `*` `#` `gn` `&` `g&`) work everywhere. The
/// question modal is not here: in vim mode its answer box has no engine.
pub const CMDLINE_SURFACES: &[VimSurface] = &[
    VimSurface::FileViewer,
    VimSurface::PromptOverlay,
    VimSurface::InputModal,
    VimSurface::Form,
    VimSurface::PromptCreator,
];

/// The set of [`VimCap`]s enabled on one editing surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VimCaps(u32);

impl VimCaps {
    /// Every engine feature (tests and surfaces with no conflicting binding).
    pub const ALL: Self = Self(u32::MAX);

    pub const fn has(self, cap: VimCap) -> bool {
        self.0 & cap.bit() != 0
    }

    pub const fn without(self, cap: VimCap) -> Self {
        Self(self.0 & !cap.bit())
    }

    /// The capabilities of `surface`: everything except the keys a
    /// [`VIM_CONFLICTS`] row omits there.
    pub const fn for_surface(surface: VimSurface) -> Self {
        let mut caps = Self::ALL;
        let mut i = 0;
        while i < VIM_CONFLICTS.len() {
            let row = &VIM_CONFLICTS[i];
            if let Some(cap) = row.cap {
                if row.applies_to(surface) {
                    caps = caps.without(cap);
                }
            }
            i += 1;
        }
        let mut j = 0;
        let mut draws_cmdline = false;
        while j < CMDLINE_SURFACES.len() {
            draws_cmdline |= CMDLINE_SURFACES[j] as u8 == surface as u8;
            j += 1;
        }
        if !draws_cmdline {
            caps = caps
                .without(VimCap::Search)
                .without(VimCap::SearchBackward)
                .without(VimCap::CmdLine);
        }
        caps
    }
}

impl Default for VimCaps {
    fn default() -> Self {
        Self::ALL
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{key, make_textarea, text_content};
    use super::super::{FileEditorCtx, VimAction, VimState, handle_vim_normal, move_cursor_to};
    use super::*;
    use crate::textarea_cursor::CursorPos;
    use crossterm::event::KeyCode;

    /// A surface whose RSI binding pre-empts `X` leaves the key to that binding.
    #[test]
    fn caps_leave_x_to_the_input_bar_binding() {
        for (surface, handled) in [
            (VimSurface::SessionInputBar, false),
            (VimSurface::FileViewer, true),
            (VimSurface::PromptOverlay, true),
        ] {
            let mut ta = make_textarea("abcdef");
            let mut state = VimState::default();
            move_cursor_to(&mut ta, 0, 3);
            let lines: Vec<String> = ta.lines().to_vec();
            let ctx = FileEditorCtx {
                indent_style: crate::types::IndentStyle::default(),
                lines: &lines,
                wrap_width: None,
                caps: VimCaps::for_surface(surface),
            };
            let action =
                handle_vim_normal(&mut ta, &mut state, key(KeyCode::Char('X')), Some(&ctx));
            if handled {
                assert_eq!(action, VimAction::Consumed, "{surface:?}");
                assert_eq!(text_content(&ta), "abdef", "{surface:?}");
            } else {
                assert_eq!(action, VimAction::Unhandled, "{surface:?}");
                assert_eq!(text_content(&ta), "abcdef", "{surface:?}");
            }
        }
    }

    #[test]
    fn for_surface_drops_only_the_conflicting_bits() {
        let bar = VimCaps::for_surface(VimSurface::SessionInputBar);
        assert!(!bar.has(VimCap::DeleteCharBefore));
        assert!(!bar.has(VimCap::Shift) && !bar.has(VimCap::Increment));
        assert_eq!(
            bar,
            VimCaps::ALL
                .without(VimCap::DeleteCharBefore)
                .without(VimCap::Shift)
                .without(VimCap::Increment)
                .without(VimCap::Search)
                .without(VimCap::SearchBackward)
                .without(VimCap::SearchRepeat)
                .without(VimCap::CmdLine)
                .without(VimCap::ReplaceMode)
        );
        let prompt = VimCaps::for_surface(VimSurface::PromptOverlay);
        // The prompt draws the `/` and `:` line (#6673); `?` stays its help.
        assert!(prompt.has(VimCap::SearchRepeat) && prompt.has(VimCap::Search));
        assert!(prompt.has(VimCap::CmdLine) && !prompt.has(VimCap::SearchBackward));
        assert!(prompt.has(VimCap::ReplaceMode) && !prompt.has(VimCap::InsertLiteral));
        let viewer = VimCaps::for_surface(VimSurface::FileViewer);
        assert!(viewer.has(VimCap::Shift) && viewer.has(VimCap::Increment));
        assert!(viewer.has(VimCap::ReplaceMode) && viewer.has(VimCap::InsertLiteral));
        // `q` closes the viewer, the prompt editor and the question modal;
        // the input bar and the prompt overlay record macros (#6585 S11).
        assert!(!viewer.has(VimCap::MacroRecord));
        assert!(!VimCaps::for_surface(VimSurface::PromptCreator).has(VimCap::MacroRecord));
        assert!(bar.has(VimCap::MacroRecord) && prompt.has(VimCap::MacroRecord));
        assert_eq!(
            VimCaps::for_surface(VimSurface::Form),
            VimCaps::ALL
                .without(VimCap::InsertLiteral)
                .without(VimCap::VisualBlock)
        );
        for surface in [
            VimSurface::InputModal,
            VimSurface::PromptCreator,
            VimSurface::Form,
        ] {
            let caps = VimCaps::for_surface(surface);
            assert!(
                caps.has(VimCap::Search) && caps.has(VimCap::SearchBackward),
                "{surface:?}"
            );
            assert!(caps.has(VimCap::CmdLine), "{surface:?}");
        }
        let question = VimCaps::for_surface(VimSurface::QuestionModal);
        assert!(!question.has(VimCap::Search) && !question.has(VimCap::CmdLine));
        assert!(bar.has(VimCap::VisualBlock) && viewer.has(VimCap::VisualBlock));
        assert!(!prompt.has(VimCap::VisualBlock));
        assert!(viewer.has(VimCap::Search) && viewer.has(VimCap::CmdLine));
        assert_eq!(VimCaps::default(), VimCaps::ALL);
    }

    #[test]
    fn a_form_opens_the_backward_search_line_and_enter_goes_to_the_match_before_the_cursor() {
        super::super::search::reset_search_state();
        let mut ta = make_textarea("alpha beta alpha beta");
        let mut state = VimState::default();
        move_cursor_to(&mut ta, 0, 14);
        let lines: Vec<String> = ta.lines().to_vec();
        let ctx = FileEditorCtx {
            indent_style: crate::types::IndentStyle::default(),
            lines: &lines,
            wrap_width: None,
            caps: VimCaps::for_surface(VimSurface::Form),
        };
        let press =
            |ta: &mut ratatui_textarea::TextArea<'static>, state: &mut VimState, code: KeyCode| {
                handle_vim_normal(ta, state, key(code), Some(&ctx))
            };

        assert_eq!(
            press(&mut ta, &mut state, KeyCode::Char('?')),
            VimAction::Consumed
        );
        let line = state.cmdline.as_ref().expect("`?` opens a line");
        assert_eq!((line.prefix(), line.prompt().as_str()), ('?', "?"));
        assert_eq!(ta.cursor_pos(), (0, 14), "an empty line moves nothing");

        for ch in "beta".chars() {
            assert_eq!(
                press(&mut ta, &mut state, KeyCode::Char(ch)),
                VimAction::Consumed
            );
        }
        let line = state.cmdline.as_ref().expect("the line is open");
        assert_eq!(line.prompt(), "?beta");
        assert_eq!(
            ta.cursor_pos(),
            (0, 6),
            "'incsearch' previews the match before the cursor, not the one after it"
        );

        let _ = press(&mut ta, &mut state, KeyCode::Enter);
        assert!(state.cmdline.is_none(), "Enter closes the line");
        assert_eq!(ta.cursor_pos(), (0, 6));
        assert_eq!(text_content(&ta), "alpha beta alpha beta");

        assert_eq!(
            press(&mut ta, &mut state, KeyCode::Char('?')),
            VimAction::Consumed
        );
        let _ = press(&mut ta, &mut state, KeyCode::Esc);
        assert!(state.cmdline.is_none(), "Esc closes the line");
        assert_eq!(ta.cursor_pos(), (0, 6), "and the cursor stays where it was");
    }
}
