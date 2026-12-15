//! A block-based dynamic range estimate, distinct from EBU loudness range.

const WINDOW_SECONDS: usize = 3;
// Keep the estimate bounded even if a live/very long source does not end.
const MAX_WINDOWS: usize = 24 * 60 * 60 / WINDOW_SECONDS;

#[derive(Default)]
struct ChannelStats {
    window_power: f64,
    window_peak: f64,
    mean_power: Vec<f64>,
    peaks: [f64; 2],
}

impl ChannelStats {
    fn end_window(&mut self, frames: usize) {
        self.mean_power.push(self.window_power / frames as f64);
        if self.window_peak > self.peaks[0] {
            self.peaks = [self.window_peak, self.peaks[0]];
        } else if self.window_peak > self.peaks[1] {
            self.peaks[1] = self.window_peak;
        }
        self.window_peak = 0.0;
        self.window_power = 0.0;
    }

    fn estimate(mut self) -> Option<f64> {
        let n = self.mean_power.len();
        let peak = match n {
            0 => return None,
            1 => self.peaks[0],
            _ => self.peaks[1],
        };
        let loudest = n.div_ceil(5);
        if loudest < n {
            self.mean_power
                .select_nth_unstable_by(loudest, |a, b| b.total_cmp(a));
        }
        let power = self.mean_power[..loudest].iter().sum::<f64>() / loudest as f64;
        (peak > 0.0 && power > 0.0).then(|| 20.0 * (peak / (2.0 * power).sqrt()).log10())
    }
}

pub(super) struct DynamicRange {
    channels: Vec<ChannelStats>,
    window_frames: usize,
    frames: usize,
    windows: usize,
    exceeded: bool,
}

impl DynamicRange {
    pub(super) fn new(channels: usize, rate: u32) -> Self {
        Self {
            channels: (0..channels).map(|_| ChannelStats::default()).collect(),
            window_frames: rate as usize * WINDOW_SECONDS,
            frames: 0,
            windows: 0,
            exceeded: false,
        }
    }

    pub(super) fn add<T: Copy>(&mut self, samples: &[T], scale: impl Fn(T) -> f64) {
        if self.exceeded {
            return;
        }
        let channels = self.channels.len();
        for frame in samples.chunks_exact(channels) {
            if self.windows == MAX_WINDOWS {
                self.exceeded = true;
                self.channels.clear();
                return;
            }
            for (state, &sample) in self.channels.iter_mut().zip(frame) {
                let v = scale(sample);
                state.window_peak = state.window_peak.max(v.abs());
                state.window_power += v * v;
            }
            self.frames += 1;
            if self.frames == self.window_frames {
                self.end_window();
            }
        }
    }

    fn end_window(&mut self) {
        for channel in &mut self.channels {
            channel.end_window(self.frames);
        }
        self.frames = 0;
        self.windows += 1;
    }

    pub(super) fn finish(mut self) -> Option<f64> {
        if self.exceeded {
            return None;
        }
        if self.frames != 0 {
            self.end_window();
        }
        let (sum, count) = self
            .channels
            .into_iter()
            .filter_map(ChannelStats::estimate)
            .fold((0.0, 0), |(sum, n), v| (sum + v, n + 1));
        (count > 0).then(|| sum / f64::from(count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_loud_windows_and_second_peak_not_a_single_transient() {
        let samples = (0..10)
            .flat_map(|window| {
                (0..48).flat_map(move |i| {
                    let a = match (window, i % 4) {
                        (0, 1) => 0.5,
                        (0, 3) => -0.5,
                        (1, 1) => 0.25,
                        (1, 3) => -0.25,
                        (2, _) if i == 10 => 1.0,
                        _ => 0.0,
                    };
                    [a, a * 0.125, 0.0]
                })
            })
            .collect::<Vec<_>>();
        let mut dr = DynamicRange::new(3, 16);
        for part in samples.chunks(71 * 3) {
            dr.add(part, |v| v);
        }
        let want = 20.0 * (0.5 / ((0.25 + 0.0625) / 2.0_f64).sqrt()).log10();
        assert!((dr.finish().unwrap() - want).abs() <= 1e-12);
    }

    #[test]
    fn final_short_window_and_bounded_history() {
        let mut dr = DynamicRange::new(1, 16);
        dr.add(&[0.0, 1.0, 0.0, -1.0], |x| x);
        assert_eq!(dr.finish(), Some(0.0));

        let mut dr = DynamicRange::new(1, 1);
        dr.add(&vec![0.5; MAX_WINDOWS * 3], |x| x);
        assert_eq!(dr.windows, MAX_WINDOWS);
        assert!(dr.channels[0].mean_power.len() <= MAX_WINDOWS);
        dr.add(&[0.5], |x| x);
        assert!(dr.channels.is_empty());
        assert_eq!(dr.finish(), None);
    }
}
