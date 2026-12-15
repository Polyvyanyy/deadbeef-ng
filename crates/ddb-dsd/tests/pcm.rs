use ddb_dsd::PcmDecoder;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackRange};
use std::io;

struct Dsd {
    rate: u32,
    pos: u64,
    bits: u64,
    known: bool,
    group: usize,
}
impl Decoder for Dsd {
    fn format(&self) -> Format {
        Format {
            rate: self.rate,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::DsdMsb,
        }
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        self.known.then_some(self.bits)
    }
    fn seek(&mut self, n: u64) -> io::Result<()> {
        if n > self.bits || n % 8 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid test seek",
            ));
        }
        self.pos = n;
        Ok(())
    }
    fn read(&mut self, b: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::Dsd(b) = b else {
            panic!("DSD expected");
        };
        let n = (self.bits - self.pos).min((b.len() / 2).min(self.group) as u64 * 8) as usize;
        for i in 0..n.div_ceil(8) {
            let at = self.pos / 8 + i as u64;
            b[i * 2] = if at % 197 < 74 { 0x71 } else { 0x69 };
            b[i * 2 + 1] = if at % 71 < 40 { 0xea } else { 0x69 };
        }
        if n % 8 != 0 {
            let i = (n / 8) * 2;
            let mask = 0xff << (8 - n % 8);
            b[i] = (b[i] & mask) | (0x69 & !mask);
            b[i + 1] = (b[i + 1] & mask) | (0x69 & !mask);
        }
        self.pos += n as u64;
        Ok(n)
    }
}
#[test]
fn compensated_presentation_seeks_bit_identically_and_preserves_rate() {
    let bits = 65_537;
    let source = || {
        Box::new(Dsd {
            rate: 2_822_400,
            pos: 0,
            bits,
            known: true,
            group: 83,
        })
    };
    let mut d = PcmDecoder::for_playback(source()).unwrap();
    let n = bits.div_ceil(32);
    assert_eq!(d.total_frames(), Some(n));
    let left = d.map_range(TrackRange::new(0, Some(33)).unwrap()).unwrap();
    let right = d
        .map_range(TrackRange::new(33, Some(bits)).unwrap())
        .unwrap();
    assert_eq!(left.end, Some(right.start));
    assert_eq!(right.end, Some(n));
    assert_eq!(
        d.format(),
        Format {
            rate: 88_200,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::F32
        }
    );
    let mut linear = Vec::new();
    let mut b = [0.0; 3014];
    loop {
        let frames = d.read(AudioMut::F32(&mut b)).unwrap();
        if frames == 0 {
            break;
        }
        linear.extend_from_slice(&b[..frames * 2]);
    }
    assert_eq!(linear.len(), n as usize * 2);
    assert!(linear.iter().any(|&x| x.abs() > 0.001));
    for pos in [1029, 19, 1700, 0, n - 25] {
        d.seek(pos).unwrap();
        assert_eq!(d.position(), pos);
        let mut result = Vec::new();
        while result.len() < 50 {
            let count = d.read(AudioMut::F32(&mut b[..50 - result.len()])).unwrap();
            assert_ne!(count, 0);
            result.extend_from_slice(&b[..count * 2]);
        }
        assert_eq!(
            result,
            linear[pos as usize * 2..pos as usize * 2 + 50],
            "seek at {pos}"
        );
    }
    assert_eq!(d.read(AudioMut::F32(&mut b)).unwrap(), 0);
}

#[test]
fn unknown_length_odd_tail_is_bounded_and_dsd512_uses_f32() {
    let bits = 11_997;
    let mut d = PcmDecoder::for_playback(Box::new(Dsd {
        rate: 22_579_200,
        pos: 0,
        bits,
        known: false,
        group: 29,
    }))
    .unwrap();
    assert_eq!(d.total_frames(), None);
    assert_eq!(d.format().rate, 88_200);
    assert_eq!(d.format().encoding, Encoding::F32);
    let mut b = [0.0; 42];
    let mut count = 0;
    loop {
        let n = d.read(AudioMut::F32(&mut b)).unwrap();
        if n == 0 {
            break;
        }
        count += n as u64;
    }
    assert_eq!(count, bits.div_ceil(256));
    assert_eq!(d.total_frames(), Some(count));
}
