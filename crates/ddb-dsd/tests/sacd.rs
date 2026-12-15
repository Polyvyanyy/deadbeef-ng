use ddb_dsd::{read_toc, SacdFactory};
use ddb_plugin_api::{AudioMut, DecoderFactory, Encoding, Media};
use std::io::{self, Cursor, Read, Seek, SeekFrom};
struct Bytes(Cursor<Vec<u8>>);
impl Read for Bytes {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.0.read(b)
    }
}
impl Seek for Bytes {
    fn seek(&mut self, s: SeekFrom) -> io::Result<u64> {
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
const SECTOR: usize = 2048;
fn page(image: &mut [u8], n: usize) -> &mut [u8] {
    &mut image[n * SECTOR..(n + 1) * SECTOR]
}
fn u16be(b: &mut [u8], at: usize, n: u16) {
    b[at..at + 2].copy_from_slice(&n.to_be_bytes());
}
fn u32be(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_be_bytes());
}
fn write_area(image: &mut [u8], which: usize, ch: u8, lsn: usize, raw: &[u8]) {
    let area = page(image, which);
    area[..8].copy_from_slice(if ch == 2 { b"TWOCHTOC" } else { b"MULCHTOC" });
    area[8] = 1;
    u16be(area, 10, 4);
    area[20] = 4;
    area[21] = 2;
    area[32] = ch;
    area[69] = 1;
    area[90] = 2;
    u32be(area, 72, lsn as u32);
    let mut rest = raw;
    let mut sections = 0;
    while !rest.is_empty() {
        let start = sections == 0;
        let p = page(image, lsn + sections);
        p[0] = if start { 0x24 } else { 0x20 };
        let at = if start { 6 } else { 3 };
        let len = rest.len().min(SECTOR - at);
        u16be(p, 1, (if start { 0x9000 } else { 0x1000 }) | len as u16);
        p[at..at + len].copy_from_slice(&rest[..len]);
        rest = &rest[len..];
        sections += 1;
    }
    u32be(page(image, which), 76, (lsn + sections - 1) as u32);
    let p = page(image, which + 1);
    p[..8].copy_from_slice(b"SACDTTxt");
    u16be(p, 8, 16);
    p[16..28].copy_from_slice(b"\x01\0\0\0\x01 Track\0");
    let p = page(image, which + 2);
    p[..8].copy_from_slice(b"SACDTRL1");
    u32be(p, 8, lsn as u32);
    u32be(p, 1028, sections as u32);
    let p = page(image, which + 3);
    p[..8].copy_from_slice(b"SACDTRL2");
    p[1030] = 1;
}
fn synthetic_disc() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut image = vec![0; 600 * SECTOR];
    let m = page(&mut image, 510);
    m[..8].copy_from_slice(b"SACDMTOC");
    m[8] = 1;
    m[128] = 1;
    m[138] = 2;
    u32be(m, 64, 520);
    u32be(m, 72, 524);
    u16be(m, 84, 4);
    u16be(m, 86, 4);
    let text = page(&mut image, 511);
    text[..8].copy_from_slice(b"SACDText");
    u16be(text, 16, 32);
    text[32..37].copy_from_slice(b"Caf\xe9\0");
    let a: Vec<_> = (0..4704 * 2).map(|i| (i * 7 + 1) as u8).collect();
    let b: Vec<_> = (0..4704 * 6).map(|i| (i * 5 + 2) as u8).collect();
    write_area(&mut image, 520, 2, 540, &a);
    write_area(&mut image, 524, 6, 555, &b);
    (image, a, b)
}

fn wrap_sectors(logical: &[u8], stride: usize, offset: usize) -> Vec<u8> {
    assert_eq!(logical.len() % SECTOR, 0);
    let mut stored = vec![0xa5; logical.len() / SECTOR * stride];
    for (src, dst) in logical
        .chunks_exact(SECTOR)
        .zip(stored.chunks_exact_mut(stride))
    {
        dst[offset..offset + SECTOR].copy_from_slice(src);
    }
    stored
}

#[test]
fn stereo_and_multichannel_tracks_read_across_sector_layouts() {
    let (logical, a, b) = synthetic_disc();
    for (stride, offset) in [(2048, 0), (2054, 6), (2064, 12)] {
        let image = wrap_sectors(&logical, stride, offset);
        let signature = 510 * stride + offset;
        assert_eq!(SacdFactory.probe(&image[..signature + 8], None), 100);
        assert_eq!(SacdFactory.probe(&image[..signature + 7], None), 0);
        let tracks = read_toc(&mut Bytes(Cursor::new(image.clone()))).unwrap();
        assert_eq!(tracks.len(), 2);
        for (track, id, ch, mask, raw) in
            [(&tracks[0], 1, 2, 3, &a), (&tracks[1], 65537, 6, 0x3f, &b)]
        {
            assert_eq!(track.stream, id);
            assert_eq!(track.title, "Track");
            assert_eq!(track.album, "Café");
            assert_eq!(track.channels, ch as u16);
            assert_eq!(track.channel_mask, mask);
            assert_eq!(track.frames, 37_632);
            let mut d = SacdFactory
                .open(Box::new(Bytes(Cursor::new(image.clone()))), Some(id))
                .unwrap();
            assert_eq!(d.format().rate, 2_822_400);
            assert_eq!(d.format().encoding, Encoding::DsdMsb);
            assert_eq!(d.format().channels, ch as u16);
            let mut out = vec![0; raw.len()];
            assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 37_632);
            assert_eq!(&out, raw);
            let mut odd = vec![0; ch * 4];
            let p = 1019 * 8 + 3;
            d.seek(p).unwrap();
            assert_eq!(d.position(), p);
            assert_eq!(d.read(AudioMut::Dsd(&mut odd)).unwrap(), 32);
            for i in 0..odd.len() {
                assert_eq!(
                    odd[i],
                    (raw[1019 * ch + i] << 3) | (raw[1020 * ch + i] >> 5)
                );
            }
        }
    }
}

#[test]
fn incomplete_2054_sector_fails_before_a_partial_frame() {
    let (logical, _, _) = synthetic_disc();
    let mut image = wrap_sectors(&logical, 2054, 6);
    // Keep all logical sectors before the last sector of the
    // multichannel frame, but not that sector's entire payload.
    let end = 524 * SECTOR + 76;
    let last = u32::from_be_bytes(logical[end..end + 4].try_into().unwrap()) as usize;
    image.truncate((last + 1) * 2054 - 1);
    let mut decoder = SacdFactory
        .open(Box::new(Bytes(Cursor::new(image))), Some(65537))
        .unwrap();
    let error = decoder.read(AudioMut::Dsd(&mut [0; 6])).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "SACD sector outside image");
    assert_eq!(decoder.position(), 0);
}

#[test]
fn compressed_area_in_2054_sectors_is_recognized_but_not_decoded() {
    let (mut logical, _, _) = synthetic_disc();
    page(&mut logical, 520)[21] = 0;
    let image = wrap_sectors(&logical, 2054, 6);
    let tracks = read_toc(&mut Bytes(Cursor::new(image.clone()))).unwrap();
    assert_eq!(
        tracks.iter().map(|t| t.stream).collect::<Vec<_>>(),
        [1, 65537]
    );
    let error = SacdFactory
        .open(Box::new(Bytes(Cursor::new(image.clone()))), Some(1))
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert_eq!(error.to_string(), "DST-compressed SACD track");
    assert!(SacdFactory
        .open(Box::new(Bytes(Cursor::new(image))), Some(65537))
        .is_ok());
}
