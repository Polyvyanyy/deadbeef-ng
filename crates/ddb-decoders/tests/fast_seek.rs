#![cfg(all(feature = "native-codecs", target_os = "linux"))]
use ddb_decoders::PcmFactory;
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Media};
use std::{
    io::{self, Cursor, Read, Seek, SeekFrom},
    sync::{atomic::{AtomicU64, Ordering}, Arc},
};

struct Counted(Cursor<Arc<[u8]>>, Arc<AtomicU64>);
impl Read for Counted {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let read = self.0.read(b)?;
        self.1.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}
impl Seek for Counted {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> { self.0.seek(to) }
}
impl Media for Counted {
    fn is_seekable(&self) -> bool { true }
    fn byte_len(&self) -> Option<u64> { Some(self.0.get_ref().len() as u64) }
}
fn decode_samples(decoder: &mut dyn Decoder, mut skip: u64, out: &mut [f32]) {
    let mut scratch = [0.0; 1024];
    while skip != 0 {
        let amount = skip.min(scratch.len() as u64) as usize;
        let n = decoder.read(AudioMut::F32(&mut scratch[..amount])).unwrap();
        assert!(n > 0);
        skip -= n as u64;
    }
    let mut filled = 0;
    while filled < out.len() {
        let n = decoder.read(AudioMut::F32(&mut out[filled..])).unwrap();
        assert!(n > 0);
        filled += n;
    }
}
fn packet_fixture() -> Vec<Vec<u8>> {
    let file = include_bytes!("fixtures/opus-packets.ogg");
    let mut pos = 0;
    let mut packets = Vec::new();
    let mut packet = Vec::new();
    while pos < file.len() {
        let count = usize::from(file[pos + 26]);
        let laces = &file[pos + 27..pos + 27 + count];
        pos += 27 + count;
        for &lace in laces {
            packet.extend_from_slice(&file[pos..pos + usize::from(lace)]);
            pos += usize::from(lace);
            if lace < 255 { packets.push(std::mem::take(&mut packet)); }
        }
    }
    packets
}
fn ogg_page(out: &mut Vec<u8>, sequence: u32, flags: u8, granule: u64, packets: &[Vec<u8>]) {
    let start = out.len();
    out.extend(b"OggS");
    out.extend([0, flags]);
    out.extend(granule.to_le_bytes());
    out.extend(0x72656631u32.to_le_bytes());
    out.extend(sequence.to_le_bytes());
    out.extend([0; 5]);
    for packet in packets {
        out.extend(std::iter::repeat_n(255, packet.len() / 255));
        out.push((packet.len() % 255) as u8);
    }
    out[start + 26] = (out.len() - start - 27) as u8;
    for packet in packets { out.extend(packet); }
    let crc = out[start..].iter().fold(0u32, |mut crc, &byte| {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 { crc = (crc << 1) ^ if crc & (1 << 31) != 0 { 0x04c1_1db7 } else { 0 }; }
        crc
    });
    out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
}
#[test]
fn distant_native_opus_seek_matches_linear_pcm_without_decoding_prefix() {
    let packets = packet_fixture();
    let audio = &packets[2..packets.len() - 1];
    let mut ogg = Vec::new();
    ogg_page(&mut ogg, 0, 2, 0, &packets[..1]);
    ogg_page(&mut ogg, 1, 0, 0, &packets[1..2]);
    let mut granule = 0u64;
    for page in 0..180 {
        granule += (audio.len() * 960) as u64;
        ogg_page(&mut ogg, page + 2, if page == 179 { 4 } else { 0 }, granule, audio);
    }
    let target = 137 * 48_000 + 123;
    let len = ogg.len() as u64;
    let data: Arc<[u8]> = ogg.into();
    let bytes_read = Arc::new(AtomicU64::new(0));
    let open = || PcmFactory.open(Box::new(Counted(Cursor::new(data.clone()), bytes_read.clone())), None).unwrap();
    let mut linear = open();
    let mut expected = [0.0; 257];
    decode_samples(linear.as_mut(), target, &mut expected);
    let mut cold = open();
    bytes_read.store(0, Ordering::Relaxed);
    cold.seek(target).unwrap();
    assert_eq!(cold.position(), target);
    let mut actual = [0.0; 257];
    decode_samples(cold.as_mut(), 0, &mut actual);
    assert!(actual.iter().zip(expected).all(|(a, b)| (a - b).abs() < 0.000_02), "wrong absolute PCM window");
    assert!(bytes_read.load(Ordering::Relaxed) < len / 2, "seek scanned most of the physical stream");
}
