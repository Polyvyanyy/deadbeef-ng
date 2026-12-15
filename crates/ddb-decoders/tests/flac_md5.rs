use ddb_decoders::{verify_flac_md5, FlacMd5};
use ddb_plugin_api::Media;
use std::{
    io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

struct Input {
    data: Cursor<Vec<u8>>,
    read: Arc<AtomicUsize>,
}
impl Read for Input {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let n = self.data.read(dst)?;
        self.read.fetch_add(n, Ordering::Relaxed);
        Ok(n)
    }
}
impl Seek for Input {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.data.seek(to)
    }
}
impl Media for Input {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.data.get_ref().len() as u64)
    }
}

fn input(data: Vec<u8>) -> Input {
    Input {
        data: Cursor::new(data),
        read: Arc::new(AtomicUsize::new(0)),
    }
}

fn verify(data: Vec<u8>) -> io::Result<FlacMd5> {
    verify_flac_md5(Box::new(input(data)), || false)
}

fn digest(hex: &str) -> [u8; 16] {
    std::array::from_fn(|i| u8::from_str_radix(&hex[i * 2..][..2], 16).unwrap())
}

// Digests independently measured on the original integer samples,
// via little-endian two's complement and Python hashlib.
const GOLDEN: [(u8, &str); 4] = [
    (16, "3013fd70964b12a1ca77862c5fbf8482"),
    (20, "d7c275bdd1f34322f91da37a5a2a63a3"),
    (24, "15514a2fa36e117a07b7c06cd83951c6"),
    (32, "ab931bcb79590385d6e74d7df92e3d20"),
];

fn sample(width: u8, i: usize, ch: usize) -> i32 {
    let edge = 1i64 << (width - 1);
    let choices = [
        -edge,
        edge - 1,
        -1,
        1,
        -edge + 1,
        edge - 2,
        edge / 3 + (i % 31) as i64,
        -edge / 5 - ((i * 7 + ch) % 17) as i64,
    ];
    choices[(i + 3 * ch) % 8] as i32
}

fn fixture(width: u8, block: u16, md5: [u8; 16]) -> Vec<u8> {
    let mut flac = b"fLaC\x80\0\0\x22".to_vec();
    flac.extend(block.to_be_bytes());
    flac.extend(block.to_be_bytes());
    flac.extend([0; 6]);
    let fields =
        (44_100u64 << 44) | (1 << 41) | (u64::from(width - 1) << 36) | (u64::from(block) * 2);
    flac.extend(fields.to_be_bytes());
    flac.extend(md5);
    for frame in 0..2u8 {
        // Fixed frame numbers, inherited sample size, stereo verbatim.
        let mut block_out = vec![0xff, 0xf8, 0x79, 0x10, frame];
        block_out.extend((block - 1).to_be_bytes());
        block_out.push(block_out.iter().fold(0u8, |mut crc, &byte| {
            crc ^= byte;
            for _ in 0..8 {
                crc = crc << 1 ^ if crc & 128 != 0 { 7 } else { 0 };
            }
            crc
        }));
        let mut position = 0;
        let mut push = |value: u32, width: u8| {
            for n in (0..width).rev() {
                if position == 0 {
                    block_out.push(0);
                }
                *block_out.last_mut().unwrap() |= ((value >> n) as u8 & 1) << (7 - position);
                position = (position + 1) % 8;
            }
        };
        for ch in 0..2 {
            push(2, 8);
            for i in 0..usize::from(block) {
                let n = usize::from(frame) * usize::from(block) + i;
                push(sample(width, n, ch) as u32, width);
            }
        }
        let crc = block_out.iter().fold(0u16, |mut crc, &byte| {
            crc ^= u16::from(byte) << 8;
            for _ in 0..8 {
                crc = crc << 1 ^ if crc & 32768 != 0 { 0x8005 } else { 0 };
            }
            crc
        });
        block_out.extend(crc.to_be_bytes());
        flac.extend(block_out);
    }
    flac
}

#[test]
fn checks_all_integer_depths_and_reports_only_digest_mismatch() {
    for (width, hex) in GOLDEN {
        let md5 = digest(hex);
        let stream = fixture(width, 257, md5);
        let mut source = input(stream.clone());
        source.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(
            verify_flac_md5(Box::new(source), || false).unwrap(),
            FlacMd5::Match {
                digest: md5,
                frames: 514,
            },
        );

        let mut wrong = stream;
        wrong[26] ^= 1;
        assert_eq!(
            verify(wrong.clone()).unwrap(),
            FlacMd5::Mismatch {
                expected: wrong[26..42].try_into().unwrap(),
                actual: md5,
                frames: 514,
            },
        );
    }
}

#[test]
fn distinguishes_unset_digest_and_bad_flac() {
    let source = input(fixture(32, 8192, [0; 16]));
    let read = source.read.clone();
    assert_eq!(
        verify_flac_md5(Box::new(source), || false).unwrap(),
        FlacMd5::NotAvailable,
    );
    assert!(read.load(Ordering::Relaxed) < 16_384);

    let mut truncated_header = fixture(20, 257, [1; 16]);
    truncated_header.truncate(41);
    assert!(verify(truncated_header).is_err());

    let mut bad_frame = fixture(20, 257, [1; 16]);
    *bad_frame.last_mut().unwrap() ^= 1;
    assert_eq!(
        verify(bad_frame).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn verifies_without_declared_sample_count_but_does_not_accept_a_prefix() {
    let mut stream = fixture(16, 257, digest(GOLDEN[0].1));
    // Clear only the 36-bit count, leaving rate/channel/width unchanged.
    stream[21] &= 0xf0;
    stream[22..26].fill(0);
    assert!(matches!(
        verify(stream.clone()).unwrap(),
        FlacMd5::Match { frames: 514, .. },
    ));

    // A checksum of just the first block must not pass when a second
    // frame is physically present beyond the declared sample count.
    stream[24..26].copy_from_slice(&257u16.to_be_bytes());
    stream[26..42].copy_from_slice(&digest("fc9de2d5d38d1b52fd6630bf7de39721"));
    assert_eq!(verify(stream).unwrap_err().kind(), ErrorKind::InvalidData);
}

#[test]
fn cancellation_is_observed_while_reading_a_frame() {
    let data = fixture(32, 8192, [1; 16]);
    let limit = data.len();
    let source = input(data);
    let read = source.read.clone();
    let error =
        verify_flac_md5(Box::new(source), || read.load(Ordering::Relaxed) >= 16_384).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert!(read.load(Ordering::Relaxed) < limit / 3);
}

#[test]
#[ignore = "independent FLAC decoder requires the flac executable"]
fn reference_flac_agrees_for_all_precisions_and_header_mismatch() {
    use std::{fs, path::PathBuf, process::Command};
    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!("ddb-flac-md5-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let dir = Directory(dir);
    for (width, hex) in GOLDEN {
        let mut stream = fixture(width, 257, digest(hex));
        let path = dir.0.join(format!("{width}-bit.flac"));
        for (scenario, valid) in [
            ("perfect digest", true),
            ("wrong digest", false),
            ("unset digest", true),
        ] {
            if scenario == "wrong digest" {
                stream[26] ^= 1;
            } else if scenario == "unset digest" {
                stream[26..42].fill(0);
            }
            fs::write(&path, &stream).unwrap();
            let outcome = Command::new("flac")
                .args(["--test", "--silent"])
                .arg(&path)
                .output()
                .unwrap();
            assert_eq!(
                outcome.status.success(),
                valid,
                "{width} bits, {scenario}: {}",
                String::from_utf8_lossy(&outcome.stderr),
            );
        }
    }
}
