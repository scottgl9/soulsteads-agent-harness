//! One explicitly selected local file. Bind review to the directory object,
//! then use that same descriptor for all reads or the no-replace publish.
use crate::{
    beneath::Dir,
    error::HarnessError,
    journal::handoff::{refuse, MAX_BYTES},
};
use std::{
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(super) struct Selected {
    dir: Dir,
    pub(super) path: PathBuf,
    pub(super) parent_id: (u64, u64),
}

fn owned(meta: &std::fs::Metadata) -> bool {
    // SAFETY: geteuid takes no arguments.
    meta.uid() == unsafe { libc::geteuid() }
}

impl Selected {
    pub(super) fn open(file: &Path) -> Result<Self, HarnessError> {
        let invalid = || refuse("select a directory you own without group or other write access");
        let file = std::path::absolute(file)?;
        let parent = file.parent().ok_or_else(invalid)?.canonicalize()?;
        let path = parent.join(file.file_name().ok_or_else(invalid)?);
        if path.to_str().is_none() {
            return Err(invalid());
        }
        let dir = Dir::open_base(&parent)?;
        let meta = dir.metadata()?;
        if !owned(&meta) || meta.mode() & 0o022 != 0 {
            return Err(invalid());
        }
        Ok(Self {
            dir,
            path,
            parent_id: (meta.dev(), meta.ino()),
        })
    }

    fn name(&self) -> &Path {
        Path::new(self.path.file_name().expect("selected file"))
    }

    pub(super) fn require_absent(&self) -> Result<(), HarnessError> {
        match self.dir.stat_nofollow(self.name()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(refuse(
                "choose a new output file, existing files are never replaced",
            )),
        }
    }

    pub(super) fn read(&self) -> Result<Vec<u8>, HarnessError> {
        let file = self.dir.open_file(self.name(), libc::O_RDONLY, 0, None)?;
        let meta = file.metadata()?;
        if !meta.is_file() || !owned(&meta) || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
            return Err(refuse(
                "input must be a private regular file with one link owned by this user",
            ));
        }
        let mut data = vec![];
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
        if data.len() > MAX_BYTES {
            return Err(refuse("the handoff exceeds 256 KiB"));
        }
        Ok(data)
    }

    pub(super) fn publish(&self, bytes: &[u8]) -> Result<(), HarnessError> {
        let tmp = PathBuf::from(format!(".handoff-{}", uuid::Uuid::new_v4()));
        let mut f = self.dir.open_file(
            &tmp,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
            None,
        )?;
        let here = Path::new("");
        let result = f.write_all(bytes).and_then(|_| f.sync_all()).and_then(|_| {
            self.dir
                .rename_noreplace(here, tmp.as_os_str(), self.name().as_os_str())
        });
        if let Err(e) = result {
            let _ = self.dir.unlink(here, tmp.as_os_str());
            return Err(e.into());
        }
        self.dir.sync(here)?;
        Ok(())
    }
}
