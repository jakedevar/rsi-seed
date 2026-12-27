use std::io;
use std::path::Path;
use std::process::Command;

/// These scripts are executed by another program, so we cannot retry its
/// exec. Open the destination only in a short-lived child. Concurrent forks
/// of the test process can then never inherit a writable descriptor.
pub fn write(path: &Path, body: impl AsRef<str>) -> io::Result<()> {
    let status = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1""#, "sh"])
        .arg(path)
        .arg(body.as_ref())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "write {}: {status}",
            path.display()
        )));
    }
    Ok(())
}
