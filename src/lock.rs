//! The locks that SQLite's own readers take, so that nobody changes the database during the check.
//!
//! They are byte ranges of the files, see "File Locking And Concurrency" and "WAL-mode File Format" at sqlite.org.
//! `File::lock` of the standard library is no use here: on Unix it takes another kind of lock, which SQLite ignores.

use std::fs::File;
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
pub use system::{Guard, is_reserved, log, shared};

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
mod system {
    use super::File;
    use crate::pager::PENDING_BYTE;
    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, fcntl};
    use nix::libc;
    use std::time::{Duration, Instant};

    /// In the database file.
    const PENDING: (u64, u64) = (PENDING_BYTE, 1);
    const RESERVED: (u64, u64) = (PENDING_BYTE + 1, 1);
    const SHARED: (u64, u64) = (PENDING_BYTE + 2, 510);
    /// In the index of the write-ahead log. Whoever copies pages from the log to the database holds the first one.
    const CHECKPOINT: (u64, u64) = (121, 1);
    /// The last of the marks of readers. Nobody starts the log anew while any of them is held.
    const READER: (u64, u64) = (127, 1);
    /// Held by everyone who uses the log. The first one to come clears the index.
    const IN_USE: (u64, u64) = (128, 1);

    /// How long to wait for others.
    const PATIENCE: Duration = Duration::from_secs(5);

    fn range((start, len): (u64, u64), kind: libc::c_int) -> libc::flock {
        libc::flock {
            l_type: kind as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: start as libc::off_t,
            l_len: len as libc::off_t,
            l_pid: 0,
        }
    }

    // On Linux, these locks belong to the open file. Others belong to the process, and would end when any part of it
    // closes the same file.
    #[cfg(not(target_os = "macos"))]
    fn arguments(l: &mut libc::flock, set: bool) -> FcntlArg<'_> {
        if set { FcntlArg::F_OFD_SETLK(l) } else { FcntlArg::F_OFD_GETLK(l) }
    }
    #[cfg(target_os = "macos")]
    fn arguments(l: &mut libc::flock, set: bool) -> FcntlArg<'_> {
        if set { FcntlArg::F_SETLK(l) } else { FcntlArg::F_GETLK(l) }
    }

    /// Whether it worked, which it does not if someone else has a lock there.
    fn set(f: &File, at: (u64, u64), kind: libc::c_int) -> Result<bool, String> {
        match fcntl(f, arguments(&mut range(at, kind), true)) {
            Ok(_) => Ok(true),
            Err(Errno::EAGAIN | Errno::EACCES) => Ok(false),
            Err(e) => Err(format!("cannot lock the database: {e}")),
        }
    }

    fn read_lock(f: &File, at: (u64, u64)) -> Result<bool, String> {
        set(f, at, libc::F_RDLCK as libc::c_int)
    }

    fn unlock(f: &File, at: (u64, u64)) -> Result<(), String> {
        set(f, at, libc::F_UNLCK as libc::c_int).map(|_| ())
    }

    #[derive(PartialEq)]
    enum Holder {
        Nobody,
        Readers,
        Writer,
    }

    /// Who else has a lock there.
    fn holder(f: &File, at: (u64, u64)) -> Result<Holder, String> {
        let mut l = range(at, libc::F_WRLCK as libc::c_int);
        fcntl(f, arguments(&mut l, false)).map_err(|e| format!("cannot see the locks of the database: {e}"))?;
        Ok(match libc::c_int::from(l.l_type) {
            k if k == libc::F_UNLCK as libc::c_int => Holder::Nobody,
            k if k == libc::F_RDLCK as libc::c_int => Holder::Readers,
            _ => Holder::Writer,
        })
    }

    /// Tries until there is a result.
    fn patiently<T>(attempt: impl Fn() -> Result<Option<T>, String>) -> Result<T, String> {
        let start = Instant::now();
        loop {
            if let Some(x) = attempt()? {
                return Ok(x);
            }
            if start.elapsed() > PATIENCE {
                return Err("another program has locked the database".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ends all locks of the file when dropped. Closing the file is not enough: a program that is being started by
    /// another thread has a copy of it for a moment, and with it the locks.
    pub struct Guard(pub File);

    impl Drop for Guard {
        fn drop(&mut self) {
            // A length of 0 means all of the file. If it fails, the locks still end with the file.
            let _ = unlock(&self.0, (0, 0));
        }
    }

    /// Lets others read, but not write to the file, as long as the result exists.
    pub fn shared(db: &File) -> Result<Guard, String> {
        let guard = Guard(db.try_clone().map_err(|e| e.to_string())?);
        patiently(|| {
            // A writer that waits for its turn holds this one, so that no new readers come.
            if !read_lock(db, PENDING)? {
                return Ok(None);
            }
            let ok = read_lock(db, SHARED)?;
            unlock(db, PENDING)?;
            Ok(ok.then_some(()))
        })?;
        Ok(guard)
    }

    /// Whether someone is writing a transaction, but not yet to the file, as [`shared`] prevents that.
    pub fn is_reserved(db: &File) -> Result<bool, String> {
        Ok(holder(db, RESERVED)? != Holder::Nobody)
    }

    /// Keeps the log as it is, though others can add to it, as long as the result exists. `None` if nobody uses the log.
    /// Then this does nothing: the first one to come would have to clear the index, and must not find it locked.
    /// `read` gets what the index says, or `None` if someone still has to write it.
    pub fn log<T>(index: File, read: impl Fn(&File) -> Option<T>) -> Result<Option<(Guard, T)>, String> {
        let guard = Guard(index);
        let index = &guard.0;
        let found = patiently(|| {
            match holder(index, IN_USE)? {
                Holder::Nobody => return Ok(Some(None)),
                Holder::Writer => return Ok(None),
                Holder::Readers => {}
            }
            // From now on, nobody takes the index for a leftover, even if all others leave.
            if !read_lock(index, IN_USE)? {
                return Ok(None);
            }
            if read_lock(index, CHECKPOINT)?
                && read_lock(index, READER)?
                && let Some(x) = read(index)
            {
                return Ok(Some(Some(x)));
            }
            // Without the rest, this must not keep anyone from anything.
            [CHECKPOINT, READER, IN_USE].into_iter().try_for_each(|at| unlock(index, at))?;
            Ok(None)
        })?;
        Ok(found.map(|x| (guard, x)))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
mod other {
    use super::File;
    const NO: &str = "locking is not supported on this system; run it without --lock while nobody uses the database";

    pub struct Guard;

    pub fn shared(_: &File) -> Result<Guard, String> {
        Err(NO.into())
    }
    pub fn is_reserved(_: &File) -> Result<bool, String> {
        Err(NO.into())
    }
    pub fn log<T>(_: File, _: impl Fn(&File) -> Option<T>) -> Result<Option<(Guard, T)>, String> {
        Err(NO.into())
    }
}
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
pub use other::{Guard, is_reserved, log, shared};
