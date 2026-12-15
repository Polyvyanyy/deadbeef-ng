use ddb_dsd::DsdFactory;
use ddb_plugin_api::{AudioMut, DecoderFactory, Media};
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
    let crc = data.iter().fold(u32::MAX, |crc, &b| {
        crc.wrapping_mul(3).wrapping_add(u32::from(b))
    });
    let flags = 0x8000_0000u32 | (9 << 23) | 0x1800;
    let mut b = b"wvpk".to_vec();
    b.extend((28 + data.len() as u32).to_le_bytes());
    b.extend(0x410u16.to_le_bytes());
    b.extend([0, 0]);
    b.extend(total.to_le_bytes());
    b.extend(group.to_le_bytes());
    b.extend((data.len() as u32 / 2).to_le_bytes());
    b.extend(flags.to_le_bytes());
    b.extend(crc.to_le_bytes());
    b.extend([14, (data.len() as u8 + 2) / 2, 3, 0]);
    b.extend_from_slice(data);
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
