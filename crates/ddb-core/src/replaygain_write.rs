//! Bridge verified whole-FLAC analysis results to explicit tag writes.
use super::*;
use ddb_plugin_api::TrackRange;
use ddb_tags::flac_replaygain::{self, FlacReplayGainPlan};
pub use ddb_tags::flac_replaygain::{FlacReplayGainCommit, FlacSourceStamp, ReplayGainValue};

pub const MAX_FLAC_REPLAYGAIN_BATCH_FILES: usize = 256;
const MAX_BATCH_METADATA_BYTES: usize = 64 * 1024 * 1024;

/// Supply an analyzed row, with the stamp captured from its actual open
/// source. Only include an album gain when the analysis associated it with
/// this row's explicitly selected album group.
#[derive(Clone, Debug)]
pub struct AnalyzedFlacReplayGain {
    pub entry: EntryId,
    pub key: TrackKey,
    pub source: FlacSourceStamp,
    pub track_gain: ReplayGainValue,
    pub album_gain: Option<ReplayGainValue>,
}

pub struct FlacReplayGainPreview {
    entry: Entry,
    path: PathBuf,
    track_gain: ReplayGainValue,
    album_gain: Option<ReplayGainValue>,
    plan: FlacReplayGainPlan,
}

impl FlacReplayGainPreview {
    pub fn entry(&self) -> EntryId {
        self.entry.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn track_gain(&self) -> ReplayGainValue {
        self.track_gain
    }

    pub fn album_gain(&self) -> Option<ReplayGainValue> {
        self.album_gain
    }

    pub fn would_write(&self) -> bool {
        self.plan.would_write()
    }
}

/// Review of one complete, explicitly selected set. Dropping it writes nothing.
pub struct FlacReplayGainBatchPreview {
    tab: PlaylistId,
    revision: u64,
    files: Vec<FlacReplayGainPreview>,
}

impl FlacReplayGainBatchPreview {
    pub fn files(&self) -> &[FlacReplayGainPreview] {
        &self.files
    }
}

/// Scope of an explicit playlist ReplayGain action. The whole-tab action
/// intentionally ignores playlist marks. A selected action binds them.
pub enum FlacReplayGainSelection<'a> {
    WholeTab,
    Selected(&'a [(EntryId, TrackKey)]),
}

/// A frozen editable action playlist. Unsupported rows are retained in the
/// identity check but omitted from the file candidates exposed to the caller.
pub struct FlacReplayGainScope {
    tab: PlaylistId,
    revision: u64,
    captured: Arc<[Entry]>,
    selected_intent: Option<u64>,
    rows: Vec<Entry>,
    skipped: usize,
}

impl FlacReplayGainScope {
    pub fn tab(&self) -> PlaylistId {
        self.tab
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn rows(&self) -> &[Entry] {
        &self.rows
    }

    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// Narrow the file candidates without loosening the original scope.
    /// IDs must be unique and from the current subset. Returns tab order.
    pub fn subset(&self, ids: &[EntryId]) -> io::Result<Self> {
        if ids.is_empty() || ids.len() > self.rows.len() {
            return Err(bad("ReplayGain subset must contain known FLAC rows"));
        }
        let wanted: HashSet<_> = ids.iter().copied().collect();
        let rows: Vec<_> = self
            .rows
            .iter()
            .filter(|entry| wanted.contains(&entry.id))
            .cloned()
            .collect();
        if rows.len() != ids.len() {
            return Err(bad("ReplayGain subset contains a duplicate or foreign row"));
        }
        Ok(Self {
            tab: self.tab,
            revision: self.revision,
            captured: self.captured.clone(),
            selected_intent: self.selected_intent,
            rows,
            skipped: self.skipped,
        })
    }
}

/// One consumable, reviewed subset of a frozen action playlist.
pub struct FlacReplayGainScopedPreview {
    scope: FlacReplayGainScope,
    files: Vec<FlacReplayGainScopedFile>,
}

impl FlacReplayGainScopedPreview {
    pub fn files(&self) -> &[FlacReplayGainScopedFile] {
        &self.files
    }
}

pub struct FlacReplayGainScopedFile {
    entry: Entry,
    path: PathBuf,
    plan: FlacReplayGainPlan,
}

impl FlacReplayGainScopedFile {
    pub fn entry(&self) -> EntryId {
        self.entry.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn would_write(&self) -> bool {
        self.plan.would_write()
    }
}

impl From<FlacReplayGainPreview> for FlacReplayGainScopedFile {
    fn from(preview: FlacReplayGainPreview) -> Self {
        Self {
            entry: preview.entry,
            path: preview.path,
            plan: preview.plan,
        }
    }
}

#[derive(Debug)]
pub struct FlacReplayGainFileOutcome {
    pub entry: EntryId,
    pub path: PathBuf,
    pub result: FlacReplayGainFileResult,
}

#[derive(Debug)]
pub enum FlacReplayGainFileResult {
    Written,
    Unchanged,
    Failed(io::Error),
    NotAttempted,
}

type FlacBatchTarget = (Entry, PathBuf);

impl Player {
    /// Capture the exact bounded action rows without opening media or changing
    /// selection, playback, Undo, or the active tab.
    pub fn capture_flac_replaygain_scope(
        &self,
        tab: PlaylistId,
        revision: u64,
        selection: FlacReplayGainSelection<'_>,
    ) -> io::Result<FlacReplayGainScope> {
        let state = self.lock();
        Self::ensure_open(&state)?;
        let active = flac_action_tab(&state, tab, revision)?;
        let (captured, selected_intent) = match selection {
            FlacReplayGainSelection::WholeTab => {
                if active.data.entries.len() > MAX_FLAC_REPLAYGAIN_BATCH_FILES {
                    return Err(bad("ReplayGain action playlist exceeds the file limit"));
                }
                (active.data.entries.clone(), None)
            }
            FlacReplayGainSelection::Selected(requested) => {
                if requested.is_empty() || requested.len() > MAX_FLAC_REPLAYGAIN_BATCH_FILES {
                    return Err(bad(
                        "select a bounded set of rows for this ReplayGain action",
                    ));
                }
                let wanted: HashMap<_, _> = requested.iter().map(|(id, key)| (*id, key)).collect();
                if wanted.len() != requested.len()
                    || active
                        .data
                        .selected
                        .iter()
                        .filter(|id| wanted.contains_key(id))
                        .count()
                        != wanted.len()
                {
                    return Err(bad(
                        "ReplayGain selection changed or contains a duplicate row",
                    ));
                }
                let captured: Vec<_> = active
                    .data
                    .entries
                    .iter()
                    .filter(|row| {
                        wanted
                            .get(&row.id)
                            .is_some_and(|key| *key == &row.track.key)
                    })
                    .take(wanted.len())
                    .cloned()
                    .collect();
                if captured.len() != wanted.len() {
                    return Err(bad(
                        "ReplayGain selection no longer matches its exact tracks",
                    ));
                }
                (Arc::from(captured), Some(state.view_authority))
            }
        };
        let rows: Vec<_> = captured
            .iter()
            .filter(|row| !virtual_track(&row.track) && local_target(&row.track.key).is_ok())
            .cloned()
            .collect();
        Ok(FlacReplayGainScope {
            tab,
            revision,
            skipped: captured.len() - rows.len(),
            captured,
            selected_intent,
            rows,
        })
    }

    /// Read-side checks before and after the file service filters/scans a scope.
    pub fn validate_flac_replaygain_scope(&self, scope: &FlacReplayGainScope) -> io::Result<()> {
        let state = self.lock();
        Self::ensure_open(&state)?;
        validate_scope(&state, scope)
    }

    /// Stage track gain only; the guarded file plan refuses a Track Gain
    /// field already present on disk, even if cached tags or analysis disagree.
    pub fn preview_flac_replaygain_if_unscanned(
        &self,
        scope: FlacReplayGainScope,
        analyzed: &[AnalyzedFlacReplayGain],
    ) -> io::Result<FlacReplayGainScopedPreview> {
        if scope.selected_intent.is_some()
            || analyzed.len() != scope.rows.len()
            || analyzed.iter().any(|row| row.album_gain.is_some())
        {
            return Err(bad(
                "scan-if-unscanned needs the action playlist and one track gain per scoped row",
            ));
        }
        let receipts: Vec<_> = analyzed
            .iter()
            .map(|row| (row.entry, &row.key, row.source))
            .collect();
        self.prepare_scoped_flac_batch(scope, &receipts, |path, index, source| {
            flac_replaygain::prepare_if_track_gain_absent(path, source, analyzed[index].track_gain)
        })
    }

    /// Stage removal of only ReplayGain comments from the exact inspected
    /// marked whole files. A selection change abandons the preview.
    pub fn preview_flac_replaygain_remove(
        &self,
        scope: FlacReplayGainScope,
        inspected: &[(EntryId, TrackKey, FlacSourceStamp)],
    ) -> io::Result<FlacReplayGainScopedPreview> {
        if scope.selected_intent.is_none() || inspected.len() != scope.rows.len() {
            return Err(bad(
                "ReplayGain removal needs the exact inspected marked scope",
            ));
        }
        let receipts: Vec<_> = inspected
            .iter()
            .map(|(entry, key, source)| (*entry, key, *source))
            .collect();
        self.prepare_scoped_flac_batch(scope, &receipts, |path, _, source| {
            flac_replaygain::prepare_remove(path, source)
        })
    }

    fn prepare_scoped_flac_batch(
        &self,
        scope: FlacReplayGainScope,
        receipts: &[(EntryId, &TrackKey, FlacSourceStamp)],
        mut prepare: impl FnMut(&Path, usize, FlacSourceStamp) -> io::Result<FlacReplayGainPlan>,
    ) -> io::Result<FlacReplayGainScopedPreview> {
        if scope.rows.is_empty() || receipts.len() != scope.rows.len() {
            return Err(bad(
                "ReplayGain needs one source receipt per exact scoped file",
            ));
        }
        let mut by_entry = HashMap::with_capacity(receipts.len());
        let mut sources = HashSet::with_capacity(receipts.len());
        for (index, &(entry, key, source)) in receipts.iter().enumerate() {
            if by_entry.insert(entry, (index, key, source)).is_some() || !sources.insert(source) {
                return Err(bad("duplicate row or physical source in ReplayGain action"));
            }
        }
        let mut paths = HashSet::with_capacity(receipts.len());
        let targets: Vec<_> = scope
            .rows
            .iter()
            .map(|entry| {
                let path = local_target(&entry.track.key)?;
                if !paths.insert(path.clone()) {
                    return Err(bad("a ReplayGain batch can update each path only once"));
                }
                Ok((entry.clone(), path))
            })
            .collect::<io::Result<_>>()?;
        let ordered: Vec<_> = targets
            .iter()
            .map(|(entry, _)| {
                by_entry
                    .remove(&entry.id)
                    .filter(|(_, key, _)| *key == &entry.track.key)
                    .ok_or_else(|| bad("the ReplayGain receipt does not match its exact row"))
            })
            .collect::<io::Result<_>>()?;
        drop(self.authorize_scoped_flac_batch(&scope, &targets, false)?);
        let mut files = Vec::with_capacity(targets.len());
        let mut retained_bytes = 0usize;
        for ((index, _, source), (entry, path)) in ordered.into_iter().zip(&targets) {
            let plan = prepare(path, index, source)?;
            retained_bytes = retained_bytes.saturating_add(plan.retained_metadata_bytes());
            if retained_bytes > MAX_BATCH_METADATA_BYTES {
                return Err(bad(
                    "ReplayGain preview is too large; select fewer FLAC files",
                ));
            }
            files.push(FlacReplayGainScopedFile {
                entry: entry.clone(),
                path: path.clone(),
                plan,
            });
        }
        drop(self.authorize_scoped_flac_batch(&scope, &targets, false)?);
        Ok(FlacReplayGainScopedPreview { scope, files })
    }

    /// Consume the reviewed write receipt with the same stopped-playback,
    /// full preflight, guarded replacement, and partial-result contract as
    /// the measured FLAC batch.
    pub fn commit_scoped_flac_replaygain(
        &self,
        preview: FlacReplayGainScopedPreview,
    ) -> io::Result<Vec<FlacReplayGainFileOutcome>> {
        let FlacReplayGainScopedPreview { scope, files } = preview;
        let targets: Vec<_> = files
            .iter()
            .map(|file| (file.entry.clone(), file.path.clone()))
            .collect();
        commit_preflight_and_files(files, || {
            self.authorize_scoped_flac_batch(&scope, &targets, true)
        })
    }

    fn authorize_scoped_flac_batch(
        &self,
        scope: &FlacReplayGainScope,
        targets: &[FlacBatchTarget],
        require_stopped: bool,
    ) -> io::Result<MutexGuard<'_, State>> {
        let state = self.lock();
        Self::ensure_open(&state)?;
        check_flac_batch_playback(&state, require_stopped)?;
        validate_scope(&state, scope)?;
        validate_batch_whole(&state, targets)?;
        Ok(state)
    }

    /// Prepare one exact whole local FLAC from a completed analysis; preview
    /// does not write. Embedded or external CUE tracks require the dedicated
    /// sidecar authorization path, not an edit of their FLAC image.
    pub fn preview_flac_replaygain(
        &self,
        analyzed: &AnalyzedFlacReplayGain,
    ) -> io::Result<FlacReplayGainPreview> {
        let path = local_target(&analyzed.key)?;
        let entry = {
            let state = self.lock();
            Self::ensure_open(&state)?;
            let (_, entry) = state
                .entry_matching(analyzed.entry, &analyzed.key)
                .ok_or_else(|| bad("analyzed ReplayGain entry no longer matches its source"))?;
            validate_whole(&state, &entry, &path)?;
            entry
        };
        let plan = flac_replaygain::prepare(
            &path,
            analyzed.source,
            analyzed.track_gain,
            analyzed.album_gain,
        )?;
        self.check_flac_replaygain(&entry, &path)?;
        Ok(FlacReplayGainPreview {
            entry,
            path,
            plan,
            track_gain: analyzed.track_gain,
            album_gain: analyzed.album_gain,
        })
    }

    /// Commit only after this individual preview was confirmed. The core checks
    /// the exact entry again before staging and just before replacement, without
    /// holding its lock across media I/O. This is not a multi-file transaction.
    pub fn commit_flac_replaygain(
        &self,
        preview: FlacReplayGainPreview,
    ) -> io::Result<FlacReplayGainCommit> {
        let FlacReplayGainPreview {
            entry, path, plan, ..
        } = preview;
        self.check_flac_replaygain(&entry, &path)?;
        plan.commit_checked(|| self.check_flac_replaygain(&entry, &path))
    }

    /// Authorize a read-only review of exactly one completed scan. The
    /// caller must pass the original selection, not a list filtered from scan
    /// successes. No selection, tab, path, or physical source may be replaced,
    /// omitted, or duplicated. Results follow the original selection order.
    pub fn preview_flac_replaygain_batch(
        &self,
        tab: PlaylistId,
        revision: u64,
        selected: &[(EntryId, TrackKey)],
        analyzed: &[AnalyzedFlacReplayGain],
    ) -> io::Result<FlacReplayGainBatchPreview> {
        if selected.is_empty()
            || selected.len() > MAX_FLAC_REPLAYGAIN_BATCH_FILES
            || selected.len() != analyzed.len()
        {
            return Err(bad(
                "whole FLAC ReplayGain needs a complete bounded selection",
            ));
        }

        let mut measurements = HashMap::with_capacity(analyzed.len());
        let mut sources = HashSet::with_capacity(analyzed.len());
        let mut paths = HashSet::with_capacity(analyzed.len());
        for measured in analyzed {
            if measurements.insert(measured.entry, measured).is_some()
                || !sources.insert(measured.source)
            {
                return Err(bad(
                    "duplicate row or physical source in ReplayGain analysis",
                ));
            }
        }
        let ordered = selected
            .iter()
            .map(|(id, key)| {
                let measured = measurements
                    .remove(id)
                    .filter(|measured| &measured.key == key)
                    .ok_or_else(|| bad("ReplayGain result does not match the selected rows"))?;
                let path = local_target(key)?;
                if !paths.insert(path.clone()) {
                    return Err(bad("a ReplayGain batch can update each path only once"));
                }
                Ok((measured, path))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let targets = {
            let state = self.lock();
            Self::ensure_open(&state)?;
            let tab = flac_batch_tab(&state, tab, revision)?;
            let wanted: HashSet<_> = selected.iter().map(|(id, _)| *id).collect();
            let rows: HashMap<_, _> = tab
                .data
                .entries
                .iter()
                .filter(|row| wanted.contains(&row.id))
                .take(wanted.len())
                .map(|row| (row.id, row))
                .collect();
            let targets = ordered
                .iter()
                .map(|(measured, path)| {
                    let row = rows
                        .get(&measured.entry)
                        .filter(|row| row.track.key == measured.key)
                        .ok_or_else(|| {
                            bad("ReplayGain row is no longer in the analyzed playlist")
                        })?;
                    Ok(((**row).clone(), path.clone()))
                })
                .collect::<io::Result<Vec<_>>>()?;
            validate_batch_whole(&state, &targets)?;
            targets
        };

        let mut files = Vec::with_capacity(targets.len());
        let mut retained_bytes = 0;
        for ((measured, path), (entry, _)) in ordered.into_iter().zip(&targets) {
            let plan = flac_replaygain::prepare(
                &path,
                measured.source,
                measured.track_gain,
                measured.album_gain,
            )?;
            retained_bytes += plan.retained_metadata_bytes();
            if retained_bytes > MAX_BATCH_METADATA_BYTES {
                return Err(bad(
                    "ReplayGain preview is too large; select fewer FLAC files",
                ));
            }
            files.push(FlacReplayGainPreview {
                entry: entry.clone(),
                path,
                plan,
                track_gain: measured.track_gain,
                album_gain: measured.album_gain,
            });
        }
        drop(self.authorize_flac_batch(tab, revision, &targets, false)?);
        Ok(FlacReplayGainBatchPreview {
            tab,
            revision,
            files,
        })
    }

    /// Commit only after approval of the complete review. Stale initial scope
    /// or any stale file detected in preflight returns an error without changing
    /// any file. Once started, each replacement is independently atomic, not
    /// one filesystem transaction: after the first failure, later files are
    /// not attempted and every outcome is returned in selection order.
    ///
    /// Call off the UI/audio threads with playback stopped; refresh playlist
    /// tags for written files only after this call has returned.
    pub fn commit_flac_replaygain_batch(
        &self,
        preview: FlacReplayGainBatchPreview,
    ) -> io::Result<Vec<FlacReplayGainFileOutcome>> {
        let FlacReplayGainBatchPreview {
            tab,
            revision,
            files,
        } = preview;
        let targets: Vec<_> = files
            .iter()
            .map(|file| (file.entry.clone(), file.path.clone()))
            .collect();
        commit_preflight_and_files(files.into_iter().map(Into::into).collect(), || {
            self.authorize_flac_batch(tab, revision, &targets, true)
        })
    }

    fn authorize_flac_batch(
        &self,
        tab: PlaylistId,
        revision: u64,
        targets: &[FlacBatchTarget],
        require_stopped: bool,
    ) -> io::Result<MutexGuard<'_, State>> {
        let state = self.lock();
        Self::ensure_open(&state)?;
        check_flac_batch_playback(&state, require_stopped)?;
        let tab = flac_batch_tab(&state, tab, revision)?;
        let mut expected: HashMap<_, _> = targets
            .iter()
            .map(|(entry, _)| (entry.id, &entry.track))
            .collect();
        for row in tab.data.entries.iter() {
            if expected
                .remove(&row.id)
                .is_some_and(|track| !Arc::ptr_eq(track, &row.track))
            {
                return Err(bad("measured FLAC row changed after preview"));
            }
            if expected.is_empty() {
                break;
            }
        }
        if !expected.is_empty() {
            return Err(bad("measured FLAC row no longer belongs to this playlist"));
        }
        validate_batch_whole(&state, targets)?;
        Ok(state)
    }

    fn check_flac_replaygain(&self, expected: &Entry, path: &Path) -> io::Result<()> {
        let state = self.lock();
        Self::ensure_open(&state)?;
        let (_, entry) = state
            .entry_matching(expected.id, &expected.track.key)
            .filter(|(_, row)| Arc::ptr_eq(&row.track, &expected.track))
            .ok_or_else(|| bad("ReplayGain entry changed after preview"))?;
        validate_whole(&state, &entry, path)
    }
}

fn flac_action_tab(state: &State, tab: PlaylistId, revision: u64) -> io::Result<&Tab> {
    if state.active != tab {
        return Err(bad("the active playlist changed; open ReplayGain again"));
    }
    flac_batch_tab(state, tab, revision)
}

fn validate_scope(state: &State, scope: &FlacReplayGainScope) -> io::Result<()> {
    let tab = flac_action_tab(state, scope.tab, scope.revision)?;
    if scope
        .selected_intent
        .is_some_and(|intent| intent != state.view_authority)
    {
        return Err(bad("the action selection changed; open ReplayGain again"));
    }
    let mut expected: HashMap<_, _> = scope
        .captured
        .iter()
        .map(|entry| (entry.id, &entry.track))
        .collect();
    for row in tab.data.entries.iter() {
        if expected
            .remove(&row.id)
            .is_some_and(|track| !Arc::ptr_eq(track, &row.track))
        {
            return Err(bad("ReplayGain action track changed; open it again"));
        }
        if expected.is_empty() {
            break;
        }
    }
    if !expected.is_empty() {
        return Err(bad(
            "a ReplayGain action track no longer belongs to its playlist",
        ));
    }
    Ok(())
}

fn flac_batch_tab(state: &State, tab: PlaylistId, revision: u64) -> io::Result<&Tab> {
    let tab = state.editable(tab)?;
    if tab.data.revision != revision {
        return Err(bad("playlist changed; scan the selected FLAC files again"));
    }
    Ok(tab)
}

fn validate_batch_whole(state: &State, targets: &[FlacBatchTarget]) -> io::Result<()> {
    let paths: HashSet<_> = targets.iter().map(|(_, path)| path.as_path()).collect();
    let uris: HashSet<_> = targets
        .iter()
        .map(|(entry, _)| entry.track.key.uri.as_str())
        .collect();
    if state
        .tabs
        .values()
        .flat_map(|tab| tab.data.entries.iter())
        .any(|row| {
            virtual_track(&row.track)
                && (uris.contains(row.track.key.uri.as_str())
                    || ddb_vfs::local_path(&row.track.key.uri)
                        .is_ok_and(|source| paths.contains(source.as_path())))
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "virtual ranges and known shared images require an explicit CUE write",
        ));
    }
    Ok(())
}

fn check_flac_batch_playback(state: &State, require_stopped: bool) -> io::Result<()> {
    if require_stopped && state.playing.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "stop playback before writing FLAC ReplayGain tags",
        ));
    }
    Ok(())
}

fn commit_preflight_and_files<'a>(
    mut files: Vec<FlacReplayGainScopedFile>,
    authorize: impl Fn() -> io::Result<MutexGuard<'a, State>>,
) -> io::Result<Vec<FlacReplayGainFileOutcome>> {
    drop(authorize()?);
    for file in &mut files {
        file.plan.verify_current().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "ReplayGain preflight failed for {}: {error}",
                    file.path.display()
                ),
            )
        })?;
    }
    drop(authorize()?);
    Ok(commit_batch_files(files, |plan| {
        drop(authorize()?);
        plan.commit_guarded(&authorize)
    }))
}

fn commit_batch_files(
    files: Vec<FlacReplayGainScopedFile>,
    mut commit: impl FnMut(FlacReplayGainPlan) -> io::Result<FlacReplayGainCommit>,
) -> Vec<FlacReplayGainFileOutcome> {
    let mut failed = false;
    files
        .into_iter()
        .map(|FlacReplayGainScopedFile { entry, path, plan }| {
            let result = if failed {
                FlacReplayGainFileResult::NotAttempted
            } else {
                match commit(plan) {
                    Ok(FlacReplayGainCommit::Written) => FlacReplayGainFileResult::Written,
                    Ok(FlacReplayGainCommit::Unchanged) => FlacReplayGainFileResult::Unchanged,
                    Err(error) => {
                        failed = true;
                        FlacReplayGainFileResult::Failed(error)
                    }
                }
            };
            FlacReplayGainFileOutcome {
                entry: entry.id,
                path,
                result,
            }
        })
        .collect()
}

fn local_target(key: &TrackKey) -> io::Result<PathBuf> {
    let uri = &key.uri;
    let file_url_has_suffix = uri
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("file:"))
        && uri.contains(['?', '#']);
    if uri.is_empty()
        || uri.len() > 8192
        || uri.chars().any(char::is_control)
        || file_url_has_suffix
    {
        return Err(bad("invalid local ReplayGain source location"));
    }
    let path = ddb_vfs::local_path(uri)?;
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ReplayGain writes require a whole local FLAC",
        ));
    }
    Ok(path)
}

fn virtual_track(track: &Track) -> bool {
    track.cue.is_some() || track.key.stream.is_some() || track.key.range != TrackRange::default()
}

fn validate_whole(state: &State, entry: &Entry, path: &Path) -> io::Result<()> {
    if virtual_track(&entry.track)
        || state.tabs.values().any(|tab| {
            tab.data.entries.iter().any(|row| {
                virtual_track(&row.track)
                    && (row.track.key.uri == entry.track.key.uri
                        || ddb_vfs::local_path(&row.track.key.uri)
                            .is_ok_and(|source| source == path))
            })
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "virtual ranges and known shared images require an explicit CUE write",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::CueRef;
    use std::fs;

    fn flac() -> Vec<u8> {
        let mut bytes = b"fLaC\x80\0\0\x22".to_vec();
        bytes.extend([0; 34]);
        bytes.extend_from_slice(b"untouched synthetic audio frames");
        bytes
    }

    fn track_gain() -> ReplayGainValue {
        ReplayGainValue {
            gain_db: -5.25,
            peak: 0.875,
        }
    }

    fn insert(player: &Player, track: Track) -> io::Result<Entry> {
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track],
        })?;
        Ok(player
            .snapshot()
            .tabs
            .iter()
            .find(|row| row.id == tab)
            .unwrap()
            .entries
            .last()
            .unwrap()
            .clone())
    }

    fn analyzed(entry: Entry, path: &Path) -> io::Result<AnalyzedFlacReplayGain> {
        Ok(AnalyzedFlacReplayGain {
            entry: entry.id,
            key: entry.track.key.clone(),
            source: FlacSourceStamp::from_open_metadata(&fs::File::open(path)?.metadata()?)?,
            track_gain: track_gain(),
            album_gain: None,
        })
    }

    fn insert_flac(player: &Player, directory: &Path, name: &str) -> io::Result<Entry> {
        let path = directory.join(name);
        fs::write(&path, flac())?;
        insert(player, ddb_playlist::uri_track(path.to_str().unwrap()))
    }

    fn file_analysis(row: &Entry) -> io::Result<AnalyzedFlacReplayGain> {
        analyzed(row.clone(), &local_target(&row.track.key)?)
    }

    fn selection(rows: &[Entry]) -> Vec<(EntryId, TrackKey)> {
        rows.iter()
            .map(|row| (row.id, row.track.key.clone()))
            .collect()
    }

    fn active_scope(player: &Player) -> (PlaylistId, u64) {
        let snapshot = player.snapshot();
        let id = snapshot.active.unwrap();
        let revision = snapshot
            .tabs
            .iter()
            .find(|tab| tab.id == id)
            .unwrap()
            .revision;
        (id, revision)
    }

    #[test]
    fn action_scope_counts_mixed_rows_and_does_not_change_marks() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let player = Player::new();
        let a = insert_flac(&player, dir.path(), "a.flac")?;
        let unsupported = insert(&player, ddb_playlist::uri_track("/fixture/other.dsf"))?;
        let b = insert_flac(&player, dir.path(), "b.flac")?;
        let (tab, revision) = active_scope(&player);
        player.replace_playlist_marks(tab, revision, &[], &[b.id])?;
        let before = player.snapshot();
        let whole = player.capture_flac_replaygain_scope(
            tab,
            revision,
            FlacReplayGainSelection::WholeTab,
        )?;
        assert_eq!(whole.skipped(), 1);
        assert_eq!(selection(whole.rows()), selection(&[a.clone(), b.clone()]));
        assert_eq!(
            selection(whole.subset(&[b.id, a.id])?.rows()),
            selection(&[a.clone(), b.clone()])
        );
        assert!(whole.subset(&[a.id, a.id]).is_err());
        assert!(whole.subset(&[unsupported.id]).is_err());
        assert!(whole.subset(&[a.id])?.subset(&[b.id]).is_err());
        assert_eq!(before, player.snapshot());

        let selected = selection(std::slice::from_ref(&b));
        let marked = player.capture_flac_replaygain_scope(
            tab,
            revision,
            FlacReplayGainSelection::Selected(&selected),
        )?;
        player.replace_playlist_marks(tab, revision, &[b.id], &[a.id])?;
        player.replace_playlist_marks(tab, revision, &[a.id], &[b.id])?;
        assert!(player.validate_flac_replaygain_scope(&marked).is_err());
        player.validate_flac_replaygain_scope(&whole)?;
        {
            // Same key/revision with a replaced Track Arc in an omitted row is
            // still a changed action, even after narrowing to a different file.
            let mut state = player.lock();
            let tab = state.tabs.get_mut(&tab).unwrap();
            let row = &mut Arc::make_mut(&mut tab.data.entries)[1];
            row.track = Arc::new((*row.track).clone());
        }
        assert!(player
            .validate_flac_replaygain_scope(&whole.subset(&[a.id])?)
            .is_err());
        Ok(())
    }

    #[test]
    fn scoped_conditional_gain_preserves_scanned_file_and_removal_requires_fresh_marks(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let player = Player::new();
        let a = insert_flac(&player, dir.path(), "a.flac")?;
        let b = insert_flac(&player, dir.path(), "b.flac")?;
        let (tab, revision) = active_scope(&player);
        let a_path = dir.path().join("a.flac");
        let b_path = dir.path().join("b.flac");
        player.commit_flac_replaygain(player.preview_flac_replaygain(&file_analysis(&a)?)?)?;
        let scanned = fs::read(&a_path)?;
        let whole = player.capture_flac_replaygain_scope(
            tab,
            revision,
            FlacReplayGainSelection::WholeTab,
        )?;
        assert!(player
            .preview_flac_replaygain_if_unscanned(whole.subset(&[a.id])?, &[file_analysis(&a)?])
            .is_err());
        let preview = player
            .preview_flac_replaygain_if_unscanned(whole.subset(&[b.id])?, &[file_analysis(&b)?])?;
        assert!(preview.files()[0].would_write());
        assert_eq!(fs::read(&b_path)?, flac());
        let result = player.commit_scoped_flac_replaygain(preview)?;
        assert!(matches!(
            result[0].result,
            FlacReplayGainFileResult::Written
        ));
        assert_eq!(fs::read(&a_path)?, scanned);
        let written = fs::read(&b_path)?;
        let inspected = flac_replaygain::inspect(&b_path)?;
        assert!(inspected.fields.track_gain);
        let receipts = [(b.id, b.track.key.clone(), inspected.source)];
        let selected = selection(std::slice::from_ref(&b));
        player.replace_playlist_marks(tab, revision, &[], &[b.id])?;
        let capture = || {
            player.capture_flac_replaygain_scope(
                tab,
                revision,
                FlacReplayGainSelection::Selected(&selected),
            )
        };
        let marked_preview = player.preview_flac_replaygain_remove(capture()?, &receipts)?;
        assert!(marked_preview.files()[0].would_write());
        assert_eq!(fs::read(&b_path)?, written);
        player.replace_playlist_marks(tab, revision, &[b.id], &[a.id])?;
        player.replace_playlist_marks(tab, revision, &[a.id], &[b.id])?;
        assert!(player
            .commit_scoped_flac_replaygain(marked_preview)
            .is_err());
        assert_eq!(fs::read(&b_path)?, written);

        let fresh = player.preview_flac_replaygain_remove(capture()?, &receipts)?;
        let result = player.commit_scoped_flac_replaygain(fresh)?;
        assert!(matches!(
            result[0].result,
            FlacReplayGainFileResult::Written
        ));
        let fields = flac_replaygain::inspect(&b_path)?.fields;
        assert!(
            !fields.track_gain && !fields.track_peak && !fields.album_gain && !fields.album_peak
        );
        assert_eq!(fs::read(&a_path)?, scanned);
        Ok(())
    }

    #[test]
    fn whole_flac_batch_reviews_original_membership_and_returns_ordered_results() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let player = Player::new();
        let a = insert_flac(&player, dir.path(), "a.flac")?;
        let b = insert_flac(&player, dir.path(), "b.flac")?;
        let selected = selection(&[b.clone(), a.clone()]);
        let measured = [file_analysis(&a)?, file_analysis(&b)?];
        let (tab, revision) = active_scope(&player);

        assert!(player
            .preview_flac_replaygain_batch(tab, revision, &selected, &measured[..1])
            .is_err());
        let duplicate_selection = selection(&[a.clone(), a.clone()]);
        assert!(player
            .preview_flac_replaygain_batch(tab, revision, &duplicate_selection, &measured)
            .is_err());
        let duplicate_result = [measured[0].clone(), measured[0].clone()];
        assert!(player
            .preview_flac_replaygain_batch(tab, revision, &selected, &duplicate_result)
            .is_err());

        let mut changed_key = measured.clone();
        changed_key[1].key.range.end = Some(1);
        assert!(player
            .preview_flac_replaygain_batch(tab, revision, &selected, &changed_key)
            .is_err());
        let preview = player.preview_flac_replaygain_batch(tab, revision, &selected, &measured)?;
        let order: Vec<_> = preview
            .files()
            .iter()
            .map(FlacReplayGainPreview::entry)
            .collect();
        assert_eq!(order, [b.id, a.id]);
        for file in preview.files() {
            assert!(file.would_write());
            assert_eq!(fs::read(file.path())?, flac());
        }
        let outcomes = player.commit_flac_replaygain_batch(preview)?;
        assert_eq!(
            outcomes
                .iter()
                .map(|result| result.entry)
                .collect::<Vec<_>>(),
            order
        );
        for outcome in &outcomes {
            assert!(matches!(outcome.result, FlacReplayGainFileResult::Written));
            let bytes = fs::read(&outcome.path)?;
            assert!(bytes.ends_with(b"untouched synthetic audio frames"));
            assert_ne!(bytes, flac());
        }
        let measured = [file_analysis(&a)?, file_analysis(&b)?];
        let preview = player.preview_flac_replaygain_batch(tab, revision, &selected, &measured)?;
        assert!(preview.files().iter().all(|file| !file.would_write()));
        assert!(player
            .commit_flac_replaygain_batch(preview)?
            .iter()
            .all(|outcome| matches!(outcome.result, FlacReplayGainFileResult::Unchanged)));

        let repeated = insert(&player, a.track.as_ref().clone())?;
        let (tab, revision) = active_scope(&player);
        assert!(player
            .preview_flac_replaygain_batch(
                tab,
                revision,
                &selection(&[a.clone(), repeated.clone()]),
                &[file_analysis(&a)?, file_analysis(&repeated)?],
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn whole_flac_batch_initial_stale_row_or_file_does_not_write_any_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let player = Player::new();
        let a = insert_flac(&player, dir.path(), "a.flac")?;
        let b = insert_flac(&player, dir.path(), "b.flac")?;
        let selected = selection(&[a.clone(), b.clone()]);
        let measured = [file_analysis(&a)?, file_analysis(&b)?];
        let (tab, revision) = active_scope(&player);
        let preview = player.preview_flac_replaygain_batch(tab, revision, &selected, &measured)?;
        insert_flac(&player, dir.path(), "unrelated.flac")?;
        assert!(player.commit_flac_replaygain_batch(preview).is_err());

        let (tab, revision) = active_scope(&player);
        let preview = player.preview_flac_replaygain_batch(tab, revision, &selected, &measured)?;
        let replacement = dir.path().join("replacement.flac");
        fs::write(&replacement, flac())?;
        fs::rename(&replacement, dir.path().join("b.flac"))?;
        let error = player.commit_flac_replaygain_batch(preview).unwrap_err();
        assert!(error.to_string().contains("b.flac"));
        assert_eq!(fs::read(dir.path().join("a.flac"))?, flac());
        assert_eq!(fs::read(dir.path().join("b.flac"))?, flac());
        assert_eq!(fs::read_dir(dir.path())?.count(), 3);

        let measured = [file_analysis(&a)?, file_analysis(&b)?];
        let preview = player.preview_flac_replaygain_batch(tab, revision, &selected, &measured)?;
        player.apply(Command::PlayEntry(a.id))?;
        assert_eq!(
            player
                .commit_flac_replaygain_batch(preview)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock,
        );
        assert_eq!(fs::read(dir.path().join("a.flac"))?, flac());
        Ok(())
    }

    #[test]
    fn whole_flac_mid_batch_failure_reports_earlier_write_and_skips_later_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let player = Player::new();
        let a = insert_flac(&player, dir.path(), "a.flac")?;
        let b = insert_flac(&player, dir.path(), "b.flac")?;
        let c = insert_flac(&player, dir.path(), "c.flac")?;
        let selected = selection(&[a.clone(), b.clone(), c.clone()]);
        let measured = [file_analysis(&a)?, file_analysis(&b)?, file_analysis(&c)?];
        let (tab, revision) = active_scope(&player);
        let preview = player.preview_flac_replaygain_batch(tab, revision, &selected, &measured)?;
        let replacement = dir.path().join("replacement.flac");
        fs::write(&replacement, flac())?;
        let mut attempted = 0;
        let outcomes = commit_batch_files(
            preview.files.into_iter().map(Into::into).collect(),
            |plan| {
                attempted += 1;
                let result = plan.commit_guarded(|| Ok(()))?;
                if attempted == 1 {
                    fs::rename(&replacement, dir.path().join("b.flac"))?;
                }
                Ok(result)
            },
        );

        assert_eq!(attempted, 2);
        assert_eq!(outcomes.len(), 3);
        assert!(matches!(
            outcomes[0].result,
            FlacReplayGainFileResult::Written
        ));
        assert!(matches!(
            outcomes[1].result,
            FlacReplayGainFileResult::Failed(_)
        ));
        assert!(matches!(
            outcomes[2].result,
            FlacReplayGainFileResult::NotAttempted
        ));
        assert_ne!(fs::read(dir.path().join("a.flac"))?, flac());
        assert_eq!(fs::read(dir.path().join("b.flac"))?, flac());
        assert_eq!(fs::read(dir.path().join("c.flac"))?, flac());
        Ok(())
    }

    #[test]
    fn exact_playlist_and_physical_file_are_required_at_preview_and_write() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("audio.flac");
        fs::write(&path, flac())?;
        let player = Player::new();
        let entry = insert(&player, ddb_playlist::uri_track(path.to_str().unwrap()))?;
        let mut changed = analyzed(entry.clone(), &path)?;
        changed.key.range.end = Some(9);
        assert!(player.preview_flac_replaygain(&changed).is_err());
        let analyzed = analyzed(entry.clone(), &path)?;
        let preview = player.preview_flac_replaygain(&analyzed)?;
        assert_eq!(preview.entry(), entry.id);
        assert_eq!(preview.track_gain(), track_gain());
        assert_eq!(preview.path(), &path);
        assert!(preview.would_write());
        assert_eq!(fs::read(&path)?, flac());
        assert_eq!(
            player.refresh_tags_for_entries(&[(
                entry.id,
                ddb_plugin_api::TagMap::from([(
                    "title".to_owned(),
                    vec!["Edited preview row".to_owned()]
                )]),
            )]),
            1
        );
        assert_eq!(player.snapshot().tabs[0].entries[0].track.key, analyzed.key);
        assert!(player.commit_flac_replaygain(preview).is_err());
        assert_eq!(fs::read(&path)?, flac());

        let preview = player.preview_flac_replaygain(&analyzed)?;
        let tab = player.snapshot().active.unwrap();
        player.remove_entries(tab, &[entry.id])?;
        let lookalike = insert(&player, entry.track.as_ref().clone())?;
        assert_ne!(lookalike.id, entry.id);
        assert!(player.commit_flac_replaygain(preview).is_err());
        assert_eq!(fs::read(&path)?, flac());

        let new_analysis = self::analyzed(lookalike, &path)?;
        let plan = player.preview_flac_replaygain(&new_analysis)?;
        assert_eq!(
            player.commit_flac_replaygain(plan)?,
            FlacReplayGainCommit::Written
        );
        let after = fs::read(&path)?;
        assert!(after.ends_with(b"untouched synthetic audio frames"));
        assert!(after
            .windows(b"REPLAYGAIN_TRACK_GAIN=-5.25 dB".len())
            .any(|bytes| bytes == b"REPLAYGAIN_TRACK_GAIN=-5.25 dB"));
        assert!(player.preview_flac_replaygain(&new_analysis).is_err()); // Old analyzed descriptor stamp.
        Ok(())
    }

    #[test]
    fn virtual_and_other_destinations_never_fall_back_to_whole_file_write() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("image.flac");
        let wav = dir.path().join("not-flac.wav");
        let sheet = dir.path().join("image.cue");
        for file in [&path, &wav, &sheet] {
            fs::write(file, flac())?;
        }
        let player = Player::new();
        let whole = ddb_playlist::uri_track(path.to_str().unwrap());
        let whole_row = insert(&player, whole.clone())?;
        let whole_gain = analyzed(whole_row, &path)?;
        let approved = player.preview_flac_replaygain(&whole_gain)?;

        let mut cue = whole;
        cue.key.range = TrackRange::new(0, Some(441))?;
        cue.cue = Some(CueRef {
            number: 1,
            sheet_uri: sheet.to_str().unwrap().to_owned(),
            embedded: false,
        });
        let virtual_row = insert(&player, cue)?;
        let virtual_gain = analyzed(virtual_row, &path)?;
        assert!(player.preview_flac_replaygain(&virtual_gain).is_err());
        assert!(player.preview_flac_replaygain(&whole_gain).is_err());
        assert!(player.commit_flac_replaygain(approved).is_err());
        assert_eq!(fs::read(&sheet)?, flac());
        assert_eq!(fs::read(&path)?, flac());

        let wav_row = insert(&player, ddb_playlist::uri_track(wav.to_str().unwrap()))?;
        assert!(player
            .preview_flac_replaygain(&analyzed(wav_row, &wav)?)
            .is_err());
        assert_eq!(fs::read(&wav)?, flac());
        let remote = insert(
            &player,
            ddb_playlist::uri_track("https://example.invalid/other.flac"),
        )?;
        assert!(player
            .preview_flac_replaygain(&analyzed(remote, &path)?)
            .is_err());
        Ok(())
    }
}
