use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use std::io;

const INPUT_FRAMES: usize = 512;

pub struct SincResampler {
    engine: SincFixedIn<f64>,
    input: Vec<Vec<f64>>,
    output: Vec<Vec<f64>>,
    input_rate: u32,
    output_rate: u32,
    pending: usize,
    source_frames: u64,
    made: u64,
    skip: usize,
    finished: bool,
}

fn error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

impl SincResampler {
    pub fn new(input_rate: u32, output_rate: u32, channels: usize) -> io::Result<Self> {
        if !(8_000..=768_000).contains(&input_rate)
            || !(8_000..=768_000).contains(&output_rate)
            || !(1..=32).contains(&channels)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid resampling format",
            ));
        }
        let ratio = f64::from(output_rate) / f64::from(input_rate);
        let parameters = SincInterpolationParameters {
            sinc_len: 256,
            f_cutoff: 0.925,
            interpolation: SincInterpolationType::Cubic,
            oversampling_factor: 128,
            window: WindowFunction::BlackmanHarris2,
        };
        let engine =
            SincFixedIn::new(ratio, 1.0, parameters, INPUT_FRAMES, channels).map_err(error)?;
        let skip = engine.output_delay();
        let count = engine.output_frames_max();
        Ok(Self {
            engine,
            input: vec![vec![0.0; INPUT_FRAMES]; channels],
            output: vec![vec![0.0; count]; channels],
            input_rate,
            output_rate,
            pending: 0,
            source_frames: 0,
            made: 0,
            skip,
            finished: false,
        })
    }

    /// Allocation is bounded by the caller's output capacity. The resampling
    /// workspaces are allocated at preparation time and reused per block.
    pub fn push(&mut self, input: &[f32], output: &mut Vec<f32>) -> io::Result<()> {
        if self.finished || input.len() % self.input.len() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid resampling block",
            ));
        }
        for frame in input.chunks_exact(self.input.len()) {
            for (src, channel) in frame.iter().zip(&mut self.input) {
                channel[self.pending] = f64::from(*src);
            }
            self.pending += 1;
            self.source_frames += 1;
            if self.pending == INPUT_FRAMES {
                self.block(output, self.target())?;
            }
        }
        Ok(())
    }

    fn target(&self) -> u64 {
        let n = self.source_frames as u128 * u128::from(self.output_rate);
        let den = u128::from(self.input_rate);
        u64::try_from((n + den / 2) / den).unwrap_or(u64::MAX)
    }

    fn block(&mut self, output: &mut Vec<f32>, limit: u64) -> io::Result<()> {
        let (_, frames) = self
            .engine
            .process_into_buffer(&self.input, &mut self.output, None)
            .map_err(error)?;
        self.pending = 0;
        let skip = self.skip.min(frames);
        self.skip -= skip;
        for frame in skip..frames {
            if self.made == limit {
                break;
            }
            for ch in &self.output {
                output.push(ch[frame] as f32);
            }
            self.made += 1;
        }
        Ok(())
    }

    /// Trim startup delay, flush the last incomplete sinc block, and cap to
    /// nearest integer rational duration. Never flush at a gapless boundary.
    pub fn finish(&mut self, output: &mut Vec<f32>) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        let limit = self.target();
        for _ in 0..16 {
            if self.made >= limit {
                self.finished = true;
                return Ok(());
            }
            for channel in &mut self.input {
                channel[self.pending..].fill(0.0);
            }
            self.block(output, limit)?;
        }
        Err(io::Error::other("resampler did not flush"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arbitrary_push_sizes_are_gapless_and_finish_exactly() {
        let input: Vec<_> = (0..4413).map(|n| ((n as f32) * 0.04).sin()).collect();
        let mut whole = Vec::new();
        let mut split = Vec::new();
        let mut a = SincResampler::new(44_100, 48_000, 1).unwrap();
        let mut b = SincResampler::new(44_100, 48_000, 1).unwrap();
        a.push(&input, &mut whole).unwrap();
        a.finish(&mut whole).unwrap();
        for chunk in input.chunks(17) {
            b.push(chunk, &mut split).unwrap();
        }
        b.finish(&mut split).unwrap();
        assert_eq!(whole, split);
        assert_eq!(split.len(), 4803);
    }
}
