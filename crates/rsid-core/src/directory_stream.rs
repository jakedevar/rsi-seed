use nix::errno::Errno;
use nix::libc;
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};
use std::ptr::NonNull;

pub struct DirectoryStream {
    dir: NonNull<libc::DIR>,
    fd: RawFd,
}

impl DirectoryStream {
    // #7859: nix 0.32 transfers the fd before fdopendir and leaks it if fdopendir fails.
    pub fn from_fd(fd: OwnedFd) -> nix::Result<Self> {
        // SAFETY: fd stays owned by the caller until fdopendir succeeds.
        let dir =
            NonNull::new(unsafe { libc::fdopendir(fd.as_raw_fd()) }).ok_or_else(Errno::last)?;
        Ok(Self {
            dir,
            fd: fd.into_raw_fd(),
        })
    }

    fn next_name(&mut self) -> Option<nix::Result<CString>> {
        Errno::clear();
        // SAFETY: the stream is live and exclusively borrowed.
        let entry = unsafe { libc::readdir(self.dir.as_ptr()) };
        if entry.is_null() {
            return (Errno::last_raw() != 0).then(|| Err(Errno::last()));
        }
        // SAFETY: d_name is NUL-terminated and valid until the next stream operation.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        Some(Ok(name.to_owned()))
    }

    pub fn names(&mut self) -> DirectoryNames<'_> {
        DirectoryNames(self)
    }
}

impl AsFd for DirectoryStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: this stream owns the descriptor until closedir in Drop.
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }
}

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: this is the only close of the stream returned by fdopendir.
        let result = Errno::result(unsafe { libc::closedir(self.dir.as_ptr()) });
        if !std::thread::panicking() && result == Err(Errno::EBADF) {
            panic!("Closing an invalid file descriptor!");
        }
    }
}

pub struct DirectoryNames<'a>(&'a mut DirectoryStream);

impl Iterator for DirectoryNames<'_> {
    type Item = nix::Result<CString>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next_name()
    }
}

impl AsFd for DirectoryNames<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Drop for DirectoryNames<'_> {
    fn drop(&mut self) {
        // SAFETY: the iterator has exclusive access to the live stream.
        unsafe { libc::rewinddir(self.0.dir.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::stat::fstat;

    #[test]
    fn a_short_scan_rewinds_the_pinned_directory() {
        let working = tempfile::tempdir().unwrap();
        std::fs::write(working.path().join("child"), b"").unwrap();
        let original = std::fs::File::open(working.path()).unwrap();
        let identity = fstat(&original).unwrap();
        let mut stream = DirectoryStream::from_fd(original.into()).unwrap();

        let mut names = stream.names();
        let first = names.next().unwrap().unwrap();
        let pinned = fstat(&names).unwrap();
        assert_eq!(
            (pinned.st_dev, pinned.st_ino),
            (identity.st_dev, identity.st_ino)
        );
        drop(names);

        let names = stream.names().collect::<nix::Result<Vec<_>>>().unwrap();
        assert_eq!(names.first(), Some(&first));
        assert!(names.iter().any(|name| name.as_c_str() == c"child"));
    }
}
