//! Checked, no-clobber movement of a reviewed file on the same filesystem.
use crate::guarded_audio::{directory_identity, open_directory, LocalAudio};
use rustix::fs::{renameat_with, statat, AtFlags, RenameFlags};
use std::{fs::File, io, path::PathBuf};

#[derive(Debug)]
pub struct MovePlan {
    pub source: PathBuf,
    pub destination: PathBuf,
    source_directory: File,
    destination_directory: File,
    stamp: crate::guarded_audio::Stamp,
}

impl MovePlan {
    pub fn prepare(source: PathBuf, destination: PathBuf) -> io::Result<Self> {
        let audio = LocalAudio::open(&source)?;
        let plan = Self {
            source_directory: open_directory(source.parent().ok_or_else(changed)?)?,
            destination_directory: open_directory(destination.parent().ok_or_else(changed)?)?,
            stamp: audio.stamp(),
            source,
            destination,
        };
        plan.check()?;
        Ok(plan)
    }

    pub fn check(&self) -> io::Result<()> {
        if LocalAudio::open(&self.source)?.stamp() != self.stamp {
            return Err(changed());
        }
        self.check_directories()?;
        if self.source != self.destination {
            match statat(
                &self.destination_directory,
                self.destination.file_name().ok_or_else(changed)?,
                AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Err(rustix::io::Errno::NOENT) => (),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "Destination already exists",
                    ))
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn check_directories(&self) -> io::Result<()> {
        for (path, held) in [
            (&self.source, &self.source_directory),
            (&self.destination, &self.destination_directory),
        ] {
            if directory_identity(held)?
                != directory_identity(&open_directory(path.parent().ok_or_else(changed)?)?)?
            {
                return Err(changed());
            }
        }
        if directory_identity(&self.source_directory)?.0
            != directory_identity(&self.destination_directory)?.0
        {
            return Err(io::Error::other("Atomic moves require the same filesystem"));
        }
        Ok(())
    }

    pub fn apply(&self) -> io::Result<()> {
        self.check()?;
        if self.source == self.destination {
            return Ok(());
        }
        renameat_with(
            &self.source_directory,
            self.source.file_name().ok_or_else(changed)?,
            &self.destination_directory,
            self.destination.file_name().ok_or_else(changed)?,
            RenameFlags::NOREPLACE,
        )?;
        Ok(())
    }

    pub fn rollback(&self) -> io::Result<()> {
        if self.source == self.destination {
            return Ok(());
        }
        self.check_directories()?;
        // Verify the same physical inode, not timestamps (rename changes ctime).
        use std::os::unix::fs::MetadataExt;
        let destination = LocalAudio::open(&self.destination)?.file.metadata()?;
        if !self.stamp.is_inode(destination.dev(), destination.ino()) {
            return Err(changed());
        }
        renameat_with(
            &self.destination_directory,
            self.destination.file_name().ok_or_else(changed)?,
            &self.source_directory,
            self.source.file_name().ok_or_else(changed)?,
            RenameFlags::NOREPLACE,
        )?;
        Ok(())
    }
}

fn changed() -> io::Error {
    io::Error::other("A reviewed move path changed; preview it again")
}
