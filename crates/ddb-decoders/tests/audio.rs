use ddb_decoders::{PcmFactory, PcmSourceCodec};
use ddb_plugin_api::{AudioMut, DecoderFactory, Encoding, Media};
use std::io::{Cursor, Read, Seek, SeekFrom};
struct Bytes(Cursor<Vec<u8>>);
impl Read for Bytes {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(b)
    }
}
impl Seek for Bytes {
    fn seek(&mut self, s: SeekFrom) -> std::io::Result<u64> {
        self.0.seek(s)
    }
}
impl Media for Bytes {
    fn byte_len(&self) -> Option<u64> {
        Some(self.0.get_ref().len() as u64)
    }
    fn is_seekable(&self) -> bool {
        true
    }
}
fn wide_flac() -> (Vec<u8>, Vec<i32>) {
    let mut info = [0; 34];
    info[..2].copy_from_slice(&16u16.to_be_bytes());
    info[2..4].copy_from_slice(&16u16.to_be_bytes());
    let fields = (44_100u64 << 44) | (1 << 41) | (31 << 36) | 32;
    info[10..18].copy_from_slice(&fields.to_be_bytes());
    let mut file = b"fLaC\x80\0\0\x22".to_vec();
    file.extend(info);
    let mut expected = Vec::new();
    for frame in 0..2 {
        let mut f = vec![0xff, 0xf8, 0x69, 0x8e, frame, 15];
        let mut crc = 0;
        for &b in &f {
            crc ^= b;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc & 0x80 != 0 { 7 } else { 0 };
            }
        }
        f.push(crc);
        f.push(0x02);
        for k in 0..16 {
            f.extend((i32::MAX - k - i32::from(frame) * 16).to_be_bytes());
        }
        f.push(0x02);
        let mut bit = 0;
        for k in 0..16 {
            let left = i32::MAX - k - i32::from(frame) * 16;
            let right = i32::MIN + k + 1;
            expected.extend([left, right]);
            let value = (i64::from(left) - i64::from(right)) as u64;
            for shift in (0..33).rev() {
                if bit == 0 {
                    f.push(0);
                }
                *f.last_mut().unwrap() |= (((value >> shift) & 1) as u8) << (7 - bit);
                bit = (bit + 1) % 8;
            }
        }
        let mut crc = 0u16;
        for &b in &f {
            crc ^= u16::from(b) << 8;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc & 0x8000 != 0 { 0x8005 } else { 0 };
            }
        }
        f.extend(crc.to_be_bytes());
        file.extend(f);
    }
    (file, expected)
}

#[test]
fn native_flac_source_properties_use_only_streaminfo_and_restore_cursor() -> std::io::Result<()> {
    use ddb_decoders::inspect_native_flac_source;

    let (original, _) = wide_flac();
    for (valid_bits, rate, total) in [
        (16_u8, 44_100_u32, 32_u64),
        (24, 96_000, 0),
        (32, 192_000, 41),
    ] {
        // No audio or later metadata are provided. The helper must stay
        // bounded to the 42 bytes containing the mandatory STREAMINFO.
        let mut streaminfo = original[..42].to_vec();
        let fields =
            (u64::from(rate) << 44) | (1 << 41) | (u64::from(valid_bits - 1) << 36) | total;
        streaminfo[18..26].copy_from_slice(&fields.to_be_bytes());
        streaminfo[4] = 0; // A subsequent metadata block is not inspected.
        let mut media = Bytes(Cursor::new(streaminfo));
        media.seek(SeekFrom::Start(7))?;
        let info = inspect_native_flac_source(&mut media)?.unwrap();
        assert_eq!(info.format.rate, rate);
        assert_eq!((info.format.channels, info.format.channel_mask), (2, 3));
        assert_eq!(info.format.encoding, Encoding::S32 { valid_bits });
        assert_eq!(info.total_frames, (total != 0).then_some(total));
        assert_eq!(media.stream_position()?, 7);
    }

    let mut bad = Bytes(Cursor::new(original[..37].to_vec()));
    bad.seek(SeekFrom::Start(10))?;
    assert!(inspect_native_flac_source(&mut bad).is_err());
    assert_eq!(bad.stream_position()?, 10);

    let mut not_flac = Bytes(Cursor::new(b"OggS".to_vec()));
    not_flac.seek(SeekFrom::Start(2))?;
    assert_eq!(inspect_native_flac_source(&mut not_flac)?, None);
    assert_eq!(not_flac.stream_position()?, 2);
    Ok(())
}

#[test]
fn flac_32bit_33bit_side_and_exact_seek() {
    let (file, expected) = wide_flac();
    let mut d = PcmFactory
        .open(Box::new(Bytes(Cursor::new(file))), None)
        .unwrap();
    assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 32 });
    let mut pcm = [0; 64];
    assert_eq!(d.read(AudioMut::S32(&mut pcm)).unwrap(), 16);
    assert_eq!(d.read(AudioMut::S32(&mut pcm[32..])).unwrap(), 16);
    assert_eq!(pcm, expected.as_slice());
    d.seek(17).unwrap();
    assert_eq!(d.read(AudioMut::S32(&mut pcm[..6])).unwrap(), 3);
    assert_eq!(&pcm[..6], &expected[34..40]);
    d.seek(7).unwrap();
    assert_eq!(d.read(AudioMut::S32(&mut pcm[..2])).unwrap(), 1);
    assert_eq!(&pcm[..2], &expected[14..16]);
}

#[test]
fn native_flac_codec_requires_streaminfo_but_keeps_audio_integrity_separate() {
    let (valid, expected) = wide_flac();
    let source = |data| Box::new(Bytes(Cursor::new(data)));
    let identified = PcmFactory
        .open_with_source_codec(source(valid.clone()), Some(0))
        .unwrap();
    assert_eq!(identified.source_codec, Some(PcmSourceCodec::Flac));
    assert_eq!(PcmSourceCodec::Flac.label(), "FLAC");
    for mut decoder in [
        identified.decoder,
        PcmFactory.open(source(valid.clone()), None).unwrap(),
        PcmFactory
            .open_for_chapters(source(valid.clone()), None)
            .unwrap(),
    ] {
        assert_eq!(decoder.position(), 0);
        assert_eq!(decoder.total_frames(), Some(32));
        for frame in [0, 17, 3, 31] {
            let mut stereo = [0; 2];
            decoder.seek(frame).unwrap();
            assert_eq!(decoder.read(AudioMut::S32(&mut stereo)).unwrap(), 1);
            assert_eq!(
                &stereo,
                &expected[2 * frame as usize..2 * frame as usize + 2]
            );
        }
    }
    assert!(PcmFactory
        .open_with_source_codec(source(valid.clone()), Some(7))
        .is_err());
    let mut malformed = valid.clone();
    malformed[8..10].fill(0); // STREAMINFO min_block_size is invalid.
    for invalid in [valid[..26].to_vec(), malformed, b"unknown source".to_vec()] {
        assert!(PcmFactory
            .open_with_source_codec(source(invalid), None)
            .is_err());
    }

    // Valid FLAC metadata identifies the selected codec, not valid audio.
    // Changing the first frame's header CRC must not affect lazy opening.
    let mut damaged_audio = valid;
    damaged_audio[42 + 6] ^= 1;
    let mut opened = PcmFactory
        .open_with_source_codec(source(damaged_audio), None)
        .unwrap();
    assert_eq!(opened.source_codec, Some(PcmSourceCodec::Flac));
    let mut out = [0; 2];
    assert!(opened.decoder.read(AudioMut::S32(&mut out)).is_err());
}

#[test]
fn wav_16bit_alignment_and_exact_seek() {
    let mut b = b"RIFF".to_vec();
    b.extend(44u32.to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(48_000u32.to_le_bytes());
    b.extend(96_000u32.to_le_bytes());
    b.extend(2u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(b"data");
    b.extend(8u32.to_le_bytes());
    for value in [123i16, -1, i16::MIN, i16::MAX] {
        b.extend(value.to_le_bytes());
    }
    let mut d = PcmFactory
        .open(Box::new(Bytes(Cursor::new(b))), None)
        .unwrap();
    assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 16 });
    d.seek(2).unwrap();
    let mut b = [0; 2];
    assert_eq!(d.read(AudioMut::S32(&mut b)).unwrap(), 2);
    assert_eq!(b, [i32::MIN, 0x7fff0000]);
}

#[test]
fn flac_rejects_a_bad_frame_checksum() {
    let (mut file, _) = wide_flac();
    *file.last_mut().unwrap() ^= 1;
    let mut d = PcmFactory
        .open(Box::new(Bytes(Cursor::new(file))), None)
        .unwrap();
    let mut out = [0; 32];
    assert_eq!(d.read(AudioMut::S32(&mut out)).unwrap(), 16);
    assert!(d.read(AudioMut::S32(&mut out)).is_err());
}

#[test]
fn tta_stereo_lossless_and_seek_over_compressed_frame_boundary() {
    let rate = 48_000;
    let n = 51_002;
    let pcm: Vec<_> = (0..n)
        .flat_map(|i| [-2_000_000 + i * 7, 4_500_000 - i * 11])
        .collect();
    let encoded = oxideav_tta::encode(&pcm, 2, 24, rate).unwrap();
    let mut d = PcmFactory
        .open(Box::new(Bytes(Cursor::new(encoded))), None)
        .unwrap();
    assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 24 });
    let start = 50_150;
    d.seek(start as u64).unwrap();
    let mut out = [0; 100];
    let mut done = 0;
    while done < out.len() {
        let got = d.read(AudioMut::S32(&mut out[done..])).unwrap();
        assert_ne!(got, 0);
        done += 2 * got;
    }
    assert_eq!(
        out.as_slice(),
        pcm[start * 2..start * 2 + 100]
            .iter()
            .map(|n| n << 8)
            .collect::<Vec<_>>()
    );
}

#[test]
fn flac_20bit_variable_mode_with_equal_block_sizes_and_seek_table() {
    let mut info = [0; 34];
    info[..2].copy_from_slice(&16u16.to_be_bytes());
    info[2..4].copy_from_slice(&16u16.to_be_bytes());
    info[10..18].copy_from_slice(&((44_100u64 << 44) | (19 << 36) | 32).to_be_bytes());
    let mut encoded = b"fLaC\0\0\0\x22".to_vec();
    encoded.extend(info);
    let mut frames = Vec::new();
    let mut seeks = Vec::new();
    let expected: Vec<i32> = (0..32).map(|i| (-500_000 + 6553 * i) << 12).collect();
    for sample in [0u8, 16] {
        seeks.extend(u64::from(sample).to_be_bytes());
        seeks.extend((frames.len() as u64).to_be_bytes());
        seeks.extend(16u16.to_be_bytes());
        let mut f = vec![0xff, 0xf9, 0x69, 0, sample, 15];
        f.push(f.iter().fold(0u8, |mut crc, &b| {
            crc ^= b;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc & 0x80 != 0 { 7 } else { 0 };
            }
            crc
        }));
        f.push(2);
        for pair in expected[usize::from(sample)..usize::from(sample) + 16].chunks_exact(2) {
            let a = (pair[0] >> 12) as u32 & 0xfffff;
            let b = (pair[1] >> 12) as u32 & 0xfffff;
            let data = (u64::from(a) << 20) | u64::from(b);
            f.extend_from_slice(&data.to_be_bytes()[3..]);
        }
        let crc = f.iter().fold(0u16, |mut crc, &b| {
            crc ^= u16::from(b) << 8;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc & 0x8000 != 0 { 0x8005 } else { 0 };
            }
            crc
        });
        f.extend(crc.to_be_bytes());
        frames.extend(f);
    }
    encoded.extend([0x83, 0, 0, seeks.len() as u8]);
    encoded.extend(seeks);
    encoded.extend(frames);
    let mut d = PcmFactory
        .open(Box::new(Bytes(Cursor::new(encoded))), None)
        .unwrap();
    assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 20 });
    for start in [15, 18, 1, 16, 31] {
        d.seek(start as u64).unwrap();
        let mut out = [0; 3];
        let mut count = 0;
        while count < 3.min(32 - start) {
            let n = d.read(AudioMut::S32(&mut out[count..])).unwrap();
            assert_ne!(n, 0);
            count += n;
        }
        assert_eq!(out[..count], expected[start..start + count]);
    }
}

#[test]
fn cold_flac_seek_can_skip_most_of_a_file_without_seek_table() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    struct Metered {
        inner: Bytes,
        read: Arc<AtomicUsize>,
    }
    impl Read for Metered {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(b)?;
            self.read.fetch_add(n, Ordering::Relaxed);
            Ok(n)
        }
    }
    impl Seek for Metered {
        fn seek(&mut self, p: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(p)
        }
    }
    impl Media for Metered {
        fn is_seekable(&self) -> bool {
            true
        }
        fn byte_len(&self) -> Option<u64> {
            self.inner.byte_len()
        }
    }
    let blocks = 2600;
    let mut info = [0u8; 34];
    info[..2].copy_from_slice(&256u16.to_be_bytes());
    info[2..4].copy_from_slice(&256u16.to_be_bytes());
    info[10..18]
        .copy_from_slice(&((44_100u64 << 44) | (15 << 36) | (blocks * 256) as u64).to_be_bytes());
    let mut encoded = b"fLaC\x80\0\0\x22".to_vec();
    encoded.extend(info);
    for block in 0..blocks {
        let mut frame = vec![0xff, 0xf8, 0x89, 0x08];
        if block < 128 {
            frame.push(block as u8);
        } else if block < 2048 {
            frame.extend([0xc0 | ((block >> 6) as u8), 0x80 | (block as u8 & 63)]);
        } else {
            frame.extend([
                0xe0 | ((block >> 12) as u8),
                0x80 | ((block >> 6) as u8 & 63),
                0x80 | (block as u8 & 63),
            ]);
        }
        frame.push(frame.iter().fold(0u8, |mut crc, &v| {
            crc ^= v;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc & 128 != 0 { 7 } else { 0 };
            }
            crc
        }));
        frame.push(2);
        for i in 0..256 {
            frame.extend(((block * 11 + i) as i16).to_be_bytes());
        }
        let crc = frame.iter().fold(0u16, |mut crc, &b| {
            crc ^= u16::from(b) << 8;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc & 0x8000 != 0 { 0x8005 } else { 0 };
            }
            crc
        });
        frame.extend(crc.to_be_bytes());
        encoded.extend(frame);
    }
    let file_bytes = encoded.len();
    let counter = Arc::new(AtomicUsize::new(0));
    let mut d = PcmFactory
        .open(
            Box::new(Metered {
                inner: Bytes(Cursor::new(encoded)),
                read: counter.clone(),
            }),
            None,
        )
        .unwrap();
    let target = 2420;
    d.seek((target * 256 + 213) as u64).unwrap();
    let mut b = [0; 32];
    assert_eq!(d.read(AudioMut::S32(&mut b)).unwrap(), 32);
    assert_eq!(
        b,
        std::array::from_fn(|i| (target * 11 + 213 + i as i32) << 16)
    );
    assert!(counter.load(Ordering::Relaxed) < file_bytes / 2);
}
