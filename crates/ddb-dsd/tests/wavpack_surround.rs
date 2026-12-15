use ddb_dsd::DsdFactory;
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Media};
use std::{
    fs,
    io::{self, Cursor, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Command,
};

const CHANNELS: usize = 6;
const BLOCK: usize = 8192;
const RATE: u32 = 11_289_600;

struct Bytes(Cursor<Vec<u8>>);
impl Read for Bytes {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.0.read(out)
    }
}
impl Seek for Bytes {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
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

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("wavpack-dsd256-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn waveform() -> Vec<u8> {
    let mut state = 0x7639_4cdfu32;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    let mut source = (0..BLOCK * CHANNELS)
        .map(|_| random() as u8)
        .collect::<Vec<_>>();
    for i in 0..BLOCK {
        for lane in 0..CHANNELS {
            source.push(
                [0x69, 0x66, 0x96, 0xa9, 0x5c, 0x3a, 0x95, 0xbc][(i / (lane + 1) + lane) % 8],
            );
        }
    }
    for gain in [8.0, 24.0, 48.0] {
        let mut short = [0.5; CHANNELS];
        let mut mean = [0.5; CHANNELS];
        for i in 0..BLOCK {
            for c in 0..CHANNELS {
                let width = (30 + 2 * c + i / 2048) as f64;
                let mut octet = 0;
                for bit in 0..8 {
                    let time = (i * 8 + bit) as f64 / f64::from(RATE);
                    let carrier = 0.085
                        * (std::f64::consts::TAU * (900.0 + 117.0 * c as f64) * time
                            + 0.3 * c as f64)
                            .sin();
                    let target = (0.5 + carrier - gain * (short[c] - mean[c])).clamp(0.01, 0.99);
                    let set = f64::from(random()) / 4_294_967_296.0 < target;
                    let density = f64::from(u8::from(set));
                    short[c] += (density - short[c]) / width;
                    mean[c] += (density - mean[c]) / (8.0 * width);
                    octet = octet << 1 | u8::from(set);
                }
                source.push(octet);
            }
        }
    }
    source
}

fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut b = tag.to_vec();
    b.extend((data.len() as u64).to_be_bytes());
    b.extend(data);
    if data.len() % 2 != 0 {
        b.push(0);
    }
    b
}

fn write_dff(path: &Path, pcm: &[u8], names: &[u8]) {
    assert_eq!(names.len() % 4, 0);
    let mut channels = (names.len() as u16 / 4).to_be_bytes().to_vec();
    channels.extend(names);
    let mut p = b"SND ".to_vec();
    p.extend(chunk(b"FS  ", &RATE.to_be_bytes()));
    p.extend(chunk(b"CHNL", &channels));
    p.extend(chunk(b"CMPR", b"DSD \x0enot compressed\0"));
    let mut form = b"DSD ".to_vec();
    form.extend(chunk(b"FVER", &[1, 5, 0, 0]));
    form.extend(chunk(b"PROP", &p));
    form.extend(chunk(b"DSD ", pcm));
    fs::write(path, chunk(b"FRM8", &form)).unwrap();
}

fn encoded_blocks(mut file: &[u8]) -> Vec<(u32, u32, u8)> {
    let mut output = Vec::new();
    while file.starts_with(b"wvpk") {
        let size = 8 + u32::from_le_bytes(file[4..8].try_into().unwrap()) as usize;
        let (head, rest) = file.split_at(size);
        let flags = u32::from_le_bytes(head[24..28].try_into().unwrap());
        let mut metadata = &head[32..];
        let mut native = None;
        while !metadata.is_empty() {
            let (id, mut n) = (metadata[0], usize::from(metadata[1]));
            metadata = &metadata[2..];
            if id & 128 != 0 {
                n += usize::from(u16::from_le_bytes(metadata[..2].try_into().unwrap())) << 8;
                metadata = &metadata[2..];
            }
            if id & 63 == 14 {
                native = Some(metadata[1]);
            }
            metadata = &metadata[n * 2..];
        }
        let frames = u32::from_le_bytes(head[20..24].try_into().unwrap());
        output.push((flags, frames, native.unwrap()));
        file = rest;
    }
    output
}

fn encoded_modes(file: &[u8]) -> Vec<(bool, u8)> {
    encoded_blocks(file)
        .into_iter()
        .map(|(flags, _, mode)| (flags & 4 != 0, mode))
        .collect()
}

fn encode(input: &Path, output: &Path, mode: &str) {
    assert!(Command::new("wavpack")
        .args(["-qy", mode, "--threads=1", "--blocksize=8192"])
        .arg(input)
        .arg("-o")
        .arg(output)
        .status()
        .unwrap()
        .success());
}

fn unpack(path: &Path, option: &str) -> Vec<u8> {
    let mut command = Command::new("wvunpack");
    command.args(["-q", option]).arg(path);
    if option == "-r" {
        command.args(["-o", "-"]);
    }
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn open(bytes: &[u8]) -> Box<dyn Decoder> {
    DsdFactory
        .open(Box::new(Bytes(Cursor::new(bytes.to_vec()))), None)
        .unwrap()
}

fn compare_seek(d: &mut dyn Decoder, reference: &[u8], start: usize) {
    let ch = usize::from(d.format().channels);
    let total = reference.len() * 8 / ch;
    let mut got = vec![0x55; 11 * ch];
    d.seek(start as u64).unwrap();
    let n = (total - start).min(88);
    assert_eq!(d.read(AudioMut::Dsd(&mut got)).unwrap(), n);
    for i in 0..n {
        for c in 0..ch {
            let source = start + i;
            let expected = (reference[source / 8 * ch + c] >> (7 - source % 8)) & 1;
            assert_eq!((got[i / 8 * ch + c] >> (7 - i % 8)) & 1, expected);
        }
    }
    if n % 8 != 0 {
        let mask = 0xff >> (n % 8);
        assert!(got[n / 8 * ch..n.div_ceil(8) * ch]
            .iter()
            .all(|&b| b & mask == 0x69 & mask));
    }
    assert_eq!(d.position(), (start + n) as u64);
}

#[test]
#[ignore = "independent six-channel DSD256 fixtures require wavpack and wvunpack"]
fn wavpack_dsd256_surround_very_high_and_fast_match_native_bytes_and_seeks() {
    let scratch = Scratch::new();
    let source = waveform();
    let dff = scratch.0.join("surround.dff");
    write_dff(&dff, &source, b"MLFTMRGTC   LFE LS  RS  ");
    let frames = source.len() * 8 / CHANNELS;
    assert_eq!(frames, 327_680);

    for (command, label) in [("-f", "fast"), ("-h", "high"), ("-hh", "very-high")] {
        let wv = scratch.0.join(format!("{label}.wv"));
        encode(&dff, &wv, command);
        let expected = unpack(&wv, "-r");
        assert!(expected == source, "external {label} round trip");
        let bytes = fs::read(wv).unwrap();
        let modes = encoded_modes(&bytes);
        assert_eq!(modes.len(), 20);
        assert!(modes
            .chunks_exact(4)
            .all(|g| !g[0].0 && g[1].0 && g[2].0 && !g[3].0));
        assert!(modes.iter().any(|&(_, m)| m == 0));
        assert!(modes.iter().any(|&(_, m)| m == 1));
        if command != "-f" {
            assert!(
                modes.contains(&(true, 3)),
                "{label} must exercise compressed mono High subblocks"
            );
            assert!(
                modes.contains(&(false, 3)),
                "{label} must exercise compressed stereo High subblocks"
            );
        }

        let mut decoder = open(&bytes);
        assert_eq!(decoder.format().channels, CHANNELS as u16);
        assert_eq!(decoder.format().rate, RATE);
        assert_eq!(decoder.format().encoding, Encoding::DsdMsb);
        assert_eq!(decoder.total_frames(), Some(frames as u64));
        let mut buffer = [0u8; 1837];
        let mut out = Vec::new();
        loop {
            let n = decoder.read(AudioMut::Dsd(&mut buffer)).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buffer[..n.div_ceil(8) * CHANNELS]);
        }
        assert!(out == expected, "{label} native six-channel interleave");
        for at in [
            3,
            BLOCK * 8 - 5,
            BLOCK * 8 + 3,
            BLOCK * 16 - 5,
            BLOCK * 32 - 1,
            frames - 3,
            frames,
        ] {
            compare_seek(open(&bytes).as_mut(), &expected, at);
        }
        for at in [BLOCK * 32 - 5, 17, BLOCK * 24 + 3, BLOCK * 8 - 2] {
            compare_seek(decoder.as_mut(), &expected, at);
        }
    }

    // The encoder can retain a noncanonical DFF lane order while reporting
    // the same channel mask. Raw bytes remain usable, but the mask alone
    // is not a proof that these lanes can be labeled as standard surround.
    let reverse = source
        .chunks_exact(CHANNELS)
        .flat_map(|lane| lane.iter().rev().copied())
        .collect::<Vec<_>>();
    let dff = scratch.0.join("reordered.dff");
    let wv = scratch.0.join("reordered.wv");
    write_dff(&dff, &reverse, b"RS  LS  LFE C   MRGTMLFT");
    encode(&dff, &wv, "-hh");
    assert_eq!(
        String::from_utf8(unpack(&wv, "-f5")).unwrap().trim(),
        "0x3f"
    );
    assert!(unpack(&wv, "-r") == reverse);
    let mut decoder = open(&fs::read(wv).unwrap());
    assert_eq!(decoder.format().channel_mask, 0);
    compare_seek(decoder.as_mut(), &reverse, BLOCK * 8 - 7);
}

#[test]
#[ignore = "independent quad DSD256 fixtures require wavpack and wvunpack"]
fn wavpack_dsd256_quad_crosses_alternating_false_stereo_and_partial_final_blocks() {
    const QUAD: usize = 4;
    const TAIL: usize = 37;
    let scratch = Scratch::new();
    let wave = waveform();
    let four = wave
        .chunks_exact(CHANNELS)
        .take(5 * BLOCK - TAIL)
        .enumerate()
        .flat_map(|(i, lanes)| {
            if i / BLOCK % 2 == 0 {
                [0x69, 0x69, lanes[2], lanes[5]]
            } else {
                [lanes[0], lanes[1], 0x69, 0x69]
            }
        })
        .collect::<Vec<_>>();
    let dff = scratch.0.join("quad.dff");
    write_dff(&dff, &four, b"MLFTMRGTLS  RS  ");
    let frames = 8 * (5 * BLOCK - TAIL);
    assert_eq!(four.len() * 8 / QUAD, frames);

    for mode in ["-f", "-h", "-hh"] {
        let wv = scratch.0.join(format!("quad{mode}.wv"));
        encode(&dff, &wv, mode);
        let expected = unpack(&wv, "-r");
        assert_eq!(expected, four);
        let bytes = fs::read(wv).unwrap();
        let receipt = encoded_blocks(&bytes);
        assert_eq!(receipt.len(), 10);
        let mut modes = Vec::new();
        for (i, pair) in receipt.chunks_exact(2).enumerate() {
            let want = if i == 4 { BLOCK - TAIL } else { BLOCK } as u32;
            assert_eq!((pair[0].1, pair[1].1), (want, want));
            for (lane, &(flags, _, compression)) in pair.iter().enumerate() {
                assert_eq!(flags & 0x1804, if lane == 0 { 0x800 } else { 0x1000 });
                assert_eq!(flags & 0x4000_0000 != 0, i % 2 == lane);
                modes.push(compression);
            }
        }
        assert!(modes.contains(&0) && modes.contains(&1));
        assert_eq!(modes.contains(&3), mode != "-f");

        // A valid compressed payload from a mismatched group cannot be
        // silently interleaved into the neighboring channel pair.
        let next =
            |at| at + 8 + u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let next_group = next(next(0));
        let late_pair = next(next_group);
        let mut misplaced = bytes.clone();
        misplaced[late_pair + 16] ^= 1;
        let mut mismatched = open(&misplaced);
        assert_eq!(
            mismatched.seek((BLOCK * 8) as u64).unwrap_err().to_string(),
            "WavPack DSD group mismatch"
        );
        assert_eq!(mismatched.position(), 0);
        compare_seek(mismatched.as_mut(), &expected, 1);

        let mut d = open(&bytes);
        assert_eq!(d.format().rate, RATE);
        assert_eq!(d.format().encoding, Encoding::DsdMsb);
        assert_eq!(d.format().channels, QUAD as u16);
        assert_eq!(d.format().channel_mask, 0);
        assert_eq!(d.total_frames(), Some(frames as u64));
        let mut out = [0u8; 139];
        let mut pos = 0;
        while pos < expected.len() {
            let n = d.read(AudioMut::Dsd(&mut out)).unwrap();
            assert!(n > 0 && n % 8 == 0);
            let limit = n / 8 * QUAD;
            assert_eq!(out[..limit], expected[pos..pos + limit]);
            pos += limit;
        }
        assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 0);
        for position in [
            3,
            BLOCK * 8 - 7,
            BLOCK * 16 - 1,
            BLOCK * 24 + 5,
            BLOCK * 32 - 5,
            frames - 5,
            frames,
        ] {
            compare_seek(open(&bytes).as_mut(), &expected, position);
        }
        for position in [BLOCK * 32 - 3, 13, BLOCK * 16 - 3, BLOCK * 8 + 5] {
            compare_seek(d.as_mut(), &expected, position);
        }
    }
}
