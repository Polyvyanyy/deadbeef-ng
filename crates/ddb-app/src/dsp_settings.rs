//! Opt-in PCM DSP choices. FIR parsing is bounded before the audio worker starts.
#[cfg(feature = "gtk4")]
pub(crate) mod named;
mod rack;
use ddb_audio::{Bs2bPreset, FirImpulse, MAX_IR_WAV_BYTES};
use ddb_core::{
    config::Preferences,
    track_eq::{GlobalSuperEq, SuperEqPreset, TrackEqOverrides},
};
pub(crate) use rack::{Rack, RackStage};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
};

pub(crate) struct Effects {
    pub bs2b: Option<Bs2bPreset>,
    pub fir: io::Result<Option<FirImpulse>>,
    pub graphic_eq: io::Result<GraphicEq>,
    pub rack: io::Result<Option<Rack>>,
}

#[derive(Default)]
pub(crate) struct GraphicEq {
    pub global: GlobalSuperEq,
    pub tracks: TrackEqOverrides,
}

pub(crate) fn eq_preset(preset: SuperEqPreset) -> ddb_audio::EqPreset {
    ddb_audio::EqPreset {
        bands_db: *preset.bands_db(),
        preamp_db: preset.preamp_db(),
    }
}

impl Effects {
    pub fn with_graphic_eq(mut self, prefs: &Preferences) -> Self {
        self.rack = Rack::load(prefs);
        self.graphic_eq = (|| {
            Ok(GraphicEq {
                global: GlobalSuperEq::from_preferences(prefs)?,
                tracks: TrackEqOverrides::from_preferences(prefs)?,
            })
        })();
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Settings {
    pub bs2b: Option<Bs2bPreset>,
    pub fir_wav: Option<PathBuf>,
}

impl Settings {
    pub fn load(prefs: &Preferences) -> Self {
        let dsp = prefs.components.get("dsp");
        let text = |key| {
            dsp.and_then(|component| component.get(key))
                .and_then(|v| v.as_str())
        };
        let bs2b = match text("bs2b") {
            Some("default") => Some(Bs2bPreset::Default),
            Some("chumoy") => Some(Bs2bPreset::ChuMoy),
            Some("janmeier") => Some(Bs2bPreset::JanMeier),
            _ => None,
        };
        Self {
            bs2b,
            fir_wav: text("fir_wav").filter(|s| !s.is_empty()).map(PathBuf::from),
        }
    }

    pub fn prepare(self) -> Effects {
        Effects {
            bs2b: self.bs2b,
            fir: self.fir_wav.as_deref().map(parse_impulse).transpose(),
            graphic_eq: Ok(GraphicEq::default()),
            rack: Ok(None),
        }
    }
}

pub(crate) fn parse_impulse(path: &Path) -> io::Result<FirImpulse> {
    let local = path
        .to_str()
        .filter(|path| path.len() <= 4096 && !path.chars().any(char::is_control))
        .ok_or_else(|| io::Error::other("Select a valid UTF-8 local WAV impulse file"))?;
    if !path.is_absolute() {
        return Err(io::Error::other(
            "A FIR impulse must be a local absolute file",
        ));
    }
    let (source, metadata) = ddb_vfs::open_local_with_metadata(local)
        .map_err(|e| io::Error::other(format!("Cannot open FIR impulse: {e}")))?;
    if metadata.len() > MAX_IR_WAV_BYTES as u64 {
        return Err(io::Error::other("FIR impulse exceeds the supported size"));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    source
        .take(MAX_IR_WAV_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    FirImpulse::from_wav(&bytes).map_err(|e| io::Error::other(format!("Invalid FIR impulse: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn impression() -> Vec<u8> {
        let mut wav = b"RIFF".to_vec();
        wav.extend(38_u32.to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(48_000_u32.to_le_bytes());
        wav.extend(96_000_u32.to_le_bytes());
        wav.extend(2_u16.to_le_bytes());
        wav.extend(16_u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(2_u32.to_le_bytes());
        wav.extend(16384_i16.to_le_bytes()); // one 0.5 coefficient
        wav
    }

    #[test]
    fn pcm_dsp_is_explicit_and_fir_is_validated_as_local_bounded_pcm() -> io::Result<()> {
        let mut prefs = Preferences::default();
        let effects = Settings::load(&prefs).prepare();
        assert_eq!(effects.bs2b, None);
        assert!(effects.fir?.is_none());
        let dir = tempfile::tempdir()?;
        let wav = dir.path().join("impulse.wav");
        std::fs::write(&wav, impression())?;
        prefs.set(Some("dsp"), "bs2b", "janmeier".into());
        prefs.set(Some("dsp"), "fir_wav", wav.to_str().unwrap().into());
        let effects = Settings::load(&prefs).prepare();
        assert_eq!(effects.bs2b, Some(Bs2bPreset::JanMeier));
        let impulse = effects.fir?.unwrap();
        assert_eq!(
            (impulse.sample_rate(), impulse.channels(), impulse.frames()),
            (48_000, 1, 1)
        );
        assert_eq!(std::fs::read(&wav)?, impression());
        prefs.set(
            Some("dsp"),
            "fir_wav",
            "https://example.invalid/impulse.wav".into(),
        );
        assert!(Settings::load(&prefs).prepare().fir.is_err());
        assert!(parse_impulse(Path::new("relative.wav")).is_err());
        std::fs::write(&wav, vec![0; MAX_IR_WAV_BYTES + 1])?;
        assert!(parse_impulse(&wav)
            .unwrap_err()
            .to_string()
            .contains("supported size"));
        Ok(())
    }

    #[cfg(all(feature = "gtk4", feature = "null-output"))]
    #[test]
    fn app_applies_fir_and_crossfeed_to_measured_pcm_not_just_the_saved_values() -> io::Result<()> {
        use ddb_cli::Output;
        use ddb_core::{Command, Control, Player};
        use ddb_gtk4::files::{LiveVisualControl, LiveVisualState, LiveVisualViews};
        use std::{
            sync::{
                atomic::{AtomicBool, Ordering},
                Arc,
            },
            thread,
            time::{Duration, Instant},
        };

        fn tone() -> Vec<u8> {
            let frames = 96_000_u32;
            let bytes = frames * 4;
            let mut wav = b"RIFF".to_vec();
            wav.extend((bytes + 36).to_le_bytes());
            wav.extend(b"WAVEfmt ");
            wav.extend(16_u32.to_le_bytes());
            wav.extend(1_u16.to_le_bytes());
            wav.extend(2_u16.to_le_bytes());
            wav.extend(48_000_u32.to_le_bytes());
            wav.extend(192_000_u32.to_le_bytes());
            wav.extend(4_u16.to_le_bytes());
            wav.extend(16_u16.to_le_bytes());
            wav.extend(b"data");
            wav.extend(bytes.to_le_bytes());
            for n in 0..frames {
                let lane = [16_384_i16, 0, -16_384, 0][((n / 40) % 4) as usize];
                wav.extend(lane.to_le_bytes());
                wav.extend(0_i16.to_le_bytes());
            }
            wav
        }

        fn measure(
            source: &Path,
            prefs: &Preferences,
        ) -> io::Result<([f32; 2], ddb_core::SignalDsp)> {
            let player = Arc::new(Player::new());
            let tab = player.snapshot().active.unwrap();
            let mut row = ddb_playlist::uri_track(source.to_str().unwrap());
            row.tags
                .insert("replaygain_track_gain".into(), vec!["-6.0 dB".into()]);
            player.apply(Command::Insert {
                tab,
                at: None,
                tracks: vec![row],
            })?;
            let entry = player.snapshot().tabs[0].entries[0].id;
            let stop = Arc::new(AtomicBool::new(false));
            let (lens, feed, analyzer) = crate::visualization::attach(stop.clone())?;
            let (output, options, profile) =
                crate::preferences::audio_setup(Some(Output::Null), None, prefs)?;
            let playback = crate::playback::start(
                player.clone(),
                stop.clone(),
                output,
                crate::playback::Startup {
                    output_binding: crate::output_binding::OutputBinding::Ordinary,
                    options,
                    profile,
                    dither: ddb_audio::DitherMode::Off,
                    pcm_rate_policy: Ok(ddb_audio::PcmRatePolicy::Original),
                    pcm_precision_policy: Ok(ddb_audio::PcmPrecisionPolicy::default()),
                    dsp: Settings::load(prefs).prepare().with_graphic_eq(prefs),
                    bookmarks: None,
                    #[cfg(feature = "dsd")]
                    dsd_pcm_fir: Ok(None),
                    headless: false,
                    visual: Some(feed),
                },
            )?;
            lens.set_views(LiveVisualViews {
                levels: true,
                ..Default::default()
            });
            let result = (|| {
                player.apply(Command::PlayEntry(entry))?;
                let until = Instant::now() + Duration::from_secs(4);
                while Instant::now() < until {
                    if let Some(snapshot) = lens.latest() {
                        if let LiveVisualState::Data(data) = &*snapshot {
                            if let Some(levels) = &data.levels {
                                if let [left, right] = levels.channels.as_ref() {
                                    if left.sample_peak > 0.01 {
                                        let observed = player.snapshot();
                                        if let Some(dsp) =
                                            observed.signal_path.as_ref().and_then(|path| path.dsp)
                                        {
                                            return Ok((
                                                [left.sample_peak, right.sample_peak],
                                                dsp,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(io::Error::other(
                    "No actual submitted stereo PCM reached the analyzer",
                ))
            })();
            stop.store(true, Ordering::Release);
            let _ = playback.audio.join();
            let _ = analyzer.join();
            result
        }

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tone.wav");
        let ir = dir.path().join("impulse.wav");
        std::fs::write(&path, tone())?;
        std::fs::write(&ir, impression())?;
        let mut prefs = Preferences::default();
        let (dry, dry_path) = measure(&path, &prefs)?;
        assert_eq!(dry, [0.5, 0.0]);
        assert!(dry_path.submitted.is_empty());
        prefs.set(Some("dsp"), "fir_wav", ir.to_str().unwrap().into());
        let (convolved, fir_path) = measure(&path, &prefs)?;
        assert!(fir_path.prepared.fir_convolver && fir_path.submitted.fir_convolver);
        assert!(
            (convolved[0] - 0.25).abs() <= 1e-6 && convolved[1] == 0.0,
            "{convolved:?}"
        );
        prefs.set(Some("dsp"), "fir_wav", "".into());
        prefs.set(Some("dsp"), "bs2b", "default".into());
        let (crossfed, crossfeed_path) = measure(&path, &prefs)?;
        assert!(crossfed[1] > 0.01, "{crossfed:?}");
        assert!(crossfeed_path.prepared.bs2b && crossfeed_path.submitted.bs2b);
        assert!(crossfeed_path.submitted.dither.is_none());
        prefs.set(Some("dsp"), "bs2b", "off".into());
        GlobalSuperEq {
            enabled: true,
            preset: SuperEqPreset::new([0.0; 18], -6.0)?,
        }
        .write_preferences(&mut prefs)?;
        let (global, _) = measure(&path, &prefs)?;
        assert!(
            (global[0] - 0.5 * 10.0_f32.powf(-6.0 / 20.0)).abs() < 0.005,
            "{global:?}"
        );
        let mut per_track = TrackEqOverrides::default();
        per_track.set(
            ddb_playlist::uri_track(path.to_str().unwrap()).key,
            ddb_core::track_eq::TrackEqOverride::Off,
        )?;
        per_track.write_preferences(&mut prefs)?;
        let (off, _) = measure(&path, &prefs)?;
        assert_eq!(off, dry);

        GlobalSuperEq::default().write_preferences(&mut prefs)?;
        per_track.remove(&ddb_playlist::uri_track(path.to_str().unwrap()).key);
        per_track.write_preferences(&mut prefs)?;
        prefs.set(Some("replaygain"), "source", "track".into());
        prefs.set(Some("replaygain"), "processing", "gain".into());
        let (gain, gain_path) = measure(&path, &prefs)?;
        assert!(
            (gain[0] - 0.5 * 10.0_f32.powf(-6.0 / 20.0)).abs() < 0.005,
            "{gain:?}"
        );
        assert_eq!(gain_path.replaygain, ddb_core::SignalReplayGain::Applied);
        Ok(())
    }
}
