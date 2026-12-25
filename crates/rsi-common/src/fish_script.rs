// #1149: fish keeps a `\'` escape inside single quotes, where the Bash lexer the guards use closes the quote.

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FishReading {
    AsWritten,
    Rewritten(String),
    Hides,
}

pub(crate) fn reading(script: &str) -> FishReading {
    let chars: Vec<char> = script.chars().collect();
    let mut fish = Fish::default();
    let mut as_written = Bash::default();
    let mut as_rewritten = Bash::default();
    let mut rewritten = String::new();
    let mut escaped_single_quote = false;
    let mut paren_rewritten = false;
    let mut written_hides = false;
    let mut rewritten_hides = false;
    let mut at = 0;
    while at < chars.len() {
        let step = fish.step(chars[at], chars.get(at + 1).copied());
        written_hides |= step.live && as_written.comparable() && as_written.hides();
        rewritten_hides |= step.live && as_rewritten.hides();
        escaped_single_quote |= step.escaped_single_quote;
        paren_rewritten |= step.bash_text == Some("$(");
        fish.substitution_seen |= step.substitution;
        let text = step.written(&chars[at..at + step.width]);
        rewritten.push_str(&text);
        for &c in &chars[at..at + step.width] {
            as_written.feed(c);
        }
        for c in text.chars() {
            as_rewritten.feed(c);
        }
        at += step.width;
    }
    if !fish.closed() {
        return FishReading::Hides;
    }
    if !escaped_single_quote {
        if written_hides {
            return FishReading::Hides;
        }
        if paren_rewritten {
            return FishReading::Rewritten(rewritten);
        }
        return FishReading::AsWritten;
    }
    if fish.substitution_seen
        || rewritten_hides
        || !as_rewritten.comparable()
        || !as_rewritten.ends_open()
    {
        return FishReading::Hides;
    }
    FishReading::Rewritten(rewritten)
}

fn is_boundary(c: char) -> bool {
    c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>')
}

struct Step {
    width: usize,
    live: bool,
    escaped_single_quote: bool,
    substitution: bool,
    bash_text: Option<&'static str>,
}

impl Step {
    fn new(width: usize) -> Self {
        Self {
            width,
            live: false,
            escaped_single_quote: false,
            substitution: false,
            bash_text: None,
        }
    }

    fn written(&self, chars: &[char]) -> String {
        match self.bash_text {
            Some(text) => text.to_string(),
            None => chars.iter().collect(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FishState {
    Code,
    Single,
    Double,
    Comment,
}

struct Fish {
    state: FishState,
    word_start: bool,
    substitution_seen: bool,
    substitutions: Vec<FishState>,
    dollar: bool,
}

impl Default for Fish {
    fn default() -> Self {
        Self {
            state: FishState::Code,
            word_start: true,
            substitution_seen: false,
            substitutions: Vec::new(),
            dollar: false,
        }
    }
}

impl Fish {
    fn closed(&self) -> bool {
        self.substitutions.is_empty() && matches!(self.state, FishState::Code | FishState::Comment)
    }

    fn step(&mut self, c: char, next: Option<char>) -> Step {
        match self.state {
            FishState::Code => self.code_step(c, next),
            FishState::Single => self.single_step(c, next),
            FishState::Double => self.double_step(c, next),
            FishState::Comment => {
                if c == '\n' {
                    self.state = FishState::Code;
                    self.word_start = true;
                }
                Step::new(1)
            }
        }
    }

    fn code_step(&mut self, c: char, next: Option<char>) -> Step {
        let after_dollar = std::mem::take(&mut self.dollar);
        let word_start = std::mem::replace(&mut self.word_start, is_boundary(c));
        if c == '\\' && next.is_some() {
            self.word_start = false;
            let mut step = Step::new(2);
            step.live = true;
            return step;
        }
        let mut step = Step::new(1);
        match c {
            '\'' => self.state = FishState::Single,
            '"' => self.state = FishState::Double,
            '#' if word_start => self.state = FishState::Comment,
            '$' => {
                step.live = true;
                self.dollar = true;
            }
            '(' => {
                step.live = true;
                self.substitutions.push(FishState::Code);
                if !after_dollar {
                    step.bash_text = Some("$(");
                }
            }
            ')' => self.close_paren(&mut step),
            c if c.is_whitespace() && c != '\n' => {}
            _ => step.live = true,
        }
        if matches!(c, '\'' | '"') {
            self.word_start = false;
        }
        step
    }

    fn close_paren(&mut self, step: &mut Step) {
        let Some(resume) = self.substitutions.pop() else {
            step.live = true;
            return;
        };
        self.state = resume;
        step.live = resume == FishState::Code;
    }

    fn single_step(&mut self, c: char, next: Option<char>) -> Step {
        if c == '\'' {
            self.state = FishState::Code;
            self.word_start = false;
            return Step::new(1);
        }
        if c != '\\' {
            return Step::new(1);
        }
        let mut step = Step::new(1);
        match next {
            Some('\'') => {
                step.width = 2;
                step.escaped_single_quote = true;
                step.bash_text = Some("'\\''");
            }
            Some('\\') => {
                step.width = 2;
                step.bash_text = Some("\\");
            }
            _ => {}
        }
        step
    }

    fn double_step(&mut self, c: char, next: Option<char>) -> Step {
        let after_dollar = std::mem::take(&mut self.dollar);
        let mut step = Step::new(1);
        match c {
            '"' => {
                self.state = FishState::Code;
                self.word_start = false;
            }
            '\\' if matches!(next, Some('"' | '$' | '\\' | '\n')) => step.width = 2,
            '$' => self.dollar = true,
            '(' if after_dollar => {
                step.substitution = true;
                self.substitutions.push(FishState::Double);
                self.state = FishState::Code;
                self.word_start = true;
            }
            _ => {}
        }
        step
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BashState {
    Open,
    Single,
    AnsiC,
    Double,
    Comment,
}

struct Bash {
    state: BashState,
    backslash: bool,
    word_start: bool,
    dollar: bool,
    uncertain: bool,
}

impl Default for Bash {
    fn default() -> Self {
        Self {
            state: BashState::Open,
            backslash: false,
            word_start: true,
            dollar: false,
            uncertain: false,
        }
    }
}

impl Bash {
    fn comparable(&self) -> bool {
        !self.uncertain
    }

    fn ends_open(&self) -> bool {
        matches!(self.state, BashState::Open | BashState::Comment) && !self.backslash
    }

    fn hides(&self) -> bool {
        self.state != BashState::Open || self.backslash
    }

    fn feed(&mut self, c: char) {
        match self.state {
            BashState::Open => self.open(c),
            BashState::Single => {
                if c == '\'' {
                    self.state = BashState::Open;
                    self.word_start = false;
                }
            }
            BashState::AnsiC => self.ansi_c(c),
            BashState::Double => self.double(c),
            BashState::Comment => {
                if c == '\n' {
                    self.state = BashState::Open;
                    self.word_start = true;
                }
            }
        }
    }

    fn open(&mut self, c: char) {
        let after_dollar = std::mem::take(&mut self.dollar);
        let word_start = std::mem::replace(&mut self.word_start, is_boundary(c));
        if std::mem::take(&mut self.backslash) {
            self.word_start = false;
            return;
        }
        match c {
            '\\' => {
                self.backslash = true;
                self.word_start = false;
            }
            '\'' if after_dollar => self.state = BashState::AnsiC,
            '\'' => self.state = BashState::Single,
            '"' => self.state = BashState::Double,
            '#' if word_start => self.state = BashState::Comment,
            '$' => {
                self.dollar = true;
                self.word_start = false;
            }
            _ => {}
        }
        if matches!(c, '\'' | '"') {
            self.word_start = false;
        }
    }

    fn ansi_c(&mut self, c: char) {
        if std::mem::take(&mut self.backslash) {
            return;
        }
        match c {
            '\\' => self.backslash = true,
            '\'' => {
                self.state = BashState::Open;
                self.word_start = false;
            }
            _ => {}
        }
    }

    fn double(&mut self, c: char) {
        let after_dollar = std::mem::take(&mut self.dollar);
        if std::mem::take(&mut self.backslash) && matches!(c, '$' | '`' | '"' | '\\' | '\n') {
            return;
        }
        match c {
            '\\' => self.backslash = true,
            '"' => {
                self.state = BashState::Open;
                self.word_start = false;
            }
            '$' => self.dollar = true,
            '(' | '{' if after_dollar => self.uncertain = true,
            '`' => self.uncertain = true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FishReading, reading};

    #[test]
    fn plain_scripts_are_read_as_written() {
        for script in [
            "echo hello",
            "echo 'a b' \"c d\"",
            "printf '%s' 'a\\\\' x",
            "echo hi # it\\'s",
            "echo \\' x",
            "echo \"it\\\"s\"",
        ] {
            assert_eq!(reading(script), FishReading::AsWritten, "{script}");
        }
    }

    #[test]
    fn escaped_single_quotes_are_rewritten_for_bash() {
        assert_eq!(
            reading("printf '%s' 'O\\'Reilly\\'s'"),
            FishReading::Rewritten("printf '%s' 'O'\\''Reilly'\\''s'".to_string())
        );
        assert_eq!(
            reading("echo 'a\\\\b\\'c' # note"),
            FishReading::Rewritten("echo 'a\\b'\\''c' # note".to_string())
        );
    }

    #[test]
    fn code_after_an_escaped_single_quote_is_judged_as_rewritten() {
        for (script, bash) in [
            (
                "grep --label='it\\'s' x ~/.npm*",
                "grep --label='it'\\''s' x ~/.npm*",
            ),
            (
                "grep --label='it\\'s' x ~/.npm* \\'",
                "grep --label='it'\\''s' x ~/.npm* \\'",
            ),
            ("echo 'a\\'b' ; pkill x \\'", "echo 'a'\\''b' ; pkill x \\'"),
            ("echo 'a\\'b'\ncat .npmrc", "echo 'a'\\''b'\ncat .npmrc"),
            ("rg -F 'it\\'s' README.md", "rg -F 'it'\\''s' README.md"),
        ] {
            assert_eq!(
                reading(script),
                FishReading::Rewritten(bash.to_string()),
                "{script}"
            );
        }
    }

    #[test]
    fn unreadable_or_diverging_scripts_are_hidden() {
        for script in [
            "echo 'a",
            "echo 'a\\'",
            "echo 'a\\'b' \"$(cat .npmrc)\"",
            "echo \"$(echo 'a\\'b')\"",
            "echo \"$(echo hi\"",
            "echo $'a\\\\' ; pkill x ' 'z\\'y'",
        ] {
            assert_eq!(reading(script), FishReading::Hides, "{script}");
        }
    }

    #[test]
    fn an_unquoted_paren_is_rewritten_as_a_bash_substitution() {
        for (script, bash) in [
            ("cat (echo a)", "cat $(echo a)"),
            ("cat (echo (echo a))", "cat $(echo $(echo a))"),
            (
                "echo \"$(echo (echo a) # \" b\n)\" x",
                "echo \"$(echo $(echo a) # \" b\n)\" x",
            ),
            ("echo \"$(echo a)\" (date)", "echo \"$(echo a)\" $(date)"),
            ("echo (echo 'a\\'b')", "echo $(echo 'a'\\''b')"),
        ] {
            assert_eq!(
                reading(script),
                FishReading::Rewritten(bash.to_string()),
                "{script}"
            );
        }
    }

    #[test]
    fn quoted_or_escaped_parens_are_read_as_written() {
        for script in [
            "cat $(echo a)",
            "echo '(a)'",
            "echo \"(a)\"",
            "echo \\(a\\)",
            "echo hi # (a",
        ] {
            assert_eq!(reading(script), FishReading::AsWritten, "{script}");
        }
    }

    #[test]
    fn an_unbalanced_paren_is_hidden() {
        for script in ["echo (date", "echo (echo (a)", "echo \"$(echo (a)\""] {
            assert_eq!(reading(script), FishReading::Hides, "{script}");
        }
    }

    #[test]
    fn a_quote_in_a_substitution_comment_does_not_close_the_double_quote() {
        for script in [
            "echo \"$(echo hi # Example \" inside a comment\n)\"",
            "echo \"$(echo \"$(echo a # \"\n)\" # \"\n)\" y",
        ] {
            assert_eq!(reading(script), FishReading::AsWritten, "{script}");
        }
    }
}
