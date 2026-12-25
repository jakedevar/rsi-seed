//! Registers and the system clipboard (#6585 S4), ported from neovim's
//! register file (`:h registers`; `op_yank`, `op_delete`,
//! `shift_delete_registers` and `get_yank_register` in `src/nvim/ops.c`).
//!
//! One register file serves every vim-editing surface, as one neovim instance
//! has one: it is thread-local, and the TUI handles keys on one thread
//! (`current_thread` runtime), so a yank in the input bar can be put in the
//! file viewer. Tests run on their own threads, so each starts empty.
//!
//! `"+` and `"*` (one shared clipboard, as on macOS and Windows) go through a
//! [`ClipboardBackend`]: the system backend writes with OSC 52 and reads with
//! the OS clipboard. When no system clipboard can be read (a headless host or
//! test), the register keeps working as an internal register, as neovim's
//! `"+` does without a clipboard provider. An unnamed yank also writes the
//! clipboard (neovim with `clipboard=unnamedplus`, PM decision on #6585);
//! deletes, named registers and `"_` never touch it.

use super::state::InsertPiece;
use std::cell::RefCell;
use std::rc::Rc;

/// How a register's text is put (`:h linewise-register`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegKind {
    /// Characters: put inside the line.
    Char,
    /// Whole lines: put above or below the cursor line.
    Line,
    /// A block of the given width (a blockwise yank or delete, #6585 S12):
    /// put column by column on successive lines.
    Block(usize),
}

/// The contents of one register: its lines and how they are put.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Register {
    pub kind: RegKind,
    /// Never empty. A charwise register spanning a line break has one entry
    /// per line part; a linewise register has one entry per line.
    pub lines: Vec<String>,
}

impl Register {
    pub fn charwise(text: &str) -> Self {
        Self {
            kind: RegKind::Char,
            lines: text.split('\n').map(str::to_string).collect(),
        }
    }

    pub fn linewise(lines: Vec<String>) -> Self {
        let lines = if lines.is_empty() {
            vec![String::new()]
        } else {
            lines
        };
        Self {
            kind: RegKind::Line,
            lines,
        }
    }

    /// Clipboard text with no type information: neovim treats text ending
    /// in a line break as linewise (`get_clipboard` in `ops.c`).
    pub fn from_clipboard(text: &str) -> Self {
        let text = text.replace("\r\n", "\n");
        match text.strip_suffix('\n') {
            Some(body) => Self::linewise(body.split('\n').map(str::to_string).collect()),
            None => Self::charwise(&text),
        }
    }

    /// The text as neovim's `getreg()` returns it: a linewise register ends
    /// in a line break.
    pub fn text(&self) -> String {
        let mut text = self.lines.join("\n");
        if self.kind == RegKind::Line {
            text.push('\n');
        }
        text
    }

    /// Append `new` (`"Ayw`): a linewise part makes the result linewise; a
    /// charwise result joins the old last line with the new first line.
    fn append(&mut self, new: Register) {
        match (self.kind, new.kind) {
            (_, RegKind::Line) => self.kind = RegKind::Line,
            // Blocks append as more lines of the block, as wide as the widest.
            (RegKind::Block(a), RegKind::Block(b)) => {
                self.kind = RegKind::Block(a.max(b));
                self.lines.extend(new.lines);
                return;
            }
            _ => {}
        }
        if self.kind == RegKind::Char {
            let mut parts = new.lines.into_iter();
            if let (Some(first), Some(last)) = (parts.next(), self.lines.last_mut()) {
                last.push_str(&first);
            }
            self.lines.extend(parts);
        } else {
            self.lines.extend(new.lines);
        }
    }
}

/// Reads and writes the system clipboard behind `"+` and `"*`.
pub trait ClipboardBackend {
    /// The clipboard text, or `None` when no clipboard can be read.
    fn read(&self) -> Option<String>;
    fn write(&self, text: &str);
}

/// The OS clipboard: OSC 52 to write (works over SSH and in tmux), the
/// native clipboard to read (`arboard`, then `xclip` on X11).
pub struct SystemClipboard;

impl ClipboardBackend for SystemClipboard {
    fn read(&self) -> Option<String> {
        crate::clipboard::read_text()
    }

    fn write(&self, text: &str) {
        crate::clipboard::osc52_copy(text);
    }
}

/// No system clipboard: `"+` and `"*` stay internal registers.
pub struct NoClipboard;

impl ClipboardBackend for NoClipboard {
    fn read(&self) -> Option<String> {
        None
    }

    fn write(&self, _text: &str) {}
}

/// A register name `"x` accepts. The read-only registers (`".`, `":`, `"%`,
/// `"/`) and the expression register are not implemented yet.
pub fn is_valid_name(name: char) -> bool {
    matches!(name, 'a'..='z' | 'A'..='Z' | '0'..='9' | '"' | '-' | '_' | '+' | '*')
}

/// `""` names the unnamed register, the same as giving no register.
fn normalize(name: Option<char>) -> Option<char> {
    name.filter(|&n| n != '"')
}

fn is_clipboard(name: char) -> bool {
    matches!(name, '+' | '*')
}

/// Neovim's register file.
#[derive(Debug, Default)]
pub struct RegisterFile {
    /// `"0` (last yank) and `"1`-`"9` (deletes, shifted).
    numbered: [Option<Register>; 10],
    /// `"a`-`"z`.
    named: [Option<Register>; 26],
    /// `"-`: the last delete within one line.
    small_delete: Option<Register>,
    /// The internal copy of `"+` / `"*`.
    clipboard: Option<Register>,
    /// The register the unnamed register points to (neovim's `y_previous`).
    previous: Option<char>,
    /// `".`: the keys typed in the last insert session, replayed as typed
    /// by `CTRL-R .`, `CTRL-A` and `CTRL-@` (#6585 S10).
    last_insert: Option<Vec<InsertPiece>>,
    /// The register `@@` runs again (neovim's `execreg_lastc`, #6585 S11).
    last_executed: Option<char>,
}

impl RegisterFile {
    fn slot(&self, key: char) -> Option<&Option<Register>> {
        match key {
            'a'..='z' => Some(&self.named[key as usize - 'a' as usize]),
            '0'..='9' => Some(&self.numbered[key as usize - '0' as usize]),
            '-' => Some(&self.small_delete),
            '+' | '*' => Some(&self.clipboard),
            _ => None,
        }
    }

    fn slot_mut(&mut self, key: char) -> Option<&mut Option<Register>> {
        match key {
            'a'..='z' => Some(&mut self.named[key as usize - 'a' as usize]),
            '0'..='9' => Some(&mut self.numbered[key as usize - '0' as usize]),
            '-' => Some(&mut self.small_delete),
            '+' | '*' => Some(&mut self.clipboard),
            _ => None,
        }
    }

    /// Write `reg` into register `name` (uppercase appends) and point the
    /// unnamed register at it.
    fn write_named(&mut self, name: char, reg: Register, clip: &dyn ClipboardBackend) {
        let key = name.to_ascii_lowercase();
        let append = name.is_ascii_uppercase();
        if let Some(slot) = self.slot_mut(key) {
            match slot {
                Some(current) if append => current.append(reg),
                _ => *slot = Some(reg),
            }
        }
        self.previous = Some(key);
        if is_clipboard(key)
            && let Some(reg) = &self.clipboard
        {
            clip.write(&reg.text());
        }
    }

    /// A yank (`y`, `Y`, visual `y`) into `name`, or into `"0` when no
    /// register was given.
    pub fn yank(&mut self, name: Option<char>, reg: Register, clip: &dyn ClipboardBackend) {
        match normalize(name) {
            Some('_') => {}
            Some(name) => self.write_named(name, reg, clip),
            None => {
                // `clipboard=unnamedplus`: the yank also becomes `"+`.
                self.clipboard = Some(reg.clone());
                clip.write(&reg.text());
                self.write_named('0', reg, clip);
            }
        }
    }

    /// A delete or change (`d`, `c`, `x`, `s`, visual `d` ...). `reg_one`
    /// marks the motions neovim always files in `"1` (`%`, `(`, `)`, `{`,
    /// `}`, and later searches and marks).
    pub fn delete(
        &mut self,
        name: Option<char>,
        reg: Register,
        reg_one: bool,
        clip: &dyn ClipboardBackend,
    ) {
        let name = normalize(name);
        if name == Some('_') {
            return;
        }
        if let Some(name) = name {
            self.write_named(name, reg.clone(), clip);
        }
        let multiline = reg.kind == RegKind::Line || reg.lines.len() > 1;
        if multiline || reg_one {
            self.numbered[1..].rotate_right(1);
            self.numbered[1] = Some(reg.clone());
            if !name.is_some_and(|n| n.is_ascii_uppercase()) {
                self.previous = Some('1');
            }
        }
        if name.is_none() && !multiline {
            self.small_delete = Some(reg);
            self.previous = Some('-');
        }
    }

    /// The register a put reads: `name`, or the one the unnamed register
    /// points to. `"+` / `"*` read the system clipboard and fall back to the
    /// internal copy when it cannot be read.
    pub fn get(&self, name: Option<char>, clip: &dyn ClipboardBackend) -> Option<Register> {
        let key = match normalize(name) {
            None => self.previous.unwrap_or('0'),
            Some('_') => return None,
            Some(name) => name.to_ascii_lowercase(),
        };
        if is_clipboard(key)
            && let Some(text) = clip.read()
        {
            let text = text.replace("\r\n", "\n");
            // Our own last write keeps its type (a linewise yank stays
            // linewise even when the clipboard dropped the final newline).
            if let Some(own) = &self.clipboard {
                let own_text = own.text();
                if own_text == text || own_text.strip_suffix('\n') == Some(text.as_str()) {
                    return Some(own.clone());
                }
            }
            return Some(Register::from_clipboard(&text));
        }
        self.slot(key).cloned().flatten()
    }

    /// A macro recorded with `q{name}` (#6585 S11): charwise text written to
    /// the register (appended for an uppercase name). The unnamed register
    /// keeps pointing where it did, as in neovim.
    pub fn record(&mut self, name: char, text: &str) {
        let reg = Register::charwise(text);
        if let Some(slot) = self.slot_mut(name.to_ascii_lowercase()) {
            match slot {
                Some(current) if name.is_ascii_uppercase() => current.append(reg),
                _ => *slot = Some(reg),
            }
        }
    }

    /// The register `@@` runs.
    pub fn last_executed(&self) -> Option<char> {
        self.last_executed
    }

    pub fn set_last_executed(&mut self, name: char) {
        self.last_executed = Some(name);
    }

    /// The text of the register the unnamed register points to, without
    /// reading the system clipboard.
    pub fn unnamed_text(&self) -> String {
        self.slot(self.previous.unwrap_or('0'))
            .and_then(Option::as_ref)
            .map(Register::text)
            .unwrap_or_default()
    }
}

thread_local! {
    static REGISTERS: RefCell<RegisterFile> = RefCell::new(RegisterFile::default());
    static BACKEND: RefCell<Rc<dyn ClipboardBackend>> = RefCell::new(default_backend());
}

fn default_backend() -> Rc<dyn ClipboardBackend> {
    // This crate's own unit tests never touch the host clipboard.
    if cfg!(test) {
        Rc::new(NoClipboard)
    } else {
        Rc::new(SystemClipboard)
    }
}

/// Replace this thread's clipboard backend; returns the previous one.
/// Tests install a fake so `"+` never reads or writes the host clipboard.
pub fn set_clipboard_backend(backend: Rc<dyn ClipboardBackend>) -> Rc<dyn ClipboardBackend> {
    BACKEND.with(|b| std::mem::replace(&mut *b.borrow_mut(), backend))
}

/// Write `text` to this thread's clipboard backend.
pub fn write_clipboard(text: &str) {
    let clip = BACKEND.with(|b| b.borrow().clone());
    clip.write(text);
}

/// Run `f` over this thread's register file and clipboard backend.
pub(super) fn with_registers<R>(
    f: impl FnOnce(&mut RegisterFile, &dyn ClipboardBackend) -> R,
) -> R {
    let clip = BACKEND.with(|b| b.borrow().clone());
    REGISTERS.with(|r| f(&mut r.borrow_mut(), &*clip))
}

/// Read register `name` as a put would (`"` for the unnamed register).
pub fn read_register(name: char) -> Option<Register> {
    with_registers(|file, clip| file.get(Some(name), clip))
}

/// Keep the keys of the insert session that just ended as `".`.
pub(super) fn set_last_insert(pieces: Vec<InsertPiece>) {
    with_registers(|file, _| file.last_insert = Some(pieces));
}

/// The keys of the last insert session (`".`), if any ended yet.
pub(super) fn last_insert() -> Option<Vec<InsertPiece>> {
    with_registers(|file, _| file.last_insert.clone())
}

/// Empty this thread's register file.
pub fn clear_registers() {
    REGISTERS.with(|r| *r.borrow_mut() = RegisterFile::default());
}

/// A test clipboard that records writes and serves a settable text.
#[cfg(test)]
#[derive(Default)]
pub(super) struct FakeClipboard {
    pub text: RefCell<Option<String>>,
    pub writes: RefCell<Vec<String>>,
}

#[cfg(test)]
impl ClipboardBackend for FakeClipboard {
    fn read(&self) -> Option<String> {
        self.text.borrow().clone()
    }

    fn write(&self, text: &str) {
        self.writes.borrow_mut().push(text.to_string());
        *self.text.borrow_mut() = Some(text.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(t: &str) -> Register {
        Register::charwise(t)
    }

    fn lines(l: &[&str]) -> Register {
        Register::linewise(l.iter().map(|s| s.to_string()).collect())
    }

    fn text_of(file: &RegisterFile, name: char) -> Option<String> {
        file.get(Some(name), &NoClipboard).map(|r| r.text())
    }

    #[test]
    fn yanks_fill_zero_and_named_registers_and_point_unnamed_at_them() {
        let mut file = RegisterFile::default();
        file.yank(None, chars("one"), &NoClipboard);
        assert_eq!(text_of(&file, '0').as_deref(), Some("one"));
        assert_eq!(file.unnamed_text(), "one");
        file.yank(Some('a'), chars("two"), &NoClipboard);
        assert_eq!(text_of(&file, 'a').as_deref(), Some("two"));
        // A named yank leaves "0 alone and the unnamed register follows it.
        assert_eq!(text_of(&file, '0').as_deref(), Some("one"));
        assert_eq!(file.unnamed_text(), "two");
        // The black hole changes nothing.
        file.yank(Some('_'), chars("gone"), &NoClipboard);
        assert_eq!(file.unnamed_text(), "two");
        assert_eq!(file.get(Some('_'), &NoClipboard), None);
    }

    #[test]
    fn uppercase_appends_with_neovim_type_rules() {
        let mut file = RegisterFile::default();
        file.yank(Some('a'), chars("ab"), &NoClipboard);
        file.yank(Some('A'), chars("cd"), &NoClipboard);
        assert_eq!(text_of(&file, 'a').as_deref(), Some("abcd"));
        // A linewise part makes the whole register linewise.
        file.yank(Some('A'), lines(&["line"]), &NoClipboard);
        let a = file.get(Some('a'), &NoClipboard).unwrap();
        assert_eq!(a.kind, RegKind::Line);
        assert_eq!(a.text(), "abcd\nline\n");
        // Charwise text appended to a linewise register is a new line.
        file.yank(Some('A'), chars("x"), &NoClipboard);
        assert_eq!(text_of(&file, 'a').as_deref(), Some("abcd\nline\nx\n"));
        // An append to an empty register just writes it.
        file.yank(Some('B'), chars("b"), &NoClipboard);
        assert_eq!(text_of(&file, 'b').as_deref(), Some("b"));
    }

    #[test]
    fn deletes_shift_numbered_registers_and_fill_the_small_delete_register() {
        let mut file = RegisterFile::default();
        file.delete(None, lines(&["l1"]), false, &NoClipboard);
        file.delete(None, chars("a\nb"), false, &NoClipboard);
        assert_eq!(text_of(&file, '1').as_deref(), Some("a\nb"));
        assert_eq!(text_of(&file, '2').as_deref(), Some("l1\n"));
        assert_eq!(file.unnamed_text(), "a\nb");
        // Within one line: "- only, the numbered registers stay.
        file.delete(None, chars("w"), false, &NoClipboard);
        assert_eq!(text_of(&file, '-').as_deref(), Some("w"));
        assert_eq!(text_of(&file, '1').as_deref(), Some("a\nb"));
        assert_eq!(file.unnamed_text(), "w");
        // A `%`-style motion files even a one-line delete in "1 and "-.
        file.delete(None, chars("(x)"), true, &NoClipboard);
        assert_eq!(text_of(&file, '1').as_deref(), Some("(x)"));
        assert_eq!(text_of(&file, '2').as_deref(), Some("a\nb"));
        assert_eq!(text_of(&file, '-').as_deref(), Some("(x)"));
        // "9 falls off the end after nine more multi-line deletes.
        for i in 0..9 {
            file.delete(None, lines(&[&format!("n{i}")]), false, &NoClipboard);
        }
        assert_eq!(text_of(&file, '1').as_deref(), Some("n8\n"));
        assert_eq!(text_of(&file, '9').as_deref(), Some("n0\n"));
    }

    #[test]
    fn named_and_black_hole_deletes() {
        let mut file = RegisterFile::default();
        file.yank(None, chars("kept"), &NoClipboard);
        file.delete(Some('_'), lines(&["gone"]), false, &NoClipboard);
        assert_eq!(file.unnamed_text(), "kept");
        assert_eq!(file.get(Some('1'), &NoClipboard), None);
        // A named one-line delete fills that register, not "-.
        file.delete(Some('q'), chars("w"), false, &NoClipboard);
        assert_eq!(text_of(&file, 'q').as_deref(), Some("w"));
        assert_eq!(file.get(Some('-'), &NoClipboard), None);
        assert_eq!(file.unnamed_text(), "w");
        // A named multi-line delete also shifts into "1 (neovim's op_delete).
        file.delete(Some('q'), lines(&["x"]), false, &NoClipboard);
        assert_eq!(text_of(&file, '1').as_deref(), Some("x\n"));
        // `""` is the unnamed register.
        assert_eq!(text_of(&file, '"').as_deref(), Some("x\n"));
    }

    #[test]
    fn clipboard_registers_read_the_system_and_fall_back_to_the_internal_copy() {
        let clip = FakeClipboard::default();
        let mut file = RegisterFile::default();
        // Headless: "+ works as an internal register.
        file.yank(Some('+'), lines(&["a"]), &NoClipboard);
        assert_eq!(text_of(&file, '+').as_deref(), Some("a\n"));
        assert_eq!(text_of(&file, '*').as_deref(), Some("a\n"));
        // An unnamed yank writes the clipboard; a named one does not.
        file.yank(None, chars("yanked"), &clip);
        file.yank(Some('a'), chars("named"), &clip);
        file.delete(None, chars("del"), false, &clip);
        assert_eq!(*clip.writes.borrow(), vec!["yanked".to_string()]);
        // Text copied elsewhere wins; a trailing newline makes it linewise.
        *clip.text.borrow_mut() = Some("from\r\nelsewhere\r\n".to_string());
        let got = file.get(Some('+'), &clip).unwrap();
        assert_eq!(got, lines(&["from", "elsewhere"]));
        // Our own linewise write keeps its type when the newline was dropped.
        file.yank(Some('*'), lines(&["own"]), &clip);
        *clip.text.borrow_mut() = Some("own".to_string());
        assert_eq!(file.get(Some('+'), &clip).unwrap(), lines(&["own"]));
        assert!(is_valid_name('+') && is_valid_name('Z') && !is_valid_name('.'));
    }

    #[test]
    fn thread_registers_and_backend_are_replaceable() {
        clear_registers();
        let previous = set_clipboard_backend(Rc::new(FakeClipboard::default()));
        with_registers(|file, clip| file.yank(None, chars("t"), clip));
        assert_eq!(read_register('"'), Some(chars("t")));
        assert_eq!(read_register('+'), Some(chars("t")));
        clear_registers();
        set_clipboard_backend(previous);
        assert_eq!(read_register('0'), None);
    }
}
