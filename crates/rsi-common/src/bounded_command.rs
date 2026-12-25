use std::fs::File;
use std::io::{self, Write};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(command: &mut Command, timeout: Duration) -> io::Result<Option<i32>> {
    let mut child = OwnedChild(command.spawn()?);
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.0.try_wait()? {
            return Ok(Some(status.code().unwrap_or(1)));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

pub fn cli_main(args: &[String], output: &mut impl Write) -> u8 {
    let result = (|| -> io::Result<serde_json::Value> {
        let seconds = args.first().and_then(|s| s.parse::<u32>().ok());
        let Some(seconds) = seconds.filter(|s| *s > 0) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected positive timeout seconds",
            ));
        };
        if args.len() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected SECONDS STDOUT STDERR BINARY [ARGS...]",
            ));
        }
        let stdout = File::create(&args[1])?;
        let stderr = File::create(&args[2])?;
        let mut command = Command::new(&args[3]);
        command.args(&args[4..]).stdout(stdout).stderr(stderr);
        Ok(
            match run(&mut command, Duration::from_secs(u64::from(seconds)))? {
                Some(code) => serde_json::json!({"exit_code": code}),
                None => serde_json::json!({"error": format!("timed out after {seconds} seconds")}),
            },
        )
    })();
    let result = result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
    if writeln!(output, "{result}").is_ok() {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn child_fixture() {
        match crate::identity::env_var("SEED_BOUNDED_CHILD_FIXTURE").as_deref() {
            Ok("stall") => std::thread::sleep(Duration::from_secs(30)),
            Ok("failure") => std::process::exit(7),
            _ => {}
        }
    }

    fn fixture(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "bounded_command::tests::child_fixture"])
            .env("SEED_BOUNDED_CHILD_FIXTURE", mode)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    #[test]
    fn stalled_child_is_killed_and_reaped_at_deadline() {
        let started = Instant::now();
        assert_eq!(
            run(&mut fixture("stall"), Duration::from_millis(100)).unwrap(),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn healthy_and_failed_children_keep_their_exit_codes() {
        for (mode, code) in [("healthy", 0), ("failure", 7)] {
            assert_eq!(
                run(&mut fixture(mode), Duration::from_secs(5)).unwrap(),
                Some(code)
            );
        }
    }
}
