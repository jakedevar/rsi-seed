//! An own-daemon run (`run-session.sh` without `--attach`) has an owner: the
//! script. A killed script cannot stop its daemon, so the daemon stops itself
//! when the owner is gone, and when the run outlives its time limit. A daemon
//! started without these flags has no owner, and neither rule applies.

use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// The bounds of an owned daemon, from its command line.
#[derive(Clone, Copy)]
pub struct Limits {
    /// From the first launch until the daemon ends the run itself.
    pub run: Duration,
    /// From the moment the daemon has to stop until the process is gone.
    pub stop: Duration,
}

pub struct Owner {
    limits: Limits,
    gone: CancellationToken,
    /// Cancelled once a launch has succeeded: the run's time limit starts there.
    pub launched: CancellationToken,
}

impl Owner {
    /// Watch the owner's pipe, which is standard input. Only the owner holds
    /// its write end, so end of file means that the owner is gone, however it
    /// died. The pipe is moved off descriptor 0, so no child of the daemon
    /// reads or inherits it.
    pub fn watch_stdin(limits: Limits) -> io::Result<Self> {
        let mut pipe = File::from(io::stdin().as_fd().try_clone_to_owned()?);
        nix::unistd::dup2_stdin(File::open("/dev/null")?)?;
        let gone = CancellationToken::new();
        let notify = gone.clone();
        std::thread::Builder::new()
            .name("owner-watch".into())
            .spawn(move || {
                // Anything written is discarded. A pipe that cannot be read
                // can no longer show that the owner lives.
                if let Err(error) = io::copy(&mut pipe, &mut io::sink()) {
                    eprintln!("seedd: cannot read the owner's pipe: {error}");
                }
                notify.cancel();
                exit_after(limits.stop);
            })?;
        Ok(Self {
            limits,
            gone,
            launched: CancellationToken::new(),
        })
    }

    /// Returns why the daemon has to stop, once it has to. Await it only once:
    /// the time limit is counted from the first poll after the launch.
    pub async fn stop_due(&self) -> &'static str {
        tokio::select! {
            () = self.gone.cancelled() => "owner gone",
            () = async {
                self.launched.cancelled().await;
                tokio::time::sleep(self.limits.run).await;
            } => {
                let bound = self.limits.stop;
                std::thread::spawn(move || exit_after(bound));
                "run time limit"
            }
        }
    }
}

/// The last resort for "exits within a bound": the clean stop has bounded
/// stages, but not every one of them is, and an owned daemon has nobody left to
/// kill it.
fn exit_after(bound: Duration) {
    std::thread::sleep(bound);
    eprintln!(
        "seedd: still running {} s after it had to stop; exiting",
        bound.as_secs()
    );
    std::process::exit(1);
}
