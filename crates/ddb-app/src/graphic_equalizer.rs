//! Control-side SuperEQ edits and explicit legacy preset files.
use ddb_core::{
    migration::EqualizerPresetFormat,
    track_eq::{GlobalSuperEq, SuperEqPreset},
};
use ddb_gtk4::files::EqualizerDelivery;
use std::{
    io::{self, Read, Write},
    path::Path,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};

const MAX_PRESET: u64 = 4096;

fn format(path: &Path) -> io::Result<EqualizerPresetFormat> {
    if !path.is_absolute() {
        return Err(io::Error::other(
            "Choose a local absolute equalizer preset path",
        ));
    }
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if ext.eq_ignore_ascii_case("ddbeq") {
        Ok(EqualizerPresetFormat::DeaDBeeF)
    } else if ext.eq_ignore_ascii_case("feq") {
        Ok(EqualizerPresetFormat::Foobar2000)
    } else {
        Err(io::Error::other("Choose a .ddbeq or .feq equalizer preset"))
    }
}

pub(crate) fn import(path: &Path) -> io::Result<SuperEqPreset> {
    let kind = format(path)?;
    let uri = path
        .to_str()
        .ok_or_else(|| io::Error::other("Invalid preset filename"))?;
    let (file, _) = ddb_vfs::open_local_with_metadata(uri)?;
    let mut bytes = Vec::new();
    file.take(MAX_PRESET + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PRESET {
        return Err(io::Error::other("Equalizer preset exceeds 4096 bytes"));
    }
    SuperEqPreset::from_legacy_bytes(&bytes, kind)
}

pub(crate) fn export(path: &Path, preset: SuperEqPreset) -> io::Result<()> {
    let bytes = preset.to_legacy_bytes(format(path)?)?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Preset directory is missing"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("Preset filename is missing"))?;
    let parent = parent.canonicalize()?;
    let mut staged = tempfile::NamedTempFile::new_in(&parent)?;
    staged.write_all(&bytes)?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(parent.join(name))
        .map_err(|failure| failure.error)?;
    Ok(())
}

pub(crate) struct Edit {
    pub epoch: u64,
    pub desired: GlobalSuperEq,
    pub done: mpsc::SyncSender<EqualizerDelivery>,
}

type Mailbox = Arc<Mutex<Option<Edit>>>;

#[derive(Clone)]
pub(crate) struct Sender(Mailbox);

pub(crate) struct Receiver(Mailbox);

pub(crate) fn channel() -> (Sender, Receiver) {
    let pending = Mailbox::default();
    (Sender(pending.clone()), Receiver(pending))
}

impl Sender {
    /// Settings have already been saved. A timeout cannot undo the save
    /// and says nothing about which audio frames have changed.
    pub(crate) fn submit(&self, epoch: u64, desired: GlobalSuperEq) -> EqualizerDelivery {
        let (done, reply) = mpsc::sync_channel(1);
        let old = match self.0.lock() {
            Ok(mut pending) => pending.replace(Edit {
                epoch,
                desired,
                done,
            }),
            Err(_) => return EqualizerDelivery::Pending,
        };
        if let Some(old) = old {
            let _ = old.done.try_send(EqualizerDelivery::Pending);
        }
        reply
            .recv_timeout(Duration::from_millis(180))
            .unwrap_or(EqualizerDelivery::Pending)
    }
}

impl Receiver {
    pub(crate) fn latest(&self) -> Option<Edit> {
        self.0.try_lock().ok()?.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_preset_files_round_trip_and_never_replace_an_existing_file() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("reference.ddbeq");
        let mut bands = [0.0; 18];
        bands[0] = -6.25;
        bands[17] = 3.75;
        let preset = SuperEqPreset::new(bands, -1.5)?;
        export(&path, preset)?;
        assert_eq!(import(&path)?, preset);
        let original = std::fs::read(&path)?;
        assert!(export(&path, SuperEqPreset::default()).is_err());
        assert_eq!(std::fs::read(&path)?, original);
        let wrong = temp.path().join("oversize.feq");
        std::fs::write(&wrong, vec![b'0'; MAX_PRESET as usize + 1])?;
        assert!(import(&wrong).is_err());
        assert!(export(&temp.path().join("lossy.feq"), preset).is_err());
        Ok(())
    }
}
