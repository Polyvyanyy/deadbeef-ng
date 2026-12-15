use ddb_dsd::{read_toc, SacdFactory};
use ddb_plugin_api::{AudioMut, DecoderFactory, Media};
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
#[test]
fn stereo_and_multichannel_tracks_read_across_sectors() {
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
    let tracks = read_toc(&mut Bytes(Cursor::new(image.clone()))).unwrap();
    assert_eq!(tracks.len(), 2);
    for (track, id, ch, raw) in [(&tracks[0], 1, 2, &a), (&tracks[1], 65537, 6, &b)] {
        assert_eq!(track.stream, id);
        assert_eq!(track.title, "Track");
        assert_eq!(track.album, "Café");
        let mut d = SacdFactory
            .open(Box::new(Bytes(Cursor::new(image.clone()))), Some(id))
            .unwrap();
        let mut out = vec![0; raw.len()];
        assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 37_632);
        assert_eq!(&out, raw);
        let mut odd = vec![0; ch * 4];
        let p = 1019 * 8 + 3;
        d.seek(p).unwrap();
        assert_eq!(d.read(AudioMut::Dsd(&mut odd)).unwrap(), 32);
        for i in 0..odd.len() {
            assert_eq!(
                odd[i],
                (raw[1019 * ch + i] << 3) | (raw[1020 * ch + i] >> 5)
            );
        }
    }
}
