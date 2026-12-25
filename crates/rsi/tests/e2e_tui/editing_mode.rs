//! #1628 slice 4: Termwright E2E for the `editing_mode` setting, on the seed's
//! daemon (`first_daemon::start_first_daemon`).
//!
//! * the first-start prompt on a session-less fresh daemon (both choices; Esc
//!   never dismisses it; the choice lands in the daemon setting and survives a
//!   TUI restart).
//!
//! Fixture data only: no session is seeded. The composer and palette cases and
//! the live switch of the setting through Settings were retired with the
//! Codex stub session they sent messages to (TERMINAL-LANE.md, "LANE 3 group d").

use super::first_daemon::{
    Evidence, FirstDaemon, spawn_tui, start_first_daemon, wait_until_serving,
};
use super::*;

const PROMPT_TITLE: &str = "Choose how you edit text";
const ROWS: u16 = 40;

fn screen_error(what: impl std::fmt::Display, screen: &str) -> Box<dyn Error + Send + Sync> {
    test_error(format!("{what}; screen:\n{screen}"))
}

async fn press(term: &Terminal, key: Key) -> E2eResult<()> {
    let label = format!("{key:?}");
    term.send_key(key)
        .await
        .map(|_| ())
        .map_err(|error| test_error(format!("key {label}: {error:?}")))
}

/// Upper bound for a screen condition. A passing wait returns the moment the
/// text renders, so the bound only matters on a loaded host (#2421).
const VISIBLE_DEADLINE: Duration = Duration::from_secs(30);

async fn visible(term: &Terminal, text: &str) -> E2eResult<()> {
    if let Err(error) = term.expect(text).timeout(VISIBLE_DEADLINE).await {
        let screen = term.screen().await.text();
        return Err(screen_error(
            format!("expected {text:?}: {error:?}"),
            &screen,
        ));
    }
    Ok(())
}

async fn settled(term: &Terminal) {
    tokio::time::sleep(Duration::from_millis(400)).await;
    let _ = term;
}

/// Start the seed's daemon and wait until it serves. The harness keeps
/// the scratch directory alive through log collection.
async fn start_daemon(h: &mut E2eHarness) -> E2eResult<(FirstDaemon, DaemonClient)> {
    h.phase = "editing-mode-daemon";
    let daemon = start_first_daemon(h)?;
    let client = wait_until_serving(h).await?;
    Ok((daemon, client))
}

fn find_field(value: &serde_json::Value, field: &str) -> Option<serde_json::Value> {
    match value {
        serde_json::Value::Object(map) => map
            .get(field)
            .cloned()
            .or_else(|| map.values().find_map(|inner| find_field(inner, field))),
        serde_json::Value::Array(items) => items.iter().find_map(|inner| find_field(inner, field)),
        _ => None,
    }
}

/// The `editing_mode` value the daemon reports to a fresh operator client.
async fn daemon_editing_mode(h: &E2eHarness) -> E2eResult<String> {
    let mut client = DaemonClient::for_test_daemon(&h.daemon_home);
    client
        .connect()
        .await
        .map_err(|error| test_error(format!("connect for config: {error}")))?;
    let config = client
        .get_daemon_config()
        .await
        .map_err(|error| test_error(format!("GetDaemonConfig: {error}")))?;
    client.disconnect();
    find_field(&config, "editing_mode")
        .and_then(|value| value.as_str().map(str::to_string))
        .ok_or_else(|| test_error(format!("no editing_mode in config: {config}")))
}

async fn wait_daemon_editing_mode(h: &E2eHarness, want: &str) -> E2eResult<()> {
    let deadline = tokio::time::Instant::now() + VISIBLE_DEADLINE;
    let mut last = daemon_editing_mode(h).await?;
    while last != want {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        last = daemon_editing_mode(h).await?;
    }
    if last == want {
        return Ok(());
    }
    Err(test_error(format!(
        "daemon editing_mode stayed {last:?}, wanted {want:?}"
    )))
}

/// Tear everything down; the outcome decides the result. A failed case keeps
/// its evidence (`Evidence::keep_failure`).
async fn finish(mut h: E2eHarness, term: &Terminal, outcome: E2eResult<()>) -> E2eResult<()> {
    h.final_screen_text = Some(term.screen().await.text());
    let _ = term.kill().await;
    h.shutdown_daemon();
    let Err(error) = outcome else {
        return Ok(());
    };
    let kept = Evidence::from_environment()?.keep_failure(&h, &error.to_string())?;
    Err(test_error(format!(
        "{error}; editing mode evidence: {}",
        kept.display()
    )))
}

fn e2e_enabled() -> bool {
    std::env::var("RSI_E2E").unwrap_or_default() == "1"
}

// ---------------------------------------------------------------------------
// First-start prompt
// ---------------------------------------------------------------------------

/// Esc and stray keys never dismiss the prompt; the screen still shows it.
async fn prove_prompt_is_required(term: &Terminal) -> E2eResult<()> {
    visible(term, PROMPT_TITLE).await?;
    visible(term, "Recommended if you are not").await?;
    visible(term, "The mode RSI was built").await?;
    let screen = term.screen().await.text();
    let button_row = screen
        .lines()
        .find(|line| line.contains("Standard") && line.contains("Vim") && line.contains("] "))
        .ok_or_else(|| screen_error("no button row", &screen))?;
    let standard_at = button_row.find("Standard");
    let vim_at = button_row.find("Vim");
    if standard_at >= vim_at {
        return Err(screen_error("Standard must be the left button", &screen));
    }
    press(term, Key::Escape).await?;
    press(term, Key::Char('x')).await?;
    press(term, Key::Escape).await?;
    settled(term).await;
    visible(term, PROMPT_TITLE).await
}

#[tokio::test]
async fn test_e2e_editing_mode_first_start_standard_by_click() -> E2eResult<()> {
    if !e2e_enabled() {
        return Ok(());
    }
    let mut h = E2eHarness::for_first_daemon()?;
    let (daemon, mut client) = start_daemon(&mut h).await?;
    client.disconnect();
    // No sessions are seeded: the existing-install rule must not fire.
    let term = spawn_tui(&h, &daemon).await?;
    let outcome = async {
        prove_prompt_is_required(&term).await?;
        let unset = daemon_editing_mode(&h).await?;
        if unset != "unset" {
            return Err(test_error(format!(
                "an unanswered prompt must leave the setting unset, got {unset:?}"
            )));
        }
        // Click the Standard button on the screen it was rendered to.
        let screen = term.screen().await;
        let row = (0..ROWS)
            .find(|row| {
                screen
                    .line(*row)
                    .is_some_and(|line| line.contains("[s] Standard"))
            })
            .ok_or_else(|| screen_error("no Standard button row", &screen.text()))?;
        let line = screen.line(row).unwrap_or_default();
        let col = line
            .chars()
            .collect::<Vec<_>>()
            .windows("[s] Standard".chars().count())
            .position(|window| window.iter().collect::<String>() == "[s] Standard")
            .ok_or_else(|| screen_error("no Standard button column", &screen.text()))?;
        term.mouse_click(row, u16::try_from(col + 3)?, MouseButton::Left)
            .await
            .map_err(|error| test_error(format!("click Standard: {error:?}")))?;
        wait_daemon_editing_mode(&h, "standard").await?;
        visible(&term, "Sessions").await?;
        // The choice persists: a second TUI against the same daemon asks nothing.
        let _ = term.kill().await;
        let again = spawn_tui(&h, &daemon).await?;
        let second = async {
            visible(&again, "Sessions").await?;
            settled(&again).await;
            let screen = again.screen().await.text();
            if screen.contains(PROMPT_TITLE) {
                return Err(screen_error("prompt came back after answering", &screen));
            }
            Ok(())
        }
        .await;
        let _ = again.kill().await;
        second
    }
    .await;
    finish(h, &term, outcome).await
}

#[tokio::test]
async fn test_e2e_editing_mode_first_start_vim_by_keys() -> E2eResult<()> {
    if !e2e_enabled() {
        return Ok(());
    }
    let mut h = E2eHarness::for_first_daemon()?;
    let (daemon, mut client) = start_daemon(&mut h).await?;
    client.disconnect();
    let term = spawn_tui(&h, &daemon).await?;
    let outcome = async {
        prove_prompt_is_required(&term).await?;
        // Standard is focused first; Right moves to Vim, Enter chooses it.
        press(&term, Key::Right).await?;
        press(&term, Key::Enter).await?;
        wait_daemon_editing_mode(&h, "vim").await?;
        visible(&term, "Sessions").await?;
        settled(&term).await;
        let screen = term.screen().await.text();
        if screen.contains(PROMPT_TITLE) {
            return Err(screen_error("prompt stayed after choosing Vim", &screen));
        }
        Ok(())
    }
    .await;
    finish(h, &term, outcome).await
}
