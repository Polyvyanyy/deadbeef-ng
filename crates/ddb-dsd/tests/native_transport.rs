use ddb_dsd::{pack, transport_format, DsdFactory};
use ddb_plugin_api::{AudioMut, BitOrder, DecoderFactory, DsdWord, Encoding, Media, WireEncoding};
use std::io::{self, Cursor, Read, Seek, SeekFrom};

const BLOCK_BYTES: usize = 4096;
const BYTES_PER_CHANNEL: usize = BLOCK_BYTES + 8;
const CHANNELS: usize = 2;

struct Memory(Cursor<Vec<u8>>);

impl Read for Memory {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.0.read(dst)
    }
}
impl Seek for Memory {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}
impl Media for Memory {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.0.get_ref().len() as u64)
    }
}

fn dsf(rate: u32, msb: &[u8]) -> Vec<u8> {
    let mut audio = Vec::new();
    for block in msb.chunks(BLOCK_BYTES * CHANNELS) {
        for channel in 0..CHANNELS {
            audio.extend(
                block
                    .chunks_exact(CHANNELS)
                    .map(|group| group[channel].reverse_bits()),
            );
            audio.resize(audio.len() + BLOCK_BYTES - block.len() / CHANNELS, 0xa6);
        }
    }
    let mut bytes = b"DSD ".to_vec();
    bytes.extend(28u64.to_le_bytes());
    bytes.extend((92 + audio.len() as u64).to_le_bytes());
    bytes.extend(0u64.to_le_bytes());
    bytes.extend(b"fmt ");
    bytes.extend(52u64.to_le_bytes());
    for field in [1u32, 0, 2, CHANNELS as u32, rate, 1] {
        bytes.extend(field.to_le_bytes());
    }
    bytes.extend(((msb.len() / CHANNELS) as u64 * 8).to_le_bytes());
    bytes.extend((BLOCK_BYTES as u32).to_le_bytes());
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend((12 + audio.len() as u64).to_le_bytes());
    bytes.extend(audio);
    bytes
}

fn dff(rate: u32, msb: &[u8]) -> Vec<u8> {
    fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_vec();
        bytes.extend((payload.len() as u64).to_be_bytes());
        bytes.extend_from_slice(payload);
        if payload.len() % 2 != 0 {
            bytes.push(0);
        }
        bytes
    }
    let mut properties = b"SND ".to_vec();
    properties.extend(chunk(b"FS  ", &rate.to_be_bytes()));
    properties.extend(chunk(b"CHNL", b"\0\x02SLFTSRGT"));
    properties.extend(chunk(b"CMPR", b"DSD \x0enot compressed\0"));
    let mut form = b"DSD ".to_vec();
    form.extend(chunk(b"FVER", &[1, 5, 0, 0]));
    form.extend(chunk(b"PROP", &properties));
    form.extend(chunk(b"DSD ", msb));
    chunk(b"FRM8", &form)
}

fn big_endian_words(msb: &[u8]) -> Vec<u8> {
    msb.chunks_exact(8)
        .flat_map(|x| [x[0], x[2], x[4], x[6], x[1], x[3], x[5], x[7]])
        .collect()
}

fn reference_window(msb: &[u8], at: usize, count: usize) -> Vec<u8> {
    let mut out = vec![0; count.div_ceil(8) * CHANNELS];
    for bit in 0..count {
        for ch in 0..CHANNELS {
            let source = at + bit;
            let value = (msb[source / 8 * CHANNELS + ch] >> (7 - source % 8)) & 1;
            out[bit / 8 * CHANNELS + ch] |= value << (7 - bit % 8);
        }
    }
    out
}

#[test]
fn dsf_and_dff_reach_identical_native_msb_stereo_words_at_all_dsd_rates() {
    let raw = (0..BYTES_PER_CHANNEL)
        .flat_map(|i| {
            let pattern = [[0x12, 0x9a], [0x34, 0xbc], [0x56, 0xde], [0x78, 0xf0]][i % 4];
            let variation = (i / 4) as u8;
            [
                pattern[0] ^ variation,
                pattern[1] ^ variation.rotate_left(3),
            ]
        })
        .collect::<Vec<_>>();
    let expected = big_endian_words(&raw);
    assert_eq!(
        &expected[..8],
        &[0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0]
    );
    let encoding = WireEncoding::NativeDsd {
        word: DsdWord::U32Be,
        order: BitOrder::MsbFirst,
    };

    for (bits_per_second, bytes_per_second) in [
        (2_822_400, 352_800),
        (5_644_800, 705_600),
        (11_289_600, 1_411_200),
        (22_579_200, 2_822_400),
    ] {
        for source in [dsf(bits_per_second, &raw), dff(bits_per_second, &raw)] {
            let mut decoder = DsdFactory
                .open(Box::new(Memory(Cursor::new(source))), None)
                .unwrap();
            let format = decoder.format();
            assert_eq!(format.rate, bits_per_second);
            assert_eq!(format.encoding, Encoding::DsdMsb);
            assert_eq!((format.channels, format.channel_mask), (2, 3));
            assert_eq!(decoder.total_frames(), Some(BYTES_PER_CHANNEL as u64 * 8));
            let wire = transport_format(format, encoding).unwrap();
            let interleave = wire.frame_bytes() / CHANNELS;
            assert_eq!(interleave, 4);
            // The wire rate counts stereo words, not bytes. A native
            // DSD sink's byte rate is per channel, not aggregate stereo.
            assert_eq!(wire.rate, bytes_per_second / 4);
            assert_eq!(wire.rate * interleave as u32, bytes_per_second);
            assert_eq!(format.rate / 8, bytes_per_second);
            assert_eq!((wire.channels, wire.channel_mask), (2, 3));

            let mut decoded = vec![0; raw.len()];
            assert_eq!(
                decoder.read(AudioMut::Dsd(&mut decoded)).unwrap(),
                BYTES_PER_CHANNEL * 8,
            );
            // DSF's bit reversal happened at decode; DFF was unchanged.
            assert_eq!(decoded, raw);
            let mut wire_bytes = vec![0; raw.len()];
            let mut phase = 0x05;
            assert_eq!(
                pack(wire, &decoded, &mut wire_bytes, &mut phase).unwrap(),
                BYTES_PER_CHANNEL / 4,
            );
            assert_eq!(wire_bytes, expected);
            assert_eq!(phase, 0x05);
            assert_eq!(decoder.position(), BYTES_PER_CHANNEL as u64 * 8);

            // Cross a real DSF channel-block boundary at a sub-byte
            // position, then seek back. Wire packing changes no position.
            for start in [BLOCK_BYTES * 8 - 3, 3] {
                decoder.seek(start as u64).unwrap();
                assert_eq!(decoder.position(), start as u64);
                let mut data = [0; 16];
                assert_eq!(decoder.read(AudioMut::Dsd(&mut data)).unwrap(), 64);
                let window = reference_window(&raw, start, 64);
                assert_eq!(data.as_slice(), window);
                let mut words = [0; 16];
                assert_eq!(pack(wire, &data, &mut words, &mut phase).unwrap(), 2);
                assert_eq!(words.as_slice(), big_endian_words(&window));
                assert_eq!(decoder.position(), start as u64 + 64);
            }
        }
    }
}
