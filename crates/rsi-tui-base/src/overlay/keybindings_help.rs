//! Which page the keybindings help overlay shows (#4228 slice 4).
//! `rsi::overlay::keybindings_help` re-exports it and keeps the overlay.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpView {
    Contextual,
    All,
    Symbols,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_views_are_distinct() {
        assert_ne!(HelpView::Contextual, HelpView::All);
        assert_ne!(HelpView::All, HelpView::Symbols);
    }
}
