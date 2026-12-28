use rsi::app::App;
use rsi::client::DaemonClient;
use std::path::Path;

fn main() -> color_eyre::Result<()> {
    rsi_common::identity::enter_process();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> color_eyre::Result<()> {
    color_eyre::install()?;
    rsi_common::harness_keys::disable_core_dumps()?;

    // Initialize tracing to file (not stdout — that's the terminal)
    let log_dir = rsi_common::identity::data_dir();
    let _ = std::fs::create_dir_all(&log_dir);
    let bin = rsi_common::identity::CLI_BINARY;

    // #6018: `seed todo` is an operator CLI command, not the TUI. It talks to the daemon and exits.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == "key") {
        if let Err(message) = rsi::harness_keys::command(&args[1..]).await {
            eprintln!("{bin}: {message}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // #6186: `seed export-scan` needs no daemon either: it reads the project registry.
    if let Some(parsed) = rsi::export_scan::parse(&args) {
        let parsed = parsed.unwrap_or_else(|error| {
            eprintln!("{bin}: {error}\n\nusage:\n{}", rsi::export_scan::USAGE);
            std::process::exit(2);
        });
        match rsi::export_scan::run_cli(&parsed) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("{bin}: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    // #3789: `seed report-issue` needs no daemon (works on an unpaired install).
    if let Some(parsed) = rsi::report_issue::parse(&args) {
        let parsed = parsed.unwrap_or_else(|error| {
            eprintln!("{bin}: {error}\n\nusage:\n{}", rsi::report_issue::USAGE);
            std::process::exit(2);
        });
        match rsi::report_issue::run_cli(&parsed) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("{bin}: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if let Some(parsed) = rsi::resolve_review_thread::parse(&args) {
        let parsed = parsed.unwrap_or_else(|error| {
            eprintln!(
                "{bin}: {error}\n\nusage:\n{}",
                rsi::resolve_review_thread::USAGE
            );
            std::process::exit(2);
        });
        match rsi::resolve_review_thread::run_cli(&parsed) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("{bin}: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if let Some(parsed) = rsi::goal_tree_cli::parse(&args) {
        let command = parsed.unwrap_or_else(|error| {
            eprintln!("{bin}: {error}\n\n{}", rsi::portable_cli::USAGE);
            std::process::exit(2);
        });
        let mut client = DaemonClient::for_operator_command();
        if let Err(error) = rsi::goal_tree_cli::run(command, &mut client).await {
            eprintln!("{bin}: {error}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(parsed) = rsi::seed_memory_cli::parse(&args) {
        let command = parsed.unwrap_or_else(|error| {
            eprintln!("{bin}: {error}\n\n{}", rsi::portable_cli::USAGE);
            std::process::exit(2);
        });
        let mut client = DaemonClient::new(rsi_common::identity::resolve_socket_path());
        let mut console = rsi::seed_memory_cli::TerminalConsole;
        if let Err(error) = rsi::seed_memory_cli::run(command, &mut client, &mut console).await {
            eprintln!("{bin}: {error}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(parsed) = rsi::portable_cli::parse(&args) {
        let command = match parsed {
            Ok(command) => command,
            Err(error) => {
                eprintln!("{bin}: {error}\n\n{}", rsi::portable_cli::USAGE);
                std::process::exit(2);
            }
        };
        let mut client = DaemonClient::new(rsi_common::identity::resolve_socket_path());
        if let Err(error) = rsi::portable_cli::run(command, &mut client).await {
            eprintln!("{bin}: {error}");
            std::process::exit(1);
        }
        return Ok(());
    }

    let log_path = log_dir.join("tui.log");
    if log_path.exists() {
        if let Err(err) = rotate_log_file(&log_path, &log_dir) {
            eprintln!("failed to rotate {:?}: {}", &log_path, err);
        }
    }

    let log_file = std::fs::File::create(&log_path)?;
    tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(log_file))
        .with_ansi(false)
        .init();

    // Chained panic hook: log message + backtrace to ~/.rsi-seed/tui.log, then
    // delegate to the previous (color_eyre) hook. Must be installed after
    // color_eyre::install() (so we wrap its hook) and after the tracing
    // subscriber init (so the log write lands). The hook only LOGS — it must
    // not touch the terminal, because it also fires for tokio-task panics
    // that don't kill the TUI. Terminal restore is TerminalGuard's job.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // force_capture: deterministic backtrace without RUST_BACKTRACE set.
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!("panic: {info}\nbacktrace:\n{backtrace}");
        prev_hook(info);
    }));

    tracing::info!("rsi TUI starting...");
    ignore_sigint();

    // Setup terminal
    crossterm::terminal::enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    crossterm::execute!(
        stdout,
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableBracketedPaste,
        crossterm::event::PushKeyboardEnhancementFlags(
            crossterm::event::KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                .union(crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
    )?;
    // From here on, the guard's Drop is the single terminal-teardown path:
    // it runs on clean return, on `?`-error return, and on panic unwind.
    let _guard = TerminalGuard;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal = QuietTerminal::new(ratatui::Terminal::new(backend)?);
    if let Some(t) = terminal.as_mut() {
        rsi::event::clear_terminal(t)?;
    }

    // Create app
    let socket_path = rsi_common::identity::resolve_socket_path();
    let client = DaemonClient::new(socket_path);
    let mut app = App::new(client);

    // Run event loop
    if let Some(t) = terminal.as_mut() {
        rsi::event::run_event_loop(t, &mut app).await;
    }

    // Pasted images may still be named by queued messages: the daemon's
    // retention rule removes them (local #155), never the TUI.
    let left = rsi::clipboard::leave_paste_dir_to_daemon(&app.paste_dir);
    tracing::debug!(left, "pasted images left for daemon retention");

    // Terminal restore happens in TerminalGuard::drop at end of scope.
    tracing::info!("rsi TUI exited cleanly");

    Ok(())
}

/// The TUI never dies of a SIGINT (#3434): Ctrl-C is not a quit key, and a
/// real SIGINT (the terminal outside raw mode, for example while suspended to
/// an external editor, or a `kill -INT`) must neither close rsi nor be
/// forwarded to the daemon. A handler, not SIG_IGN, so spawned children keep
/// the default disposition and the foreground editor still receives its own
/// Ctrl-C. Must run inside the tokio runtime.
fn ignore_sigint() {
    #[cfg(unix)]
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()) {
        Ok(mut sigint) => {
            tokio::spawn(async move {
                while sigint.recv().await.is_some() {
                    tracing::info!("ignored SIGINT: rsi quits only with :q or ZZ");
                }
            });
        }
        Err(error) => tracing::warn!(%error, "cannot install the SIGINT guard"),
    }
}

struct QuietTerminal<B: ratatui::backend::Backend>(Option<ratatui::Terminal<B>>);

impl<B: ratatui::backend::Backend> QuietTerminal<B> {
    const fn new(terminal: ratatui::Terminal<B>) -> Self {
        Self(Some(terminal))
    }

    const fn as_mut(&mut self) -> Option<&mut ratatui::Terminal<B>> {
        self.0.as_mut()
    }
}

impl<B: ratatui::backend::Backend> Drop for QuietTerminal<B> {
    fn drop(&mut self) {
        // #8735: ratatui::Terminal::drop eprintln!s on show_cursor error and panics on a dead tty.
        if let Some(mut terminal) = self.0.take()
            && terminal.show_cursor().is_err()
        {
            std::mem::forget(terminal);
        }
    }
}

/// Restores the terminal when dropped — on clean exit, `?`-error return, or
/// panic unwind through `main`. Mirrors the inverse of the setup sequence on
/// a fresh stdout handle; every call is best-effort so Drop never panics.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::event::PopKeyboardEnhancementFlags,
            crossterm::event::DisableBracketedPaste,
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::event::DisableMouseCapture,
            crossterm::cursor::Show,
        );
        if std::thread::panicking() {
            // #8735: ignore stderr write errors so teardown never double-panics on a dead tty.
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "{} crashed; panic details in ~/.rsi-seed/tui.log",
                rsi_common::identity::CLI_BINARY
            );
        }
    }
}

fn rotate_log_file(current_path: &Path, log_dir: &Path) -> std::io::Result<()> {
    let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut rotated_path = log_dir.join(format!("tui-{}.log", timestamp));
    let mut suffix = 1;

    while rotated_path.exists() {
        rotated_path = log_dir.join(format!("tui-{}-{}.log", timestamp, suffix));
        suffix += 1;
    }

    std::fs::rename(current_path, rotated_path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn quiet_terminal_skips_ratatui_drop_when_show_cursor_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        struct ToggleWriter {
            fail: Arc<AtomicBool>,
            failed_writes: Arc<AtomicUsize>,
        }

        impl io::Write for ToggleWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.fail.load(Ordering::SeqCst) {
                    self.failed_writes.fetch_add(1, Ordering::SeqCst);
                    return Err(io::Error::from_raw_os_error(5));
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                if self.fail.load(Ordering::SeqCst) {
                    return Err(io::Error::from_raw_os_error(5));
                }
                Ok(())
            }
        }

        let fail = Arc::new(AtomicBool::new(false));
        let failed_writes = Arc::new(AtomicUsize::new(0));
        let backend = ratatui::backend::CrosstermBackend::new(ToggleWriter {
            fail: Arc::clone(&fail),
            failed_writes: Arc::clone(&failed_writes),
        });
        let inner = ratatui::Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 10, 5)),
            },
        )?;
        let mut terminal = super::QuietTerminal::new(inner);
        terminal.as_mut().ok_or("terminal missing")?.hide_cursor()?;
        fail.store(true, Ordering::SeqCst);
        drop(terminal);
        assert_eq!(failed_writes.load(Ordering::SeqCst), 1);
        Ok(())
    }
}
