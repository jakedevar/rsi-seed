//! Shared theme implementation; App/settings integration tests stay here.
pub use rsi_tui_base::ui::theme::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme_roles::ThemeRole;
    use ratatui::style::Color;

    #[test]
    fn all_themes_have_valid_tiers_and_readable_chrome() {
        let _guard = pin_theme_state();

        for i in 0..theme_count() {
            set_theme_by_index(i);
            let key = theme_key(i);
            assert_ne!(tier_base(), Color::Reset, "{key}: tier_base");
            assert_ne!(tier_panel(), Color::Reset, "{key}: tier_panel");
            assert_ne!(tier_raised(), Color::Reset, "{key}: tier_raised");
            assert_ne!(tier_selected(), Color::Reset, "{key}: tier_selected");
            assert_ne!(
                tier_panel(),
                tier_selected(),
                "{key}: tier_panel and tier_selected must be distinct"
            );
            assert_ne!(
                viewed_session_row_bg(),
                tier_panel(),
                "{key}: viewed session background must remain visible above the panel"
            );
            assert_ne!(
                viewed_session_row_bg(),
                tier_selected(),
                "{key}: viewed session background must remain dimmer than the cursor"
            );
            assert_ne!(
                operations_deck_cell_bg(),
                operations_deck_cell_border(),
                "{key}: operations_deck_cell_bg/border must be distinct"
            );
            assert_eq!(
                active_row_rail(),
                focused_border(),
                "{key}: active_row_rail should equal focused_border"
            );
            assert_eq!(
                error_status(),
                red(),
                "{key}: error_status should equal red"
            );

            // T1.1: with default settings (backfill toggle OFF), the
            // text-area bg source must resolve to the caller's theme
            // fallback on every opaque theme (full background under a
            // translucent terminal) and stay Reset on Transparent (the
            // locked baseline — the Reset leg is transparent-only).
            let default_settings = crate::settings::UserSettings::default();
            let backfill_off_bg =
                crate::settings::text_area_bg_color(&default_settings, tier_panel());
            if is_transparent_theme() {
                assert_eq!(
                    backfill_off_bg,
                    Color::Reset,
                    "{key}: transparent keeps Reset when backfill is OFF"
                );
            } else {
                assert_eq!(
                    backfill_off_bg,
                    tier_panel(),
                    "{key}: opaque theme must use the fallback when backfill is OFF"
                );
            }
        }

        assert!(set_theme_by_name("goth"));
    }

    #[test]
    fn app_construction_cannot_clear_a_scoped_override_mid_render() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let handle = with_theme_state(|| {
            set_theme_role_override(ThemeRole::Pin, Some([9, 8, 7]));
            let handle = std::thread::spawn(move || {
                started_tx.send(()).expect("test receiver");
                let _app = crate::app::App::new(crate::client::DaemonClient::new(
                    std::path::PathBuf::from("/tmp/theme-scope-test.sock"),
                ));
                finished_tx.send(()).expect("test receiver");
            });
            started_rx.recv().expect("construction started");
            assert!(
                finished_rx.recv_timeout(Duration::from_millis(25)).is_err(),
                "App construction must wait for the active theme test scope"
            );
            assert_eq!(semantic_color(ThemeRole::Pin), Color::Rgb(9, 8, 7));
            handle
        });
        finished_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("App construction resumes after scope");
        handle.join().expect("App construction thread");
    }

    #[test]
    fn reexports_share_theme_globals_and_nested_guard() {
        use rsi_tui_base::ui::theme as base;
        let _outer = pin_theme_state();
        assert!(set_theme_by_name("goth"));
        clear_theme_role_overrides();
        {
            let _scope = pin_theme_state();
            assert!(base::test_render_guard().is_none());
            base::clear_theme_role_overrides();
            base::set_theme_by_index(0);
            set_theme_role_override(ThemeRole::Pin, Some([9, 8, 7]));
            assert_eq!(base::pin(), Color::Rgb(9, 8, 7));
            let nested = base::pin_theme_state();
            assert!(test_render_guard().is_none());
            base::set_theme_role_override(ThemeRole::Pin, Some([6, 5, 4]));
            set_theme_by_index(1);
            assert_eq!(base::active_theme_index(), 1);
            assert_eq!(pin(), Color::Rgb(6, 5, 4));
            drop(nested);
            assert_eq!(pin(), Color::Rgb(6, 5, 4));
        }
        // Nested scopes share the outermost snapshot and retain changes.
        assert_eq!(active_theme_index(), 1);
        assert_eq!(base::pin(), Color::Rgb(6, 5, 4));
    }
}
