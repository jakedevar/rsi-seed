//! The engine half of the conflict-row tests (#6585 S13). Every
//! [`VIM_CONFLICTS`] row that switches an engine feature off (`cap`) is driven
//! through a real [`InputSurface`] on each surface the row names, with the
//! surface's own [`VimCaps`]: the vim key does nothing there, so the RSI
//! binding keeps it. The same keys do their neovim job on a surface the row
//! does not name. Rows without a cap are checked at the surface's own key
//! handler (`crates/rsi/src/vim_conflict_tests.rs`), because the RSI handler
//! runs before the engine there.

use super::registers::clear_registers;
use super::search::reset_search_state;
use super::search_tests::parse_keys;
use super::tests::make_textarea;
use super::{VIM_CONFLICTS, VimCap, VimCaps, VimSurface, VisualMode, move_cursor_to};
use crate::input_surface::{InputAction, InputSurface, InputSurfaceConfig, handle_key};
use crate::textarea_cursor::CursorPos;
use crate::types::PopupMode;

/// What one cap's key does when the engine runs it.
struct CapProbe {
    cap: VimCap,
    text: &'static str,
    cursor: (usize, usize),
    start: PopupMode,
    /// The vim key (as the conflict row names it), typed in this order.
    keys: &'static str,
    /// Whether the neovim feature happened.
    happened: fn(&InputSurface) -> bool,
}

const PROBES: &[CapProbe] = &[
    CapProbe {
        cap: VimCap::DeleteCharBefore,
        text: "abcdef",
        cursor: (0, 3),
        start: PopupMode::Normal,
        keys: "X",
        happened: |s| s.content() == "abdef",
    },
    CapProbe {
        cap: VimCap::Shift,
        text: "abc",
        cursor: (0, 0),
        start: PopupMode::Normal,
        keys: ">>",
        happened: |s| s.content() != "abc",
    },
    CapProbe {
        cap: VimCap::Increment,
        text: "x 9",
        cursor: (0, 0),
        start: PopupMode::Normal,
        keys: "<C-a>",
        happened: |s| s.content() == "x 10",
    },
    CapProbe {
        cap: VimCap::Search,
        text: "foo bar",
        cursor: (0, 0),
        start: PopupMode::Normal,
        keys: "/",
        happened: |s| s.vim_state.cmdline.is_some(),
    },
    CapProbe {
        cap: VimCap::SearchBackward,
        text: "foo bar",
        cursor: (0, 0),
        start: PopupMode::Normal,
        keys: "?",
        happened: |s| s.vim_state.cmdline.is_some(),
    },
    CapProbe {
        cap: VimCap::SearchRepeat,
        text: "foo bar foo",
        cursor: (0, 0),
        start: PopupMode::Normal,
        // `*` jumps to the second foo; `n` wraps back to the first.
        keys: "*n",
        happened: |s| s.textarea.cursor_pos() == (0, 0),
    },
    CapProbe {
        cap: VimCap::CmdLine,
        text: "foo bar",
        cursor: (0, 0),
        start: PopupMode::Normal,
        keys: ":",
        happened: |s| s.vim_state.cmdline.is_some(),
    },
    CapProbe {
        cap: VimCap::ReplaceMode,
        text: "abc",
        cursor: (0, 0),
        start: PopupMode::Normal,
        keys: "RX",
        happened: |s| s.content() == "Xbc",
    },
    CapProbe {
        cap: VimCap::InsertLiteral,
        text: "",
        cursor: (0, 0),
        start: PopupMode::Insert,
        // CTRL-Q u0041 inserts `A` by its number; without the cap the first
        // key is the surface's close key and the rest types as text.
        keys: "<C-q>u0041",
        happened: |s| s.content() == "A",
    },
    CapProbe {
        cap: VimCap::MacroRecord,
        text: "abc",
        cursor: (0, 0),
        start: PopupMode::Normal,
        keys: "qa",
        happened: |s| s.vim_state.macros.recording() == Some('a'),
    },
    CapProbe {
        cap: VimCap::VisualBlock,
        text: "abc\ndef",
        cursor: (0, 0),
        start: PopupMode::Normal,
        keys: "<C-q>",
        happened: |s| s.vim_state.visual == Some(VisualMode::Block),
    },
];

fn config(surface: VimSurface, caps: VimCaps) -> InputSurfaceConfig<'static> {
    InputSurfaceConfig {
        // The input bar hands unhandled keys to the session view.
        pass_through_unhandled: surface == VimSurface::SessionInputBar,
        available_commands: &[],
        working_dir: None,
        submit_on_enter: false,
        standard_editing: false,
        vim_caps: caps,
    }
}

/// Type the probe's keys into a fresh surface; returns it and the last action.
fn drive(probe: &CapProbe, config: &InputSurfaceConfig<'_>) -> (InputSurface, Option<InputAction>) {
    reset_search_state();
    clear_registers();
    let mut surface = InputSurface::default();
    *surface.textarea = make_textarea(probe.text);
    move_cursor_to(&mut surface.textarea, probe.cursor.0, probe.cursor.1);
    surface.mode = probe.start;
    let mut last = None;
    for key in parse_keys(probe.keys) {
        last = Some(handle_key(&mut surface, key, config));
    }
    (surface, last)
}

fn probe_for(cap: VimCap) -> &'static CapProbe {
    PROBES
        .iter()
        .find(|p| p.cap == cap)
        .unwrap_or_else(|| panic!("no probe for {cap:?}: add one to PROBES"))
}

/// Every capability has a probe, and every row naming a cap is a row the
/// probes cover.
#[test]
fn every_capability_has_a_probe() {
    for &cap in VimCap::ALL {
        let _ = probe_for(cap);
    }
    assert_eq!(PROBES.len(), VimCap::ALL.len());
}

/// On each surface a row names, the surface's own caps make the vim key do
/// nothing: the feature does not happen, and the surface hands the key to its
/// RSI binding (the input bar returns it, the overlays close or ignore it).
/// The key's vim effect is the documented one: it happens with the caps a
/// surface that does not name the row has.
#[test]
fn rsi_binding_wins_on_every_surface_a_cap_row_names() {
    for row in VIM_CONFLICTS {
        let Some(cap) = row.cap else { continue };
        let probe = probe_for(cap);
        // The feature itself works where no RSI binding pre-empts it: the file
        // viewer draws the command line and has every other cap but `q`.
        let free = VimCaps::ALL;
        let (surface, _) = drive(probe, &config(VimSurface::FileViewer, free));
        assert!(
            (probe.happened)(&surface),
            "{}: the vim key `{}` must work without the conflict",
            row.key,
            probe.keys
        );
        for &named in row.surfaces {
            let caps = VimCaps::for_surface(named);
            assert!(!caps.has(cap), "{} on {named:?}", row.key);
            let (surface, last) = drive(probe, &config(named, caps));
            assert!(
                !(probe.happened)(&surface),
                "{}: `{}` must not run the vim feature on {named:?}",
                row.key,
                probe.keys
            );
            assert!(
                surface.vim_state.cmdline.is_none() && surface.vim_state.visual.is_none(),
                "{} on {named:?}: no engine mode may start",
                row.key
            );
            if named == VimSurface::SessionInputBar && probe.start == PopupMode::Normal {
                // The key falls through to the session view's binding.
                assert!(
                    matches!(last, Some(InputAction::Passthrough(_))),
                    "{} on {named:?}: expected Passthrough, got {last:?}",
                    row.key
                );
            }
        }
    }
}

/// A cap that no row takes on a surface stays on there (a surface that does
/// not draw the command line, today only the question modal, which runs no
/// engine in vim mode, loses only the three line keys).
#[test]
fn a_surface_keeps_every_cap_no_row_takes() {
    for &surface in VimSurface::ALL {
        for &cap in VimCap::ALL {
            let named = VIM_CONFLICTS
                .iter()
                .any(|row| row.cap == Some(cap) && row.applies_to(surface));
            let line_key = matches!(
                cap,
                VimCap::Search | VimCap::SearchBackward | VimCap::CmdLine
            );
            let draws = super::caps::CMDLINE_SURFACES.contains(&surface);
            let expected = !named && !(line_key && !draws);
            assert_eq!(
                VimCaps::for_surface(surface).has(cap),
                expected,
                "{cap:?} on {surface:?}"
            );
        }
    }
}
