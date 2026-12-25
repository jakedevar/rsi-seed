//! Embedded terminal emulator — PTY management and VT100 screen state.
//!
//! Uses `portable-pty` for cross-platform PTY allocation and `vt100` for
//! ANSI sequence parsing. The shell session persists across overlay toggles.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use rsi_common::pty_cursor_report::{CursorPositionRequestScanner, cursor_position_report};
use std::io::Write;
use std::num::NonZeroU16;

/// Embedded terminal state — owns the PTY connection and VT100 screen.
pub struct EmbeddedTerminal {
    /// VT100 screen parser — receives raw PTY output and maintains cell grid.
    parser: vt100::Parser,
    /// Writer to send keystrokes to the shell's stdin.
    writer: Box<dyn Write + Send>,
    /// PTY master handle for resize operations.
    pty_master: Box<dyn portable_pty::MasterPty + Send>,
    /// Child process handle for lifecycle management.
    child: Box<dyn portable_pty::Child + Send + Sync>,
    cursor_requests: CursorPositionRequestScanner,
    /// Whether the shell process is still alive.
    pub alive: bool,
}

impl EmbeddedTerminal {
    /// Spawn a new shell in a PTY.
    ///
    /// Uses `$SHELL` or falls back to `/bin/sh`. Returns the terminal state
    /// and an unbounded receiver for PTY output bytes. The caller must poll
    /// the receiver and feed bytes to [`process_bytes`].
    pub fn spawn(
        rows: u16,
        cols: u16,
    ) -> Result<(Self, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>), String> {
        let shell =
            rsi_common::identity::env_var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        Self::spawn_command(shell_command(&shell), rows, cols)
    }

    fn spawn_command(
        cmd: CommandBuilder,
        rows: u16,
        cols: u16,
    ) -> Result<(Self, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>), String> {
        let rows = terminal_dimension(rows);
        let cols = terminal_dimension(cols);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.get(),
                cols: cols.get(),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("PTY open failed: {e}"))?;

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("Shell spawn failed: {e}"))?;
        // Critical: drop slave so master reader sees EOF when child exits
        drop(pair.slave);

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("PTY reader clone failed: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("PTY writer failed: {e}"))?;

        // Dedicated reader thread — blocking I/O, sends bytes over channel
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut reader = reader;
                let mut buf = [0u8; 4096];
                loop {
                    match std::io::Read::read(&mut reader, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("Reader thread spawn failed: {e}"))?;

        Ok((
            Self {
                parser: vt100::Parser::new(rows, cols, 1000),
                cursor_requests: CursorPositionRequestScanner::new(),
                writer,
                pty_master: pair.master,
                child,
                alive: true,
            },
            rx,
        ))
    }

    /// Feed raw PTY output bytes into the VT100 parser.
    pub fn process_bytes(&mut self, data: &[u8]) {
        let mut start = 0;
        for end in self.cursor_requests.scan(data) {
            self.parser.process(&data[start..end]);
            start = end;
            let (row, col) = self.parser.screen().cursor_position();
            let report = cursor_position_report(row.saturating_add(1), col.saturating_add(1));
            let _ = self.write_input(&report);
        }
        self.parser.process(&data[start..]);
    }

    /// Write bytes to the PTY (send keystrokes to shell).
    pub fn write_input(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(data)?;
        self.writer.flush()
    }

    /// Forward pasted clipboard text to the PTY.
    ///
    /// If the inner program enabled bracketed paste mode (DECSET 2004),
    /// wrap the text in `\e[200~ … \e[201~` so the program treats it as a
    /// single paste (e.g. shells/editors won't auto-execute on embedded
    /// newlines). Otherwise send the raw text, translating newlines to `\r`
    /// to match what the Enter key sends.
    pub fn paste(&mut self, text: &str) -> std::io::Result<()> {
        let payload = build_paste_payload(text, self.parser.screen().bracketed_paste());
        self.writer.write_all(&payload)?;
        self.writer.flush()
    }

    /// Get the current VT100 screen state for rendering.
    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// Resize the terminal dimensions. Notifies shell via TIOCSWINSZ.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let rows = terminal_dimension(rows);
        let cols = terminal_dimension(cols);
        if self.parser.screen().size() == (rows, cols) {
            return;
        }
        self.parser.set_size(rows, cols);
        let _ = self.pty_master.resize(PtySize {
            rows: rows.get(),
            cols: cols.get(),
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    /// Kill the shell process.
    pub fn kill(&mut self) {
        if self.alive {
            let _ = self.child.kill();
            self.alive = false;
        }
    }
}

impl Drop for EmbeddedTerminal {
    fn drop(&mut self) {
        self.kill();
    }
}

fn terminal_dimension(size: u16) -> NonZeroU16 {
    NonZeroU16::new(size).unwrap_or(NonZeroU16::MIN)
}

fn shell_command(shell: &str) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(shell);
    export_login_shell(&mut cmd);
    cmd
}

fn export_login_shell(cmd: &mut CommandBuilder) {
    // #7829: portable-pty 0.9 keeps an inherited SHELL; without one it exports the login shell, as 0.8 always did.
    #[cfg(unix)]
    cmd.env_remove("SHELL");
    #[cfg(not(unix))]
    let _ = cmd;
}

/// Convert a crossterm KeyEvent to bytes suitable for writing to a PTY.
pub fn crossterm_key_to_bytes(key: KeyEvent) -> Vec<u8> {
    // Handle Ctrl+key combinations
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char(c) if c.is_ascii_lowercase() => {
                return vec![(c as u8) - b'a' + 1];
            }
            KeyCode::Char(c) if c.is_ascii_uppercase() => {
                return vec![(c.to_ascii_lowercase() as u8) - b'a' + 1];
            }
            _ => {}
        }
    }

    // Handle Alt+key (send ESC prefix)
    if key.modifiers.contains(KeyModifiers::ALT) {
        if let KeyCode::Char(c) = key.code {
            let mut buf = vec![0x1b]; // ESC
            let mut char_buf = [0u8; 4];
            let s = c.encode_utf8(&mut char_buf);
            buf.extend_from_slice(s.as_bytes());
            return buf;
        }
    }

    match key.code {
        KeyCode::Char(c) => {
            let mut buf = [0u8; 4];
            let s = c.encode_utf8(&mut buf);
            s.as_bytes().to_vec()
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::F(n) => match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            5 => b"\x1b[15~".to_vec(),
            6 => b"\x1b[17~".to_vec(),
            7 => b"\x1b[18~".to_vec(),
            8 => b"\x1b[19~".to_vec(),
            9 => b"\x1b[20~".to_vec(),
            10 => b"\x1b[21~".to_vec(),
            11 => b"\x1b[23~".to_vec(),
            12 => b"\x1b[24~".to_vec(),
            _ => vec![],
        },
        _ => vec![],
    }
}

/// Build the byte payload to forward pasted clipboard text to a PTY.
///
/// When `bracketed` is true (inner program enabled DECSET 2004), the text is
/// wrapped in `\e[200~ … \e[201~` so it is treated as a single paste. When
/// false, newlines are normalized to `\r` to match the Enter key.
pub fn build_paste_payload(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        let mut buf = Vec::with_capacity(text.len() + 12);
        buf.extend_from_slice(b"\x1b[200~");
        buf.extend_from_slice(text.as_bytes());
        buf.extend_from_slice(b"\x1b[201~");
        buf
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::build_paste_payload;

    #[test]
    fn bracketed_paste_wraps_text_verbatim() {
        let out = build_paste_payload("echo hi\nls\n", true);
        assert_eq!(out, b"\x1b[200~echo hi\nls\n\x1b[201~");
    }

    #[test]
    fn unbracketed_paste_normalizes_newlines_to_cr() {
        assert_eq!(build_paste_payload("a\nb", false), b"a\rb");
        assert_eq!(build_paste_payload("a\r\nb", false), b"a\rb");
        assert_eq!(build_paste_payload("a\rb", false), b"a\rb");
    }

    #[test]
    fn unbracketed_paste_without_newline_is_unchanged() {
        assert_eq!(build_paste_payload("hello", false), b"hello");
    }

    #[cfg(unix)]
    mod pty {
        use super::super::{EmbeddedTerminal, export_login_shell};
        use portable_pty::CommandBuilder;
        use tokio::sync::mpsc::UnboundedReceiver;

        fn script(source: &str) -> CommandBuilder {
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args(["-c", source]);
            cmd
        }

        fn read_until(
            terminal: &mut EmbeddedTerminal,
            output: &mut UnboundedReceiver<Vec<u8>>,
            expected: &str,
        ) {
            while !terminal.screen().contents().contains(expected) {
                let Some(chunk) = output.blocking_recv() else {
                    panic!("terminal closed at: {:?}", terminal.screen().contents());
                };
                terminal.process_bytes(&chunk);
            }
        }

        #[test]
        fn spawned_child_sees_input_and_the_resized_terminal() {
            let cmd = script("stty size; read line; stty size; echo got:$line");
            let (mut terminal, mut output) =
                EmbeddedTerminal::spawn_command(cmd, 24, 80).expect("spawn on a PTY");
            read_until(&mut terminal, &mut output, "24 80");

            terminal.resize(10, 40);
            terminal.write_input(b"go\r").expect("write to the PTY");
            read_until(&mut terminal, &mut output, "got:go");

            assert_eq!(terminal.screen().contents(), "24 80\ngo\n10 40\ngot:go");
        }

        #[test]
        fn cursor_position_query_is_answered_with_the_screen_cursor() {
            let cmd = script(
                "stty -icanon -echo min 1; printf 'ab\\033[6n'; \
                 r=$(dd bs=1 count=6 2>/dev/null | tr -d '\\033'); echo \"reply=$r\"",
            );
            let (mut terminal, mut output) =
                EmbeddedTerminal::spawn_command(cmd, 24, 80).expect("spawn on a PTY");
            read_until(&mut terminal, &mut output, "reply=[1;3R");
        }

        #[test]
        fn resize_keeps_the_cursor_line_visible_and_restores_scrollback() {
            let cmd = script("printf 'one\\ntwo\\nthree'");
            let (mut terminal, mut output) =
                EmbeddedTerminal::spawn_command(cmd, 3, 20).expect("spawn on a PTY");
            read_until(&mut terminal, &mut output, "three");

            terminal.resize(2, 20);
            assert_eq!(terminal.screen().contents(), "two\nthree");
            assert_eq!(terminal.screen().cursor_position(), (1, 5));

            terminal.resize(4, 20);
            assert_eq!(terminal.screen().contents(), "one\ntwo\nthree");
            assert_eq!(terminal.screen().cursor_position(), (2, 5));
        }

        #[test]
        fn zero_dimensions_are_clamped_on_spawn_and_resize() {
            let (mut terminal, _output) =
                EmbeddedTerminal::spawn_command(script("exit 0"), 0, 20).expect("spawn on a PTY");
            let (rows, cols) = terminal.screen().size();
            assert_eq!((rows.get(), cols.get()), (1, 20));
            let size = terminal.pty_master.get_size().expect("read PTY size");
            assert_eq!((size.rows, size.cols), (1, 20));

            terminal.resize(4, 0);
            let (rows, cols) = terminal.screen().size();
            assert_eq!((rows.get(), cols.get()), (4, 1));
            let size = terminal.pty_master.get_size().expect("read PTY size");
            assert_eq!((size.rows, size.cols), (4, 1));
        }

        #[test]
        fn screen_cells_carry_style_wide_characters_and_split_input() {
            let (mut terminal, _output) =
                EmbeddedTerminal::spawn_command(script("exit 0"), 2, 20).expect("spawn on a PTY");
            let bytes = "\x1b[?2004h\x1b[1;3;4;38;2;1;2;3;48;5;4mA\x1b[0m漢é".as_bytes();
            for byte in bytes {
                terminal.process_bytes(std::slice::from_ref(byte));
            }

            let screen = terminal.screen();
            assert!(screen.bracketed_paste());
            assert_eq!(screen.contents(), "A漢é");
            let styled = screen.cell(0, 0).expect("styled cell");
            assert_eq!(styled.contents(), "A");
            assert!(styled.bold() && styled.italic() && styled.underline());
            assert_eq!(styled.fgcolor(), vt100::Color::Rgb(1, 2, 3));
            assert_eq!(styled.bgcolor(), vt100::Color::Idx(4));
            assert!(screen.cell(0, 1).expect("wide cell").is_wide());
            assert!(
                screen
                    .cell(0, 2)
                    .expect("second half")
                    .is_wide_continuation()
            );
            assert_eq!(screen.cursor_position(), (0, 4));
        }

        #[test]
        fn child_shell_variable_is_the_login_shell() {
            let mut login = CommandBuilder::new("/bin/sh");
            login.env_remove("SHELL");
            let expected = format!("shell={}.", login.get_shell());
            let mut cmd = script("echo shell=$SHELL.");
            cmd.env("SHELL", "/inherited/by/the/tui");
            export_login_shell(&mut cmd);

            let (mut terminal, mut output) =
                EmbeddedTerminal::spawn_command(cmd, 24, 200).expect("spawn on a PTY");
            read_until(&mut terminal, &mut output, &expected);

            assert_eq!(terminal.screen().contents(), expected);
        }
    }
}
