//! #6601: every TUI view follows the active theme.
//!
//! The Issues board and the kanban board showed the terminal background under
//! an opaque theme because their pane was erased with `ratatui::widgets::Clear`
//! (cells reset to the terminal default) and nothing repainted it. `render`
//! now ends every frame with `theme::fill_terminal_default_cells`, so every
//! view, including a new one, is themed by default. These guards render each
//! audited view under a non-default theme and pin that its cells carry theme
//! colours, and that a terminal-default theme keeps the terminal background.

use super::render;
use super::theme;
use crate::app::{App, app_test_helpers};
use crate::types::{
    IssueLocalView, IssueWorkspaceDataKind, IssueWorkspaceLoadState, IssueWorkspaceState,
    IssueWorkspaceTab, OverlayState, Pane,
};
use crate::ui::theme_roles::ThemeRole;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;

const CANVAS: [u8; 3] = [17, 34, 51];

fn render_buffer(app: &mut App) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).expect("terminal");
    terminal.draw(|frame| render(frame, app)).expect("render");
    terminal.backend().buffer().clone()
}

fn set_pane(app: &mut App, pane: Pane) {
    let focused = app.active_tab().focused_pane;
    *app.active_tab_mut()
        .layout
        .find_pane_mut(focused)
        .expect("focused pane") = pane;
}

fn issues(tab: IssueWorkspaceTab, view: IssueLocalView) -> Pane {
    let mut state = IssueWorkspaceState::new(Some(uuid::Uuid::new_v4()));
    state.active_tab = tab;
    state.local.view = view;
    for kind in [
        IssueWorkspaceDataKind::LocalPage,
        IssueWorkspaceDataKind::Board,
    ] {
        state.data_state_mut(kind).load_state = IssueWorkspaceLoadState::Fresh;
    }
    Pane::Issues(state)
}

/// The audited views: every workspace pane kind plus overlays that erase their
/// area with `Clear` and can be opened from default state.
fn audited_views() -> Vec<(&'static str, Pane, OverlayState)> {
    let session_list = || app_test_helpers::with_session_list(1);
    let list_pane = session_list().focused_pane().cloned().expect("list pane");
    let none = || OverlayState::None;
    vec![
        ("session list", list_pane.clone(), none()),
        ("settings", Pane::Settings, none()),
        ("prompt creator", Pane::PromptCreator, none()),
        (
            "issues local table",
            issues(IssueWorkspaceTab::Local, IssueLocalView::Table),
            none(),
        ),
        (
            "issues kanban board",
            issues(IssueWorkspaceTab::Local, IssueLocalView::Board),
            none(),
        ),
        (
            "gm workspace",
            list_pane.clone(),
            OverlayState::GlobalManagerWorkspace(Box::default()),
        ),
        (
            "fleet",
            list_pane.clone(),
            OverlayState::Fleet(Box::default()),
        ),
        (
            "manager tree",
            list_pane.clone(),
            OverlayState::ManagerTree(Box::default()),
        ),
        (
            "global dashboard",
            list_pane.clone(),
            OverlayState::GlobalDashboard(Box::default()),
        ),
        (
            "operator notices",
            list_pane.clone(),
            OverlayState::OperatorNotices(Box::default()),
        ),
        (
            "standing directives",
            list_pane.clone(),
            OverlayState::StandingDirectives(Box::default()),
        ),
        (
            "topology experiments",
            list_pane.clone(),
            OverlayState::TopologyExperiments(Box::default()),
        ),
        (
            "to-do popup",
            list_pane.clone(),
            OverlayState::TodoPopup(Default::default()),
        ),
        (
            "theme picker",
            list_pane.clone(),
            OverlayState::ThemePicker {
                selected_index: 0,
                original_index: 0,
            },
        ),
        (
            "sort picker",
            list_pane.clone(),
            OverlayState::SortPicker { selected_index: 0 },
        ),
        (
            "project picker",
            list_pane.clone(),
            OverlayState::ProjectPicker {
                filter: String::new(),
                selected_index: 0,
                context: Default::default(),
            },
        ),
        (
            "text-area background editor",
            list_pane.clone(),
            OverlayState::TextAreaBgEditor {
                input: String::new(),
                error: false,
            },
        ),
        ("diagnostics", list_pane, OverlayState::Diagnostics),
    ]
}

/// Every audited view, rendered under an opaque non-default theme with a
/// custom canvas, carries a theme colour on every cell (no terminal-default
/// cell leaks through), and the workspace panes that expose the root surface
/// show the canvas behind their content. A runtime theme switch repaints the
/// view on the next frame with the new theme. The session list and the
/// overlays paint their own panel surfaces, so they are held to the every-cell
/// rule.
#[test]
fn every_audited_view_paints_the_active_theme_background() {
    theme::with_theme_state(|| {
        let canvas = Color::Rgb(CANVAS[0], CANVAS[1], CANVAS[2]);
        for (label, pane, overlay) in audited_views() {
            let exposes_canvas =
                matches!(overlay, OverlayState::None) && !matches!(pane, Pane::SessionList { .. });
            let mut app = app_test_helpers::with_session_list(1);
            set_pane(&mut app, pane);
            app.overlay = overlay;

            assert!(theme::set_theme_by_name("light"));
            theme::clear_theme_role_overrides();
            theme::set_theme_role_override(ThemeRole::Canvas, Some(CANVAS));
            assert_eq!(theme::root_bg(), canvas, "{label}: canvas override");
            assert_themed(
                label,
                &render_buffer(&mut app),
                exposes_canvas.then_some(canvas),
            );

            // A runtime theme switch repaints the same view on the next frame.
            theme::clear_theme_role_overrides();
            assert!(theme::set_theme_by_name("gruvbox-warm"));
            let switched = theme::root_bg();
            assert_ne!(switched, canvas, "{label}: switched canvas");
            assert_themed(
                label,
                &render_buffer(&mut app),
                exposes_canvas.then_some(switched),
            );
        }
    });
}

/// Every cell carries a resolved theme colour and, when given, the canvas
/// colour shows behind the view's content.
fn assert_themed(label: &str, buffer: &Buffer, canvas: Option<Color>) {
    let themed = buffer
        .content
        .iter()
        .filter(|cell| theme::resolve_rgb(cell.bg).is_some())
        .count();
    assert_eq!(
        themed,
        buffer.content.len(),
        "{label}: every cell carries a theme background"
    );
    if let Some(canvas) = canvas {
        assert!(
            buffer.content.iter().any(|cell| cell.bg == canvas),
            "{label}: the theme canvas fills the view"
        );
    }
}

/// A terminal-default (transparent) theme honours the terminal background on
/// the same views consistently: the root surface yields to the terminal while
/// default text takes the theme's text colour.
#[test]
fn a_terminal_default_theme_keeps_the_terminal_background_on_every_view() {
    theme::with_theme_state(|| {
        for (label, pane, overlay) in audited_views() {
            let mut app = app_test_helpers::with_session_list(1);
            set_pane(&mut app, pane);
            app.overlay = overlay;
            theme::clear_theme_role_overrides();
            assert!(theme::set_theme_by_name("truly-transparent"));
            assert_eq!(theme::root_bg(), Color::Reset, "{label}: root yields");
            let buffer = render_buffer(&mut app);
            assert!(
                buffer
                    .content
                    .iter()
                    .any(|cell| cell.bg == Color::Reset && cell.fg == theme::text()),
                "{label}: the terminal background shows behind theme text"
            );
        }
    });
}
