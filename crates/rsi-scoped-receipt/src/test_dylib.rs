use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub const ENV_VAR: &str = "PATH";
#[cfg(target_os = "macos")]
pub const ENV_VAR: &str = "DYLD_FALLBACK_LIBRARY_PATH";
#[cfg(target_os = "aix")]
pub const ENV_VAR: &str = "LIBPATH";
#[cfg(target_os = "haiku")]
pub const ENV_VAR: &str = "LIBRARY_PATH";
#[cfg(not(any(windows, target_os = "macos", target_os = "aix", target_os = "haiku")))]
pub const ENV_VAR: &str = "LD_LIBRARY_PATH";

pub const RUSTC_ARGS: [&str; 2] = ["--print", "target-libdir"];

pub fn search_path(
    rustc_stdout: &str,
    existing: Option<&OsStr>,
    home: Option<&OsStr>,
) -> io::Result<OsString> {
    let directory = rustc_stdout.trim_end_matches(['\n', '\r']);
    let libdir = Path::new(directory);
    if !libdir.is_absolute() || directory.contains(['\n', '\r']) {
        return Err(io::Error::other(
            "rustc --print target-libdir did not return an absolute directory",
        ));
    }
    let mut paths = vec![libdir.to_owned()];
    paths.extend(
        existing
            .filter(|path| !path.is_empty())
            .into_iter()
            .flat_map(std::env::split_paths),
    );
    if cfg!(target_os = "macos") && paths.len() == 1 {
        paths.extend(home.map(|path| Path::new(path).join("lib")));
        paths.extend([PathBuf::from("/usr/local/lib"), PathBuf::from("/usr/lib")]);
    }
    std::env::join_paths(paths).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn puts_the_reported_libdir_before_existing_paths() {
        let libdir = if cfg!(windows) {
            r"C:\rust toolchain\lib"
        } else {
            "/rust toolchain/lib"
        };
        let existing = std::env::join_paths(["existing lib", "other lib"]).unwrap();
        let path = search_path(&format!("{libdir}\r\n"), Some(&existing), None).unwrap();
        assert_eq!(
            std::env::split_paths(&path).collect::<Vec<_>>(),
            [libdir, "existing lib", "other lib"].map(PathBuf::from)
        );
    }
}
