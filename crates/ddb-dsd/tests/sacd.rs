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
fn malformed_compressed_six_channel_area_is_listed_but_rejected() {
    let (mut logical, _, _) = synthetic_disc();
    page(&mut logical, 524)[21] = 0;
    let image = wrap_sectors(&logical, 2054, 6);
    let tracks = read_toc(&mut Bytes(Cursor::new(image.clone()))).unwrap();
    assert_eq!(
        tracks.iter().map(|t| t.stream).collect::<Vec<_>>(),
        [1, 65537]
    );
    let error = SacdFactory
        .open(Box::new(Bytes(Cursor::new(image.clone()))), Some(65537))
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "SACD sector coding differs from its area");
    assert!(SacdFactory
        .open(Box::new(Bytes(Cursor::new(image))), Some(1))
        .is_ok());
}

type DstPacket<'a> = (Option<(u8, u8)>, &'a [u8]);

fn dst_page(image: &mut [u8], n: usize, packets: &[DstPacket<'_>]) {
    let page = page(image, n);
    page.fill(0);
    let count = packets.len();
    let starts = packets.iter().filter(|p| p.0.is_some()).count();
    page[0] = ((count << 5) | (starts << 2) | 1) as u8;
    let mut record = 1 + count * 2;
    let mut data = record + starts * 4;
    for (i, (start, bytes)) in packets.iter().enumerate() {
        let flags = if start.is_some() { 0x9000 } else { 0x1000 };
        u16be(page, 1 + 2 * i, flags | bytes.len() as u16);
        if let Some((stamp, span)) = start {
            page[record + 2] = *stamp;
            page[record + 3] = span << 2;
            record += 4;
        }
        page[data..data + bytes.len()].copy_from_slice(bytes);
        data += bytes.len();
    }
}

fn synthetic_dst() -> (Vec<u8>, [Vec<u8>; 3]) {
    let (mut image, _, _) = synthetic_disc();
    let raw = std::array::from_fn(|f| {
        (0..9408)
            .map(|i| (i * (7 + f * 2) + f * 11 + 1) as u8)
            .collect::<Vec<_>>()
    });
    let coded = raw.each_ref().map(|raw| [vec![0], raw.clone()].concat());
    let [a, b, c] = &coded;
    dst_page(&mut image, 540, &[(Some((0, 5)), &a[..2000])]);
    for i in 1..4 {
        dst_page(&mut image, 540 + i, &[(None, &a[i * 2000..(i + 1) * 2000])]);
    }
    dst_page(
        &mut image,
        544,
        &[(None, &a[8000..]), (Some((1, 6)), &b[..600])],
    );
    for i in 0..4 {
        dst_page(
            &mut image,
            545 + i,
            &[(None, &b[600 + i * 2000..2600 + i * 2000])],
        );
    }
    dst_page(
        &mut image,
        549,
        &[(None, &b[8600..]), (Some((2, 6)), &c[..1200])],
    );
    for i in 0..4 {
        dst_page(
            &mut image,
            550 + i,
            &[(None, &c[1200 + i * 2000..3200 + i * 2000])],
        );
    }
    dst_page(&mut image, 554, &[(None, &c[9200..])]);

    let area = page(&mut image, 520);
    area[21] = 0;
    area[69] = 2;
    u32be(area, 76, 554);
    let offsets = page(&mut image, 522);
    u32be(offsets, 1028, 4);
    u32be(offsets, 12, 544);
    u32be(offsets, 1032, 11);
    let times = page(&mut image, 523);
    times[14] = 1;
    times[1034] = 2;
    (image, raw)
}

#[test]
fn dst_packet_assembly_respects_shared_track_sector_and_bit_seeks() {
    const FRAME: u64 = 37_632;
    let (logical, raw) = synthetic_dst();
    let second = [&raw[1][..], &raw[2][..]].concat();
    for (stride, offset) in [(2048, 0), (2054, 6), (2064, 12)] {
        let image = wrap_sectors(&logical, stride, offset);
        let toc = read_toc(&mut Bytes(Cursor::new(image.clone()))).unwrap();
        assert_eq!(toc[0].frames, FRAME);
        assert_eq!(toc[1].frames, 2 * FRAME);
        for (id, expected) in [(1, &raw[0]), (2, &second)] {
            let mut d = SacdFactory
                .open(Box::new(Bytes(Cursor::new(image.clone()))), Some(id))
                .unwrap();
            assert_eq!(d.format().channels, 2);
            assert_eq!(d.format().encoding, Encoding::DsdMsb);
            assert_eq!(d.total_frames(), Some(expected.len() as u64 * 4));
            let mut out = vec![0; expected.len() + 2];
            assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), expected.len() * 4);
            assert_eq!(&out[..expected.len()], expected);
            assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 0);
            for pos in [0, 7999, 18_817, FRAME - 3, FRAME + 5, 3] {
                if pos + 32 > expected.len() as u64 * 4 {
                    continue; // At the shorter track's end there is no following frame.
                }
                d.seek(pos).unwrap();
                assert_eq!(d.position(), pos);
                assert_eq!(d.read(AudioMut::Dsd(&mut out[..8])).unwrap(), 32);
                let shift = pos % 8;
                let at = (pos / 8) as usize * 2;
                for (i, b) in out[..8].iter().enumerate() {
                    let (first, next) = (expected[at + i], expected[at + i + 2]);
                    assert_eq!(
                        *b,
                        ((u16::from(first) << shift) | (u16::from(next) >> (8 - shift))) as u8
                    );
                }
            }
        }
    }
}

#[test]
fn dst_errors_do_not_advance_position_or_poison_a_valid_seek() {
    let (mut logical, raw) = synthetic_dst();
    // Report an incorrect duration for track 2's second stored frame,
    // so the decoder cannot treat the truncated literal data as silence.
    page(&mut logical, 549)[8] = 5 << 2;
    let mut d = SacdFactory
        .open(Box::new(Bytes(Cursor::new(logical))), Some(2))
        .unwrap();
    let mut buf = [0; 4];
    let err = d.seek(37_632).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(d.position(), 0);
    d.seek(0).unwrap();
    assert_eq!(d.read(AudioMut::Dsd(&mut buf)).unwrap(), 16);
    assert_eq!(buf, raw[1][..4]);
}

#[test]
fn dst_routes_arithmetic_frames_and_rejects_malformed_mapping() {
    let (mut logical, _, _) = synthetic_disc();
    let area = page(&mut logical, 520);
    area[21] = 0;
    u32be(area, 76, 541);
    u32be(page(&mut logical, 522), 1028, 2);
    // The same one-tap mathematical vector used for the DFF decoder:
    // shared first-order tap -1, constant probability, zero arithmetic point.
    // Its reconstructed bytes are 0xaa in both channels.
    let coded = [0xfc, 0x00, 0xff, 0x80];
    dst_page(&mut logical, 540, &[(Some((0, 2)), &coded[..2])]);
    dst_page(&mut logical, 541, &[(None, &coded[2..])]);
    let mut d = SacdFactory
        .open(Box::new(Bytes(Cursor::new(logical.clone()))), None)
        .unwrap();
    let mut out = [0; 9408];
    assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 37_632);
    assert_eq!(out, [0xaa; 9408]);

    // Changing the mapping bit without supplying the matching table data
    // makes this frame malformed even when alternate mappings are supported.
    page(&mut logical, 540)[7] = 0xf8;
    let err = SacdFactory
        .open(Box::new(Bytes(Cursor::new(logical))), None)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn five_channel_shared_coded_frame_is_assembled_in_the_multichannel_area() {
    let (mut logical, _, _) = synthetic_disc();
    let area = page(&mut logical, 524);
    area[21] = 0;
    area[32] = 5;
    u32be(area, 76, 556);
    u32be(page(&mut logical, 526), 1028, 2);
    let coded = [0xfc, 0, 0x1f, 0xf0, 0];
    dst_page(&mut logical, 555, &[(Some((0, 2)), &coded[..2])]);
    dst_page(&mut logical, 556, &[(None, &coded[2..])]);
    let image = wrap_sectors(&logical, 2054, 6);
    let mut d = SacdFactory
        .open(Box::new(Bytes(Cursor::new(image))), Some(65537))
        .unwrap();
    assert_eq!(d.format().channels, 5);
    assert_eq!(d.format().channel_mask, 0x37);
    assert_eq!(d.total_frames(), Some(37_632));
    d.seek(1).unwrap();
    let mut out = [0; 10];
    assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), 16);
    assert_eq!(out, [0x55; 10]);
}
