// SPDX-License-Identifier: MIT

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use tempfile::{NamedTempFile, TempDir};

use crate::manifest::{self, Entry, Kind};

/// Owns one private staging directory. Dropping it aborts the batch and
/// removes every verified or partial file created in it.
pub struct Batch {
    directory: TempDir,
    entries: Vec<Entry>,
    verified: Vec<bool>,
}

impl Batch {
    /// `inbox` is an existing directory owned by the local user.
    pub fn new(inbox: &Path, entries: Vec<Entry>, max_bytes: u64) -> io::Result<Self> {
        manifest::validate(&entries, max_bytes)?;
        let directory = tempfile::Builder::new()
            .prefix("incoming-")
            .tempdir_in(inbox)?;
        let mut verified = Vec::with_capacity(entries.len());
        for entry in &entries {
            let is_directory = entry.kind == Kind::Directory;
            if is_directory {
                fs::create_dir_all(directory.path().join(&entry.name))?;
            }
            verified.push(is_directory);
        }
        Ok(Self {
            directory,
            entries,
            verified,
        })
    }

    pub fn receive(&mut self, index: usize, contents: impl Read) -> io::Result<()> {
        let Some(Entry {
            name,
            kind: Kind::File { size, sha256 },
        }) = self.entries.get(index)
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file at manifest index",
            ));
        };
        if self.verified[index] {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "file already received",
            ));
        }
        let destination = self.directory.path().join(name);
        let parent = destination
            .parent()
            .ok_or_else(|| io::Error::other("missing staging parent"))?;
        let mut output = NamedTempFile::new_in(parent)?;
        manifest::verify_into(contents, output.as_file_mut(), *size, sha256)?;
        output.as_file().sync_all()?;
        output
            .persist_noclobber(destination)
            .map_err(|error| error.error)?;
        self.verified[index] = true;
        Ok(())
    }

    /// Allows the native drag to expose the staged top-level files while the
    /// returned value owns their lifetime.
    pub fn complete(self) -> io::Result<VerifiedBatch> {
        if self.verified.iter().any(|verified| !verified) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete staged batch",
            ));
        }
        let top = self
            .entries
            .iter()
            .filter(|entry| !entry.name.contains('/'))
            .map(|entry| self.directory.path().join(&entry.name))
            .collect();
        Ok(VerifiedBatch {
            directory: self.directory,
            top,
        })
    }
}

pub struct VerifiedBatch {
    directory: TempDir,
    top: Vec<PathBuf>,
}

impl VerifiedBatch {
    pub fn directory(&self) -> &Path {
        self.directory.path()
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.top
    }

    pub fn close(self) -> io::Result<()> {
        self.directory.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn entries() -> Vec<Entry> {
        vec![
            Entry {
                name: "资料".into(),
                kind: Kind::Directory,
            },
            Entry {
                name: "资料/demo.txt".into(),
                kind: Kind::File {
                    size: 3,
                    sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                        .into(),
                },
            },
        ]
    }

    #[test]
    fn corrupt_or_partial_upload_can_retry_without_exposing_bytes() {
        let inbox = tempfile::tempdir().unwrap();
        let mut batch = Batch::new(inbox.path(), entries(), 3).unwrap();
        assert!(batch.receive(1, &b"abx"[..]).is_err());
        assert!(batch.receive(1, &b"a"[..]).is_err());
        assert_eq!(
            fs::read_dir(batch.directory.path().join("资料"))
                .unwrap()
                .count(),
            0
        );
        batch.receive(1, &b"abc"[..]).unwrap();
        assert_eq!(
            batch.receive(1, &b"abc"[..]).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let verified = batch.complete().unwrap();
        assert_eq!(verified.paths().len(), 1);
        assert_eq!(
            fs::read(verified.paths()[0].join("demo.txt")).unwrap(),
            b"abc"
        );
        verified.close().unwrap();
        assert_eq!(fs::read_dir(inbox.path()).unwrap().count(), 0);
    }

    #[test]
    fn incomplete_batch_is_removed_and_existing_file_is_never_replaced() {
        let inbox = tempfile::tempdir().unwrap();
        let mut batch = Batch::new(inbox.path(), entries(), 3).unwrap();
        let destination = batch.directory.path().join("资料/demo.txt");
        let mut existing = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .unwrap();
        existing.write_all(b"keep").unwrap();
        drop(existing);
        assert!(batch.receive(1, &b"abc"[..]).is_err());
        assert_eq!(fs::read(destination).unwrap(), b"keep");
        assert!(batch.complete().is_err());
        assert_eq!(fs::read_dir(inbox.path()).unwrap().count(), 0);
    }
}
