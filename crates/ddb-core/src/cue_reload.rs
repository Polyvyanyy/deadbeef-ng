//! Read-only previews for an explicitly selected external CUE sheet.
use super::*;
use ddb_plugin_api::{
    CueRef, Encoding, Entry, EntryId, Format as StreamFormat, PlaylistId, TrackKey,
};
use std::{sync::Arc, time::SystemTime};

pub use ddb_cue::CueCharset;

pub(crate) const MAX_RELOAD_ROWS: usize = 4096;
const MAX_RELOAD_SOURCES: usize = 512;

#[derive(Clone)]
pub struct CueReloadPreview {
    pub(crate) sheet_uri: String,
    charset: CueCharset,
    original: Vec<u8>,
    sheet_stamp: CueSourceStamp,
    sources: Vec<(PathBuf, SourceRevision)>,
    local_files: LocalCueFiles,
    pub(crate) rows: Vec<CueReloadRow>,
    cross_file_pairs: BTreeMap<(u32, u32), cross_file_cue::CrossFilePairProof>,
}

#[path = "cross_file_cue.rs"]
mod cross_file_cue;
pub use cross_file_cue::CrossFileCuePrelude;

// A cheap observation, not a content hash or a file lock: a CUE can describe
// several large images, and a preview must not cache or reread their audio.
#[derive(Clone, PartialEq, Eq)]
struct SourceRevision {
    uri: String,
    stamp: CueSourceStamp,
}

/// Capture this observation from the same open regular descriptor handed to
/// the PCM analyzer, not from a separate path lookup. Not a content fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CueSourceStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl CueSourceStamp {
    pub fn from_open_metadata(metadata: &fs::Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        if !metadata.is_file() {
            return Err(invalid("CUE FILE is not a regular local media file"));
        }
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        })
    }
}

impl SourceRevision {
    fn read(candidate: &Path) -> io::Result<Self> {
        let path = fs::canonicalize(candidate)?;
        Ok(Self {
            uri: display_path(&path)?,
            stamp: CueSourceStamp::from_open_metadata(&fs::metadata(&path)?)?,
        })
    }
}

#[derive(Clone, Debug)]
pub struct CueReloadRow {
    pub(crate) entry: EntryId,
    pub(crate) before: Arc<Track>,
    pub(crate) after: CueTrack,
}

impl CueReloadRow {
    pub fn entry(&self) -> EntryId {
        self.entry
    }

    pub fn before(&self) -> &Track {
        &self.before
    }

    pub fn replacement(&self) -> &CueTrack {
        &self.after
    }
}

impl CueReloadPreview {
    pub fn sheet_uri(&self) -> &str {
        &self.sheet_uri
    }

    pub fn charset(&self) -> CueCharset {
        self.charset
    }

    pub fn rows(&self) -> &[CueReloadRow] {
        &self.rows
    }

    /// Recheck the exact sheet and resolved source revisions without mutation.
    /// This is an observation, not a file lock or a compare-and-swap.
    pub fn verify_current_inputs(&self) -> io::Result<()> {
        self.verify_inputs(false)
    }

    pub(crate) fn verify_measured_inputs(&self) -> io::Result<()> {
        self.verify_inputs(true)
    }

    fn verify_inputs(&self, require_sheet_stamp: bool) -> io::Result<()> {
        let path = Path::new(&self.sheet_uri);
        if fs::canonicalize(path)? != path {
            return Err(invalid("CUE changed after preview; reload it again"));
        }
        let (bytes, stamp) = read_sheet(&self.sheet_uri)?;
        if bytes != self.original || (require_sheet_stamp && stamp != self.sheet_stamp) {
            return Err(invalid("CUE changed after preview; reload it again"));
        }
        self.local_files.verify()?;
        verify_sources(&self.sources)
    }
}

fn verify_sources(sources: &[(PathBuf, SourceRevision)]) -> io::Result<()> {
    for (candidate, expected) in sources {
        if &SourceRevision::read(candidate)? != expected {
            return Err(invalid("CUE source changed after preview; reload it again"));
        }
    }
    Ok(())
}

fn read_sheet(uri: &str) -> io::Result<(Vec<u8>, CueSourceStamp)> {
    let (media, metadata) = ddb_vfs::open_local_with_metadata(uri)?;
    let stamp = CueSourceStamp::from_open_metadata(&metadata)?;
    let mut bytes = Vec::new();
    media.take(CUE_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > CUE_LIMIT {
        return Err(invalid("CUE sheet exceeds size limit"));
    }
    Ok((bytes, stamp))
}

/// Exact occurrence selection for scanning one complete external CUE album.
/// Reading, scanning and matching this selection never grants write permission.
pub struct CueAlbumSelection {
    sheet_uri: String,
    entries: Vec<Entry>,
}

impl CueAlbumSelection {
    pub(crate) fn new(entries: Vec<Entry>) -> io::Result<Self> {
        let origin = entries
            .first()
            .and_then(|entry| entry.track.cue.as_ref())
            .filter(|origin| !origin.embedded)
            .ok_or_else(|| invalid("select tracks from one external local CUE sheet"))?;
        let path = local_path(&origin.sheet_uri)?;
        if !path.is_absolute() || !cue_file(&path) {
            return Err(invalid("album scan needs an absolute local .cue origin"));
        }
        let mut tracks = BTreeSet::new();
        if entries.iter().any(|entry| {
            !entry.track.cue.as_ref().is_some_and(|cue| {
                !cue.embedded && cue.sheet_uri == origin.sheet_uri && tracks.insert(cue.number)
            })
        }) {
            return Err(invalid(
                "select exactly one occurrence of each track from one CUE sheet",
            ));
        }
        Ok(Self {
            sheet_uri: origin.sheet_uri.clone(),
            entries,
        })
    }

    pub fn sheet_uri(&self) -> &str {
        &self.sheet_uri
    }

    /// Exact selected entries in the caller's order, independent of adjacency.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Verify the entire sheet and the selected ranges before scanning.
    /// This reads the external sheet and probes media; call off the UI thread.
    pub fn preview(
        &self,
        charset: CueCharset,
        probe: &ProbeSource<'_>,
    ) -> io::Result<CueReloadPreview> {
        preview_cue_reload_scope(&self.entries, charset, probe, true)
    }

    /// Match the whole, unfiltered scanner group before lifting album gains.
    /// Order does not matter. This checks membership, not scan completion,
    /// audio provenance or measurement values; check those independently.
    pub fn verify_measured_members<'a>(
        &self,
        members: impl IntoIterator<Item = (EntryId, &'a TrackKey)>,
    ) -> io::Result<()> {
        let mut expected: BTreeMap<_, _> = self
            .entries
            .iter()
            .map(|row| (row.id, &row.track.key))
            .collect();
        for (id, key) in members {
            if expected.remove(&id) != Some(key) {
                return Err(invalid(
                    "measured CUE album includes an unexpected or repeated row",
                ));
            }
        }
        if !expected.is_empty() {
            return Err(invalid("measured CUE album is missing selected rows"));
        }
        Ok(())
    }
}

/// Re-read one exact local sidecar from selected existing occurrences. This
/// does not change a playlist, save settings, or write to any media. A changed
/// FILE mapping must be re-imported, never silently paired with a new image.
pub fn preview_cue_reload(
    entries: &[Entry],
    charset: CueCharset,
    probe: &ProbeSource<'_>,
) -> io::Result<CueReloadPreview> {
    preview_cue_reload_scope(entries, charset, probe, false)
}

fn preview_cue_reload_scope(
    entries: &[Entry],
    charset: CueCharset,
    probe: &ProbeSource<'_>,
    complete_album: bool,
) -> io::Result<CueReloadPreview> {
    let origin = entries
        .first()
        .and_then(|entry| entry.track.cue.as_ref())
        .filter(|origin| !origin.embedded)
        .ok_or_else(|| invalid("select tracks from one external local CUE sheet"))?;
    let path = local_path(&origin.sheet_uri)?;
    if !path.is_absolute() || !cue_file(&path) {
        return Err(invalid("CUE reload needs an absolute local .cue origin"));
    }
    let path = fs::canonicalize(path)?;
    let sheet_uri = display_path(&path)?;
    if sheet_uri != origin.sheet_uri {
        return Err(invalid("CUE origin no longer points to the same sheet"));
    }

    let mut ids = BTreeSet::new();
    if entries.len() > MAX_RELOAD_ROWS
        || entries.iter().any(|entry| {
            !ids.insert(entry.id)
                || !entry
                    .track
                    .cue
                    .as_ref()
                    .is_some_and(|origin| !origin.embedded && origin.sheet_uri == sheet_uri)
        })
    {
        return Err(invalid("reload requires distinct rows from one CUE sheet"));
    }

    let options = ImportOptions::default();
    let mut importer = Importer::new(&options, probe);
    let (original, sheet_stamp) = read_sheet(&sheet_uri)?;
    let sheet = ddb_cue::parse(&original, charset.label())?;
    let indexed: BTreeMap<_, _> = sheet
        .entries
        .iter()
        .filter(|entry| entry.kind == "AUDIO")
        .map(|entry| (entry.number, entry))
        .collect();
    if complete_album && entries.len() != indexed.len() {
        return Err(invalid(
            "select every AUDIO track from this CUE sheet to scan an album",
        ));
    }
    let files: BTreeSet<_> = sheet.file_names().collect();
    if files.len() > MAX_RELOAD_SOURCES {
        return Err(invalid("too many CUE sources in a reload"));
    }
    let single_hint = entries
        .first()
        .and_then(|entry| local_path(&entry.track.key.uri).ok());
    let local_files = LocalCueFiles::read(&path, files, single_hint.as_deref(), true)?;
    let paths: BTreeMap<_, _> = local_files
        .paths
        .iter()
        .map(|(name, candidate)| {
            Ok((
                name.clone(),
                (candidate.clone(), SourceRevision::read(candidate)?),
            ))
        })
        .collect::<io::Result<_>>()?;

    let mut selected = BTreeSet::new();
    for entry in entries {
        let cue = entry
            .track
            .cue
            .as_ref()
            .ok_or_else(|| invalid("CUE reference missing"))?;
        let number = cue.number;
        let source = indexed
            .get(&number)
            .and_then(|entry| entry.indices.get(&1))
            .and_then(|index| paths.get(&index.file))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "CUE track no longer exists"))?;
        // Check each selected row before probing any source or reading tags.
        if entry.track.key.uri != source.1.uri || entry.track.key.stream.is_some() {
            return Err(invalid(
                "CUE track refers to a different source; re-import the sheet",
            ));
        }
        selected.insert(number);
    }

    let sources = paths
        .iter()
        .map(|(file, (_, source))| Ok((file.clone(), importer.source(&source.uri)?)))
        .collect::<io::Result<_>>()?;
    let all_tracks = sheet.resolve(&sheet_uri, &sources)?;
    if complete_album {
        let resolved: BTreeMap<_, _> = all_tracks
            .iter()
            .filter_map(|row| Some((row.track.cue.as_ref()?.number, &row.track)))
            .collect();
        #[cfg(unix)]
        let revisions: BTreeMap<_, _> = paths
            .values()
            .map(|(_, source)| (source.uri.as_str(), source))
            .collect();
        let mut ranges = BTreeSet::new();
        for row in entries {
            let number = row
                .track
                .cue
                .as_ref()
                .ok_or_else(|| invalid("CUE reference missing"))?
                .number;
            let after = resolved
                .get(&number)
                .ok_or_else(|| invalid("selected CUE track has no resolved audio range"))?;
            let range = after.key.range;
            let end = range
                .end
                .filter(|end| *end > range.start)
                .ok_or_else(|| invalid("CUE album requires finite nonempty track ranges"))?;
            if row.track.key != after.key || row.track.sample_rate != after.sample_rate {
                return Err(invalid(
                    "CUE audio geometry changed; reload the tracks before scanning",
                ));
            }
            #[cfg(unix)]
            {
                let source = revisions
                    .get(after.key.uri.as_str())
                    .ok_or_else(|| invalid("missing resolved CUE source"))?;
                let (device, inode, _, _) = source.stamp.identity;
                if !ranges.insert((device, inode, range.start, end)) {
                    return Err(invalid("CUE album repeats the same physical source range"));
                }
            }
            #[cfg(not(unix))]
            if !ranges.insert((after.key.uri.as_str(), range.start, end)) {
                return Err(invalid("CUE album repeats the same source range"));
            }
        }
    }
    let cross_file_pairs = cross_file_cue::validated_pairs(&sheet, &paths, &all_tracks, &selected);
    let mut tracks: Vec<_> = all_tracks
        .into_iter()
        .filter(|cue| {
            cue.track
                .cue
                .as_ref()
                .is_some_and(|origin| selected.contains(&origin.number))
        })
        .collect();
    importer.enrich_cue(&mut tracks);
    let resolved: BTreeMap<_, _> = tracks
        .into_iter()
        .filter_map(|track| Some((track.track.cue.as_ref()?.number, track)))
        .collect();

    let rows = entries
        .iter()
        .map(|entry| {
            let cue = entry
                .track
                .cue
                .as_ref()
                .ok_or_else(|| invalid("CUE reference missing"))?;
            let after = resolved
                .get(&cue.number)
                .ok_or_else(|| invalid("CUE track missing from results"))?;
            if after.track.cue.as_ref() != Some(cue) {
                return Err(invalid("CUE identity changed"));
            }
            Ok(CueReloadRow {
                entry: entry.id,
                before: entry.track.clone(),
                after: after.clone(),
            })
        })
        .collect::<io::Result<_>>()?;
    let preview = CueReloadPreview {
        sheet_uri,
        charset,
        original,
        sheet_stamp,
        sources: paths.into_values().collect(),
        local_files,
        rows,
        cross_file_pairs,
    };
    // Probing and reading tags may open their own descriptors. Reject any
    // input change observed across this operation or later at apply time.
    preview.verify_measured_inputs()?;
    Ok(preview)
}

/// Album measurement associated with one explicit scanner group.
#[derive(Clone, Debug, PartialEq)]
pub struct MeasuredCueAlbum {
    pub group: String,
    pub gain: Gain,
}

/// A successful finite PCM measurement of one selected CUE occurrence.
/// The resolved end and format come from the scanner; silence with no measured
/// gain does not create this record. The source stamp comes from the decoder's
/// input descriptor.
#[derive(Clone, Debug)]
pub struct MeasuredCueReplayGain {
    pub entry: EntryId,
    pub key: TrackKey,
    pub end: u64,
    pub format: StreamFormat,
    pub source: CueSourceStamp,
    pub gain: Gain,
    pub album: Option<MeasuredCueAlbum>,
}

/// Review of exact measured values for one external CUE sheet. Drop to
/// cancel; only the explicit, consuming Player commit can write these bytes.
pub struct MeasuredCueReplayGainProposal {
    plan: CueReplayGainPlan,
    #[cfg(target_os = "linux")]
    selected: Vec<(PlaylistId, Entry)>,
    #[cfg(target_os = "linux")]
    sources: Vec<(PathBuf, SourceRevision)>,
    #[cfg(target_os = "linux")]
    local_files: LocalCueFiles,
    #[cfg(target_os = "linux")]
    sidecar: ddb_vfs::GuardedLocalFile,
}

impl MeasuredCueReplayGainProposal {
    pub fn sheet_uri(&self) -> &str {
        self.plan.sheet_uri()
    }

    pub fn original_bytes(&self) -> &[u8] {
        self.plan.original_bytes()
    }

    pub fn proposed_bytes(&self) -> &[u8] {
        self.plan.proposed_bytes()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn selected(&self) -> &[(PlaylistId, Entry)] {
        &self.selected
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn write_checked<T>(
        &self,
        authorize_rows: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<CueReplayGainCommit> {
        if self
            .sidecar
            .replace_if_unchanged_checked(self.proposed_bytes(), || {
                self.local_files.verify()?;
                verify_sources(&self.sources)?;
                authorize_rows()
            })?
        {
            Ok(CueReplayGainCommit::Written)
        } else {
            Ok(CueReplayGainCommit::Unchanged)
        }
    }
}

impl CueReloadPreview {
    pub(crate) fn bind_measured_replaygain(
        &self,
        plan: CueReplayGainPlan,
        selected: Vec<(PlaylistId, Entry)>,
    ) -> io::Result<MeasuredCueReplayGainProposal> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;

            let sidecar = ddb_vfs::GuardedLocalFile::read(Path::new(&self.sheet_uri), CUE_LIMIT)?;
            let opened = sidecar.open_metadata()?;
            if sidecar.bytes() != self.original
                || CueSourceStamp::from_open_metadata(&opened)? != self.sheet_stamp
            {
                return Err(invalid("CUE changed after preview; reload it again"));
            }
            if opened.nlink() != 1 {
                return Err(invalid(
                    "measured ReplayGain needs an unshared external CUE file",
                ));
            }
            if plan.proposed.len() as u64 > CUE_LIMIT {
                return Err(invalid("ReplayGain update exceeds the CUE size limit"));
            }
            self.local_files.verify()?;
            verify_sources(&self.sources)?;
            Ok(MeasuredCueReplayGainProposal {
                plan,
                selected,
                sources: self.sources.clone(),
                local_files: self.local_files.clone(),
                sidecar,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = selected;
            self.verify_measured_inputs()?;
            Ok(MeasuredCueReplayGainProposal { plan })
        }
    }

    pub(crate) fn propose_measured_replaygain(
        &self,
        measured: &[MeasuredCueReplayGain],
        include_album: bool,
    ) -> io::Result<CueReplayGainPlan> {
        if measured.is_empty() || measured.len() > self.rows.len() {
            return Err(invalid("choose measured tracks from this CUE preview"));
        }
        let rows: BTreeMap<_, _> = self.rows.iter().map(|row| (row.entry, row)).collect();
        let sources: BTreeMap<_, _> = self
            .sources
            .iter()
            .map(|(_, source)| (source.uri.as_str(), &source.stamp))
            .collect();
        let mut selected = Vec::with_capacity(measured.len());
        let mut gains = BTreeMap::new();
        #[cfg(unix)]
        let mut programs = BTreeSet::new();
        for result in measured {
            let row = rows
                .get(&result.entry)
                .ok_or_else(|| invalid("measurement was not selected in this CUE preview"))?;
            let replacement = &row.after.track;
            result.format.validate()?;
            if result.key != row.before.key
                || result.key != replacement.key
                || result.key.range.end != Some(result.end)
                || result.key.range.start >= result.end
                || replacement.sample_rate != Some(result.format.rate)
                || result.format.encoding == Encoding::DsdMsb
                || sources.get(result.key.uri.as_str()).copied() != Some(&result.source)
            {
                return Err(invalid(
                    "measured CUE range, format or opened source no longer matches",
                ));
            }
            let cue = replacement
                .cue
                .as_ref()
                .ok_or_else(|| invalid("missing resolved CUE identity"))?;
            if gains.insert(cue.number, result.gain).is_some() {
                return Err(invalid(
                    "select one occurrence per CUE track to propose gains",
                ));
            }
            #[cfg(unix)]
            {
                let (dev, inode, _, _) = result.source.identity;
                if !programs.insert((dev, inode, result.key.range.start, result.end)) {
                    return Err(invalid(
                        "multiple measured CUE tracks name the same source range",
                    ));
                }
            }
            selected.push(cue.clone());
        }

        let album = if include_album {
            // Album REMs are sheet-wide. Don't promote a partial scan, two
            // groups, or repeated playlist copies into an album-wide edit.
            let result = measured[0]
                .album
                .as_ref()
                .filter(|album| !album.group.trim().is_empty() && album.group.len() <= 256)
                .ok_or_else(|| invalid("select a completed explicit album measurement"))?;
            let sheet = ddb_cue::parse(&self.original, self.charset.label())?;
            if measured
                .iter()
                .any(|row| row.album.as_ref() != Some(result))
                || sheet
                    .entries
                    .iter()
                    .filter(|entry| entry.kind == "AUDIO")
                    .any(|entry| !gains.contains_key(&entry.number))
            {
                return Err(invalid(
                    "album gain requires every CUE track in one measured group",
                ));
            }
            Some(result.gain)
        } else {
            None
        };
        plan_cue_replaygain(&selected, &self.original, self.charset, album, &gains)
    }
}

/// A write proposal, not a permission to write. Keep the exact original
/// bytes available for the caller's stale-file check.
#[derive(Clone)]
pub struct CueReplayGainPlan {
    sheet_uri: String,
    original: Vec<u8>,
    proposed: Vec<u8>,
    #[cfg(target_os = "linux")]
    checked_file: Option<Arc<ddb_vfs::GuardedLocalFile>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CueReplayGainCommit {
    Unchanged,
    Written,
}

impl CueReplayGainPlan {
    pub fn sheet_uri(&self) -> &str {
        &self.sheet_uri
    }

    pub fn original_bytes(&self) -> &[u8] {
        &self.original
    }

    pub fn proposed_bytes(&self) -> &[u8] {
        &self.proposed
    }

    /// Commit only a plan read by `prepare_cue_replaygain`, and only after
    /// explicit approval of these proposed bytes. Call off the UI/audio threads.
    ///
    /// Reject stale bytes and inode/path changes detected at verification.
    /// Replacement is an atomic rename, not an atomic compare-and-swap.
    pub fn commit(&self) -> io::Result<CueReplayGainCommit> {
        #[cfg(target_os = "linux")]
        {
            let file = self.checked_file.as_ref().ok_or_else(|| {
                invalid("prepare the ReplayGain plan from the actual CUE file first")
            })?;
            if file.replace_if_unchanged(&self.proposed)? {
                Ok(CueReplayGainCommit::Written)
            } else {
                Ok(CueReplayGainCommit::Unchanged)
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "guarded CUE writes require Linux",
            ))
        }
    }
}

/// Read the exact selected local CUE sidecar and build a guarded proposal.
/// This opens no audio sources and does not modify the sidecar.
pub fn prepare_cue_replaygain(
    selected: &[CueRef],
    charset: CueCharset,
    album: Option<Gain>,
    gains: &BTreeMap<u32, Gain>,
) -> io::Result<CueReplayGainPlan> {
    #[cfg(target_os = "linux")]
    {
        let (_, path, _) = replaygain_target(selected)?;
        let checked = Arc::new(ddb_vfs::GuardedLocalFile::read(&path, CUE_LIMIT)?);
        let mut plan = plan_cue_replaygain(selected, checked.bytes(), charset, album, gains)?;
        plan.checked_file = Some(checked);
        Ok(plan)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (selected, charset, album, gains);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "guarded CUE writes require Linux",
        ))
    }
}

/// Propose only the explicitly named gains for rows from one exact local
/// sheet. Source bytes are supplied by the caller; this performs no file I/O.
pub fn plan_cue_replaygain(
    selected: &[CueRef],
    original: &[u8],
    charset: CueCharset,
    album: Option<Gain>,
    gains: &BTreeMap<u32, Gain>,
) -> io::Result<CueReplayGainPlan> {
    let (origin, _, numbers) = replaygain_target(selected)?;
    let sheet = ddb_cue::parse(original, charset.label())?;
    let audio: BTreeSet<_> = sheet
        .entries
        .iter()
        .filter(|track| track.kind == "AUDIO" && track.indices.contains_key(&1))
        .map(|track| track.number)
        .collect();
    if !numbers.is_subset(&audio) || gains.keys().any(|number| !numbers.contains(number)) {
        return Err(invalid(
            "ReplayGain target is not a selected CUE audio track",
        ));
    }
    let proposed = ddb_cue::plan_replaygain(original, charset, album, gains)?;
    Ok(CueReplayGainPlan {
        sheet_uri: origin.sheet_uri.clone(),
        original: original.to_vec(),
        proposed,
        #[cfg(target_os = "linux")]
        checked_file: None,
    })
}

fn replaygain_target(selected: &[CueRef]) -> io::Result<(&CueRef, PathBuf, BTreeSet<u32>)> {
    let origin = selected
        .first()
        .filter(|origin| !origin.embedded)
        .ok_or_else(|| invalid("select one external local CUE sheet"))?;
    let file_url_has_suffix = origin
        .sheet_uri
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
        && origin.sheet_uri.contains(['?', '#']);
    if file_url_has_suffix {
        return Err(invalid("CUE origin must not have a URL query or fragment"));
    }
    let path = local_path(&origin.sheet_uri)?;
    if !path.is_absolute() || !cue_file(&path) || selected.len() > MAX_RELOAD_ROWS {
        return Err(invalid(
            "ReplayGain plan requires a bounded local .cue selection",
        ));
    }
    let mut numbers = BTreeSet::new();
    for reference in selected {
        if reference.embedded || reference.sheet_uri != origin.sheet_uri {
            return Err(invalid(
                "ReplayGain targets must come from the same CUE sheet",
            ));
        }
        numbers.insert(reference.number);
    }
    Ok((origin, path, numbers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, Control, PlaybackStatus, Player};
    use ddb_cue::Segment;
    use ddb_plugin_api::TrackRange;

    const HEAD: &[u8] = b"FILE album.flac WAVE\r\nTRACK 01 AUDIO\r\n  TITLE \"";
    const TAIL: &[u8] = b"\"\r\n INDEX 01 00:00:00\r\nTRACK 02 AUDIO\r\n TITLE \"Other\"\r\n PREGAP 00:00:02\r\n INDEX 00 00:00:74\r\n INDEX 01 00:01:01\r\n";

    fn probe(_: &str) -> io::Result<ProbedSource> {
        Ok(ProbedSource {
            sample_rate: 44_100,
            total_frames: Some(132_300),
        })
    }

    fn sheet(title: &[u8]) -> Vec<u8> {
        [HEAD, title, TAIL].concat()
    }

    fn fixture(path: &Path) -> io::Result<(PathBuf, Player, ddb_plugin_api::PlaylistId)> {
        let sidecar = path.join("album.cue");
        fs::write(path.join("album.flac"), b"synthetic media for the probe")?;
        fs::write(&sidecar, sheet(b"Old title"))?;
        let imported = import_media_paths(
            std::slice::from_ref(&sidecar),
            &ImportOptions::default(),
            &probe,
        )?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: imported.tracks,
        })?;
        Ok((sidecar, player, tab))
    }

    #[test]
    fn cue_album_selection_checks_full_sheet_and_unfiltered_scanner_members() -> io::Result<()> {
        const SHEET: &[u8] = b"FILE \"a.wav\" WAVE\r\nTRACK 01 AUDIO\r\n TITLE \"\xd2\xe8\xf5\xee\"\r\n INDEX 01 00:00:00\r\nTRACK 02 AUDIO\r\n INDEX 01 00:00:50\r\nFILE \"b.wav\" WAVE\r\nTRACK 03 AUDIO\r\n INDEX 01 00:00:02\r\nTRACK 04 MODE1/2352\r\n INDEX 01 00:01:00\r\n";
        let scratch = tempfile::tempdir()?;
        let path = fs::canonicalize(scratch.path())?;
        let sheet = path.join("album.cue");
        let other_sheet = path.join("other.cue");
        for source in ["a.wav", "b.wav"] {
            fs::write(
                path.join(source),
                b"synthetic input; decoder probed by fixture",
            )?;
        }
        fs::write(&sheet, SHEET)?;
        fs::write(&other_sheet, SHEET)?;
        let charset = CueCharset::named("cp1251")?;
        let mut options = ImportOptions::default();
        for path in [&sheet, &other_sheet] {
            options.encodings.insert(path.clone(), "cp1251".into());
        }
        let probe = |_: &str| {
            Ok(ProbedSource {
                sample_rate: 48_000,
                total_frames: Some(144_000),
            })
        };
        let import = |file: &PathBuf| {
            import_media_paths(std::slice::from_ref(file), &options, &probe).map(|v| v.tracks)
        };
        let album = import(&sheet)?;
        let foreign = import(&other_sheet)?;
        assert_eq!(album.len(), 3);
        assert_eq!(foreign.len(), 3);
        let player = crate::Player::new();
        let tab = player.snapshot().active.unwrap();
        let copy_tab = player.create_tab("Another copy")?;
        let mut embedded = album[1].clone();
        embedded.cue.as_mut().unwrap().embedded = true;
        let raw = ddb_playlist::uri_track(sheet.to_str().unwrap());
        player.apply(crate::Command::Insert {
            tab,
            at: None,
            tracks: vec![
                album[0].clone(),
                foreign[1].clone(),
                album[1].clone(),
                album[2].clone(),
                album[1].clone(),
                embedded,
                raw,
            ],
        })?;
        player.apply(crate::Command::Insert {
            tab: copy_tab,
            at: None,
            tracks: album,
        })?;
        let current = player.snapshot();
        let view = current.tabs.iter().find(|view| view.id == tab).unwrap();
        let row = |at: usize| {
            let row = &view.entries[at];
            (row.id, row.track.key.clone())
        };
        let choose = |items: &[(EntryId, TrackKey)]| {
            player.prepare_cue_album_selection(tab, view.revision, items)
        };
        let exact = [row(3), row(0), row(2)];
        let receipt = choose(&exact)?;
        assert_eq!(receipt.sheet_uri(), sheet.to_str().unwrap());
        assert_eq!(
            receipt
                .entries()
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            exact.iter().map(|row| row.0).collect::<Vec<_>>()
        );
        let review = receipt.preview(charset, &probe)?;
        let range = |index: usize| review.rows()[index].replacement().track.key.range;
        assert_eq!(range(1), ddb_plugin_api::TrackRange::new(0, Some(32_000))?);
        assert_eq!(
            range(2),
            ddb_plugin_api::TrackRange::new(32_000, Some(144_000))?
        );
        assert_eq!(
            range(0),
            ddb_plugin_api::TrackRange::new(1_280, Some(48_000))?
        );
        assert_eq!(view.entries[0].track.key.uri, view.entries[2].track.key.uri);
        assert_ne!(view.entries[2].track.key.uri, view.entries[3].track.key.uri);
        assert_eq!(review.rows()[1].replacement().track.tags["title"], ["Тихо"]);

        // Missing AUDIO must fail before any media probe, but ordinary
        // single-track preview still works.
        let prefix = choose(&[row(0), row(2)])?;
        let no_probe = |_: &str| panic!("partial album reached the media probe");
        assert!(prefix.preview(charset, &no_probe).is_err());
        assert!(preview_cue_reload(&view.entries[..1], charset, &probe).is_ok());
        for wrong in [
            vec![row(0), row(1), row(3)], // same display metadata, different sheet
            vec![row(0), row(2), row(4)], // duplicate occurrence of Track 02
            vec![row(0), row(2), row(2)], // repeated ID
            vec![row(0), row(5), row(3)], // embedded
            vec![row(0), row(6), row(3)], // raw audio
            vec![row(0), (row(2).0, row(3).1), row(3)], // correct ID, wrong key
        ] {
            assert!(choose(&wrong).is_err());
        }
        let copied = &current
            .tabs
            .iter()
            .find(|view| view.id == copy_tab)
            .unwrap()
            .entries[1];
        assert!(choose(&[row(0), (copied.id, copied.track.key.clone()), row(3)]).is_err());

        let compare = |group: &[(EntryId, TrackKey)]| {
            receipt.verify_measured_members(group.iter().map(|(id, key)| (*id, key)))
        };
        compare(&[row(0), row(2), row(3)])?; // order independent
        assert!(compare(&[row(0), row(2)]).is_err());
        assert!(compare(&[row(0), row(2), row(3), row(1)]).is_err());
        assert!(compare(&[row(0), row(2), row(3), row(0)]).is_err());
        assert!(compare(&[row(0), (copied.id, copied.track.key.clone()), row(3)]).is_err());
        assert!(compare(&[row(0), (row(2).0, row(3).1), row(3)]).is_err());
        let changed_probe = |_: &str| {
            Ok(ProbedSource {
                sample_rate: 96_000,
                total_frames: Some(288_000),
            })
        };
        assert!(receipt.preview(charset, &changed_probe).is_err());
        assert_eq!(fs::read(sheet)?, SHEET);
        assert_eq!(current, player.snapshot());
        player.rename_tab(tab, "Changed revision".into())?;
        assert!(choose(&exact).is_err());
        Ok(())
    }

    #[test]
    fn relative_native_playlist_reopens_the_same_local_cue_for_checked_reload() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fixtures = dir.path().join("fixtures");
        let exports = dir.path().join("exports");
        fs::create_dir(&fixtures)?;
        fs::create_dir(&exports)?;
        let (cue, source, original_tab) = fixture(&fixtures)?;
        let saved = exports.join("portable.json");
        source.save_playlist(original_tab, Some(&saved), true, false)?;
        let bytes = fs::read(&saved)?;
        let raw: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(raw["tracks"][0]["uri"], "../fixtures/album.flac");
        assert_eq!(
            raw["tracks"][0]["cue"]["sheet_uri"],
            "../fixtures/album.cue"
        );

        let reopened = Player::new();
        let tab = reopened.open_playlist(&saved)?;
        let before = reopened.snapshot();
        let original = before.tabs[0].entries.clone();
        let exact = preview_cue_reload(&original, CueCharset::AUTO, &probe)?;
        assert_eq!(exact.sheet_uri(), cue.to_str().unwrap());
        assert_eq!(
            exact.rows()[0].before().key.uri,
            fixtures.join("album.flac").to_str().unwrap()
        );
        assert_eq!(reopened.apply_cue_reload(&exact)?, 0);

        reopened.apply(Command::Select {
            tab,
            entries: vec![original[0].id],
        })?;
        fs::write(&cue, sheet(b"Title after reload"))?;
        let edited = preview_cue_reload(&original[..1], CueCharset::AUTO, &probe)?;
        assert_eq!(reopened.apply_cue_reload(&edited)?, 1);
        let after = reopened.snapshot();
        assert_eq!(after.tabs[0].entries[0].id, original[0].id);
        assert_eq!(after.tabs[0].entries[0].track.key, original[0].track.key);
        assert_eq!(
            after.tabs[0].entries[0].track.tags["title"],
            ["Title after reload"]
        );
        assert_eq!(after.tabs[0].entries[1], original[1]);
        assert_eq!(after.tabs[0].selected.as_ref(), &[original[0].id]);
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(fs::read(&saved)?, bytes);
        assert_eq!(
            fs::read(fixtures.join("album.flac"))?,
            b"synthetic media for the probe"
        );
        Ok(())
    }

    #[test]
    fn decodes_selected_windows_1251_and_gbk_and_bom_without_losing_exact_gaps() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (file, player, _) = fixture(dir.path())?;
        let snapshot = player.snapshot();
        let rows = &snapshot.tabs[0].entries;
        for (encoding, fixture, title) in [
            (
                CueCharset::named("cp1251")?,
                sheet(&[0xd2, 0xe8, 0xf5, 0xee]),
                "Тихо",
            ),
            (
                CueCharset::named("gb2312")?,
                sheet(&[0xd6, 0xd0, 0xce, 0xc4]),
                "中文",
            ),
            (
                CueCharset::AUTO,
                [&[0xef, 0xbb, 0xbf][..], &sheet("Ночь".as_bytes())].concat(),
                "Ночь",
            ),
        ] {
            fs::write(&file, &fixture)?;
            let preview = preview_cue_reload(rows, encoding, &probe)?;
            assert_eq!(preview.sheet_uri(), file.to_str().unwrap());
            assert_eq!(preview.charset(), encoding);
            assert_eq!(preview.rows()[0].entry(), rows[0].id);
            assert_eq!(preview.rows()[0].replacement().track.tags["title"], [title]);
            assert_eq!(
                preview.rows()[0].replacement().track.key.range,
                TrackRange::new(0, Some(43_512))?
            );
            let second = preview.rows()[1].replacement();
            assert_eq!(
                second.track.key.range,
                TrackRange::new(44_688, Some(132_300))?
            );
            assert_eq!(second.pregap_frames, 1_176);
            assert_eq!(
                second.index00.as_ref().unwrap().range,
                TrackRange::new(43_512, Some(44_688))?
            );
            assert_eq!(
                second.segments(true).first(),
                Some(&Segment::Silence(1_176))
            );
            assert!(
                matches!(second.segments(false).first(), Some(Segment::Source(key)) if *key == second.track.key)
            );
            assert_eq!(fs::read(&file)?, fixture);
            assert_eq!(player.snapshot(), snapshot);
        }
        assert!(preview_cue_reload(rows, CueCharset::named("windows-1251")?, &probe).is_err());
        assert!(CueCharset::named("replacement").is_err());
        Ok(())
    }

    #[test]
    fn preserves_id_selection_queue_and_live_playback_with_atomic_sidecar_guard() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (file, player, tab) = fixture(dir.path())?;
        let initial = player.snapshot();
        let ids: Vec<_> = initial.tabs[0].entries.iter().map(|row| row.id).collect();
        player.apply(Command::Select {
            tab,
            entries: vec![ids[0], ids[1]],
        })?;
        player.enqueue(&[ids[1], ids[0]])?;
        player.apply(Command::PlayEntry(ids[0]))?;
        let current = player.snapshot().playhead;
        assert!(player.report_ready(current.epoch, 44_100, Some(43_512), true));
        assert!(player.report_position(current.epoch, 10_000));
        player.apply(Command::Pause)?;
        let live = player.snapshot();

        let altered = String::from_utf8(sheet(b"New title"))
            .unwrap()
            .replace("00:00:74", "00:00:73")
            .replace("00:01:01", "00:01:00");
        fs::write(&file, &altered)?;
        let preview = preview_cue_reload(&live.tabs[0].entries, CueCharset::AUTO, &probe)?;
        assert_eq!(
            preview.rows()[1].replacement().track.key.range.start,
            44_100
        );
        assert_eq!(
            player.apply_cue_reload(&preview).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(player.snapshot(), live);

        player.apply(Command::Stop)?;
        let stopped = player.snapshot();
        fs::write(&file, b"temporary incomplete file")?;
        assert!(player.apply_cue_reload(&preview).is_err());
        assert_eq!(player.snapshot(), stopped);
        fs::write(&file, &altered)?;
        assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
        let background = player.create_tab("Background")?;
        player.apply(Command::Insert {
            tab: background,
            at: None,
            tracks: vec![uri_track("unrelated.flac")],
        })?;
        let background_entry = player.snapshot().tabs[1].entries[0].id;
        player.apply(Command::PlayEntry(background_entry))?;
        let unrelated = player.snapshot();
        assert_eq!(player.apply_cue_reload(&preview)?, 2);
        let reloaded = player.snapshot();
        assert_eq!(reloaded.playhead, unrelated.playhead);
        assert_eq!(reloaded.playing, unrelated.playing);
        assert_eq!(
            reloaded.tabs[0]
                .entries
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(reloaded.tabs[0].selected, stopped.tabs[0].selected);
        assert_eq!(reloaded.queue, stopped.queue);
        assert_eq!(
            reloaded.tabs[0].entries[0].track.tags["title"],
            ["New title"]
        );
        assert_eq!(reloaded.tabs[0].entries[1].track.key.range.start, 44_100);
        assert_eq!(
            reloaded.tabs[0].entries[0].track.cue,
            initial.tabs[0].entries[0].track.cue
        );
        assert!(player.apply_cue_reload(&preview).is_err());
        assert_eq!(player.snapshot(), reloaded);
        assert_eq!(fs::read(&file)?, altered.as_bytes());
        Ok(())
    }

    #[test]
    fn reloads_exact_multifile_occurrences_and_rejects_changed_sheet_or_source() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let dir = fs::canonicalize(scratch.path())?;
        let sidecar = dir.join("set.cue");
        let first_file = dir.join("disc-a.flac");
        let second_file = dir.join("disc-b.flac");
        fs::write(&first_file, b"first synthetic source")?;
        fs::write(&second_file, b"second synthetic source")?;
        let probe = |uri: &str| {
            let (sample_rate, total_frames) = if uri.ends_with("disc-b.flac") {
                (48_000, 144_000)
            } else {
                (44_100, 88_200)
            };
            Ok(ProbedSource {
                sample_rate,
                total_frames: Some(total_frames),
            })
        };
        let make_sheet = |title: &[u8], gap: &str, pregap: &str, start: &str| {
            [
                &b"FILE disc-a.flac WAVE\nTRACK 01 AUDIO\n TITLE \""[..],
                title,
                format!(
                    "\"\n INDEX 01 00:00:00\nTRACK 02 AUDIO\n TITLE \"Second\"\n\
                     PREGAP {pregap}\n INDEX 00 {gap}\nFILE disc-b.flac WAVE\n INDEX 01 {start}\n"
                )
                .as_bytes(),
            ]
            .concat()
        };
        fs::write(
            &sidecar,
            make_sheet(b"First", "00:00:74", "00:00:02", "00:00:01"),
        )?;
        let imported = import_media_paths(
            std::slice::from_ref(&sidecar),
            &ImportOptions::default(),
            &probe,
        )?;
        let player = Player::new();
        let first_tab = player.snapshot().active.unwrap();
        let second_tab = player.create_tab("Other occurrences")?;
        for tab in [first_tab, second_tab] {
            player.apply(Command::Insert {
                tab,
                at: None,
                tracks: imported.tracks.clone(),
            })?;
        }
        player.apply(Command::Insert {
            tab: second_tab,
            at: None,
            tracks: vec![uri_track("unrelated.flac")],
        })?;
        let snapshot = player.snapshot();
        let [one, two] = snapshot.tabs.as_ref() else {
            panic!("expected two tabs");
        };
        let rows = [one.entries[0].clone(), two.entries[1].clone()];
        let unrelated = two.entries[2].id;
        for (tab, row) in [(first_tab, &rows[0]), (second_tab, &rows[1])] {
            player.apply(Command::Select {
                tab,
                entries: vec![row.id],
            })?;
        }
        player.enqueue(&[rows[1].id, one.entries[1].id])?;
        player.apply(Command::PlayEntry(unrelated))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(88_200), true));
        assert!(player.report_position(epoch, 42_000));
        let before = player.snapshot();

        let updated = make_sheet(
            &[0xd2, 0xe8, 0xf5, 0xee],
            "00:00:73",
            "00:00:03",
            "00:00:02",
        );
        fs::write(&sidecar, &updated)?;
        let codec = CueCharset::named("cp1251")?;
        let mut prefs = crate::cue_preferences::CueImportPreferences::default();
        prefs.set_charset(&sidecar, codec)?;
        let preview = preview_cue_reload(&rows, prefs.charset_for(&sidecar), &probe)?;
        assert_eq!(
            preview.rows()[0].replacement().track.tags["title"],
            ["Тихо"]
        );
        let a = preview.rows()[0].replacement();
        let b = preview.rows()[1].replacement();
        assert_eq!(a.track.key.range, TrackRange::new(0, Some(42_924))?);
        assert_eq!(b.track.key.range, TrackRange::new(1_280, Some(144_000))?);
        assert_eq!(b.track.sample_rate, Some(48_000));
        assert_eq!(b.pregap_frames, 1_920);
        assert_eq!(b.index00.as_ref().unwrap().uri, a.track.key.uri);
        assert_eq!(
            b.index00.as_ref().unwrap().range,
            TrackRange::new(42_924, Some(88_200))?
        );

        fs::write(&sidecar, b"updated while preview was open")?;
        assert!(player.apply_cue_reload(&preview).is_err());
        assert_eq!(player.snapshot(), before);
        fs::write(&sidecar, &updated)?;
        let replacement = dir.join("replacement.flac");
        fs::write(&replacement, b"second synthetic source")?;
        fs::rename(replacement, &second_file)?;
        assert!(player.apply_cue_reload(&preview).is_err());
        assert_eq!(player.snapshot(), before);

        let current = preview_cue_reload(&rows, codec, &probe)?;
        assert_eq!(player.apply_cue_reload(&current)?, 2);
        let after = player.snapshot();
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.playing, before.playing);
        assert_eq!(after.active, before.active);
        assert_eq!(after.queue, before.queue);
        for (prior, refreshed) in before.tabs.iter().zip(after.tabs.iter()) {
            assert_eq!(refreshed.selected, prior.selected);
            for (old, now) in prior.entries.iter().zip(refreshed.entries.iter()) {
                assert_eq!(old.id, now.id);
                if let Some(exact) = current.rows().iter().find(|row| row.entry() == now.id) {
                    assert_eq!(now.track.as_ref(), &exact.replacement().track);
                    assert_eq!(old.track.cue, now.track.cue);
                } else {
                    assert!(Arc::ptr_eq(&old.track, &now.track));
                }
            }
        }
        assert_eq!(fs::read(&sidecar)?, updated);
        assert_eq!(fs::read(&first_file)?, b"first synthetic source");
        assert_eq!(fs::read(&second_file)?, b"second synthetic source");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn measured_cue_proposal_rejects_retargeted_ranges_sources_and_album_claims() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let sidecar = dir.path().join("set.cue");
        let first = dir.path().join("first.wav");
        let second = dir.path().join("second.wav");
        fs::write(&first, b"First synthetic source")?;
        fs::write(&second, b"Second synthetic source")?;
        let bytes = b"REM UNKNOWN keep\r\nFILE first.wav WAVE\r\nTRACK 01 AUDIO\r\n\
                      TITLE \"\xd2\xe8\xf5\xee\"\r\n INDEX 01 00:00:01\r\nTRACK 02 AUDIO\r\n\
                      PREGAP 00:00:03\r\n INDEX 00 00:01:50\r\nFILE second.wav WAVE\r\n\
                      INDEX 01 00:00:02\r\n";
        fs::write(&sidecar, bytes)?;
        let sidecar = fs::canonicalize(sidecar)?;
        let codec = CueCharset::named("cp1251")?;
        let probe = |uri: &str| {
            Ok(if uri.ends_with("second.wav") {
                ProbedSource {
                    sample_rate: 48_000,
                    total_frames: Some(144_000),
                }
            } else {
                ProbedSource {
                    sample_rate: 44_100,
                    total_frames: Some(88_200),
                }
            })
        };
        let mut options = ImportOptions::default();
        options
            .encodings
            .insert(sidecar.clone(), codec.label().unwrap().into());
        let imported = import_media_paths(std::slice::from_ref(&sidecar), &options, &probe)?;
        let player = Player::new();
        let first_tab = player.snapshot().active.unwrap();
        let second_tab = player.create_tab("Another copy")?;
        for tab in [first_tab, second_tab] {
            player.apply(Command::Insert {
                tab,
                at: None,
                tracks: imported.tracks.clone(),
            })?;
        }
        let current = player.snapshot();
        let rows = [
            current.tabs[0].entries[0].clone(),
            current.tabs[1].entries[1].clone(),
            current.tabs[1].entries[0].clone(),
        ];
        let before = preview_cue_reload(&rows, codec, &probe)?;
        assert_eq!(
            before.rows()[0].replacement().track.key.range,
            TrackRange::new(588, Some(73_500))?
        );
        assert_eq!(
            before.rows()[1].replacement().track.key.range,
            TrackRange::new(1_280, Some(144_000))?
        );
        let a_gain = Gain {
            db: -4.25,
            peak: 0.75,
        };
        let b_gain = Gain {
            db: -2.5,
            peak: 0.80,
        };
        let album = MeasuredCueAlbum {
            group: "explicit-sheet-group".into(),
            gain: Gain {
                db: -3.5,
                peak: 0.8,
            },
        };
        let measure = |entry: &Entry, gain| -> io::Result<MeasuredCueReplayGain> {
            let file = fs::File::open(&entry.track.key.uri)?;
            Ok(MeasuredCueReplayGain {
                entry: entry.id,
                key: entry.track.key.clone(),
                end: entry.track.key.range.end.unwrap(),
                format: StreamFormat {
                    rate: entry.track.sample_rate.unwrap(),
                    channels: 2,
                    channel_mask: 0,
                    encoding: Encoding::F32,
                },
                source: CueSourceStamp::from_open_metadata(&file.metadata()?)?,
                gain,
                album: Some(album.clone()),
            })
        };
        let a = measure(&rows[0], a_gain)?;
        let b = measure(&rows[1], b_gain)?;
        let duplicate = measure(&rows[2], a_gain)?;
        let propose = |measured: &[MeasuredCueReplayGain], album| {
            player.preview_measured_cue_replaygain(&before, measured, album)
        };
        assert!(propose(&[a.clone(), duplicate], false).is_err());
        assert!(propose(std::slice::from_ref(&a), true).is_err());
        let mut wrong = b.clone();
        wrong.album.as_mut().unwrap().group = "different-explicit-group".into();
        assert!(propose(&[a.clone(), wrong], true).is_err());
        let mut wrong = b.clone();
        wrong.source = a.source.clone();
        assert!(propose(&[a.clone(), wrong], false).is_err());
        let mut wrong = b.clone();
        wrong.end -= 1;
        assert!(propose(&[a.clone(), wrong], false).is_err());

        let proposal = propose(&[a.clone(), b.clone()], true)?;
        assert_eq!(proposal.original_bytes(), bytes);
        drop(proposal); // Dropping a review must not write the sidecar.
        let proposal = propose(&[a.clone(), b.clone()], true)?;
        let result = ddb_cue::parse(proposal.proposed_bytes(), codec.label())?;
        assert_eq!(result.album["replaygain_album_gain"], ["-3.50 dB"]);
        assert_eq!(result.album["unknown"], ["keep"]);
        assert_eq!(
            result.entries[0].tags["replaygain_track_gain"],
            ["-4.25 dB"]
        );
        assert_eq!(result.entries[0].tags["title"], ["Тихо"]);
        assert_eq!(
            result.entries[1].tags["replaygain_track_gain"],
            ["-2.50 dB"]
        );
        assert_eq!(fs::read(&sidecar)?, bytes);
        assert_eq!(player.snapshot(), current);

        let changed = bytes
            .windows(8)
            .position(|part| part == b"00:00:02")
            .unwrap();
        let mut retargeted = bytes.to_vec();
        retargeted[changed + 7] = b'4';
        fs::write(&sidecar, retargeted)?;
        // The legacy planner accepts the same number on the changed sheet.
        let cue = rows[1].track.cue.clone().unwrap();
        assert!(
            prepare_cue_replaygain(&[cue], codec, None, &BTreeMap::from([(2, b_gain)])).is_ok()
        );
        assert!(propose(&[a.clone(), b.clone()], true).is_err());
        let shifted = preview_cue_reload(&rows, codec, &probe)?;
        assert!(player
            .preview_measured_cue_replaygain(&shifted, std::slice::from_ref(&b), false)
            .is_err());

        fs::write(&sidecar, bytes)?;
        let same_sheet = preview_cue_reload(&rows, codec, &probe)?;
        let same = dir.path().join("replacement.cue");
        fs::copy(&sidecar, &same)?;
        fs::rename(&same, &sidecar)?;
        assert!(player
            .preview_measured_cue_replaygain(&same_sheet, &[a.clone(), b.clone()], true)
            .is_err());

        let same_sources = preview_cue_reload(&rows, codec, &probe)?;
        let same = dir.path().join("replacement.wav");
        fs::copy(&second, &same)?;
        fs::rename(&same, &second)?;
        assert!(player
            .preview_measured_cue_replaygain(&same_sources, &[a.clone(), b], true)
            .is_err());

        let updated = preview_cue_reload(&rows, codec, &probe)?;
        player.remove_entries(first_tab, &[rows[0].id])?;
        assert!(player
            .preview_measured_cue_replaygain(&updated, &[a], false)
            .is_err());
        assert_eq!(fs::read(&sidecar)?, bytes);
        assert_eq!(fs::read(first)?, b"First synthetic source");
        assert_eq!(fs::read(second)?, b"Second synthetic source");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn measured_cue_commit_consumes_only_the_reviewed_local_sidecar() -> io::Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir()?;
        let (sidecar, player, tab) = fixture(dir.path())?;
        let codec = CueCharset::named("cp1251")?;
        let original = [&b"REM OTHER untouched\r\n"[..], &sheet(b"\xd2\xe8\xf5\xee")].concat();
        fs::write(&sidecar, &original)?;
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o640))?;
        let rows = player.snapshot().tabs[0].entries.to_vec();
        let first = &rows[0];
        let media = &first.track.key.uri;
        let source = fs::File::open(media)?;
        let measured = MeasuredCueReplayGain {
            entry: first.id,
            key: first.track.key.clone(),
            end: first.track.key.range.end.unwrap(),
            format: StreamFormat {
                rate: 44_100,
                channels: 2,
                channel_mask: 0,
                encoding: Encoding::F32,
            },
            source: CueSourceStamp::from_open_metadata(&source.metadata()?)?,
            gain: Gain {
                db: -2.5,
                peak: 0.8,
            },
            album: None,
        };
        let review = || {
            let before = preview_cue_reload(&rows, codec, &probe)?;
            player.preview_measured_cue_replaygain(&before, std::slice::from_ref(&measured), false)
        };
        let inode = || fs::metadata(&sidecar).map(|info| info.ino());

        let old_inode = inode()?;
        drop(review()?);
        assert_eq!(inode()?, old_inode);
        assert_eq!(fs::read(&sidecar)?, original);

        let hard_link = dir.path().join("not-the-destination.cue");
        fs::hard_link(&sidecar, &hard_link)?;
        assert!(review().is_err());
        assert_eq!(fs::read(&hard_link)?, original);
        fs::remove_file(hard_link)?;

        let receipt = review()?;
        player.apply(Command::PlayEntry(first.id))?;
        assert_eq!(
            player
                .commit_measured_cue_replaygain(receipt)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(inode()?, old_inode);
        assert_eq!(fs::read(&sidecar)?, original);
        player.apply(Command::Stop)?;

        let receipt = review()?;
        let changed = [original.as_slice(), b"REM EXTRA external-edit\r\n"].concat();
        fs::write(&sidecar, &changed)?;
        assert!(player.commit_measured_cue_replaygain(receipt).is_err());
        assert_eq!(inode()?, old_inode);
        assert_eq!(fs::read(&sidecar)?, changed);

        fs::write(&sidecar, &original)?;
        let receipt = review()?;
        let replacement = dir.path().join("replacement.cue");
        fs::copy(&sidecar, &replacement)?;
        fs::rename(&replacement, &sidecar)?;
        let replaced_inode = inode()?;
        assert_ne!(replaced_inode, old_inode);
        assert!(player.commit_measured_cue_replaygain(receipt).is_err());
        assert_eq!(inode()?, replaced_inode);
        assert_eq!(fs::read(&sidecar)?, original);

        let receipt = review()?;
        let dst = player.create_tab("Second tab")?;
        player.apply(Command::Move {
            src: tab,
            dst,
            entries: vec![first.id],
            before: None,
        })?;
        assert!(player.commit_measured_cue_replaygain(receipt).is_err());
        assert_eq!(inode()?, replaced_inode);
        player.apply(Command::Undo)?;

        let receipt = review()?;
        player.apply(Command::Select {
            tab,
            entries: vec![rows[1].id],
        })?;
        let state = player.snapshot();
        let expected = receipt.proposed_bytes().to_vec();
        assert_ne!(expected, original);
        assert_eq!(
            player.commit_measured_cue_replaygain(receipt)?,
            CueReplayGainCommit::Written
        );
        let new_inode = inode()?;
        assert_ne!(new_inode, replaced_inode);
        assert_eq!(fs::read(&sidecar)?, expected);
        assert_eq!(player.snapshot(), state);
        assert_eq!(fs::metadata(&sidecar)?.mode() & 0o777, 0o640);
        let edited = ddb_cue::parse(&expected, codec.label())?;
        assert_eq!(edited.entries[0].tags["title"], ["Тихо"]);
        assert_eq!(
            edited.entries[0].tags["replaygain_track_gain"],
            ["-2.50 dB"]
        );
        assert!(!edited.entries[1].tags.contains_key("replaygain_track_gain"));
        assert_eq!(edited.album["other"], ["untouched"]);

        let same = review()?;
        assert_eq!(same.original_bytes(), same.proposed_bytes());
        assert_eq!(
            player.commit_measured_cue_replaygain(same)?,
            CueReplayGainCommit::Unchanged
        );
        assert_eq!(inode()?, new_inode);

        let stale_noop = review()?;
        let replacement = dir.path().join("audio-replacement.flac");
        fs::copy(media, &replacement)?;
        fs::rename(replacement, media)?;
        assert!(player.commit_measured_cue_replaygain(stale_noop).is_err());
        assert_eq!(inode()?, new_inode);
        assert_eq!(fs::read(&sidecar)?, expected);
        assert_eq!(fs::read(media)?, b"synthetic media for the probe");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn measured_cue_checks_duplicate_programs_even_through_source_aliases() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let sheet = dir.path().join("alias.cue");
        let original = dir.path().join("original.flac");
        fs::write(&original, b"synthetic media")?;
        fs::hard_link(&original, dir.path().join("alias.flac"))?;
        fs::write(
            &sheet,
            b"FILE original.flac WAVE\nTRACK 01 AUDIO\n INDEX 01 00:00:00\n\
              FILE alias.flac WAVE\nTRACK 02 AUDIO\n INDEX 01 00:00:00\n",
        )?;
        let imported = import_media_paths(&[sheet], &ImportOptions::default(), &probe)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: imported.tracks,
        })?;
        let entries = player.snapshot().tabs[0].entries.clone();
        assert_eq!(entries.len(), 2);
        assert_ne!(entries[0].track.key.uri, entries[1].track.key.uri);
        let preview = preview_cue_reload(&entries, CueCharset::AUTO, &probe)?;
        let source = CueSourceStamp::from_open_metadata(&fs::File::open(&original)?.metadata()?)?;
        let results: Vec<_> = entries
            .iter()
            .map(|row| MeasuredCueReplayGain {
                entry: row.id,
                key: row.track.key.clone(),
                end: row.track.key.range.end.unwrap(),
                format: StreamFormat {
                    rate: 44_100,
                    channels: 2,
                    channel_mask: 0,
                    encoding: Encoding::F32,
                },
                source: source.clone(),
                gain: Gain {
                    db: -2.5,
                    peak: 0.8,
                },
                album: None,
            })
            .collect();
        let err = player
            .preview_measured_cue_replaygain(&preview, &results, false)
            .err()
            .expect("physical duplicate must be refused");
        assert!(err.to_string().contains("same source range"), "{err}");
        Ok(())
    }

    #[test]
    fn replaygain_preview_affects_only_explicitly_selected_track_numbers() -> io::Result<()> {
        let first = CueRef {
            sheet_uri: "/synthetic/missing-on-purpose.cue".into(),
            number: 1,
            embedded: false,
        };
        let second = CueRef {
            number: 2,
            ..first.clone()
        };
        let different = CueRef {
            sheet_uri: "/synthetic/different.cue".into(),
            ..second.clone()
        };
        let data = sheet(b"Fixture");
        let gain = Gain {
            db: -2.25,
            peak: 0.6,
        };
        let selected = std::slice::from_ref(&second);
        let edits = BTreeMap::from([(2, gain)]);
        let proposed = plan_cue_replaygain(selected, &data, CueCharset::AUTO, None, &edits)?;
        assert_eq!(proposed.sheet_uri(), second.sheet_uri);
        assert_eq!(proposed.original_bytes(), data);
        let preview = ddb_cue::parse(proposed.proposed_bytes(), None)?;
        assert!(!preview.entries[0]
            .tags
            .contains_key("replaygain_track_gain"));
        assert_eq!(
            preview.entries[1].tags["replaygain_track_gain"],
            ["-2.25 dB"]
        );
        assert!(plan_cue_replaygain(&[first], &data, CueCharset::AUTO, None, &edits).is_err());
        assert!(
            plan_cue_replaygain(&[second, different], &data, CueCharset::AUTO, None, &edits)
                .is_err()
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn cue_gain() -> BTreeMap<u32, Gain> {
        BTreeMap::from([(
            2,
            Gain {
                db: -2.5,
                peak: 0.75,
            },
        )])
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confirmed_replaygain_commit_writes_exact_proposal_and_noop_keeps_inode() -> io::Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("album.cue");
        let media = dir.path().join("album.flac");
        fs::write(&media, b"audio must remain unchanged")?;
        let text = String::from_utf8(sheet("Ночь".as_bytes()))
            .unwrap()
            .replace(
                "TRACK 02 AUDIO",
                "TRACK 02 AUDIO\r\n  REM UNKNOWN_MARKER intact",
            );
        let mut original = vec![0xff, 0xfe];
        original.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        fs::write(&path, &original)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
        let mut old_descriptor = fs::File::open(&path)?;
        let old_meta = old_descriptor.metadata()?;
        let selected = [CueRef {
            sheet_uri: path.to_str().unwrap().to_owned(),
            number: 2,
            embedded: false,
        }];
        let plan = prepare_cue_replaygain(&selected, CueCharset::AUTO, None, &cue_gain())?;
        assert_eq!(plan.original_bytes(), original);
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(plan.commit()?, CueReplayGainCommit::Written);
        let encoded = fs::read(&path)?;
        assert_eq!(encoded, plan.proposed_bytes());
        assert!(encoded.starts_with(&[0xff, 0xfe]));
        let decoded = String::from_utf16(
            &encoded[2..]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(decoded.contains("REM UNKNOWN_MARKER intact\r\n"));
        assert!(decoded.contains("REM REPLAYGAIN_TRACK_GAIN -2.50 dB\r\n"));
        assert!(decoded.contains("Ночь"));
        assert_eq!(fs::read(&media)?, b"audio must remain unchanged");

        let new_meta = fs::metadata(&path)?;
        assert_eq!(new_meta.mode() & 0o7777, 0o640);
        assert_eq!(
            (new_meta.uid(), new_meta.gid()),
            (old_meta.uid(), old_meta.gid())
        );
        assert_ne!(new_meta.ino(), old_meta.ino());
        let mut previous = Vec::new();
        old_descriptor.read_to_end(&mut previous)?;
        assert_eq!(previous, original);

        let unchanged = prepare_cue_replaygain(&selected, CueCharset::AUTO, None, &cue_gain())?;
        assert_eq!(unchanged.original_bytes(), unchanged.proposed_bytes());
        assert_eq!(unchanged.commit()?, CueReplayGainCommit::Unchanged);
        assert_eq!(fs::metadata(&path)?.ino(), new_meta.ino());
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replaygain_commit_refuses_detached_stale_and_same_bytes_replacement() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("album.cue");
        let data = sheet(b"Original fixture");
        fs::write(&path, &data)?;
        let selected = [CueRef {
            sheet_uri: path.to_str().unwrap().to_owned(),
            number: 2,
            embedded: false,
        }];
        let detached = plan_cue_replaygain(&selected, &data, CueCharset::AUTO, None, &cue_gain())?;
        assert!(detached.commit().is_err());
        assert_eq!(fs::read(&path)?, data);

        let plan = prepare_cue_replaygain(&selected, CueCharset::AUTO, None, &cue_gain())?;
        let changed = sheet(b"Updated elsewhere");
        fs::write(&path, &changed)?;
        assert!(plan.commit().is_err());
        assert_eq!(fs::read(&path)?, changed);

        let plan = prepare_cue_replaygain(&selected, CueCharset::AUTO, None, &cue_gain())?;
        let replacement = dir.path().join("replacement.cue");
        fs::write(&replacement, &changed)?;
        fs::rename(&replacement, &path)?;
        assert!(plan.commit().is_err());
        assert_eq!(fs::read(&path)?, changed);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replaygain_commit_refuses_symlink_redirection_and_non_sidecar_references() -> io::Result<()>
    {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("album.cue");
        let media = dir.path().join("other.flac");
        let data = sheet(b"Fixture");
        fs::write(&path, &data)?;
        fs::write(&media, &data)?;
        let selected = [CueRef {
            sheet_uri: path.to_str().unwrap().to_owned(),
            number: 2,
            embedded: false,
        }];
        let plan = prepare_cue_replaygain(&selected, CueCharset::AUTO, None, &cue_gain())?;
        fs::rename(&path, dir.path().join("held.cue"))?;
        symlink(&media, &path)?;
        assert!(plan.commit().is_err());
        assert!(prepare_cue_replaygain(&selected, CueCharset::AUTO, None, &cue_gain()).is_err());
        assert!(fs::symlink_metadata(&path)?.is_symlink());
        assert_eq!(fs::read(&media)?, data);

        for invalid in [
            CueRef {
                embedded: true,
                ..selected[0].clone()
            },
            CueRef {
                sheet_uri: "zip:///synthetic/archive.zip#album.cue".into(),
                ..selected[0].clone()
            },
            CueRef {
                sheet_uri: media.to_str().unwrap().to_owned(),
                ..selected[0].clone()
            },
        ] {
            assert!(
                prepare_cue_replaygain(&[invalid], CueCharset::AUTO, None, &cue_gain()).is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn missing_or_changed_file_reference_does_not_probe_or_mutate() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (file, player, _) = fixture(dir.path())?;
        let snapshot = player.snapshot();
        let rows = &snapshot.tabs[0].entries;
        let count = std::cell::Cell::new(0);
        let measured = |uri: &str| {
            count.set(count.get() + 1);
            probe(uri)
        };
        fs::write(dir.path().join("other.flac"), b"not selected")?;
        let redirected = String::from_utf8(sheet(b"Different source"))
            .unwrap()
            .replace("FILE album.flac", "FILE other.flac");
        fs::write(&file, redirected)?;
        assert!(preview_cue_reload(rows, CueCharset::AUTO, &measured).is_err());
        assert_eq!(count.get(), 0);
        fs::write(
            &file,
            b"FILE album.flac WAVE\nTRACK 02 AUDIO\n INDEX 01 00:00:00\n",
        )?;
        assert!(preview_cue_reload(rows, CueCharset::AUTO, &measured).is_err());
        assert_eq!(count.get(), 0);
        fs::remove_file(&file)?;
        assert!(preview_cue_reload(rows, CueCharset::AUTO, &measured).is_err());
        assert_eq!(count.get(), 0);
        assert_eq!(player.snapshot(), snapshot);
        Ok(())
    }
}
