//! #6807: how a CLI launch hands its prompt to the provider process.
//!
//! A prompt passed as one argv string is bounded by the kernel's single
//! argument limit (Linux `MAX_ARG_STRLEN`, 128 KiB); past it `execve` fails
//! with E2BIG ("Argument list too long") and no turn starts. A scheduled
//! resume wake carries a job result and its typed receipt, which can exceed
//! that. Message size must never be the reason a turn cannot start, so a
//! prompt above [`ARGV_PROMPT_MAX_BYTES`] leaves argv: Claude reads it from
//! stdin, and Codex and Antigravity (#7473) always do.
//!
//! #6816: the same limit applies to Claude's `--system-prompt=<text>`; an
//! oversized system prompt is written to a private file and passed with
//! `--system-prompt-file=<path>`. Codex's system prompt rides its stdin payload,
//! Antigravity's goes to a `system.md` file, and the OpenAI, Harness and
//! app-server adapters send it in a request body, so none of them uses argv.

use crate::{claude::StreamEvent, error::Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicU8, atomic::Ordering::*};
use tokio::{io::AsyncWriteExt, sync::mpsc::Sender, sync::oneshot};
#[derive(Clone, Default)]
pub struct PromptTransportProof(Arc<AtomicU8>);
pub(crate) type StdinRx = oneshot::Receiver<std::result::Result<(), String>>;
impl PromptTransportProof {
    pub(crate) fn proven() -> Self {
        Self(Arc::new(AtomicU8::new(1)))
    }
    pub fn is_proven(&self) -> bool {
        self.0.load(Acquire) == 1
    }
}
pub(crate) fn spawn_stdin(
    stdin: Option<tokio::process::ChildStdin>,
    b: Vec<u8>,
    ok: bool,
) -> (PromptTransportProof, Option<StdinRx>) {
    let p = PromptTransportProof::default();
    let Some(mut s) = stdin else { return (p, None) };
    let (wp, (tx, rx)) = (p.0.clone(), oneshot::channel());
    tokio::spawn(async move {
        let r: std::io::Result<()> = async {
            s.write_all(&b).await?;
            s.flush().await?;
            s.shutdown().await
        }
        .await;
        drop(s);
        let _ = wp.compare_exchange(0, if r.is_ok() && ok { 1 } else { 2 }, AcqRel, Acquire);
        let _ = tx.send(r.map_err(|e| e.to_string()));
    });
    (p, Some(rx))
}
pub(crate) async fn finish_stdin(
    rx: Option<StdinRx>,
    p: &PromptTransportProof,
    tx: &Sender<StreamEvent>,
) {
    let Some(rx) = rx else { return };
    let r = match tokio::time::timeout(std::time::Duration::from_millis(500), rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err("prompt stdin writer aborted".into()),
        Err(_) => Err("prompt stdin writer timed out".into()),
    };
    if let Err(e) = r {
        p.0.store(2, Release);
        let data = serde_json::json!({"error": e, "source": "stdin", "terminal": true, "error_class": "provider_prompt_write_error"});
        let _ = tx
            .send(StreamEvent {
                event_type: "process_error".into(),
                data,
            })
            .await;
    }
}

/// The largest prompt still passed as one argv string. Well below Linux's
/// 128 KiB `MAX_ARG_STRLEN` so the rest of the argument block (flags, the
/// `--settings` JSON, the environment) keeps its headroom under `ARG_MAX`;
/// macOS bounds the whole block (`ARG_MAX` 1 MiB) and Windows the command
/// line (32 Ki UTF-16 units), both of which a smaller argv only helps.
pub(crate) const ARGV_PROMPT_MAX_BYTES: usize = 96 * 1024;

/// Whether `prompt` may travel as one argv string. Small prompts keep the
/// exact argv they always had.
pub(crate) fn prompt_fits_argv(prompt: &str) -> bool {
    prompt.len() <= ARGV_PROMPT_MAX_BYTES
}

/// Write `prompt` byte-for-byte to a new private (0600) file under `dir`.
pub(crate) fn write_prompt_file(dir: &Path, prompt: &str) -> Result<PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("rsi-prompt-{}.md", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(prompt.as_bytes())?;
    file.flush()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_prompts_leave_argv_for_a_private_file_6807() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(prompt_fits_argv(&"x".repeat(ARGV_PROMPT_MAX_BYTES)));
        let large = format!("{}tail", "y".repeat(200 * 1024));
        assert!(!prompt_fits_argv(&large));
        let file = write_prompt_file(dir.path(), &large).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), large.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
