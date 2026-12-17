use super::{
    exact_tracks, filename_program, filename_stem, Dir, FolderPlan, Input, Output, Stamp, MAX_ROWS,
};
use crate::conversion_presets::codecs;
use ddb_converter::{DitherMode, StreamingWave, WavPreset};
use ddb_core::Player;
use ddb_gtk4::files::{
    CodecAvailability, CodecConversionOptions, ConversionCodec, ConversionRequest, DitherSetting,
    FileJob, FileProgress, ReleaseReply, WavePreset,
};
use ddb_plugin_api::{
    AudioMut, Decoder, Encoding, EntryId, Format, PcmRackDither, PcmRackPreferences, TrackKey,
};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::Ordering,
    time::Duration,
};

#[derive(Default)]
pub(super) struct State {
    next: u64,
    pending: Option<Plan>,
}

struct Source {
    input: Input,
    format: Format,
    bounds: (u64, u64),
    gain: f32,
}

struct MediaOutput {
    file: usize,
    source: std::ops::Range<usize>,
    target: Format,
    dither: DitherMode,
    cue: Option<usize>,
}

struct FolderArt {
    source: PathBuf,
    stamp: Stamp,
    output: usize,
}

struct Plan {
    options: CodecConversionOptions,
    rows: Vec<(EntryId, TrackKey)>,
    sources: Vec<Source>,
    folder: Dir,
    files: Vec<Output>,
    dirs: FolderPlan,
    media: Vec<MediaOutput>,
    art: Vec<FolderArt>,
    codec: ConversionCodec,
    rack: Option<DspSnapshot>,
}

fn expired() -> io::Error {
    io::Error::other("Converter preview changed; preview the selection again")
}
fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Conversion cancelled")
}
fn checkpoint(job: &FileJob) -> io::Result<()> {
    if job.cancel.load(Ordering::Acquire) {
        Err(cancelled())
    } else {
        Ok(())
    }
}

fn dither(setting: DitherSetting) -> DitherMode {
    match setting {
        DitherSetting::Off => DitherMode::Off,
        DitherSetting::Tpdf => DitherMode::Tpdf,
        DitherSetting::NoiseShaped => DitherMode::NoiseShaped,
    }
}

fn target(codec: &ConversionCodec, format: Format, dither: DitherMode) -> io::Result<Format> {
    let wave = match codec {
        ConversionCodec::Wave(WavePreset::Preserve) => WavPreset::Preserve,
        ConversionCodec::Wave(WavePreset::Pcm16)
        | ConversionCodec::Mp3V0
        | ConversionCodec::Mp3Cbr320
        | ConversionCodec::Opus
        | ConversionCodec::Vorbis => WavPreset::Pcm16(dither),
        ConversionCodec::Wave(WavePreset::Pcm24)
        | ConversionCodec::AacM4a
        | ConversionCodec::Alac => WavPreset::Pcm24(dither),
        ConversionCodec::Wave(WavePreset::Pcm32) => WavPreset::Pcm32(dither),
        ConversionCodec::Wave(WavePreset::Float32) => WavPreset::Float32,
        ConversionCodec::Flac => match format.encoding {
            Encoding::S32 {
                valid_bits: 8 | 16 | 24 | 32,
            } => WavPreset::Preserve,
            _ => WavPreset::Pcm24(dither),
        },
        ConversionCodec::WavPack | ConversionCodec::Command { .. } => WavPreset::Preserve,
    };
    Ok(wave.inspect(format)?.format)
}

fn open(input: &Input) -> io::Result<Box<dyn Decoder>> {
    if let Some(path) = &input.canonical {
        if ddb_vfs::local_path(&input.track.key.uri)?.canonicalize()? != *path {
            return Err(expired());
        }
    }
    let opened = crate::playback::open_bookmark_source(&input.track)?;
    if Stamp::from(&opened.metadata) != input.stamp {
        return Err(expired());
    }
    Ok(opened.decoder)
}

fn rg(track: &ddb_plugin_api::Track) -> f32 {
    let number = |key: &str| {
        track
            .tags
            .iter()
            .find(|(field, _)| field.eq_ignore_ascii_case(key))
            .and_then(|(_, values)| values.first())
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite())
    };
    let gain = number("replaygain_track_gain")
        .or_else(|| number("replaygain_album_gain"))
        .unwrap_or_default();
    let peak = number("replaygain_track_peak")
        .or_else(|| number("replaygain_album_peak"))
        .unwrap_or_default();
    let linear = 10.0_f32.powf(gain.clamp(-60.0, 60.0) / 20.0);
    if peak > 0.0 {
        linear.min(1.0 / peak)
    } else {
        linear
    }
}

struct DspSnapshot {
    chain: ddb_audio::PcmDspChain,
    global: Option<ddb_core::track_eq::SuperEqPreset>,
    tracks: ddb_core::track_eq::TrackEqOverrides,
}

impl DspSnapshot {
    fn load(prefs: &ddb_core::config::Preferences, rack: &PcmRackPreferences) -> io::Result<Self> {
        use ddb_core::device_profiles::{DeviceProfiles, OutputBackend};
        use ddb_core::track_eq::{GlobalSuperEq, TrackEqOverrides};
        let output = prefs.components.get("output");
        let backend = |key| {
            output
                .and_then(|section| section.get(key))
                .and_then(|value| value.as_str())
        };
        let driver = match backend("device_backend").or_else(|| backend("backend")) {
            Some("alsa") => OutputBackend::Alsa,
            Some("null") => OutputBackend::Null,
            _ => OutputBackend::PipeWire,
        };
        let profiles = DeviceProfiles::from_preferences(prefs)?;
        let profile = profiles
            .resolve(driver, backend("device"), prefs)
            .map_err(io::Error::other)?;
        let peq = profile
            .profile()
            .peq
            .as_ref()
            .map(crate::playback::peq_preset);
        Ok(Self {
            chain: crate::dsp_settings::prepare_pcm_rack(rack, peq.as_ref())?,
            global: GlobalSuperEq::from_preferences(prefs)?.active_preset(),
            tracks: TrackEqOverrides::from_preferences(prefs)?,
        })
    }
}

fn rack(
    rack: Option<&DspSnapshot>,
    format: Format,
    key: &TrackKey,
) -> io::Result<Option<ddb_audio::PreparedPcmRack>> {
    let Some(rack) = rack else {
        return Ok(None);
    };
    let graphic = rack
        .tracks
        .resolve(key, rack.global)
        .map(crate::dsp_settings::eq_preset);
    ddb_audio::PreparedPcmRack::prepare(&rack.chain, format, graphic).map(Some)
}

fn dither_mode(
    options: &CodecConversionOptions,
    rack: &Option<ddb_audio::PreparedPcmRack>,
) -> DitherMode {
    if options.dither != DitherSetting::Off {
        return dither(options.dither);
    }
    match rack.as_ref().and_then(ddb_audio::PreparedPcmRack::dither) {
        Some(PcmRackDither::Tpdf) => DitherMode::Tpdf,
        Some(PcmRackDither::NoiseShaped) => DitherMode::NoiseShaped,
        None => DitherMode::Off,
    }
}

impl super::Converter {
    pub(crate) fn release(
        &self,
        player: &Player,
        store: &Path,
        request: ConversionRequest,
        rack: PcmRackPreferences,
    ) -> io::Result<ReleaseReply> {
        match request {
            ConversionRequest::Presets => Ok(ReleaseReply::ConversionPresets(codecs::load(store)?)),
            ConversionRequest::SavePreset(edit) => {
                let _settings = self.release.lock().map_err(|_| expired())?;
                codecs::save(store, edit)?;
                Ok(ReleaseReply::ConversionPresets(codecs::load(store)?))
            }
            ConversionRequest::RemovePreset { id } => {
                let _settings = self.release.lock().map_err(|_| expired())?;
                codecs::remove(store, &id)?;
                Ok(ReleaseReply::ConversionPresets(codecs::load(store)?))
            }
            ConversionRequest::Preview { options, job } => {
                if checkpoint(&job).is_err() {
                    return Ok(ReleaseReply::ConversionPreviewCancelled);
                }
                let (ticket, preset) = {
                    let mut state = self.release.lock().map_err(|_| expired())?;
                    state.next = state.next.checked_add(1).ok_or_else(expired)?;
                    state.pending = None;
                    let preset = codecs::load(store)?
                        .into_iter()
                        .find(|p| p.id == options.preset_id)
                        .ok_or_else(|| io::Error::other("Select an available encoder preset"))?;
                    (state.next, preset)
                };
                if let CodecAvailability::Missing { program, package } = preset.availability {
                    return Err(io::Error::other(match package {
                        Some(package) => format!("Encoder {program} not found; install {package}"),
                        None => format!("Encoder {program} not found"),
                    }));
                }
                let dsp = if options.dsp_rack {
                    let prefs = ddb_core::config::Preferences::load(
                        &store.with_file_name("preferences.json"),
                    )?;
                    Some(DspSnapshot::load(&prefs, &rack)?)
                } else {
                    None
                };
                let prepared = match Plan::preview(player, options, preset.codec, dsp, &job) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        return Ok(ReleaseReply::ConversionPreviewCancelled);
                    }
                    result => result?,
                };
                let outputs = prepared
                    .files
                    .iter()
                    .map(|output| prepared.folder.display.join(output.relative_path()))
                    .collect();
                let mut state = self.release.lock().map_err(|_| expired())?;
                if state.next != ticket {
                    return Err(expired());
                }
                if checkpoint(&job).is_err() {
                    return Ok(ReleaseReply::ConversionPreviewCancelled);
                }
                state.pending = Some(prepared);
                Ok(ReleaseReply::ConversionPreview { ticket, outputs })
            }
            ConversionRequest::Discard { ticket } => {
                let mut state = self.release.lock().map_err(|_| expired())?;
                if ticket == state.next {
                    state.pending = None;
                }
                Ok(ReleaseReply::Done)
            }
            ConversionRequest::Run { ticket, job } => {
                let prepared = {
                    let mut state = self.release.lock().map_err(|_| expired())?;
                    if state.next != ticket {
                        return Err(expired());
                    }
                    state.pending.take().ok_or_else(expired)?
                };
                prepared.run(player, &job).map(ReleaseReply::ConversionDone)
            }
        }
    }
}

impl Plan {
    fn preview(
        player: &Player,
        options: CodecConversionOptions,
        codec: ConversionCodec,
        settings: Option<DspSnapshot>,
        job: &FileJob,
    ) -> io::Result<Self> {
        checkpoint(job)?;
        if options.rows.is_empty() || options.rows.len() > MAX_ROWS {
            return Err(io::Error::other("Select between 1 and 256 playlist rows"));
        }
        if options.write_cue && (!options.merge || options.rows.len() > 99) {
            return Err(io::Error::other(
                "CUE export needs a merge of at most 99 tracks",
            ));
        }
        let rows = options
            .rows
            .iter()
            .map(|row| (row.entry, row.key.clone()))
            .collect::<Vec<_>>();
        let tracks = exact_tracks(player, &rows)?;
        let folder = Dir::read(&options.folder)?;
        let naming = filename_program(options.filename_pattern.as_deref())?;
        let paths = tracks
            .iter()
            .map(|row| {
                checkpoint(job)?;
                let path = ddb_vfs::local_path(&row.track.key.uri)?;
                if !path.is_absolute() {
                    return Err(io::Error::other(
                        "Converter needs a local absolute media path",
                    ));
                }
                ddb_vfs::canonicalize_local_path(&path)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let directories = if options.preserve_structure {
            super::folders::source_relatives(&paths)?
        } else {
            vec![PathBuf::new(); paths.len()]
        };
        let mut sources = Vec::with_capacity(rows.len());
        let mut formats = Vec::with_capacity(rows.len());
        let mut names = Vec::with_capacity(rows.len());
        let total = paths.len();
        for (completed, ((row, path), directory)) in tracks.into_iter().zip(&paths).zip(directories).enumerate() {
            checkpoint(job)?;
            job.publish(FileProgress {
                completed,
                total,
                current: path.file_name().map(|name| name.to_string_lossy().into_owned()),
                item_permille: None,
            });
            let meta = ddb_vfs::local_metadata(path)?;
            if !meta.is_file() {
                return Err(io::Error::other("Converter needs a regular media file"));
            }
            let name = if options.sanitize_filenames || naming.is_none() {
                filename_stem(naming.as_ref(), &row, path)?
            } else {
                let program = naming.as_ref().ok_or_else(expired)?;
                let rendered = program
                    .render(&ddb_core::tf::Context {
                        track: Some(&row.track),
                        playlist: Some(&row.playlist),
                        list_index: Some(row.position),
                        list_total: Some(row.total),
                        suppress_dynamic: true,
                        ..Default::default()
                    })?
                    .text
                    .trim()
                    .to_owned();
                if rendered.is_empty()
                    || matches!(rendered.as_str(), "." | "..")
                    || rendered.contains('/')
                    || rendered.len() > 220
                    || rendered.chars().any(char::is_control)
                {
                    return Err(io::Error::other(
                        "Filename template must produce a single usable name",
                    ));
                }
                rendered
            };
            names.push((directory, name));
            let input = Input {
                track: row.track,
                stamp: Stamp::from(&meta),
                canonical: Some(path.clone()),
            };
            let gain = if options.replay_gain {
                rg(&input.track)
            } else {
                1.0
            };
            let decoder = open(&input)?;
            let format = decoder.format();
            if format.encoding == Encoding::DsdMsb {
                return Err(io::Error::other(
                    "Native DSD is not PCM and cannot be exported as a WAVE stream",
                ));
            }
            let range = input.track.key.range;
            let end = range
                .end
                .or_else(|| decoder.total_frames())
                .ok_or_else(|| io::Error::other("Converter needs a finite source"))?;
            if end <= range.start || decoder.total_frames().is_some_and(|frames| end > frames) {
                return Err(io::Error::other(
                    "The selected track range is outside the source",
                ));
            }
            let processing = rack(settings.as_ref(), format, &input.track.key)?;
            let processed = processing
                .as_ref()
                .map(ddb_audio::PreparedPcmRack::output_format)
                .unwrap_or(format);
            let mode = dither_mode(&options, &processing);
            formats.push((target(&codec, processed, mode)?, mode));
            sources.push(Source {
                input,
                format,
                bounds: (range.start, end),
                gain,
            });
        }
        let mut media = Vec::new();
        let mut files = Vec::new();
        let mut used = HashSet::new();
        let mut push = |directory: &Path, name: String| -> io::Result<usize> {
            let relative = directory.join(&name);
            if !used.insert(relative.to_string_lossy().to_lowercase()) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Two planned files use {}", relative.display()),
                ));
            }
            let index = files.len();
            files.push(Output {
                directory: directory.to_owned(),
                name,
            });
            Ok(index)
        };
        let extension = codecs::extension(&codec);
        let count = if options.merge { 1 } else { sources.len() };
        for offset in 0..count {
            let (directory, stem) = &names[offset];
            let (format, dither) = formats[offset];
            let range = if options.merge {
                0..sources.len()
            } else {
                offset..offset + 1
            };
            if formats[range.clone()]
                .iter()
                .any(|&(other, _)| other != format)
            {
                return Err(io::Error::other("Merged tracks need the same output sample rate, layout and precision; use rack resampling or an explicit WAV preset"));
            }
            let file = push(directory, format!("{stem}.{extension}"))?;
            let cue = if options.write_cue {
                Some(push(directory, format!("{stem}.cue"))?)
            } else {
                None
            };
            media.push(MediaOutput {
                file,
                source: range,
                target: format,
                dither,
                cue,
            });
        }
        let mut art = Vec::new();
        if options.copy_folder_art {
            let mut folders = BTreeMap::new();
            for (source, (directory, _)) in paths.iter().zip(&names) {
                let directory = if options.merge {
                    &names[0].0
                } else {
                    directory
                };
                folders.insert(
                    (
                        source.parent().ok_or_else(expired)?.to_path_buf(),
                        directory.clone(),
                    ),
                    (),
                );
            }
            for ((source, directory), ()) in folders {
                for entry in fs::read_dir(&source)? {
                    let entry = entry?;
                    let name = entry.file_name().into_string().unwrap_or_default();
                    if !matches!(
                        Path::new(&name)
                            .extension()
                            .and_then(|s| s.to_str())
                            .map(str::to_ascii_lowercase)
                            .as_deref(),
                        Some("jpg" | "png")
                    ) {
                        continue;
                    }
                    let meta = fs::symlink_metadata(entry.path())?;
                    if !meta.is_file() {
                        continue;
                    }
                    if art.len() >= 1_024 {
                        return Err(io::Error::other("Too many folder artwork files"));
                    }
                    let out = push(&directory, name)?;
                    art.push(FolderArt {
                        source: entry.path(),
                        stamp: Stamp::from(&meta),
                        output: out,
                    });
                }
            }
        }
        let root = folder.guarded()?;
        let dirs = FolderPlan::capture(&root, &files)?;
        dirs.check_destinations(&root, &files)?;
        Ok(Self {
            options,
            rows,
            sources,
            folder,
            files,
            dirs,
            media,
            art,
            codec,
            rack: settings,
        })
    }

    fn run(self, player: &Player, job: &FileJob) -> io::Result<Vec<PathBuf>> {
        exact_tracks(player, &self.rows)?;
        checkpoint(job)?;
        let root = self.folder.guarded()?;
        self.dirs.check_destinations(&root, &self.files)?;
        for source in &self.sources {
            let _ = open(&source.input)?;
            checkpoint(job)?;
        }
        for art in &self.art {
            if Stamp::from(&fs::symlink_metadata(&art.source)?) != art.stamp {
                return Err(expired());
            }
        }
        let cwd = tempfile::tempdir()?;
        let mut staged = Vec::<(usize, PathBuf)>::new();
        let total = self.sources.len();
        for (index, media) in self.media.iter().enumerate() {
            let path = cwd.path().join(format!("audio-{index}.wav"));
            let mut wave = StreamingWave::create(&path, media.target, media.dither)?;
            let mut points = Vec::new();
            for seq in media.source.clone() {
                points.push(wave.frames());
                self.convert_source(seq, &mut wave, media, job)?;
                job.publish(FileProgress {
                    completed: seq + 1,
                    total,
                    current: None,
                    item_permille: None,
                });
            }
            wave.finish()?;
            let encoded = cwd.path().join(format!(
                "encoded-{index}.{}",
                codecs::extension(&self.codec)
            ));
            let path = if let Some(mut command) = codecs::command(&self.codec, &path, &encoded)? {
                let mut child = command
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()?;
                loop {
                    if let Err(error) = checkpoint(job) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(error);
                    }
                    if let Some(status) = child.try_wait()? {
                        if !status.success() {
                            return Err(io::Error::other(format!("Encoder exited with {status}")));
                        }
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                let m = fs::symlink_metadata(&encoded)?;
                if !m.is_file() || m.len() == 0 {
                    return Err(io::Error::other(
                        "Encoder did not write a regular output file",
                    ));
                }
                encoded
            } else {
                path
            };
            self.metadata(media.source.start, &path)?;
            staged.push((media.file, path));
            if let Some(cue_index) = media.cue {
                let cue_path = cwd.path().join(format!("audio-{index}.cue"));
                self.cue(media, &points, &cue_path)?;
                staged.push((cue_index, cue_path));
            }
        }
        let opened = self.dirs.materialize(&root, &self.files, &job.cancel)?;
        let mut publish = Vec::new();
        for (index, path) in staged
            .iter()
            .map(|(index, path)| (*index, path.as_path()))
            .chain(
                self.art
                    .iter()
                    .map(|art| (art.output, art.source.as_path())),
            )
        {
            let output = &self.files[index];
            let dir = opened.directory(&output.directory)?;
            let target = dir.child_path(OsStr::new(&output.name))?;
            let folder = target.parent().ok_or_else(expired)?;
            let mut temp = tempfile::NamedTempFile::new_in(folder)?;
            let mut input = fs::File::open(path)?;
            if let Some(art) = self.art.iter().find(|art| art.output == index) {
                if Stamp::from(&input.metadata()?) != art.stamp {
                    return Err(expired());
                }
            }
            use std::io::Read;
            let mut block = vec![0; 256 * 1024];
            loop {
                checkpoint(job)?;
                let read = input.read(&mut block)?;
                if read == 0 {
                    break;
                }
                temp.write_all(&block[..read])?;
            }
            temp.as_file().sync_all()?;
            publish.push((index, target, temp));
        }
        exact_tracks(player, &self.rows)?;
        checkpoint(job)?;
        let mut finished = Vec::new();
        for (index, target, staged) in publish {
            let output = &self.files[index];
            let result = self
                .dirs
                .recheck_leaf(&root, &opened, output)
                .and_then(|()| {
                    staged
                        .persist_noclobber(target)
                        .map(|_| ())
                        .map_err(io::Error::from)
                });
            if let Err(error) = result {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "{}: {error}; {} files were saved",
                        output.relative_path().display(),
                        finished.len()
                    ),
                ));
            }
            finished.push(self.folder.display.join(output.relative_path()));
        }
        Ok(finished)
    }

    fn convert_source(
        &self,
        seq: usize,
        wave: &mut StreamingWave,
        media: &MediaOutput,
        job: &FileJob,
    ) -> io::Result<()> {
        let source = &self.sources[seq];
        let mut decoder = open(&source.input)?;
        if decoder.format() != source.format {
            return Err(expired());
        }
        let (start, end) = source.bounds;
        if decoder.position() != start {
            decoder.seek(start)?;
        }
        if decoder.position() != start {
            return Err(io::Error::other("Could not seek precisely to track range"));
        }
        let mut rack = rack(self.rack.as_ref(), source.format, &source.input.track.key)?;
        let channels = usize::from(source.format.channels);
        let mut ints = vec![0; 4096 * channels];
        let mut floats = vec![0.0; 4096 * channels];
        let mut out = Vec::new();
        let mut pos = start;
        let total = self.sources.len();
        let display = source
            .input
            .canonical
            .as_deref()
            .unwrap_or_else(|| Path::new(&source.input.track.key.uri));
        let mut reported = 0;
        while pos < end {
            checkpoint(job)?;
            let frames = ((end - pos).min(4096)) as usize;
            let n = match source.format.encoding {
                Encoding::F32 => decoder.read(AudioMut::F32(&mut floats[..frames * channels]))?,
                Encoding::S32 { .. } => {
                    decoder.read(AudioMut::S32(&mut ints[..frames * channels]))?
                }
                Encoding::DsdMsb => return Err(io::Error::other("Converter needs PCM")),
            };
            if n == 0 || n > frames {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Source ended before the previewed boundary",
                ));
            }
            let count = n * channels;
            if rack.is_none()
                && source.gain == 1.0
                && matches!(source.format.encoding, Encoding::S32 { .. })
            {
                let narrow = match (source.format.encoding, media.target.encoding) {
                    (Encoding::S32 { valid_bits: input }, Encoding::S32 { valid_bits: output }) => {
                        input > output
                    }
                    _ => false,
                };
                wave.push_s32(&ints[..count], narrow)?;
            } else {
                let samples = &mut floats[..count];
                if matches!(source.format.encoding, Encoding::S32 { .. }) {
                    for (sample, integer) in samples.iter_mut().zip(&ints[..count]) {
                        *sample = (f64::from(*integer) / 2_147_483_648.0) as f32;
                    }
                }
                for sample in samples.iter_mut() {
                    *sample *= source.gain;
                }
                if let Some(rack) = &mut rack {
                    out.clear();
                    rack.push(samples, &mut out)?;
                    wave.push_f32(&out)?;
                } else {
                    wave.push_f32(samples)?;
                }
            }
            pos += n as u64;
            let fraction = (((pos - start) as u128 * 1000) / u128::from(end - start)) as u16;
            if fraction >= reported + 10 {
                reported = fraction;
                job.publish(FileProgress {
                    completed: seq,
                    total,
                    current: Some(display.display().to_string()),
                    item_permille: Some(fraction),
                });
            }
        }
        if let Some(rack) = &mut rack {
            out.clear();
            rack.finish(&mut out)?;
            wave.push_f32(&out)?;
        }
        Ok(())
    }

    fn metadata(&self, index: usize, output: &Path) -> io::Result<()> {
        let source = &self.sources[index].input;
        let tags: ddb_plugin_api::TagMap = if self.options.copy_tags {
            source
                .track
                .tags
                .iter()
                .filter(|(key, _)| {
                    !matches!(
                        key.as_str(),
                        "duration"
                            | "duration_ms"
                            | "size"
                            | "bits_per_sample"
                            | "bitrate"
                            | "samplerate"
                            | "channels"
                    )
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        } else {
            Default::default()
        };
        let artwork = if self.options.copy_cover {
            let path = source.canonical.as_ref().ok_or_else(expired)?;
            let mut pictures = Vec::new();
            for kind in [3, 4] {
                if let Some(image) = ddb_tags::read_artwork_path(path, kind)? {
                    pictures.push(image);
                }
            }
            (!pictures.is_empty()).then_some(pictures)
        } else {
            None
        };
        if !tags.is_empty() || artwork.is_some() {
            ddb_tags::write_path(
                output,
                &ddb_tags::Edit {
                    tags,
                    artwork,
                    target: None,
                },
            )?;
        }
        Ok(())
    }

    fn cue(&self, output: &MediaOutput, points: &[u64], path: &Path) -> io::Result<()> {
        let mut file = fs::File::options()
            .create_new(true)
            .write(true)
            .open(path)?;
        let label = |text: &str| text.replace(['"', '\r', '\n'], " ");
        let kind = match self.codec {
            ConversionCodec::Mp3V0 | ConversionCodec::Mp3Cbr320 => "MP3",
            _ => "WAVE",
        };
        writeln!(
            file,
            "FILE \"{}\" {kind}",
            label(&self.files[output.file].name)
        )?;
        for (ordinal, (seq, &sample)) in output.source.clone().zip(points).enumerate() {
            let cue = sample.saturating_mul(75) / u64::from(output.target.rate);
            writeln!(file, "  TRACK {:02} AUDIO", ordinal + 1)?;
            for (key, rem) in [("title", "TITLE"), ("artist", "PERFORMER")] {
                if let Some(tag) = self.sources[seq]
                    .input
                    .track
                    .tags
                    .get(key)
                    .and_then(|tag| tag.first())
                {
                    writeln!(file, "    {rem} \"{}\"", label(tag))?;
                }
            }
            writeln!(
                file,
                "    INDEX 01 {:02}:{:02}:{:02}",
                cue / 4500,
                (cue / 75) % 60,
                cue % 75
            )?;
        }
        file.sync_all()
    }
}
