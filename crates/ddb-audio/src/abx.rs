//! Bounded, level-matched PCM ABX playback with a shared sample cursor.

use ddb_dsp::db_to_linear;
use ddb_plugin_api::{Encoding, Format, Render, RenderReport, WireEncoding, WireFormat};
use std::{
    fs::File,
    io::{self, Read},
    mem::size_of,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
};

pub const MAX_ABX_SECONDS: u32 = 30;
pub const MAX_ABX_PAIR_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_ABX_TRIALS: u16 = 256;
const NO_SEEK: u64 = u64::MAX;
const NOT_HEARD: usize = usize::MAX;
const LISTEN_MASK: usize = 3;
const SECRET_BIT: usize = 4;
const TRIAL_SHIFT: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbxListen {
    A,
    B,
    /// Concealed A or B for this trial.
    X,
    /// The other excerpt, also concealed, on the same frame cursor.
    Y,
}

impl AbxListen {
    fn index(self) -> usize {
        match self {
            Self::A => 0,
            Self::B => 1,
            Self::X => 2,
            Self::Y => 3,
        }
    }

    fn from_route(route: usize) -> Self {
        match route & LISTEN_MASK {
            1 => Self::B,
            2 => Self::X,
            3 => Self::Y,
            _ => Self::A,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbxAnswer {
    A,
    B,
}

/// PCM excerpt and its measured integrated loudness. The caller must measure
/// exactly these frames, using the same loudness method for both excerpts.
pub struct AbxExcerpt {
    pub format: Format,
    pub samples: Vec<f32>,
    pub integrated_lufs: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AbxResult {
    pub correct: u16,
    pub trials: u16,
    pub p_value: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AbxProgress {
    pub listening: AbxListen,
    /// Frames submitted by the renderer, not the device's hardware clock.
    pub position_frames: u64,
    pub length_frames: u64,
    pub paused: bool,
    pub answered: u16,
    pub trials: u16,
    /// No scores or answer history are exposed until all trials are answered.
    pub result: Option<AbxResult>,
}

/// One-sided probability of obtaining at least `correct` successes in
/// `trials` fair trials. Evaluates the finite binomial tail, not a Gaussian
/// approximation.
pub fn abx_binomial_p(correct: u16, trials: u16) -> Option<f64> {
    if trials == 0 || trials > MAX_ABX_TRIALS || correct > trials {
        return None;
    }
    if correct == 0 {
        return Some(1.0);
    }
    // Start at the extreme tail so very small probabilities are never
    // computed by subtracting a rounded number close to one.
    let mut mass = 0.5_f64.powi(i32::from(trials));
    let mut tail = mass;
    for k in (correct + 1..=trials).rev() {
        mass *= f64::from(k) / f64::from(trials - k + 1);
        tail += mass;
    }
    Some(tail.min(1.0))
}

fn bad(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

pub(crate) fn abx_pcm_format(format: Format) -> io::Result<Format> {
    format.validate()?;
    if format.encoding == Encoding::DsdMsb
        || !matches!(
            (format.channels, format.channel_mask),
            // Preserve mono WAV's front-left layout without mapping it to center.
            (1, 0 | 1 | 4) | (2, 0 | 3)
        )
        || !(8_000..=192_000).contains(&format.rate)
    {
        return Err(bad("ABX requires mono/stereo PCM at 8–192 kHz"));
    }
    Ok(Format {
        encoding: Encoding::F32,
        ..format
    })
}

pub(crate) fn abx_sample_count(format: Format, frames: u64) -> io::Result<usize> {
    let channels = u64::from(format.channels);
    let max_samples = (MAX_ABX_PAIR_BYTES / (2 * size_of::<f32>())) as u64;
    if frames == 0
        || frames > u64::from(format.rate) * u64::from(MAX_ABX_SECONDS)
        || frames > max_samples / channels
    {
        return Err(bad("ABX excerpts are empty or exceed the preview limits"));
    }
    Ok((frames * channels) as usize)
}

struct PreparedPair {
    wire: WireFormat,
    frames: u64,
    a: Box<[f32]>,
    b: Box<[f32]>,
}

impl PreparedPair {
    fn new(mut a: AbxExcerpt, mut b: AbxExcerpt) -> io::Result<Self> {
        if a.format != b.format || a.samples.len() != b.samples.len() {
            return Err(bad("ABX excerpts must have the same format and duration"));
        }
        if a.format.encoding != Encoding::F32 {
            return Err(bad("ABX requires explicitly prepared float PCM excerpts"));
        }
        let format = abx_pcm_format(a.format)?;
        let channels = usize::from(format.channels);
        if a.samples.len() % channels != 0 {
            return Err(bad("ABX excerpts must contain whole PCM frames"));
        }
        let frames = a.samples.len() / channels;
        abx_sample_count(format, frames as u64)?;
        if !(-100.0..=24.0).contains(&a.integrated_lufs)
            || !(-100.0..=24.0).contains(&b.integrated_lufs)
        {
            return Err(bad(
                "ABX requires finite measured loudness for both excerpts",
            ));
        }
        fn peak(samples: &[f32]) -> io::Result<f64> {
            let mut peak = 0.0_f64;
            for &value in samples {
                if !value.is_finite() {
                    return Err(bad("ABX excerpt contains a non-finite sample"));
                }
                peak = peak.max(f64::from(value).abs());
            }
            if peak == 0.0 {
                return Err(bad("ABX cannot level-match a silent excerpt"));
            }
            Ok(peak)
        }

        let target = a.integrated_lufs.min(b.integrated_lufs);
        let gain_a = db_to_linear(target - a.integrated_lufs);
        let gain_b = db_to_linear(target - b.integrated_lufs);
        let max_peak = (peak(&a.samples)? * gain_a).max(peak(&b.samples)? * gain_b);
        let headroom = (1.0 / max_peak).min(1.0);
        for (samples, gain) in [(&mut a.samples, gain_a), (&mut b.samples, gain_b)] {
            for sample in samples {
                *sample = (f64::from(*sample) * gain * headroom) as f32;
            }
        }

        Ok(Self {
            wire: WireFormat {
                rate: format.rate,
                channels: format.channels,
                channel_mask: format.channel_mask,
                encoding: WireEncoding::F32Le,
            },
            frames: frames as u64,
            a: a.samples.into_boxed_slice(),
            b: b.samples.into_boxed_slice(),
        })
    }
}

struct Control {
    // The private bit never crosses the public controller/renderer interfaces.
    // Store public mode, private lane, and trial number in one atomic snapshot.
    route: AtomicUsize,
    heard_trial: AtomicUsize,
    renderer_leased: AtomicBool,
    paused: AtomicBool,
    cursor: AtomicU64,
    pending_seek: AtomicU64,
}

/// Blind session controller. The renderer sees only its private routing bit,
/// and UI-facing methods expose only the public A/B/X/Y selection.
pub struct AbxSession {
    pair: Arc<PreparedPair>,
    control: Arc<Control>,
    assignments: [u8; MAX_ABX_TRIALS as usize / 8],
    goal: u16,
    answered: u16,
    correct: u16,
}

impl AbxSession {
    /// Prepare matched excerpts and obtain private trial bits from Linux OS
    /// entropy. Call from a worker; opening the audio output is separate.
    pub fn prepare(a: AbxExcerpt, b: AbxExcerpt, trials: u16) -> io::Result<Self> {
        let mut assignments = [0_u8; MAX_ABX_TRIALS as usize / 8];
        File::open("/dev/urandom")?.read_exact(&mut assignments)?;
        Self::with_assignments(a, b, trials, assignments)
    }

    fn with_assignments(
        a: AbxExcerpt,
        b: AbxExcerpt,
        trials: u16,
        assignments: [u8; MAX_ABX_TRIALS as usize / 8],
    ) -> io::Result<Self> {
        if !(1..=MAX_ABX_TRIALS).contains(&trials) {
            return Err(bad("ABX trial count must be 1–256"));
        }
        let pair = Arc::new(PreparedPair::new(a, b)?);
        let route = if assignments[0] & 1 == 1 {
            SECRET_BIT
        } else {
            0
        };
        Ok(Self {
            pair,
            control: Arc::new(Control {
                route: AtomicUsize::new(route),
                heard_trial: AtomicUsize::new(NOT_HEARD),
                renderer_leased: AtomicBool::new(false),
                paused: AtomicBool::new(false),
                cursor: AtomicU64::new(0),
                pending_seek: AtomicU64::new(NO_SEEK),
            }),
            assignments,
            goal: trials,
            answered: 0,
            correct: 0,
        })
    }

    pub fn wire_format(&self) -> WireFormat {
        self.pair.wire
    }

    /// Borrow one output renderer at a time. Drop the previous renderer before
    /// reconnecting an output; the next renderer resumes from the same cursor.
    pub fn renderer(&self) -> io::Result<AbxRender> {
        if self.control.renderer_leased.swap(true, Ordering::AcqRel) {
            return Err(bad("an ABX renderer is already connected"));
        }
        Ok(AbxRender {
            pair: self.pair.clone(),
            control: self.control.clone(),
            cursor: self.control.cursor.load(Ordering::Acquire) as usize,
        })
    }

    pub(crate) fn check_audible_frame(&self, frame: u64) -> io::Result<()> {
        if frame >= self.pair.frames {
            return Err(bad("ABX seek needs a frame inside the common excerpt"));
        }
        Ok(())
    }

    // Acquire the lease before replacing the public cursor, so a render
    // already attached to another output can never be repositioned here.
    pub(crate) fn renderer_from_frame(&self, frame: u64) -> io::Result<AbxRender> {
        self.check_audible_frame(frame)?;
        let mut render = self.renderer()?;
        render.cursor = frame as usize;
        self.control.pending_seek.store(NO_SEEK, Ordering::Release);
        self.control.cursor.store(frame, Ordering::Release);
        Ok(render)
    }

    pub fn select(&self, source: AbxListen) -> io::Result<()> {
        if self.answered == self.goal {
            return Err(bad("ABX trials are complete"));
        }
        // Only answer(&mut self) can change the trial bits, so there is no
        // concurrent writer to them while this shared reference is in use.
        let trial = self.control.route.load(Ordering::Acquire) & !LISTEN_MASK;
        self.control
            .route
            .store(trial | source.index(), Ordering::Release);
        Ok(())
    }

    pub fn set_paused(&self, paused: bool) {
        if self.answered != self.goal {
            self.control.paused.store(paused, Ordering::Release);
        }
    }

    pub fn seek_frame(&self, frame: u64) -> io::Result<()> {
        if frame > self.pair.frames {
            return Err(bad("ABX seek is outside the common excerpt"));
        }
        self.control.pending_seek.store(frame, Ordering::Release);
        Ok(())
    }

    /// Reset only the audio position; the trial stays blind and unchanged.
    pub fn rewind(&self) {
        self.control.pending_seek.store(0, Ordering::Release);
    }

    /// Whether at least one X frame has been rendered for the current
    /// unanswered trial. Does not reveal the reference behind X or certify
    /// that the device has played the rendered frame.
    pub fn can_answer(&self) -> bool {
        self.answered < self.goal
            && self.control.heard_trial.load(Ordering::Acquire) == usize::from(self.answered)
    }

    /// Answer whether X was A or B after X has rendered. Listening only to Y
    /// does not qualify. Correctness is not returned here; both choices start
    /// the next trial in the public A mode.
    pub fn answer(&mut self, answer: AbxAnswer) -> io::Result<()> {
        let trial = usize::from(self.answered);
        if self.answered == self.goal {
            return Err(bad("ABX trials are complete"));
        }
        if !self.can_answer() {
            return Err(bad("listen to X before answering this trial"));
        }
        if (answer == AbxAnswer::B) == self.is_b(trial) {
            self.correct += 1;
        }
        self.answered += 1;
        if self.answered == self.goal {
            self.control.paused.store(true, Ordering::Release);
        } else {
            let next = usize::from(self.answered);
            let lane = if self.is_b(next) { SECRET_BIT } else { 0 };
            self.control
                .route
                .store((next << TRIAL_SHIFT) | lane, Ordering::Release);
        }
        Ok(())
    }

    pub fn progress(&self) -> AbxProgress {
        AbxProgress {
            listening: AbxListen::from_route(self.control.route.load(Ordering::Acquire)),
            position_frames: self.control.cursor.load(Ordering::Acquire),
            length_frames: self.pair.frames,
            paused: self.control.paused.load(Ordering::Acquire),
            answered: self.answered,
            trials: self.goal,
            result: if self.answered == self.goal {
                abx_binomial_p(self.correct, self.answered).map(|p_value| AbxResult {
                    correct: self.correct,
                    trials: self.goal,
                    p_value,
                })
            } else {
                None
            },
        }
    }

    fn is_b(&self, trial: usize) -> bool {
        self.assignments[trial / 8] & (1 << (trial % 8)) != 0
    }
}

/// Device-facing renderer with immutable buffers. Selection is read once per
/// callback, and all modes consume the same sample-frame cursor.
pub struct AbxRender {
    pair: Arc<PreparedPair>,
    control: Arc<Control>,
    cursor: usize,
}

impl Render for AbxRender {
    fn format(&self) -> WireFormat {
        self.pair.wire
    }

    fn render(&mut self, dst: &mut [u8]) -> RenderReport {
        let seek = self.control.pending_seek.swap(NO_SEEK, Ordering::AcqRel);
        if seek != NO_SEEK {
            self.cursor = seek as usize;
            self.control.cursor.store(seek, Ordering::Release);
        }
        if self.control.paused.load(Ordering::Acquire) {
            return RenderReport::default();
        }
        let channels = usize::from(self.pair.wire.channels);
        let route = self.control.route.load(Ordering::Acquire);
        let listen = AbxListen::from_route(route);
        let x_is_b = route & SECRET_BIT != 0;
        let b = match listen {
            AbxListen::A => false,
            AbxListen::B => true,
            AbxListen::X => x_is_b,
            AbxListen::Y => !x_is_b,
        };
        let samples = if b { &self.pair.b } else { &self.pair.a };

        let frames = (dst.len() / (channels * 4)).min(self.pair.frames as usize - self.cursor);
        let begin = self.cursor * channels;
        let selected = &samples[begin..begin + frames * channels];
        for (bytes, &sample) in dst.chunks_exact_mut(4).zip(selected) {
            bytes.copy_from_slice(&sample.to_le_bytes());
        }
        self.cursor += frames;
        self.control
            .cursor
            .store(self.cursor as u64, Ordering::Release);
        if listen == AbxListen::X && frames > 0 {
            self.control
                .heard_trial
                .store(route >> TRIAL_SHIFT, Ordering::Release);
        }
        RenderReport {
            media_frames: frames,
            output_frames: frames,
            eof: self.cursor as u64 == self.pair.frames,
        }
    }
}

impl Drop for AbxRender {
    fn drop(&mut self) {
        self.control.renderer_leased.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn excerpt(samples: &[f32], integrated_lufs: f64) -> AbxExcerpt {
        AbxExcerpt {
            format: Format {
                rate: 48_000,
                channels: 1,
                channel_mask: 4,
                encoding: Encoding::F32,
            },
            samples: samples.to_vec(),
            integrated_lufs,
        }
    }

    fn read(render: &mut AbxRender, frames: usize) -> (RenderReport, Vec<f32>) {
        let mut bytes = vec![0x7f; frames * 4];
        let report = render.render(&mut bytes);
        let samples = bytes[..4 * report.output_frames]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        (report, samples)
    }

    #[test]
    fn choices_share_one_cursor_and_scores_appear_only_after_the_last_trial() {
        let a = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
        let b = [-0.1, -0.2, -0.3, -0.4, -0.5, -0.6];
        let mut hidden = [0; MAX_ABX_TRIALS as usize / 8];
        hidden[0] = 1; // Trial one is B, then trial two is A.
        let mut session =
            AbxSession::with_assignments(excerpt(&a, -20.0), excerpt(&b, -20.0), 2, hidden)
                .unwrap();
        let mut render = session.renderer().unwrap();
        assert_eq!(session.wire_format(), render.format());
        assert!(!session.can_answer());
        assert_eq!(read(&mut render, 2).1, a[..2]);
        session.select(AbxListen::B).unwrap();
        assert_eq!(read(&mut render, 1).1, b[2..3]);
        assert!(!session.can_answer());
        session.select(AbxListen::X).unwrap();
        assert!(!session.can_answer());
        assert!(session.answer(AbxAnswer::B).is_err());
        assert_eq!(read(&mut render, 1).1, b[3..4]);
        assert!(session.can_answer());
        assert_eq!(session.progress().listening, AbxListen::X);
        session.answer(AbxAnswer::B).unwrap();
        assert!(!session.can_answer());
        assert_eq!(session.progress().answered, 1);
        assert_eq!(session.progress().result, None);
        assert_eq!(session.progress().listening, AbxListen::A);
        session.select(AbxListen::X).unwrap();
        assert_eq!(read(&mut render, 1).1, a[4..5]);
        assert!(session.can_answer());
        session.answer(AbxAnswer::A).unwrap();
        assert!(!session.can_answer());
        assert_eq!(
            session.progress().result,
            Some(AbxResult {
                correct: 2,
                trials: 2,
                p_value: 0.25
            })
        );
        assert!(session.progress().paused);
        assert!(session.answer(AbxAnswer::A).is_err());
        assert_eq!(read(&mut render, 1).0, RenderReport::default());
    }

    #[test]
    fn y_is_complementary_on_the_same_cursor_without_exposing_the_assignment() {
        let a = [0.125, 0.25, 0.375, 0.5, 0.625];
        let b = a.map(|x| -x);
        let exercise = |x_is_b: bool| {
            let mut bits = [0; MAX_ABX_TRIALS as usize / 8];
            bits[0] = u8::from(x_is_b);
            let mut session =
                AbxSession::with_assignments(excerpt(&a, -20.0), excerpt(&b, -20.0), 2, bits)
                    .unwrap();
            let mut render = session.renderer().unwrap();
            let mut public = Vec::new();
            let original_x = if x_is_b { &b } else { &a };
            let original_y = if x_is_b { &a } else { &b };
            for (i, (listen, expected)) in [
                (AbxListen::A, &a),
                (AbxListen::Y, original_y),
                (AbxListen::X, original_x),
                (AbxListen::Y, original_y),
                (AbxListen::B, &b),
            ]
            .into_iter()
            .enumerate()
            {
                session.select(listen).unwrap();
                let (report, pcm) = read(&mut render, 1);
                assert_eq!(pcm, expected[i..i + 1]);
                assert_eq!(session.progress().listening, listen);
                assert_eq!(session.progress().position_frames, i as u64 + 1);
                assert_eq!(session.progress().result, None);
                if i == 1 {
                    let err = session.answer(AbxAnswer::A).unwrap_err();
                    assert_eq!(err.to_string(), "listen to X before answering this trial");
                }
                public.push((
                    session.wire_format(),
                    render.format(),
                    report,
                    session.progress(),
                ));
            }
            session.answer(AbxAnswer::A).unwrap();
            assert_eq!(session.progress().answered, 1);
            assert_eq!(session.progress().result, None);
            public
        };
        assert_eq!(
            exercise(false),
            exercise(true),
            "identity changed public metadata"
        );
    }

    #[test]
    fn measured_loudness_is_matched_without_boost_or_sample_slip() {
        let gain_db = 20.0 * 2.0_f64.log10();
        let session = AbxSession::with_assignments(
            excerpt(&[0.4, 0.3], -20.0 + gain_db),
            excerpt(&[0.2, 0.15], -20.0),
            1,
            [0; MAX_ABX_TRIALS as usize / 8],
        )
        .unwrap();
        let mut render = session.renderer().unwrap();
        let out = read(&mut render, 1).1;
        assert!((out[0] - 0.2).abs() < 1e-7);
        session.select(AbxListen::B).unwrap();
        session.rewind();
        let out_b = read(&mut render, 1).1;
        assert_eq!(out, out_b);

        let session = AbxSession::with_assignments(
            excerpt(&[2.0, -2.0], -10.0),
            excerpt(&[1.5, -1.5], -10.0),
            1,
            [0; MAX_ABX_TRIALS as usize / 8],
        )
        .unwrap();
        let mut render = session.renderer().unwrap();
        assert_eq!(read(&mut render, 2).1, [1.0, -1.0]);
        session.select(AbxListen::B).unwrap();
        session.rewind();
        assert_eq!(read(&mut render, 2).1, [0.75, -0.75]);
    }

    #[test]
    fn pause_seeking_eof_and_reconnect_do_not_desynchronize() {
        let samples = [0.125, -0.25, 0.25];
        let session = AbxSession::with_assignments(
            excerpt(&samples, -26.0),
            excerpt(&samples, -26.0),
            1,
            [0; MAX_ABX_TRIALS as usize / 8],
        )
        .unwrap();
        let mut render = session.renderer().unwrap();
        assert!(session.renderer().is_err());
        session.set_paused(true);
        assert_eq!(read(&mut render, 2).0, RenderReport::default());
        assert_eq!(session.progress().position_frames, 0);
        session.seek_frame(1).unwrap();
        assert_eq!(read(&mut render, 2).0, RenderReport::default());
        assert_eq!(session.progress().position_frames, 1);
        session.set_paused(false);
        drop(render);
        let mut render = session.renderer().unwrap();
        let (report, rendered) = read(&mut render, 3);
        assert!(report.eof);
        assert_eq!(report.media_frames, 2);
        assert_eq!(rendered, samples[1..]);
        assert!(session.seek_frame(4).is_err());
        session.rewind();
        assert_eq!(read(&mut render, 1).1, samples[..1]);
        assert_eq!(session.progress().answered, 0);
    }

    #[test]
    fn validates_pcm_excerpt_geometry_and_finite_loudness() {
        let a = || excerpt(&[0.2, 0.3], -20.0);
        let mut bad_rate = a();
        bad_rate.format.rate = 44_100;
        assert!(PreparedPair::new(a(), bad_rate).is_err());
        let mut raw = a();
        raw.format.encoding = Encoding::DsdMsb;
        let mut raw2 = a();
        raw2.format.encoding = Encoding::DsdMsb;
        assert!(PreparedPair::new(raw, raw2).is_err());
        assert!(PreparedPair::new(a(), excerpt(&[0.2], -20.0)).is_err());
        assert!(PreparedPair::new(a(), excerpt(&[0.2, 0.3], f64::NEG_INFINITY)).is_err());
        assert!(PreparedPair::new(a(), excerpt(&[0.2, f32::NAN], -20.0)).is_err());
        assert!(PreparedPair::new(a(), excerpt(&[0.0, 0.0], -20.0)).is_err());
        assert!(
            AbxSession::with_assignments(a(), a(), 0, [0; MAX_ABX_TRIALS as usize / 8]).is_err()
        );
    }

    #[test]
    fn binomial_tail_is_exact_at_known_points() {
        assert_eq!(abx_binomial_p(8, 10), Some(56.0 / 1024.0));
        assert_eq!(abx_binomial_p(0, 1), Some(1.0));
        assert_eq!(abx_binomial_p(1, 1), Some(0.5));
        assert_eq!(abx_binomial_p(256, 256), Some(0.5_f64.powi(256)));
        assert_eq!(abx_binomial_p(0, 0), None);
        assert_eq!(abx_binomial_p(1, 257), None);
        assert_eq!(abx_binomial_p(8, 7), None);
    }
}
