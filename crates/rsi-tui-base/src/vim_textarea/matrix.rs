//! The per-surface capability matrix (#6585 S12): which vim features each
//! editing surface supports, generated from the same flags the engine runs
//! on ([`VimSurface::runs_engine`], [`VimCaps::for_surface`] and
//! [`CMDLINE_SURFACES`]), so the documented matrix cannot drift from the
//! behaviour. `docs/keybindings.md` holds it as a generated region (the
//! operator manual renders it; `make manual` rewrites it).

use super::caps::{CMDLINE_SURFACES, VimCap, VimCaps};
use super::conflicts::{VIM_CONFLICTS, VimSurface};

/// The matrix's column headers: the feature, its keys, then one column per
/// surface in [`VimSurface::ALL`] order.
pub const MATRIX_HEADERS: &[&str] = &[
    "Feature",
    "Keys",
    "Input bar",
    "Prompt overlay",
    "Input modal",
    "File viewer",
    "Forms",
    "Prompt creator",
    "Question modal",
];

impl VimCap {
    /// The feature and its keys, as the matrix names them.
    pub const fn describe(self) -> (&'static str, &'static str) {
        match self {
            Self::DeleteCharBefore => ("Delete before the cursor", "`X`"),
            Self::Shift => ("Shift operators", "`>` `<`"),
            Self::Increment => ("Increment", "`CTRL-A` (`CTRL-X` everywhere)"),
            Self::Search => ("Search forward", "`/`"),
            Self::SearchBackward => ("Search backward", "`?`"),
            Self::SearchRepeat => ("Repeat a search", "`n` `N`"),
            Self::CmdLine => ("Command line", "`:` (`:s` `:&` `:noh` `:N` ...)"),
            Self::ReplaceMode => ("Replace mode", "`R`"),
            Self::InsertLiteral => ("Insert literally", "insert-mode `CTRL-Q`"),
            Self::MacroRecord => ("Record a macro", "`q` (`@` everywhere)"),
            Self::VisualBlock => ("Blockwise visual mode", "`CTRL-Q`"),
        }
    }
}

impl VimSurface {
    /// Whether vim mode runs the shared engine on this surface. The question
    /// modal's normal-mode keys pick options and its insert mode types plain
    /// text; only Standard editing edits its answer through the engine.
    pub const fn runs_engine(self) -> bool {
        !matches!(self, VimSurface::QuestionModal)
    }
}

fn draws_cmdline(surface: VimSurface) -> bool {
    CMDLINE_SURFACES.contains(&surface)
}

/// One cell: whether `surface` has `cap`, and if not, why.
fn cap_cell(surface: VimSurface, cap: VimCap) -> String {
    if !surface.runs_engine() {
        return "-".to_string();
    }
    if VimCaps::for_surface(surface).has(cap) {
        return "yes".to_string();
    }
    match VIM_CONFLICTS
        .iter()
        .find(|row| row.cap == Some(cap) && row.applies_to(surface))
    {
        Some(row) => format!("no: {} conflict", row.key),
        None => "not yet".to_string(),
    }
}

/// The matrix rows, one per feature, with a cell per surface.
#[must_use]
pub fn capability_matrix() -> Vec<Vec<String>> {
    let row = |feature: &str, keys: &str, cell: &dyn Fn(VimSurface) -> String| {
        let mut out = vec![feature.to_string(), keys.to_string()];
        out.extend(VimSurface::ALL.iter().map(|&s| cell(s)));
        out
    };
    let mut rows = vec![row(
        "Vim engine",
        "motions, operators, text objects, registers, undo, `.`, `v` `V`, marks, `@`, \
         insert-mode keys",
        &|s| match s {
            _ if !s.runs_engine() => "no: options and plain text".to_string(),
            VimSurface::SessionInputBar => "yes (with a draft)".to_string(),
            _ => "yes".to_string(),
        },
    )];
    for &cap in VimCap::ALL {
        let (feature, keys) = cap.describe();
        rows.push(row(feature, keys, &|s| cap_cell(s, cap)));
    }
    rows.push(row(
        "Command line, 'hlsearch' and messages drawn",
        "the `/` `?` `:` prompt, match highlighting, `E486` and counts",
        &|s| match s {
            _ if !s.runs_engine() => "-".to_string(),
            _ if draws_cmdline(s) => "yes".to_string(),
            _ if cap_cell(s, VimCap::CmdLine).starts_with("no") => cap_cell(s, VimCap::CmdLine),
            _ => "not yet".to_string(),
        },
    ));
    rows
}

/// Headers of the omitted-keys table ([`omitted_keys_table`]).
pub const OMITTED_KEYS_HEADERS: &[&str] = &[
    "Vim key",
    "What it does in neovim",
    "Surfaces where RSI keeps the key",
    "RSI binding that wins",
    "How the vim key is left out",
];

/// Every vim key RSI leaves out, one row per [`VIM_CONFLICTS`] row, so the
/// manual lists exactly the keys the code omits (#6585 S13). The last column
/// says whether the engine switches the feature off or the RSI handler runs first.
#[must_use]
pub fn omitted_keys_table() -> Vec<Vec<String>> {
    VIM_CONFLICTS
        .iter()
        .map(|row| {
            let surfaces = if row.surfaces.len() == VimSurface::ALL.len() {
                "every surface".to_string()
            } else {
                row.surfaces
                    .iter()
                    .map(|s| s.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let support = match row.cap {
                Some(cap) => format!("engine feature off there: {}", cap.describe().0),
                None => "the RSI binding runs before the engine".to_string(),
            };
            vec![
                format!("`{}`", row.key),
                row.vim_meaning.to_string(),
                surfaces,
                row.rsi_binding.to_string(),
                support,
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every cell of a capability row says what the engine does there.
    #[test]
    fn every_cap_row_matches_the_surface_flags() {
        let rows = capability_matrix();
        assert_eq!(rows.len(), VimCap::ALL.len() + 2);
        for row in &rows {
            assert_eq!(row.len(), MATRIX_HEADERS.len(), "{row:?}");
        }
        for (i, &cap) in VimCap::ALL.iter().enumerate() {
            let row = &rows[i + 1];
            assert_eq!(row[0], cap.describe().0);
            for (j, &surface) in VimSurface::ALL.iter().enumerate() {
                let cell = &row[j + 2];
                let has = VimCaps::for_surface(surface).has(cap);
                if surface.runs_engine() {
                    assert_eq!(cell == "yes", has, "{cap:?} on {surface:?}: {cell}");
                } else {
                    assert_eq!(cell, "-");
                }
            }
        }
        // The input bar's `X` is its interrupt; the viewer has everything.
        let x = &rows[1];
        assert_eq!(x[2], "no: X conflict");
        let macro_row = 1 + VimCap::MacroRecord as usize;
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row[5] == "yes", i != macro_row, "the file viewer: {row:?}");
        }
        // Every engine surface draws its command line now (#6673): `/` and
        // `:` work on the prompt overlay, whose `?` stays contextual help.
        let search = &rows[1 + VimCap::Search as usize];
        assert_eq!(search[3], "yes");
        assert_eq!(
            rows[1 + VimCap::SearchBackward as usize][3],
            "no: ? conflict"
        );
        let drawn = rows.last().unwrap();
        assert_eq!(drawn[0], "Command line, 'hlsearch' and messages drawn");
        assert_eq!(
            drawn[2..],
            ["no: : conflict", "yes", "yes", "yes", "yes", "yes", "-"]
        );
        for row in &rows {
            assert!(
                row.iter().all(|cell| !cell.starts_with("not yet")),
                "{row:?}"
            );
        }
        let block = &rows[1 + VimCap::VisualBlock as usize];
        assert_eq!(block[3], "no: CTRL-Q (normal and visual mode) conflict");
        assert_eq!(block[2], "yes");
    }
}
