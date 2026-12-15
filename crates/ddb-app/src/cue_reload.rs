//! Store one exact, user-visible CUE reload preview until Apply or Discard.
use ddb_core::{preview_cue_reload, Control, CueCharset, CueReloadPreview, Player, Snapshot};
use ddb_gtk4::files::{CueReloadCharset, CueReloadSummary, TrackActionTarget};
use ddb_plugin_api::{Entry, Track};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct State {
    issued: u64,
    pending: Option<(u64, Arc<CueReloadPreview>)>,
    encoding: Option<(u64, Arc<CueReloadPreview>)>,
}

#[derive(Default)]
pub struct CueReloader(Mutex<State>);

pub fn local_sidecar(track: &Track) -> Option<PathBuf> {
    let reference = track.cue.as_ref().filter(|origin| !origin.embedded)?;
    let path = ddb_vfs::local_path(&reference.sheet_uri).ok()?;
    (path.is_absolute()
        && path
            .extension()
            .and_then(|part| part.to_str())
            .is_some_and(|part| part.eq_ignore_ascii_case("cue")))
    .then_some(path)
}

fn find<'a>(state: &'a Snapshot, target: &TrackActionTarget) -> io::Result<&'a Entry> {
    state
        .tabs
        .iter()
        .flat_map(|tab| tab.entries.iter())
        .find(|entry| entry.id == target.entry && entry.track.key == target.key)
        .ok_or_else(|| io::Error::other("The playlist track changed; reopen Track Properties"))
}

fn charset(choice: CueReloadCharset, path: &std::path::Path) -> io::Result<CueCharset> {
    match choice {
        CueReloadCharset::Saved => crate::files::cue_options()?
            .encodings
            .get(path)
            .map_or(Ok(CueCharset::AUTO), |label| CueCharset::named(label)),
        CueReloadCharset::Auto => Ok(CueCharset::AUTO),
        CueReloadCharset::Utf8 => CueCharset::named("utf-8"),
        CueReloadCharset::Windows1251 => CueCharset::named("windows-1251"),
        CueReloadCharset::Windows1252 => CueCharset::named("windows-1252"),
        CueReloadCharset::ShiftJis => CueCharset::named("shift_jis"),
    }
}

fn title(track: &Track) -> String {
    track
        .tags
        .get("title")
        .and_then(|values| values.first())
        .or_else(|| track.tags.get("TITLE").and_then(|values| values.first()))
        .cloned()
        .unwrap_or_else(|| "(No title)".into())
}

impl CueReloader {
    pub fn preview(
        &self,
        player: &Player,
        target: TrackActionTarget,
        choice: CueReloadCharset,
    ) -> io::Result<CueReloadSummary> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("CUE reload is unavailable"))?;
        state.pending = None;
        state.encoding = None;
        let snapshot = player.snapshot();
        let entry = find(&snapshot, &target)?;
        let path = local_sidecar(&entry.track)
            .ok_or_else(|| io::Error::other("Only a local external CUE sheet can be reloaded"))?;
        let preview = preview_cue_reload(
            std::slice::from_ref(entry),
            charset(choice, &path)?,
            &crate::playback::probe,
        )?;
        let row = preview
            .rows()
            .first()
            .ok_or_else(|| io::Error::other("No row to reload from this CUE sheet"))?;
        let before = row.before();
        let after = &row.replacement().track;
        let ticket = state
            .issued
            .checked_add(1)
            .ok_or_else(|| io::Error::other("CUE preview tickets exhausted"))?;
        state.issued = ticket;
        let can_remember_encoding = choice != CueReloadCharset::Saved;
        let summary = CueReloadSummary {
            ticket,
            sheet: path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned(),
            charset: preview.charset().label().map(str::to_owned),
            before_title: title(before),
            after_title: title(after),
            before_range: (before.key.range.start, before.key.range.end),
            after_range: (after.key.range.start, after.key.range.end),
            pregap_frames: row.replacement().pregap_frames,
            changed: before != after,
            can_remember_encoding,
        };
        let preview = Arc::new(preview);
        state.pending = Some((ticket, preview.clone()));
        if can_remember_encoding {
            state.encoding = Some((ticket, preview));
        }
        Ok(summary)
    }

    pub fn apply(&self, player: &Player, ticket: u64) -> io::Result<usize> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("CUE reload is unavailable"))?;
        let (_, preview) = state
            .pending
            .as_ref()
            .filter(|(issued, _)| *issued == ticket)
            .ok_or_else(|| io::Error::other("This CUE preview expired; preview the track again"))?;
        let result = player.apply_cue_reload(preview);
        if !result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        {
            state.pending = None;
        }
        result
    }

    pub fn remember(
        &self,
        ticket: u64,
        persist: impl FnOnce(&Path, CueCharset) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("CUE reload is unavailable"))?;
        let (_, preview) = state
            .encoding
            .as_ref()
            .filter(|(issued, _)| *issued == ticket)
            .ok_or_else(|| {
                io::Error::other("This encoding preview expired; preview the track again")
            })?;
        preview.verify_current_inputs()?;
        persist(Path::new(preview.sheet_uri()), preview.charset())?;
        state.encoding = None;
        Ok(())
    }

    pub fn discard(&self, ticket: u64) -> io::Result<()> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("CUE reload is unavailable"))?;
        if state
            .pending
            .as_ref()
            .is_some_and(|(issued, _)| *issued == ticket)
        {
            state.pending = None;
        }
        if state
            .encoding
            .as_ref()
            .is_some_and(|(issued, _)| *issued == ticket)
        {
            state.encoding = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{Command, ImportOptions};
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn cue_reload_ticket_previews_then_updates_only_its_exact_existing_entry() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let pcm = temp.path().join("source.wav");
        let rate = 8_000u32;
        let len = 32_000u32;
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36 + len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(b"\x02\0\x10\0data");
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.resize(44 + len as usize, 0);
        fs::write(&pcm, &bytes)?;
        let sheet = temp.path().join("album.cue");
        let cue = |title: &[u8]| -> io::Result<()> {
            let content = [
                &b"FILE source.wav WAVE\n TRACK 01 AUDIO\n  TITLE \"Left\"\n  INDEX 01 00:00:00\n TRACK 02 AUDIO\n  TITLE \""[..],
                title,
                &b"\"\n  PREGAP 00:00:05\n  INDEX 01 00:01:00\n"[..],
            ].concat();
            fs::write(&sheet, content)
        };
        cue(b"Before")?;
        let loaded = ddb_core::import_media_paths(
            std::slice::from_ref(&sheet),
            &ImportOptions::default(),
            &crate::playback::probe,
        )?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: loaded.tracks,
        })?;
        let before = player.snapshot();
        let row = &before.tabs[0].entries[1];
        let target = TrackActionTarget {
            entry: row.id,
            key: row.track.key.clone(),
        };
        let device = CueReloader::default();

        cue(b"\xd2\xe8\xf5\xee")?;
        let discarded = device.preview(&player, target.clone(), CueReloadCharset::Windows1251)?;
        assert_eq!(discarded.after_title, "Тихо");
        assert_eq!(
            (discarded.before_range, discarded.after_range),
            ((8000, Some(16_000)), (8000, Some(16_000)))
        );
        assert_eq!(player.snapshot().version, before.version);
        device.discard(discarded.ticket)?;
        assert!(device.apply(&player, discarded.ticket).is_err());
        assert!(device
            .remember(discarded.ticket, |_, _| panic!("discarded encoding"))
            .is_err());

        let stale = device.preview(&player, target.clone(), CueReloadCharset::Windows1251)?;
        cue(b"Temporarily Changed")?;
        assert!(device
            .remember(stale.ticket, |_, _| panic!("stale encoding"))
            .is_err());
        assert!(device.apply(&player, stale.ticket).is_err());
        assert_eq!(player.snapshot().version, before.version);

        cue(b"\xd2\xe8\xf5\xee")?;
        let preview = device.preview(&player, target, CueReloadCharset::Windows1251)?;
        let inspected_sheet = fs::read(&sheet)?;
        assert_eq!(device.apply(&player, preview.ticket)?, 1);
        assert!(preview.can_remember_encoding);
        let saved_settings = temp.path().join("settings.json");
        let settings =
            crate::preferences::Settings::new(saved_settings.clone(), ddb_cli::Output::Null);
        device.remember(preview.ticket, |path, codec| {
            settings.save_cue_sheet_encoding(path, codec)
        })?;
        assert!(device
            .remember(preview.ticket, |_, _| panic!(
                "the encoding receipt was used"
            ))
            .is_err());
        let prefs = ddb_core::config::Preferences::load(&saved_settings)?;
        let stored = ddb_core::cue_preferences::CueImportPreferences::from_preferences(&prefs)?;
        assert_eq!(stored.charset_for(&sheet), CueCharset::named("cp1251")?);
        let after = player.snapshot();
        assert!(Arc::ptr_eq(
            &after.tabs[0].entries[0].track,
            &before.tabs[0].entries[0].track
        ));
        assert_eq!(after.tabs[0].entries[1].id, row.id);
        assert_eq!(title(&after.tabs[0].entries[1].track), "Тихо");
        assert_eq!(fs::read(sheet)?, inspected_sheet);
        assert_eq!(fs::read(pcm)?, bytes);
        Ok(())
    }
}
