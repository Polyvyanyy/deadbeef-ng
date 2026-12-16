use ddb_cue::{CueSheet, CueTrack, Gain, SourceInfo};
use ddb_playlist::{uri_track, Format};
use ddb_plugin_api::{TagMap, Track};
use ddb_tags::{Edit, Metadata};
use ddb_vfs::{local_path, Vfs};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

#[path = "cue_sources.rs"]
mod cue_sources;
use cue_sources::LocalCueFiles;

#[path = "cue_reload.rs"]
mod cue_reload;
pub(crate) use cue_reload::MAX_RELOAD_ROWS;
pub use cue_reload::{
    plan_cue_replaygain, prepare_cue_replaygain, preview_cue_reload, CrossFileCuePrelude,
    CueAlbumSelection, CueCharset, CueReloadPreview, CueReloadRow, CueReplayGainCommit,
    CueReplayGainPlan, CueSourceStamp, MeasuredCueAlbum, MeasuredCueReplayGain,
    MeasuredCueReplayGainProposal,
};
pub use ddb_cue::Gain as CueReplayGainValue;

const CUE_LIMIT: u64 = 8 * 1024 * 1024;
const IMPORT_LIMIT: usize = 1_000_000;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CuePreference {
    #[default]
    ExternalFirst,
    EmbeddedFirst,
    ExternalOnly,
    EmbeddedOnly,
    Never,
}

#[derive(Clone, Debug)]
pub struct ImportOptions {
    pub cue: CuePreference,
    pub auto_pair: bool,
    pub archives: bool,
    /// Patterns match the .cue filename, not its absolute path. An allow match
    /// overrides a deny match, and a nonempty allow list excludes other sheets.
    pub allow_cue: Vec<String>,
    pub deny_cue: Vec<String>,
    pub encodings: BTreeMap<PathBuf, String>,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            cue: CuePreference::ExternalFirst,
            auto_pair: true,
            archives: true,
            allow_cue: Vec::new(),
            deny_cue: Vec::new(),
            encodings: BTreeMap::new(),
        }
    }
}

fn glob(pattern: &str, name: &str) -> bool {
    let mut expr = String::from("(?i)^");
    for character in pattern.chars() {
        match character {
            '*' => expr.push_str(".*"),
            '?' => expr.push('.'),
            c => expr.push_str(&regex::escape(&c.to_string())),
        }
    }
    expr.push('$');
    regex::Regex::new(&expr).is_ok_and(|pattern| pattern.is_match(name))
}

impl ImportOptions {
    pub fn permits(&self, path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return false;
        };
        if self.allow_cue.iter().any(|pattern| glob(pattern, name)) {
            return true;
        }
        self.allow_cue.is_empty() && !self.deny_cue.iter().any(|pattern| glob(pattern, name))
    }
}

#[derive(Clone, Copy)]
pub struct ProbedSource {
    pub sample_rate: u32,
    pub total_frames: Option<u64>,
}

pub type ProbeSource<'a> = dyn Fn(&str) -> io::Result<ProbedSource> + 'a;

#[derive(Default)]
pub struct ImportResult {
    pub tracks: Vec<Track>,
    pub cue_plans: Vec<CueTrack>,
    pub warnings: Vec<String>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn display_path(path: &Path) -> io::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid("media path is not UTF-8"))
}

fn cue_file(path: &Path) -> bool {
    extension(path, "cue")
}
fn extension(path: &Path, ext: &str) -> bool {
    path.extension()
        .and_then(|x| x.to_str())
        .is_some_and(|x| x.eq_ignore_ascii_case(ext))
}

struct Importer<'a> {
    options: &'a ImportOptions,
    probe: &'a ProbeSource<'a>,
    vfs: Vfs,
    metadata: BTreeMap<String, Metadata>,
    probes: BTreeMap<String, ProbedSource>,
}

impl<'a> Importer<'a> {
    fn new(options: &'a ImportOptions, probe: &'a ProbeSource<'a>) -> Self {
        Self {
            options,
            probe,
            vfs: Vfs::default(),
            metadata: BTreeMap::new(),
            probes: BTreeMap::new(),
        }
    }
    fn probe(&mut self, uri: &str) -> io::Result<ProbedSource> {
        if let Some(info) = self.probes.get(uri) {
            return Ok(*info);
        }
        let info = (self.probe)(uri)?;
        if info.sample_rate == 0 {
            return Err(invalid("invalid source sample rate"));
        }
        self.probes.insert(uri.to_owned(), info);
        Ok(info)
    }
    fn source(&mut self, uri: &str) -> io::Result<SourceInfo> {
        let value = self.probe(uri)?;
        Ok(SourceInfo {
            uri: uri.to_owned(),
            sample_rate: value.sample_rate,
            total_frames: value
                .total_frames
                .ok_or_else(|| invalid("CUE source length is unknown"))?,
        })
    }
    fn tags(&mut self, uri: &str) -> &TagMap {
        &self
            .metadata
            .entry(uri.to_owned())
            .or_insert_with(|| {
                self.vfs
                    .open(uri)
                    .ok()
                    .filter(|media| media.is_seekable())
                    .and_then(|media| ddb_tags::read(media, &Default::default()).ok())
                    .unwrap_or_default()
            })
            .tags
    }
    fn whole(&mut self, uri: &str) -> io::Result<Track> {
        let info = self.probe(uri)?;
        let mut track = uri_track(uri);
        track.tags = self.tags(uri).clone();
        track.sample_rate = Some(info.sample_rate);
        if let Some(duration) = info.total_frames.map(|n| n / u64::from(info.sample_rate)) {
            track
                .tags
                .entry("duration".into())
                .or_insert_with(|| vec![duration.to_string()]);
        }
        Ok(track)
    }
    fn sheet(&self, uri: &str, encoding: Option<&str>) -> io::Result<CueSheet> {
        let mut bytes = Vec::new();
        self.vfs
            .open(uri)?
            .take(CUE_LIMIT + 1)
            .read_to_end(&mut bytes)?;
        ddb_cue::parse(&bytes, encoding)
    }
    fn enrich_cue(&mut self, tracks: &mut [CueTrack]) {
        for cue in tracks {
            let source_tags = self.tags(&cue.track.key.uri);
            let mut tags = TagMap::new();
            tags.extend(
                source_tags
                    .iter()
                    .filter(|(k, _)| !k.starts_with("cue_track") && k.as_str() != "cuesheet")
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
            if let Some(origin) = &cue.track.cue {
                let prefix = format!("cue_track{:02}_", origin.number);
                for (key, values) in source_tags {
                    if let Some(key) = key.strip_prefix(&prefix) {
                        tags.insert(key.to_owned(), values.clone());
                    }
                }
            }
            tags.append(&mut cue.track.tags);
            cue.track.tags = tags;
        }
    }
    fn embedded(&mut self, uri: &str) -> io::Result<Option<Vec<CueTrack>>> {
        let tags = self.tags(uri).clone();
        let mut media = self.vfs.open(uri)?;
        if !media.is_seekable() {
            return Ok(None);
        }
        if let Some(text) = tags.get("cuesheet").and_then(|values| values.first()) {
            if let Ok(sheet) = ddb_cue::parse(text.as_bytes(), Some("utf-8")) {
                if let Ok(mut tracks) = sheet.resolve_embedded(&self.source(uri)?) {
                    self.enrich_cue(&mut tracks);
                    return Ok(Some(tracks));
                }
            }
        }
        let mut magic = [0; 4];
        if media.read(&mut magic)? != 4 || &magic != b"fLaC" {
            return Ok(None);
        }
        let source = self.source(uri)?;
        ddb_cue::read_flac_cuesheet(&mut media, &source, &tags)
    }
    fn external_local(
        &mut self,
        path: &Path,
        fallback: Option<&Path>,
        per_file: bool,
    ) -> io::Result<Vec<CueTrack>> {
        let path = fs::canonicalize(path)?;
        let uri = display_path(&path)?;
        let sheet = self.sheet(&uri, self.options.encodings.get(&path).map(String::as_str))?;
        let files = LocalCueFiles::read(&path, sheet.file_names(), fallback, per_file)?;
        let sources: BTreeMap<_, _> = files
            .paths
            .iter()
            .map(|(name, candidate)| {
                let audio = display_path(&fs::canonicalize(candidate)?)?;
                Ok((name.clone(), self.source(&audio)?))
            })
            .collect::<io::Result<_>>()?;
        let mut tracks = sheet.resolve(&uri, &sources)?;
        self.enrich_cue(&mut tracks);
        Ok(tracks)
    }
    fn sibling(&self, path: &Path) -> Option<PathBuf> {
        if !self.options.auto_pair {
            return None;
        }
        let dir = path.parent()?;
        let stem = path.file_stem()?;
        let mut candidates: Vec<_> = fs::read_dir(dir)
            .ok()?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.file_stem() == Some(stem) && cue_file(p) && self.options.permits(p))
            .collect();
        candidates.sort();
        candidates.into_iter().next()
    }
    fn audio(&mut self, path: &Path, result: &mut ImportResult) -> io::Result<()> {
        let uri = display_path(path)?;
        let sibling = self.sibling(path);
        let order: &[bool] = match self.options.cue {
            CuePreference::ExternalFirst => &[false, true],
            CuePreference::EmbeddedFirst => &[true, false],
            CuePreference::ExternalOnly => &[false],
            CuePreference::EmbeddedOnly => &[true],
            CuePreference::Never => &[],
        };
        for embedded in order {
            match if *embedded {
                self.embedded(&uri)
            } else if let Some(sheet) = &sibling {
                self.external_local(sheet, Some(path), false).map(Some)
            } else {
                Ok(None)
            } {
                Ok(Some(tracks)) => {
                    if *embedded || tracks.iter().any(|t| t.track.key.uri == uri) {
                        add_cue(result, tracks);
                        return Ok(());
                    }
                }
                Ok(None) => (),
                Err(error) => result.warnings.push(format!("{uri}: {error}")),
            }
        }
        result.tracks.push(self.whole(&uri)?);
        Ok(())
    }
    fn zip_cue(
        &mut self,
        archive: &Path,
        name: &str,
        names: &BTreeSet<String>,
    ) -> io::Result<Vec<CueTrack>> {
        let uri = ddb_vfs::zip_uri(archive, name)?;
        let sheet = self.sheet(&uri, None)?;
        let base = Path::new(name).parent().unwrap_or(Path::new(""));
        let mut sources = BTreeMap::new();
        for name in sheet.file_names().collect::<BTreeSet<_>>() {
            let relative = name.replace('\\', "/");
            let candidate = base.join(relative);
            if candidate
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
            {
                return Err(invalid("invalid CUE archive reference"));
            }
            let candidate = display_path(&candidate)?;
            if !names.contains(&candidate) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("CUE archive entry not found: {candidate}"),
                ));
            }
            let audio = ddb_vfs::zip_uri(archive, &candidate)?;
            sources.insert(name.to_owned(), self.source(&audio)?);
        }
        let mut tracks = sheet.resolve(&uri, &sources)?;
        self.enrich_cue(&mut tracks);
        Ok(tracks)
    }
    fn archive(&mut self, path: &Path, result: &mut ImportResult) -> io::Result<()> {
        let entries = ddb_vfs::list_zip(path)?
            .into_iter()
            .collect::<BTreeSet<_>>();
        let mut paired = BTreeSet::new();
        if self.options.auto_pair
            && matches!(
                self.options.cue,
                CuePreference::ExternalFirst
                    | CuePreference::EmbeddedFirst
                    | CuePreference::ExternalOnly
            )
        {
            for name in entries
                .iter()
                .filter(|name| cue_file(Path::new(name)) && self.options.permits(Path::new(name)))
            {
                match self.zip_cue(path, name, &entries) {
                    Ok(mut tracks) => {
                        if self.options.cue == CuePreference::EmbeddedFirst {
                            let uris = tracks
                                .iter()
                                .map(|t| t.track.key.uri.clone())
                                .collect::<BTreeSet<_>>();
                            for uri in uris {
                                if let Ok(Some(embedded)) = self.embedded(&uri) {
                                    tracks.retain(|t| t.track.key.uri != uri);
                                    tracks.extend(embedded);
                                }
                            }
                        }
                        paired.extend(tracks.iter().map(|t| t.track.key.uri.clone()));
                        add_cue(result, tracks);
                    }
                    Err(error) => result.warnings.push(format!("{name}: {error}")),
                }
            }
        }
        for name in &entries {
            if cue_file(Path::new(name)) {
                continue;
            }
            let uri = ddb_vfs::zip_uri(path, name)?;
            if paired.contains(&uri) {
                continue;
            }
            if matches!(
                self.options.cue,
                CuePreference::ExternalFirst
                    | CuePreference::EmbeddedFirst
                    | CuePreference::EmbeddedOnly
            ) {
                if let Ok(Some(tracks)) = self.embedded(&uri) {
                    add_cue(result, tracks);
                    continue;
                }
            }
            if let Ok(track) = self.whole(&uri) {
                result.tracks.push(track);
            }
        }
        Ok(())
    }
}

fn add_cue(result: &mut ImportResult, tracks: Vec<CueTrack>) {
    result
        .tracks
        .extend(tracks.iter().map(|track| track.track.clone()));
    result.cue_plans.extend(tracks);
}

fn paths_in_directory(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut dirs = vec![path.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() {
                paths.push(entry.path());
            }
            if dirs.len().saturating_add(paths.len()) > IMPORT_LIMIT {
                return Err(invalid("import exceeds file limit"));
            }
        }
    }
    paths.sort();
    Ok(paths)
}

pub fn import_paths(
    paths: &[PathBuf],
    probe: &dyn Fn(&str) -> io::Result<(u32, u64)>,
) -> io::Result<Vec<Track>> {
    let probe = |uri: &str| {
        probe(uri).map(|(sample_rate, total_frames)| ProbedSource {
            sample_rate,
            total_frames: Some(total_frames),
        })
    };
    Ok(import_media_paths(paths, &ImportOptions::default(), &probe)?.tracks)
}

pub fn import_media_paths(
    paths: &[PathBuf],
    options: &ImportOptions,
    probe: &ProbeSource<'_>,
) -> io::Result<ImportResult> {
    let mut importer = Importer::new(options, probe);
    let mut result = ImportResult::default();
    let mut all = BTreeMap::new();
    for path in paths {
        let path = fs::canonicalize(path)?;
        if path.is_dir() {
            for candidate in paths_in_directory(&path)? {
                all.entry(candidate).or_insert(false);
            }
        } else {
            all.insert(path, true);
        }
    }
    let mut covered = BTreeSet::new();
    let external_allowed = matches!(
        options.cue,
        CuePreference::ExternalFirst | CuePreference::EmbeddedFirst | CuePreference::ExternalOnly
    );
    for (path, explicit) in all.iter().filter(|(p, _)| cue_file(p)) {
        if !*explicit && (!external_allowed || !options.auto_pair || !options.permits(path)) {
            continue;
        }
        match importer.external_local(path, None, !explicit) {
            Ok(mut tracks) => {
                if !explicit && options.cue == CuePreference::EmbeddedFirst {
                    let uris = tracks
                        .iter()
                        .map(|t| t.track.key.uri.clone())
                        .collect::<BTreeSet<_>>();
                    for uri in uris {
                        if let Ok(Some(embedded)) = importer.embedded(&uri) {
                            tracks.retain(|t| t.track.key.uri != uri);
                            tracks.extend(embedded);
                        }
                    }
                }
                if tracks
                    .iter()
                    .all(|track| covered.contains(&track.track.key.uri))
                    && !explicit
                {
                    continue;
                }
                covered.extend(tracks.iter().map(|track| track.track.key.uri.clone()));
                add_cue(&mut result, tracks);
            }
            Err(error) if !explicit => result.warnings.push(format!("{}: {error}", path.display())),
            Err(error) => return Err(error),
        }
    }
    for (path, explicit) in all.into_iter().filter(|(p, _)| !cue_file(p)) {
        let uri = display_path(&path)?;
        if covered.contains(&uri) {
            continue;
        }
        let incoming = if extension(&path, "zip") && options.archives {
            importer.archive(&path, &mut result)
        } else if Format::from_name(&uri).is_ok() {
            if explicit {
                ddb_playlist::load(&path).map(|tracks| result.tracks.extend(tracks))
            } else {
                Ok(())
            }
        } else {
            importer.audio(&path, &mut result)
        };
        if let Err(error) = incoming {
            if explicit {
                return Err(error);
            }
            if !matches!(
                error.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::InvalidData
            ) {
                result.warnings.push(format!("{}: {error}", path.display()));
            }
        }
    }
    Ok(result)
}

pub fn reload_cue_track(
    track: &Track,
    options: &ImportOptions,
    probe: &ProbeSource<'_>,
) -> io::Result<CueTrack> {
    let cue = track
        .cue
        .as_ref()
        .ok_or_else(|| invalid("track has no CUE origin"))?;
    let mut importer = Importer::new(options, probe);
    let tracks = if cue.embedded {
        importer
            .embedded(&track.key.uri)?
            .ok_or_else(|| invalid("embedded CUE missing"))?
    } else if cue.sheet_uri.starts_with("zip:") {
        let (archive, entry) = ddb_vfs::zip_parts(&cue.sheet_uri)?;
        let names = ddb_vfs::list_zip(&archive)?.into_iter().collect();
        importer.zip_cue(&archive, &entry, &names)?
    } else {
        let sheet = local_path(&cue.sheet_uri)?;
        let audio = local_path(&track.key.uri).ok();
        importer.external_local(&sheet, audio.as_deref(), true)?
    };
    let resolved = tracks
        .into_iter()
        .find(|resolved| resolved.track.cue.as_ref() == Some(cue))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "CUE track no longer exists"))?;
    if resolved.track.key != track.key || resolved.track.sample_rate != track.sample_rate {
        return Err(invalid(
            "CUE playback source or range changed; review the track again",
        ));
    }
    Ok(resolved)
}

pub fn write_cue_replaygain(
    track: &Track,
    album: Option<Gain>,
    gains: &BTreeMap<u32, Gain>,
    options: &ImportOptions,
) -> io::Result<()> {
    let cue = track
        .cue
        .as_ref()
        .ok_or_else(|| invalid("track has no CUE origin"))?;
    let path = local_path(&cue.sheet_uri)?;
    if !cue.embedded {
        return ddb_cue::write_replaygain_with_encoding(
            &path,
            options.encodings.get(&path).map(String::as_str),
            album,
            gains,
        );
    }
    let metadata = ddb_tags::read_path(&path, &Default::default())?;
    let mut edit = Edit::default();
    if let Some(text) = metadata
        .tags
        .get("cuesheet")
        .and_then(|values| values.first())
    {
        let replacement = ddb_cue::update_embedded_text(text, album, gains)?;
        edit.tags.insert("cuesheet".into(), vec![replacement]);
    } else {
        let mut insert = |prefix: &str, gain: Gain| -> io::Result<()> {
            if !gain.db.is_finite() || !gain.peak.is_finite() || gain.peak < 0.0 {
                return Err(invalid("invalid ReplayGain values"));
            }
            edit.tags.insert(
                format!("{prefix}_gain"),
                vec![format!("{:+.2} dB", gain.db)],
            );
            edit.tags
                .insert(format!("{prefix}_peak"), vec![format!("{:.8}", gain.peak)]);
            Ok(())
        };
        if let Some(album) = album {
            insert("replaygain_album", album)?;
        }
        for (number, gain) in gains {
            insert(&format!("cue_track{number:02}_replaygain_track"), *gain)?;
        }
    }
    ddb_tags::write_path(&path, &edit)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folder_recovers_each_missing_file_and_reload_checks_the_same_mapping() -> io::Result<()> {
        use ddb_plugin_api::{Entry, EntryId, TrackRange};

        let dir = tempfile::tempdir()?;
        let folder = fs::canonicalize(dir.path())?;
        let sheet = folder.join("album.cue");
        let a = folder.join("Disc A.flac");
        let b = folder.join("disc b.flac");
        let data = b"FILE \"disc a.wav\" WAVE\nTRACK 01 AUDIO\n INDEX 01 00:00:01\nFILE \"DISC B.WAV\" WAVE\nTRACK 02 AUDIO\n INDEX 01 00:00:02\n";
        fs::write(&sheet, data)?;
        fs::write(&a, b"synthetic file a")?;
        fs::write(&b, b"synthetic file b")?;
        fs::write(folder.join("Disc A.jpg"), b"not an audio candidate")?;
        let options = ImportOptions::default();
        let probe = |uri: &str| {
            if uri.ends_with(".jpg") {
                return Err(invalid("not audio"));
            }
            Ok(if uri.ends_with("Disc A.flac") {
                ProbedSource {
                    sample_rate: 44_100,
                    total_frames: Some(88_200),
                }
            } else {
                ProbedSource {
                    sample_rate: 48_000,
                    total_frames: Some(144_000),
                }
            })
        };
        let found = import_media_paths(std::slice::from_ref(&folder), &options, &probe)?;
        assert_eq!(found.tracks.len(), 2);
        assert_eq!(found.cue_plans.len(), 2);
        assert_eq!(found.tracks[0].key.uri, display_path(&a)?);
        assert_eq!(found.tracks[1].key.uri, display_path(&b)?);
        assert_eq!(
            found.tracks[0].key.range,
            TrackRange::new(588, Some(88_200))?
        );
        assert_eq!(
            found.tracks[1].key.range,
            TrackRange::new(1_280, Some(144_000))?
        );
        let rows: Vec<_> = found
            .tracks
            .into_iter()
            .enumerate()
            .map(|(index, track)| Entry {
                id: EntryId(index as u64 + 1),
                track: track.into(),
            })
            .collect();
        let preview = preview_cue_reload(&rows, CueCharset::AUTO, &probe)?;
        for (entry, reviewed) in rows.iter().zip(preview.rows()) {
            assert_eq!(reviewed.replacement().track.key, entry.track.key);
            assert_eq!(
                reload_cue_track(&entry.track, &options, &probe)?.track.key,
                entry.track.key
            );
        }

        let other = folder.join("disc a.ape");
        fs::write(&other, b"another possible image a")?;
        assert!(preview.verify_current_inputs().is_err());
        assert!(reload_cue_track(&rows[1].track, &options, &probe).is_err());
        let rejected = import_media_paths(std::slice::from_ref(&folder), &options, &probe)?;
        assert!(rejected.cue_plans.is_empty());
        assert!(rejected
            .warnings
            .iter()
            .any(|warning| warning.contains("ambiguous local CUE FILE")));
        fs::rename(other, folder.join("unrelated.ape"))?;

        let literal = folder.join("disc a.wav");
        fs::write(&literal, b"exact declaration now exists")?;
        let literal_import = import_media_paths(std::slice::from_ref(&folder), &options, &probe)?;
        assert_eq!(
            literal_import.cue_plans[0].track.key.uri,
            display_path(&literal)?
        );
        assert!(preview_cue_reload(&rows, CueCharset::AUTO, &probe).is_err());
        assert!(reload_cue_track(&rows[0].track, &options, &probe).is_err());

        assert_eq!(fs::read(&sheet)?, data);
        assert_eq!(fs::read(&a)?, b"synthetic file a");
        assert_eq!(fs::read(&b)?, b"synthetic file b");
        Ok(())
    }

    #[test]
    fn single_image_fallback_can_be_reviewed_after_import() -> io::Result<()> {
        use ddb_plugin_api::{Entry, EntryId};

        let dir = tempfile::tempdir()?;
        let base = fs::canonicalize(dir.path())?;
        let sheet = base.join("album.cue");
        let media = base.join("album.flac");
        fs::write(
            &sheet,
            b"FILE obsolete.wav WAVE\nTRACK 01 AUDIO\n INDEX 01 00:00:01\n",
        )?;
        fs::write(&media, b"synthetic audio")?;
        let probe = |_: &str| {
            Ok(ProbedSource {
                sample_rate: 44_100,
                total_frames: Some(44_100),
            })
        };
        let import = import_media_paths(&[media], &ImportOptions::default(), &probe)?;
        let track = import.tracks.into_iter().next().unwrap();
        assert!(track.cue.is_some());
        let row = Entry {
            id: EntryId(9),
            track: track.into(),
        };
        let preview = preview_cue_reload(std::slice::from_ref(&row), CueCharset::AUTO, &probe)?;
        assert_eq!(preview.rows()[0].replacement().track.key, row.track.key);
        Ok(())
    }

    #[test]
    fn image_autopair_does_not_duplicate_raw_source() {
        let disk = tempfile::tempdir().unwrap();
        let audio = disk.path().join("album.flac");
        fs::write(&audio, b"test").unwrap();
        fs::write(disk.path().join("album.cue"), b"FILE missing.wav WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:01:00\n").unwrap();
        let probe = |_: &str| {
            Ok(ProbedSource {
                sample_rate: 44100,
                total_frames: Some(88200),
            })
        };
        let found = import_media_paths(&[audio], &ImportOptions::default(), &probe).unwrap();
        assert_eq!(found.tracks.len(), 2);
        assert_eq!(found.cue_plans.len(), 2);
        assert_eq!(found.tracks[1].key.range.start, 44100);
    }
}
