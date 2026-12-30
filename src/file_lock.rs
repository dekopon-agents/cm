use std::fs::{File, TryLockError};
use std::io;

/// A lock owned by this scope. A child between fork and exec can still have
/// a copy of the descriptor, so closing our copy alone may leave it locked.
pub(crate) struct FileLock(File);

impl FileLock {
    pub(crate) fn lock(file: File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }

    pub(crate) fn lock_shared(file: File) -> io::Result<Self> {
        file.lock_shared()?;
        Ok(Self(file))
    }

    pub(crate) fn try_lock(file: File) -> Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }

    pub(crate) fn try_lock_shared(file: File) -> Result<Self, TryLockError> {
        file.try_lock_shared()?;
        Ok(Self(file))
    }

    pub(crate) fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "could not unlock {:?}", self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_of_the_descriptor_cannot_keep_a_lock_after_an_error() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let other = temp.reopen().unwrap();
        let contend = |_held: FileLock| other.try_lock();
        let check = |lock| {
            assert!(matches!(contend(lock), Err(TryLockError::WouldBlock)));
            other.try_lock().unwrap();
            other.unlock().unwrap();
        };

        // The original descriptor stays open, just as it would in a child.
        let copy = || temp.as_file().try_clone().unwrap();
        check(FileLock::lock(copy()).unwrap());
        check(FileLock::lock_shared(copy()).unwrap());
        check(FileLock::try_lock(copy()).unwrap());
        check(FileLock::try_lock_shared(copy()).unwrap());
    }
}
