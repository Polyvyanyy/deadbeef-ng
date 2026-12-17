//! Read and edit the same reviewed whole local media source without trusting a
//! new pathname open after the user has seen its tags.

use crate::{
    dsf,
    guarded_audio::{LocalAudio, Stamp},
    plan_tag_patch, read, Edit, Metadata, Options,
};
use std::{
    fs::File,
    io::{self, Read, Seek},
    path::Path,
};

/// The source and its parent directory as observed by the reader. This is an
/// optimistic filesystem witness, not a digest or a compare-and-swap token.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TagSourceStamp {
    source: Stamp,
    parent: (u64, u64),
}

fn stamp(source: &LocalAudio) -> io::Result<TagSourceStamp> {
    let observed = Stamp::from(&source.file.metadata()?);
    if observed != source.stamp() {
        return Err(changed());
    }
    Ok(TagSourceStamp {
        source: observed,
        parent: source.directory_stamp()?,
    })
}

fn changed() -> io::Error {
    io::Error::other("The media file changed after review; reopen Track Properties")
}

fn checked_source(path: &Path, expected: TagSourceStamp) -> io::Result<LocalAudio> {
    let source = LocalAudio::open(path)?;
    if stamp(&source)? != expected {
        return Err(changed());
    }
    source.ensure_writable()?;
    Ok(source)
}

/// Read the tags through the held regular descriptor, without resolving any
/// symlink. Only a writable supported source earns a write witness.
pub fn inspect(path: &Path, options: &Options) -> io::Result<(Metadata, Option<TagSourceStamp>)> {
    let mut source = LocalAudio::open(path)?;
    let observed = stamp(&source)?;
    let mut prefix = [0; 16];
    let writable = source.ensure_writable().is_ok()
        && source.file.read_exact(&mut prefix).is_ok()
        && (&prefix[..4] != b"FRM8" || &prefix[12..] != b"DSD ");
    source.file.rewind()?;
    let value = read(&mut source.file, options)?;
    source.verify_name()?;
    Ok((value, writable.then_some(observed)))
}

/// Validate the actual edit and descriptor against every reviewed source
/// before the first publication; no audio file is staged or rewritten here.
pub fn verify_source(path: &Path, expected: TagSourceStamp) -> io::Result<()> {
    checked_source(path, expected)?.verify_name()
}

/// Validate the edit itself, not just the source witness.
pub fn verify_edit(path: &Path, expected: TagSourceStamp, edit: &Edit) -> io::Result<()> {
    let mut source = checked_source(path, expected)?;
    if !edit.tags.is_empty() || edit.artwork.is_some() {
        if dsf::has_magic(&mut source.file)? {
            let _ = dsf::plan_guarded_edit(&mut source.file, edit)?;
        } else {
            let size = source.len();
            let _ = plan_tag_patch(&mut source.file, size, edit)?;
        }
    }
    source.verify_name()
}

pub struct WriteReceipt {
    /// True only when a replacement was actually published.
    pub written: bool,
    /// Reading the tags for the playlist can fail after the real replacement.
    /// The caller must still report the file as saved in that case.
    pub refreshed: io::Result<Metadata>,
}

fn refreshed(path: &Path, mut file: File, options: &Options) -> io::Result<Metadata> {
    let expected = Stamp::from(&file.metadata()?);
    file.rewind()?;
    let value = read(&mut file, options)?;
    let named = LocalAudio::open(path)?;
    if expected != named.stamp() || expected != Stamp::from(&file.metadata()?) {
        return Err(changed());
    }
    Ok(value)
}

/// Apply to exactly the same held source. The playlist recheck runs just
/// before the last physical stamp check and directory-relative publication.
/// There is no lock across Core and that filesystem operation.
pub fn write(
    path: &Path,
    expected: TagSourceStamp,
    edit: &Edit,
    recheck: impl FnOnce() -> io::Result<()>,
) -> io::Result<WriteReceipt> {
    write_with_options(path, expected, edit, &Options::default(), recheck)
}

pub fn write_with_options(
    path: &Path,
    expected: TagSourceStamp,
    edit: &Edit,
    options: &Options,
    recheck: impl FnOnce() -> io::Result<()>,
) -> io::Result<WriteReceipt> {
    let mut source = checked_source(path, expected)?;
    let (file, written) = if edit.tags.is_empty() && edit.artwork.is_none() {
        (source.keep_checked(recheck)?, false)
    } else if dsf::has_magic(&mut source.file)? {
        dsf::write_guarded(source, edit, recheck)?
    } else {
        let len = source.len();
        match plan_tag_patch(&mut source.file, len, edit)? {
            Some(patch) => (
                source.replace_streamed_checked(
                    |original, staged| patch.write(original, staged),
                    recheck,
                )?,
                true,
            ),
            None => (source.keep_checked(recheck)?, false),
        }
    };
    Ok(WriteReceipt {
        written,
        refreshed: refreshed(path, file, options),
    })
}

/// Review an external sheet as opaque bytes; the text's original encoding is
/// retained by the caller. The same held-directory guard protects publication.
pub fn read_sidecar(path: &Path) -> io::Result<(Vec<u8>, TagSourceStamp)> {
    let mut source = LocalAudio::open(path)?;
    source.ensure_writable()?;
    let witness = stamp(&source)?;
    let mut bytes = Vec::new();
    (&mut source.file)
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(io::Error::other("CUE sheet exceeds the 4 MiB review limit"));
    }
    source.verify_name()?;
    Ok((bytes, witness))
}

pub fn write_sidecar(path: &Path, expected: TagSourceStamp, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let source = checked_source(path, expected)?;
    source.replace_streamed_checked(|_, staged| staged.write_all(bytes), || Ok(()))?;
    Ok(())
}
