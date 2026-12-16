use ddb_dsd::DsdFactory;
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Media};
use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom};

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
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.0.get_ref().len() as u64)
    }
}

fn le16_samples() -> Vec<u8> {
    let mut b = b"DSD ".to_vec();
    b.extend(28u64.to_le_bytes());
    b.extend(100u64.to_le_bytes());
    b.extend(0u64.to_le_bytes());
    b.extend(b"fmt ");
    b.extend(52u64.to_le_bytes());
    for n in [1u32, 0, 2, 2, 2_822_400, 1] {
        b.extend(n.to_le_bytes());
    }
    b.extend(17u64.to_le_bytes());
    b.extend(2u32.to_le_bytes());
    b.extend(0u32.to_le_bytes());
    b.extend(b"data");
    b.extend(20u64.to_le_bytes());
    b.extend([0x12u8, 0x34, 0x9a, 0xbc, 0x80, 0, 0, 0].map(u8::reverse_bits));
    b
}
fn riff(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut b = tag.to_vec();
    b.extend((data.len() as u64).to_be_bytes());
    b.extend_from_slice(data);
    if data.len() % 2 != 0 {
        b.push(0);
    }
    b
}

#[test]
fn dsf_source_properties_distinguish_storage_bits_from_canonical_format() -> std::io::Result<()> {
    use ddb_dsd::inspect_dsf_source;
    use ddb_plugin_api::BitOrder;

    struct HeaderOnly(Bytes);
    impl Read for HeaderOnly {
        fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
            assert!(self.0.stream_position()? + dst.len() as u64 <= 92);
            self.0.read(dst)
        }
    }
    impl Seek for HeaderOnly {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(to)
        }
    }
    impl Media for HeaderOnly {
        fn is_seekable(&self) -> bool {
            true
        }
        fn byte_len(&self) -> Option<u64> {
            self.0.byte_len()
        }
    }

    for rate in [2_822_400_u32, 5_644_800, 11_289_600] {
        for (bps, order) in [(1_u32, BitOrder::LsbFirst), (8, BitOrder::MsbFirst)] {
            let mut file = le16_samples();
            file[56..60].copy_from_slice(&rate.to_le_bytes());
            file[60..64].copy_from_slice(&bps.to_le_bytes());
            let mut media = HeaderOnly(Bytes(Cursor::new(file)));
            media.seek(SeekFrom::Start(5))?;
            let info = inspect_dsf_source(&mut media)?.unwrap();
            assert_eq!(info.format.rate, rate);
            assert_eq!((info.format.channels, info.format.channel_mask), (2, 3));
            assert_eq!(info.format.encoding, Encoding::DsdMsb);
            assert_eq!(info.storage_bit_order, order);
            assert_eq!(info.total_bits_per_channel, 17);
            assert_eq!(info.bits_per_sample(), 1);
            assert_eq!(info.nominal_payload_bits_per_second(), u64::from(rate) * 2);
            assert_eq!(media.stream_position()?, 5);
        }
    }
    let mut wrong_packing = le16_samples();
    wrong_packing[60..64].copy_from_slice(&2u32.to_le_bytes());
    let mut bad = Bytes(Cursor::new(wrong_packing));
    bad.seek(SeekFrom::Start(7))?;
    assert_eq!(
        inspect_dsf_source(&mut bad).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(bad.stream_position()?, 7);
    let mut not_dsf = Bytes(Cursor::new(b"FRM8".to_vec()));
    not_dsf.seek(SeekFrom::Start(1))?;
    assert_eq!(inspect_dsf_source(&mut not_dsf)?, None);
    assert_eq!(not_dsf.stream_position()?, 1);
    Ok(())
}

#[test]
fn dsf_unpacks_blocks_and_seeks_to_an_individual_bit() {
    let data = le16_samples();
    let mut d = DsdFactory
        .open(Box::new(Bytes(Cursor::new(data))), None)
        .unwrap();
    let mut out = [0; 6];
    assert_eq!(d.total_frames(), Some(17));
    assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 17);
    assert_eq!(out, [0x12, 0x9a, 0x34, 0xbc, 0xe9, 0x69]);
    assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 0);
    d.seek(4).unwrap();
    assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 13);
    assert_eq!(&out[..2], &[0x23, 0xab]);
    assert_eq!(d.position(), 17);
}

#[test]
fn dsdiff_interleaving_and_padding() {
    let mut prop = b"SND ".to_vec();
    prop.extend(riff(b"FS  ", &5_644_800u32.to_be_bytes()));
    prop.extend(riff(b"CHNL", b"\0\x02SLFTSRGT"));
    prop.extend(riff(b"CMPR", b"DSD \0"));
    let mut form = b"DSD ".to_vec();
    form.extend(riff(b"PROP", &prop));
    form.extend(riff(b"DSD ", &[0x12, 0x9a, 0x34, 0xbc]));
    let mut d = DsdFactory
        .open(Box::new(Bytes(Cursor::new(riff(b"FRM8", &form)))), None)
        .unwrap();
    assert_eq!(d.format().rate, 5_644_800);
    assert_eq!(d.format().channel_mask, 3);
    assert_eq!(d.total_frames(), Some(16));
    let mut b = [0; 2];
    d.seek(8).unwrap();
    assert_eq!(d.read(AudioMut::Dsd(&mut b)).unwrap(), 8);
    assert_eq!(b, [0x34, 0xbc]);
}

fn wv_dsd_block(data: &[u8], group: u32, total: u32) -> Vec<u8> {
    wv_dsd_payload(data, group, total, 0, data)
}

fn wv_dsd_payload(data: &[u8], group: u32, total: u32, mode: u8, payload: &[u8]) -> Vec<u8> {
    let crc = data.iter().fold(u32::MAX, |crc, &b| {
        crc.wrapping_mul(3).wrapping_add(u32::from(b))
    });
    let flags = 0x8000_0000u32 | (9 << 23) | 0x1800;
    let mut b = b"wvpk".to_vec();
    let length = payload.len() + 2;
    let words = length.div_ceil(2);
    b.extend((26 + 2 * words as u32).to_le_bytes());
    b.extend(0x410u16.to_le_bytes());
    b.extend([0, 0]);
    b.extend(total.to_le_bytes());
    b.extend(group.to_le_bytes());
    b.extend((data.len() as u32 / 2).to_le_bytes());
    b.extend(flags.to_le_bytes());
    b.extend(crc.to_le_bytes());
    b.extend([14 | ((length as u8 & 1) << 6), words as u8, 3, mode]);
    b.extend_from_slice(payload);
    if length % 2 != 0 {
        b.push(0);
    }
    b
}
#[test]
fn wavpack_dsd_native_rate_crc_and_bit_seek_across_blocks() {
    let mut encoded = wv_dsd_block(&[0x12, 0x9a, 0x34, 0xbc], 0, 4);
    encoded.extend(wv_dsd_block(&[0x56, 0xde, 0x78, 0xf0], 2, 4));
    assert_eq!(DsdFactory.probe(&encoded[..32], Some("wv")), 100);
    let mut d = DsdFactory
        .open(Box::new(Bytes(Cursor::new(encoded))), None)
        .unwrap();
    assert_eq!(d.total_frames(), Some(32));
    assert_eq!(d.format().rate, 2_822_400);
    let mut b = [0; 8];
    assert_eq!(d.read(AudioMut::Dsd(&mut b)).unwrap(), 32);
    assert_eq!(b, [0x12, 0x9a, 0x34, 0xbc, 0x56, 0xde, 0x78, 0xf0]);
    d.seek(12).unwrap();
    assert_eq!(d.read(AudioMut::Dsd(&mut b[..4])).unwrap(), 16);
    assert_eq!(&b[..4], &[0x45, 0xcd, 0x67, 0xef]);
}

const FAST_BYTES: [u8; 8] = [0x69, 0x96, 0x96, 0x69, 0x96, 0x69, 0x69, 0x96];
const FAST_CODE: [u8; 4] = 0x697f_fffbu32.to_be_bytes();

fn fast_payload(rle: bool) -> Vec<u8> {
    // In a zero-history model, 0x69 and 0x96 each have probability 1/2.
    // This code point belongs to the interval for the eight symbols above.
    let mut payload = if rle {
        // Zero runs of 105, 44, and 105; the longer runs span two octets.
        vec![0, 160, 255, 170, 1, 204, 1, 255, 170, 0]
    } else {
        let mut out = vec![0, 255];
        let mut probabilities = [0; 256];
        probabilities[0x69] = 1;
        probabilities[0x96] = 1;
        out.extend(probabilities);
        out
    };
    payload.extend(FAST_CODE);
    payload
}

fn open_wv(bytes: Vec<u8>) -> std::io::Result<Box<dyn Decoder>> {
    DsdFactory.open(Box::new(Bytes(Cursor::new(bytes))), None)
}

#[test]
fn wavpack_dsd_fast_reads_mixed_groups_and_seeks_to_the_bit() {
    let raw = [0x12, 0x34, 0x56, 0x78];
    let reference = [raw.as_slice(), FAST_BYTES.as_slice()].concat();
    for rle in [false, true] {
        let mut encoded = wv_dsd_block(&raw, 0, 6);
        encoded.extend(wv_dsd_payload(&FAST_BYTES, 2, 6, 1, &fast_payload(rle)));
        let mut d = open_wv(encoded).unwrap();
        assert_eq!(d.format().encoding, Encoding::DsdMsb);
        assert_eq!(d.total_frames(), Some(48));
        let mut out = [0; 12];
        assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 48);
        assert_eq!(out.as_slice(), reference);
        d.seek(12).unwrap();
        assert_eq!(d.read(AudioMut::Dsd(&mut out[..6])).unwrap(), 24);
        assert_eq!(&out[..6], &[0x66, 0x89, 0x99, 0x66, 0x69, 0x96]);
        assert_eq!(d.position(), 36);
        d.seek(16).unwrap();
        assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 32);
        assert_eq!(&out[..8], &FAST_BYTES);
        assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 0);
    }
}

#[test]
fn wavpack_dsd_fast_checks_crc_after_decode_and_rejects_short_payload() {
    let payload = fast_payload(true);
    let mut wrong_crc = wv_dsd_payload(&FAST_BYTES, 0, 4, 1, &payload);
    wrong_crc[28] ^= 1;
    let crc_error = open_wv(wrong_crc).err().unwrap();
    assert_eq!(crc_error.kind(), ErrorKind::InvalidData);
    assert_eq!(crc_error.to_string(), "WavPack DSD checksum");
    let short = wv_dsd_payload(&FAST_BYTES, 0, 4, 1, &payload[..payload.len() - 1]);
    assert_eq!(open_wv(short).err().unwrap().kind(), ErrorKind::InvalidData);
}

#[test]
fn wavpack_dsd_high_endpoint_and_checksum() {
    // A zero arithmetic point selects the lower (one bit) interval.
    // The reference-encoder test below exercises changing predictions.
    let expected = [0xff; 1024];
    let mut payload = vec![6, 20];
    for _ in 0..2 {
        payload.extend([128, 128, 128, 128, 128, 0, 0]);
    }
    payload.extend([0; 256]);
    let encoded = wv_dsd_payload(&expected, 0, 512, 3, &payload);
    let mut decoder = open_wv(encoded.clone()).unwrap();
    let mut out = [0; 1024];
    assert_eq!(decoder.read(AudioMut::Dsd(&mut out)).unwrap(), 512 * 8);
    assert_eq!(out, expected);
    assert_eq!(decoder.read(AudioMut::Dsd(&mut out)).unwrap(), 0);

    let mut damaged = encoded;
    damaged[28] ^= 1;
    let error = open_wv(damaged).err().unwrap();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "WavPack DSD checksum");

    let incomplete_interval = wv_dsd_payload(&expected, 0, 512, 3, &payload[..19]);
    assert_eq!(
        open_wv(incomplete_interval).err().unwrap().kind(),
        ErrorKind::InvalidData,
    );
    payload[1] = 19;
    let unknown_curve = wv_dsd_payload(&expected, 0, 512, 3, &payload);
    assert_eq!(
        open_wv(unknown_curve).err().unwrap().kind(),
        ErrorKind::InvalidData,
    );
}

#[test]
#[ignore = "lossless WavPack DSD oracle requires wavpack and wvunpack"]
fn wavpack_dsd_modes_match_reference_encoder_and_decoder() {
    use std::{fs, path::PathBuf, process::Command};

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let channels = 2;
    let frames = 8192usize;
    let mut state = 0x1a43_529bu32;
    let mut source = (0..frames * channels)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect::<Vec<_>>();
    for i in 0..frames {
        source.extend([
            [0x69, 0x66, 0x96, 0xa9][i % 4],
            [0x96, 0x9a, 0x69, 0x99][i / 3 % 4],
        ]);
    }
    // Balance the short-term bit density against a slower moving mean.
    // A changing, bit-conditioned source exercises the adaptive mode.
    for (gain, widths) in [
        (8.0, [30.0, 42.0]),
        (24.0, [40.0, 30.0]),
        (48.0, [52.0, 45.0]),
    ] {
        let (mut short, mut mean) = ([0.5; 2], [0.5; 2]);
        for i in 0..frames {
            for c in 0..channels {
                let mut octet = 0;
                for k in 0..8 {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    let time = (i * 8 + k) as f64 / 2_822_400.0;
                    let signal =
                        0.085 * (std::f64::consts::TAU * (410.0 + 300.0 * c as f64) * time).sin();
                    let target = (0.5 + signal - gain * (short[c] - mean[c])).clamp(0.01, 0.99);
                    let bit = f64::from(state) / 4_294_967_296.0 < target;
                    let density = f64::from(u8::from(bit));
                    short[c] += (density - short[c]) / widths[c];
                    mean[c] += (density - mean[c]) / (8.0 * widths[c]);
                    octet = octet << 1 | u8::from(bit);
                }
                source.push(octet);
            }
        }
    }
    let mut prop = b"SND ".to_vec();
    prop.extend(riff(b"FS  ", &2_822_400u32.to_be_bytes()));
    prop.extend(riff(b"CHNL", b"\0\x02SLFTSRGT"));
    prop.extend(riff(b"CMPR", b"DSD \x0enot compressed\0"));
    let mut form = b"DSD ".to_vec();
    form.extend(riff(b"FVER", &[1, 5, 0, 0]));
    form.extend(riff(b"PROP", &prop));
    form.extend(riff(b"DSD ", &source));
    let path = std::env::temp_dir().join(format!("ddb-dsd-wavpack-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    let temp = TempDir(path);
    let dff = temp.0.join("signal.dff");
    let wv = temp.0.join("signal.wv");
    fs::write(&dff, riff(b"FRM8", &form)).unwrap();
    assert!(Command::new("wavpack")
        .args(["-q", "-h", "--threads=1", "--blocksize=8192"])
        .arg(&dff)
        .arg("-o")
        .arg(&wv)
        .status()
        .unwrap()
        .success());
    let oracle = Command::new("wvunpack")
        .args(["-q", "-r"])
        .arg(&wv)
        .args(["-o", "-"])
        .output()
        .unwrap();
    assert!(oracle.status.success());
    assert_eq!(oracle.stdout, source);

    let bytes = fs::read(wv).unwrap();
    let modes = encoded_dsd_modes(&bytes);
    assert_eq!(modes.len(), 5);
    assert_eq!(&modes[..2], &[0, 1]);
    assert!(
        modes.iter().filter(|&&mode| mode == 3).count() >= 2,
        "encoder did not produce multiple high blocks: {modes:?}",
    );
    let mut d = open_wv(bytes).unwrap();
    assert_eq!(
        d.total_frames(),
        Some(modes.len() as u64 * frames as u64 * 8)
    );
    assert_eq!(d.format().rate, 2_822_400);
    assert_eq!(d.format().channels, 2);
    let mut out = vec![0; source.len()];
    for packet in out.chunks_mut(frames * channels) {
        assert_eq!(d.read(AudioMut::Dsd(packet)).unwrap(), frames * 8);
    }
    assert_eq!(out, oracle.stdout);

    for (i, &mode) in modes.iter().enumerate().filter(|(_, &mode)| mode != 0) {
        let start = i * frames * channels;
        if mode == 3 {
            let mut different = [false; 256];
            for &octet in &oracle.stdout[start..start + frames * channels] {
                different[octet as usize] = true;
            }
            assert!(different.into_iter().filter(|&present| present).count() >= 32);
        }

        let pos = i * frames * 8 - 5;
        d.seek(pos as u64).unwrap();
        let mut across = [0; 26];
        assert_eq!(d.read(AudioMut::Dsd(&mut across)).unwrap(), 104);
        for i in 0..104 {
            for c in 0..channels {
                let source_bit = pos + i;
                let expected =
                    (oracle.stdout[source_bit / 8 * channels + c] >> (7 - source_bit % 8)) & 1;
                assert_eq!((across[i / 8 * channels + c] >> (7 - i % 8)) & 1, expected);
            }
        }
    }
}

fn encoded_dsd_modes(mut file: &[u8]) -> Vec<u8> {
    let mut modes = Vec::new();
    while file.starts_with(b"wvpk") {
        let size = 8 + u32::from_le_bytes(file[4..8].try_into().unwrap()) as usize;
        let (block, next) = file.split_at(size);
        let mut data = &block[32..];
        while !data.is_empty() {
            let id = data[0];
            let mut words = usize::from(data[1]);
            data = &data[2..];
            if id & 128 != 0 {
                words += usize::from(u16::from_le_bytes(data[..2].try_into().unwrap())) << 8;
                data = &data[2..];
            }
            if id & 63 == 14 {
                modes.push(data[1]);
            }
            data = &data[words * 2..];
        }
        file = next;
    }
    modes
}
