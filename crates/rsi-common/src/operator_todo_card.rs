// #8677: one operator ask is one card; `title` is the Ask and `how` holds the other parts.
// Format: `Owner:`, `Trigger:`, `Why:`, `Options:`, `Blocks:`, `Then:`, each label at the start of a line.
// Format: each option is a `- ` line under `Options:`; exactly one carries `(pick)`.

/// Format: the longest Ask (an item's `title`), in characters.
pub const OPERATOR_TODO_MAX_ASK_CHARS: usize = 60;

/// Format: `(pick)` marks the writer's pick on its option line.
const PICK_MARK: &str = "(pick)";

/// Format: `Owner: hub PM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorTodoCardLabel {
    Owner,
    Trigger,
    Why,
    Options,
    Blocks,
    Then,
}

impl OperatorTodoCardLabel {
    const ALL: [Self; 6] = [
        Self::Owner,
        Self::Trigger,
        Self::Why,
        Self::Options,
        Self::Blocks,
        Self::Then,
    ];

    /// Format: `Why`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Owner => "Owner",
            Self::Trigger => "Trigger",
            Self::Why => "Why",
            Self::Options => "Options",
            Self::Blocks => "Blocks",
            Self::Then => "Then",
        }
    }

    /// Format: `Why: text` gives `(Why, " text")`.
    #[must_use]
    pub fn split(line: &str) -> Option<(Self, &str)> {
        Self::ALL.into_iter().find_map(|label| {
            let rest = line.strip_prefix(label.name())?.strip_prefix(':')?;
            Some((label, rest))
        })
    }
}

/// Format: `- A (pick): run codex login` gives text `A: run codex login`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorTodoOption {
    pub text: String,
    pub pick: bool,
}

/// Format: the parts of a card; a multi-line part keeps its line breaks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OperatorTodoCard {
    /// Format: lines under no label.
    pub preface: String,
    pub owner: String,
    pub trigger: String,
    pub why: String,
    pub options: Vec<OperatorTodoOption>,
    pub blocks: String,
    pub then: String,
}

impl OperatorTodoCard {
    /// Format: `None` for text with no `- ` option under `Options:`, which stays plain prose.
    #[must_use]
    pub fn parse(how: &str) -> Option<Self> {
        let mut card = Self::default();
        let mut current = None;
        for line in how.lines() {
            let (label, text) = match OperatorTodoCardLabel::split(line) {
                Some((label, rest)) => {
                    current = Some(label);
                    (current, rest.trim_start())
                }
                None => (current, line),
            };
            let text = text.trim_end();
            if text.trim().is_empty() {
                continue;
            }
            let part = match label {
                None => &mut card.preface,
                Some(OperatorTodoCardLabel::Owner) => &mut card.owner,
                Some(OperatorTodoCardLabel::Trigger) => &mut card.trigger,
                Some(OperatorTodoCardLabel::Why) => &mut card.why,
                Some(OperatorTodoCardLabel::Blocks) => &mut card.blocks,
                Some(OperatorTodoCardLabel::Then) => &mut card.then,
                Some(OperatorTodoCardLabel::Options) => {
                    if let Some(option) = text.trim_start().strip_prefix("- ") {
                        card.options.push(parse_option(option));
                        continue;
                    }
                    if let Some(option) = card.options.last_mut() {
                        if !option.text.is_empty() {
                            option.text.push(' ');
                        }
                        option.text.push_str(text.trim_start());
                        continue;
                    }
                    &mut card.preface
                }
            };
            if !part.is_empty() {
                part.push('\n');
            }
            part.push_str(text);
        }
        (!card.options.is_empty()).then_some(card)
    }

    /// Format: the writer's marked option.
    #[must_use]
    pub fn pick(&self) -> Option<&OperatorTodoOption> {
        self.options.iter().find(|option| option.pick)
    }
}

/// Format: `A (pick): x` is the pick `A: x`.
fn parse_option(line: &str) -> OperatorTodoOption {
    let line = line.trim();
    let Some(at) = line.to_ascii_lowercase().find(PICK_MARK) else {
        return OperatorTodoOption {
            text: line.to_string(),
            pick: false,
        };
    };
    let before = &line[..at];
    let after = &line[at + PICK_MARK.len()..];
    let text = if before.is_empty() {
        after.trim_start().to_string()
    } else {
        format!("{}{after}", before.trim_end())
    };
    OperatorTodoOption { text, pick: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD: &str = "Owner: hub PM\n\
        Trigger: the Codex login expired\n\
        Why: reviews wait.\n\
        P1 review(c) ⇒ login\n\
        Options:\n\
        - A (pick): run codex login\n\
        - B: keep Codex paused\n  until Monday\n\
        Blocks: #8690\n\
        Then:\n\
        - A: reviews resume\n\
        - B: reviews move to Claude";

    #[test]
    fn a_card_splits_into_its_parts_and_marks_the_pick() {
        let card = OperatorTodoCard::parse(CARD).expect("card");
        assert_eq!(card.owner, "hub PM");
        assert_eq!(card.trigger, "the Codex login expired");
        assert_eq!(card.why, "reviews wait.\nP1 review(c) ⇒ login");
        assert_eq!(
            card.options,
            [
                OperatorTodoOption {
                    text: "A: run codex login".into(),
                    pick: true,
                },
                OperatorTodoOption {
                    text: "B: keep Codex paused until Monday".into(),
                    pick: false,
                },
            ]
        );
        assert_eq!(
            card.pick().map(|o| o.text.as_str()),
            Some("A: run codex login")
        );
        assert_eq!(card.blocks, "#8690");
        assert_eq!(
            card.then,
            "- A: reviews resume\n- B: reviews move to Claude"
        );
    }

    #[test]
    fn text_without_an_option_line_is_not_a_card() {
        for prose in ["codex login", "Options: yes or no", "Why: x\nOptions:\n"] {
            assert_eq!(OperatorTodoCard::parse(prose), None, "{prose:?}");
        }
    }

    #[test]
    fn unlabelled_lines_are_kept() {
        let card = OperatorTodoCard::parse("Ask: log in\nOptions:\n- (pick) do it").expect("card");
        assert_eq!(card.preface, "Ask: log in");
        assert_eq!(card.pick().map(|o| o.text.as_str()), Some("do it"));
    }
}
