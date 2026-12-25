//! Operator manual generator (Epic M design B).
//!
//! One model (`model::build_manual`) built from the registries, two writers
//! (`markdown`, `html`), and the generated regions of `docs/keybindings.md`.
//! The committed artifacts are compared by drift tests; regenerate them with
//! `make manual` (`SEED_BLESS_MANUAL=1 cargo test -p rsi --lib manual::`).

pub mod html;
pub mod markdown;
pub mod model;
pub mod open;

use std::collections::BTreeSet;

/// Committed artifacts, relative to the workspace root.
pub const MARKDOWN_PATH: &str = "docs/manual/rsi-manual.md";
pub const HTML_PATH: &str = "docs/manual/rsi-manual.html";
pub const KEYBINDINGS_PATH: &str = "docs/keybindings.md";

const REGION_BEGIN: &str = "<!-- rsi:generated:begin ";
const REGION_END: &str = "<!-- rsi:generated:end -->";

/// Render the manual as Markdown.
#[must_use]
pub fn render_markdown() -> String {
    markdown::render(&model::build_manual())
}

/// Render the manual as standalone HTML.
#[must_use]
pub fn render_html() -> String {
    html::render(&model::build_manual())
}

/// Rewrite every generated region of `doc` from the manual.
///
/// Text outside the markers is left untouched. Fails when a region id is
/// unknown, duplicated, unterminated, or when a manual region has no marker.
///
/// # Errors
///
/// Returns a description of the first malformed or missing region.
pub fn regenerate_regions(doc: &str, manual: &model::Manual) -> Result<String, String> {
    let regions = manual.regions();
    let known: BTreeSet<&str> = regions.iter().map(|(id, _)| *id).collect();
    let mut seen = BTreeSet::new();
    let mut out = String::with_capacity(doc.len());
    let mut rest = doc;
    while let Some(start) = rest.find(REGION_BEGIN) {
        let after_begin = &rest[start + REGION_BEGIN.len()..];
        let id_end = after_begin
            .find(" -->")
            .ok_or_else(|| "unterminated region begin marker".to_string())?;
        let id = &after_begin[..id_end];
        if !known.contains(id) {
            return Err(format!("unknown generated region `{id}`"));
        }
        if !seen.insert(id.to_string()) {
            return Err(format!("duplicate generated region `{id}`"));
        }
        let body_start = start + REGION_BEGIN.len() + id_end + " -->".len();
        let end = rest[body_start..]
            .find(REGION_END)
            .ok_or_else(|| format!("region `{id}` has no end marker"))?;
        let blocks = regions
            .iter()
            .find(|(region, _)| *region == id)
            .map(|(_, blocks)| *blocks)
            .unwrap_or_default();
        out.push_str(&rest[..body_start]);
        out.push('\n');
        out.push_str(&markdown::region_body(blocks));
        out.push('\n');
        out.push_str(REGION_END);
        rest = &rest[body_start + end + REGION_END.len()..];
    }
    out.push_str(rest);
    let missing: Vec<&str> = known
        .iter()
        .filter(|id| !seen.contains(**id))
        .copied()
        .collect();
    if !missing.is_empty() {
        return Err(format!("missing generated regions: {}", missing.join(", ")));
    }
    Ok(out)
}

/// Headings of a Markdown document (text after the `#`s).
#[must_use]
pub fn markdown_headings(doc: &str) -> BTreeSet<&str> {
    doc.lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| line.trim_start_matches('#').trim())
        .collect()
}

#[cfg(test)]
#[allow(clippy::expect_used)] // Test fixtures fail loudly on a broken invariant.
mod tests {
    use super::*;
    use crate::action_registry::OVERLAY_HELP_ROUTES;

    /// T11b: every overlay route has a titled section whose rows are exactly
    /// the route's entries.
    #[test]
    fn every_overlay_route_and_row_is_in_manual() {
        let manual = model::build_manual();
        let headings: BTreeSet<&str> = manual.headings().into_iter().collect();
        for route in OVERLAY_HELP_ROUTES {
            assert!(headings.contains(route.title), "section {}", route.title);
            let expected: BTreeSet<(String, String)> = route
                .entries()
                .map(|entry| (model::code(entry.keys), entry.label.to_string()))
                .collect();
            let tables = manual.region_tables(&model::overlay_region_id(route));
            let rendered: BTreeSet<(String, String)> = tables
                .iter()
                .flat_map(|table| table.rows.iter())
                .map(|row| (row[0].clone(), row[1].clone()))
                .collect();
            assert_eq!(rendered, expected, "rows of {}", route.title);
        }
    }

    /// The theme table and count come from the theme registry (D-001).
    #[test]
    fn theming_chapter_lists_every_built_in_theme() {
        let manual = model::build_manual();
        let rows: Vec<String> = manual
            .region_tables("themes")
            .iter()
            .flat_map(|table| table.rows.iter().map(|row| row[1].clone()))
            .collect();
        let expected: Vec<String> = (0..crate::ui::theme::theme_count())
            .map(|index| crate::ui::theme::theme_display_name(index).to_string())
            .collect();
        assert_eq!(rows, expected);
    }
}
