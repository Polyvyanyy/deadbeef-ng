//! Small, independently written containers with known sample values.

pub struct Flac {
    pub bytes: Vec<u8>,
    /// Independent reference in signed, left-aligned 32-bit representation.
    pub pcm: Vec<i32>,
}

const SHORT_BLOCK: usize = 257;
const LONG_BLOCK: usize = 263;
const BLOCKS: usize = 31;
pub const PCM_FRAMES: usize = SHORT_BLOCK * BLOCKS + (LONG_BLOCK - SHORT_BLOCK) * (BLOCKS / 2);

pub fn pcm_sample(frame: usize, channel: usize, bits: u8) -> i32 {
    // Neighboring high-amplitude samples differ in the lowest valid bit.
    let magnitude = (1i32 << (bits - 2)) + (frame % 251) as i32;
    let signed = if (channel + frame / 751) % 2 == 0 {
        magnitude
    } else {
        -magnitude
    };
    signed << (32 - bits)
}

fn crc(data: &[u8], width: usize, polynomial: u16) -> u16 {
    let mask = if width == 8 { 0xff } else { 0xffff };
    let top = 1 << (width - 1);
    let mut value = 0;
    for &byte in data {
        value ^= u16::from(byte) << (width - 8);
        for _ in 0..8 {
            value = if value & top != 0 {
                (value << 1) ^ polynomial
            } else {
                value << 1
            } & mask;
        }
    }
    value
}

struct Bits<'a> {
    bytes: &'a mut Vec<u8>,
    used: u8,
}

impl Bits<'_> {
    fn append(&mut self, pattern: u32, bits: u8) {
        for bit in (0..bits).rev() {
            if self.used == 0 {
                self.bytes.push(0);
            }
            let tail = self.bytes.last_mut().unwrap();
            *tail |= ((pattern >> bit) as u8 & 1) << (7 - self.used);
            self.used = (self.used + 1) % 8;
        }
    }
}

/// Stereo, fixed sample size from STREAMINFO, variable-block headers and
/// verbatim subframes. A zero STREAMINFO MD5 means no checksum was provided.
pub fn flac(rate: u32, bits: u8, seektable: bool) -> Flac {
    assert!(matches!(bits, 16 | 20 | 24 | 32));
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[if seektable { 0 } else { 0x80 }, 0, 0, 34]);
    bytes.extend_from_slice(&(SHORT_BLOCK as u16).to_be_bytes());
    bytes.extend_from_slice(&(LONG_BLOCK as u16).to_be_bytes());
    bytes.extend_from_slice(&[0; 6]); // Unknown minimum and maximum encoded sizes.
    let stream_info = (u64::from(rate) << 44)
        | (1 << 41) // Two independent channels.
        | (u64::from(bits - 1) << 36)
        | PCM_FRAMES as u64;
    bytes.extend_from_slice(&stream_info.to_be_bytes());
    bytes.extend_from_slice(&[0; 16]);

    let mut media = Vec::new();
    let mut seek_points = Vec::new();
    let mut offset = 0;
    for block in 0..BLOCKS {
        let frames = [SHORT_BLOCK, LONG_BLOCK][block % 2];
        if block % 5 == 0 {
            seek_points.extend_from_slice(&(offset as u64).to_be_bytes());
            seek_points.extend_from_slice(&(media.len() as u64).to_be_bytes());
            seek_points.extend_from_slice(&(frames as u16).to_be_bytes());
        }
        let start = media.len();
        media.extend_from_slice(&[0xff, 0xf9, 0x70, 0x10]);
        // All fixture sample numbers are below the UTF-8 surrogate range.
        let mut scratch = [0; 4];
        let encoded_number = char::from_u32(offset as u32)
            .unwrap()
            .encode_utf8(&mut scratch);
        media.extend_from_slice(encoded_number.as_bytes());
        media.extend_from_slice(&((frames - 1) as u16).to_be_bytes());
        media.push(crc(&media[start..], 8, 0x07) as u8);
        let mut sink = Bits {
            bytes: &mut media,
            used: 0,
        };
        for channel in 0..2 {
            sink.append(0x02, 8); // Verbatim subframe with no wasted bits.
            for frame in offset..offset + frames {
                let sample = pcm_sample(frame, channel, bits) >> (32 - bits);
                sink.append(sample as u32, bits);
            }
        }
        let checksum = crc(&media[start..], 16, 0x8005);
        media.extend_from_slice(&checksum.to_be_bytes());
        offset += frames;
    }
    if seektable {
        let length = (seek_points.len() as u32).to_be_bytes();
        bytes.push(0x83);
        bytes.extend_from_slice(&length[1..]);
        bytes.extend_from_slice(&seek_points);
    }
    bytes.extend(media);
    let pcm = (0..PCM_FRAMES)
        .flat_map(|frame| (0..2).map(move |channel| pcm_sample(frame, channel, bits)))
        .collect();
    Flac { bytes, pcm }
}

#[derive(Clone, Copy)]
pub enum CueEncoding {
    Utf8,
    Windows1251,
    Gbk,
}

impl CueEncoding {
    pub const fn album(self) -> &'static str {
        match self {
            Self::Utf8 => "Blue sky",
            Self::Windows1251 => "Альбом: голубое небо над городом",
            Self::Gbk => "专辑：蓝天白云下的城市",
        }
    }

    fn title_bytes(self) -> &'static [u8] {
        match self {
            Self::Utf8 => self.album().as_bytes(),
            Self::Windows1251 => b"\xc0\xeb\xfc\xe1\xee\xec: \xe3\xee\xeb\xf3\xe1\xee\xe5 \xed\xe5\xe1\xee \xed\xe0\xe4 \xe3\xee\xf0\xee\xe4\xee\xec",
            Self::Gbk => b"\xd7\xa8\xbc\xad\xa3\xba\xc0\xb6\xcc\xec\xb0\xd7\xd4\xc6\xcf\xc2\xb5\xc4\xb3\xc7\xca\xd0",
        }
    }
}

/// The second track has pregap audio stored in the image. The first may
/// instead request virtual pregap without changing either source position.
pub fn cue(encoding: CueEncoding, virtual_pregap: bool) -> Vec<u8> {
    let mut bytes = b"PERFORMER \"The Trackers\"\r\nTITLE \"".to_vec();
    bytes.extend_from_slice(encoding.title_bytes());
    bytes.extend_from_slice(
        b"\"\r\nFILE \"image.flac\" WAVE\r\n  TRACK 01 AUDIO\r\n    TITLE \"First\"\r\n",
    );
    if virtual_pregap {
        bytes.extend_from_slice(b"    PREGAP 00:00:01\r\n");
    }
    bytes.extend_from_slice(
        b"    INDEX 01 00:00:00\r\n  TRACK 02 AUDIO\r\n    TITLE \"Second\"\r\n    INDEX 00 00:00:02\r\n    INDEX 01 00:00:03",
    );
    bytes
}

pub const DSD64: u32 = 2_822_400;
pub const DSD128: u32 = DSD64 * 2;
pub const DSF_BLOCK: usize = 4096;

/// Generate unequal, asymmetric channels in oldest-bit-first, byte-interleaved
/// order. This distinguishes a byte-order bug from a channel-order bug.
pub fn dsd_pattern(channels: usize, bytes_per_channel: usize) -> Vec<u8> {
    (0..bytes_per_channel)
        .flat_map(|time| {
            (0..channels).map(move |ch| {
                (time as u8)
                    .wrapping_mul(37)
                    .wrapping_add(0x12 + (ch as u8) * 19)
                    ^ ((time >> 8) as u8)
            })
        })
        .collect()
}

pub fn dsf(rate: u32, channels: usize, dsd: &[u8], valid_bits: u64) -> Vec<u8> {
    let channel_type: u32 = match channels {
        1 => 1,
        2 => 2,
        6 => 7,
        _ => panic!("unsupported fixture channel layout"),
    };
    let bytes_per_channel = valid_bits.div_ceil(8) as usize;
    assert_eq!(dsd.len(), channels * bytes_per_channel);
    let block_count = bytes_per_channel.div_ceil(DSF_BLOCK);
    let data_len = block_count * DSF_BLOCK * channels;
    let mut bytes = b"DSD ".to_vec();
    bytes.extend_from_slice(&28u64.to_le_bytes());
    bytes.extend_from_slice(&(92u64 + data_len as u64).to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes()); // no ID3 segment
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&52u64.to_le_bytes());
    for field in [1, 0, channel_type, channels as u32, rate, 1] {
        bytes.extend_from_slice(&field.to_le_bytes());
    }
    bytes.extend_from_slice(&valid_bits.to_le_bytes());
    bytes.extend_from_slice(&(DSF_BLOCK as u32).to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(12u64 + data_len as u64).to_le_bytes());
    for block in 0..block_count {
        for channel in 0..channels {
            for frame in block * DSF_BLOCK..(block + 1) * DSF_BLOCK {
                let byte = if frame < bytes_per_channel {
                    dsd[frame * channels + channel].reverse_bits()
                } else {
                    0
                };
                bytes.push(byte);
            }
        }
    }
    bytes
}

fn iff_chunk(dst: &mut Vec<u8>, id: &[u8; 4], bytes: &[u8]) {
    dst.extend_from_slice(id);
    dst.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    dst.extend_from_slice(bytes);
    if bytes.len() % 2 != 0 {
        dst.push(0);
    }
}

pub fn dff(rate: u32, channels: usize, dsd: &[u8]) -> Vec<u8> {
    let channel_names = match channels {
        1 => &b"C   "[..],
        2 => &b"SLFTSRGT"[..],
        6 => &b"MLFTMRGTC   LFE LS  RS  "[..],
        _ => panic!("unsupported fixture channel layout"),
    };
    assert_eq!(dsd.len() % channels, 0);
    let mut sound_properties = b"SND ".to_vec();
    iff_chunk(&mut sound_properties, b"FS  ", &rate.to_be_bytes());
    let mut layout = (channels as u16).to_be_bytes().to_vec();
    layout.extend_from_slice(channel_names);
    iff_chunk(&mut sound_properties, b"CHNL", &layout);
    iff_chunk(&mut sound_properties, b"CMPR", b"DSD \x0enot compressed");
    let mut form_data = b"DSD ".to_vec();
    iff_chunk(&mut form_data, b"FVER", &0x0105_0000u32.to_be_bytes());
    iff_chunk(&mut form_data, b"PROP", &sound_properties);
    iff_chunk(&mut form_data, b"DSD ", dsd);
    let mut bytes = Vec::new();
    iff_chunk(&mut bytes, b"FRM8", &form_data);
    bytes
}

pub fn dop_reference(dsd: &[u8], channels: usize, wide: bool) -> Vec<u8> {
    assert_eq!(dsd.len() % (2 * channels), 0);
    let mut output = Vec::new();
    for (frame, pair) in dsd.chunks_exact(2 * channels).enumerate() {
        let marker = [0x05, 0xfa][frame % 2];
        for channel in 0..channels {
            if wide {
                output.push(0);
            }
            output.extend_from_slice(&[pair[channels + channel], pair[channel], marker]);
        }
    }
    output
}

/// Second-order sigma–delta reference: one low-distortion test tone per channel.
/// The reference PCM is evaluated separately from the converter.
pub fn dsd_tone(rate: u32, channels: usize, bytes_per_channel: usize) -> Vec<u8> {
    let mut state = vec![(0.0, 0.0, 0.0); channels];
    let mut bytes = Vec::with_capacity(channels * bytes_per_channel);
    for byte in 0..bytes_per_channel {
        for (ch, (first, second, previous)) in state.iter_mut().enumerate() {
            let mut packed = 0;
            for bit in 0..8 {
                let time = (byte * 8 + bit) as f64 / f64::from(rate);
                *first += reference_tone(time, ch) - *previous;
                *second += *first - *previous;
                let one = *second >= 0.0;
                *previous = if one { 1.0 } else { -1.0 };
                packed = (packed << 1) | u8::from(one);
            }
            bytes.push(packed);
        }
    }
    bytes
}

pub fn reference_tone(time: f64, channel: usize) -> f64 {
    0.23 * (std::f64::consts::TAU * (997.0 + 123.0 * channel as f64) * time).sin()
}

const SECTOR: usize = 2048;
pub const SACD_BYTES_PER_FRAME: usize = 4704;

fn area_text(dst: &mut [u8], tracks: [&[u8]; 2], artist: &[u8]) {
    dst[..8].copy_from_slice(b"SACDTTxt");
    let mut offset = 32;
    for (index, name) in tracks.into_iter().enumerate() {
        put16(dst, 8 + index * 2, offset as u16);
        let mut entry = vec![2, 0, 0, 0, 1, 0x20];
        entry.extend_from_slice(name);
        entry.extend_from_slice(&[0, 2, 0x20]);
        entry.extend_from_slice(artist);
        entry.push(0);
        dst[offset..offset + entry.len()].copy_from_slice(&entry);
        offset += entry.len();
    }
}

fn put16(dst: &mut [u8], at: usize, value: u16) {
    dst[at..at + 2].copy_from_slice(&value.to_be_bytes());
}

fn put32(dst: &mut [u8], at: usize, value: u32) {
    dst[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn sectors_for_frame(channels: usize) -> usize {
    // The first packet costs 6 header bytes, later packets cost 3. Keep
    // every packet under the smaller limit for a simple split.
    (channels * SACD_BYTES_PER_FRAME).div_ceil(SECTOR - 6)
}

fn write_sacd_frame(dst: &mut [u8], dsd: &[u8], number: u8) {
    for (i, payload) in dsd.chunks(SECTOR - 6).enumerate() {
        let sector = &mut dst[i * SECTOR..][..SECTOR];
        let offset = if i == 0 {
            sector[0] = 0x24;
            put16(sector, 1, 0x9000 | payload.len() as u16);
            sector[3..6].copy_from_slice(&[0, 0, number]);
            6
        } else {
            sector[0] = 0x20;
            put16(sector, 1, 0x1000 | payload.len() as u16);
            3
        };
        sector[offset..offset + payload.len()].copy_from_slice(payload);
    }
}

fn sacd_area(image: &mut [u8], toc: usize, first_sector: usize, channels: usize) {
    let block = &mut image[toc * SECTOR..][..SECTOR * 4];
    let header = &mut block[..SECTOR];
    let mut audio_sector = first_sector;
    let frame_sectors = sectors_for_frame(channels);
    let last_sector = first_sector + 2 * frame_sectors - 1;
    header[..8].copy_from_slice(if channels == 2 {
        b"TWOCHTOC"
    } else {
        b"MULCHTOC"
    });
    header[8..10].copy_from_slice(&[1, 20]);
    put16(header, 10, 4);
    header[20..22].copy_from_slice(&[4, 2]);
    header[32] = channels as u8;
    header[69] = 2;
    put32(header, 72, first_sector as u32);
    put32(header, 76, last_sector as u32);
    header[80] = 1;
    header[88..91].copy_from_slice(b"en\x02");
    put16(header, 128, 1);
    area_text(
        &mut block[SECTOR..2 * SECTOR],
        [b"First", b"Second"],
        b"The Trackers",
    );
    block[2 * SECTOR..2 * SECTOR + 8].copy_from_slice(b"SACDTRL1");
    block[3 * SECTOR..3 * SECTOR + 8].copy_from_slice(b"SACDTRL2");
    for i in 0..2 {
        put32(block, 2 * SECTOR + 8 + i * 4, audio_sector as u32);
        put32(block, 2 * SECTOR + 1028 + i * 4, frame_sectors as u32);
        block[3 * SECTOR + 8 + i * 4 + 2] = i as u8;
        block[3 * SECTOR + 1028 + i * 4 + 2] = 1;
        audio_sector += frame_sectors;
    }
    for i in 0..2 {
        let offset = (first_sector + i * frame_sectors) * SECTOR;
        let dsd = sacd_track_reference(channels, i);
        write_sacd_frame(&mut image[offset..], &dsd, i as u8);
    }
}

/// The canonical MSB-first reference for each one-frame synthetic track.
pub fn sacd_track_reference(channels: usize, index: usize) -> Vec<u8> {
    let mut dsd = dsd_pattern(channels, SACD_BYTES_PER_FRAME);
    if index == 1 {
        dsd.iter_mut().for_each(|byte| *byte ^= 0x7f);
    }
    dsd
}

/// Minimal ISO sector prelude and SACD stereo/multi-channel TOCs with
/// uncompressed audio frames. Not a disc image for authoring or burning.
pub fn sacd() -> Vec<u8> {
    let stereo_audio = 540;
    let multi_audio = stereo_audio + 2 * sectors_for_frame(2);
    let sectors = multi_audio + 2 * sectors_for_frame(6);
    let mut image = vec![0u8; sectors * SECTOR];
    image[16 * SECTOR..16 * SECTOR + 7].copy_from_slice(b"\x01CD001\x01");
    image[17 * SECTOR..17 * SECTOR + 7].copy_from_slice(b"\xffCD001\x01");
    let master = &mut image[510 * SECTOR..][..SECTOR];
    master[..8].copy_from_slice(b"SACDMTOC");
    master[8..10].copy_from_slice(&[1, 20]);
    put32(master, 64, 520);
    put32(master, 72, 524);
    put16(master, 84, 4);
    put16(master, 86, 4);
    master[128] = 1;
    master[136..139].copy_from_slice(b"en\x02");
    let text = &mut image[511 * SECTOR..][..SECTOR];
    text[..8].copy_from_slice(b"SACDText");
    put16(text, 16, 32);
    put16(text, 18, 48);
    text[32..43].copy_from_slice(b"Caf\xe9 Album\0");
    text[48..61].copy_from_slice(b"The Trackers\0");
    sacd_area(&mut image, 520, stereo_audio, 2);
    sacd_area(&mut image, 524, multi_audio, 6);
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_checksums_use_standard_flac_polynomials() {
        assert_eq!(crc(b"123456789", 8, 0x07), 0xf4);
        assert_eq!(crc(b"123456789", 16, 0x8005), 0xfee8);
    }

    #[test]
    fn dop_reference_uses_distinct_channels_and_frame_markers() {
        let dsd = [0x12, 0x9a, 0x34, 0xbc, 0x56, 0xde, 0x78, 0xf0];
        assert_eq!(
            dop_reference(&dsd, 2, false),
            [0x34, 0x12, 5, 0xbc, 0x9a, 5, 0x78, 0x56, 0xfa, 0xf0, 0xde, 0xfa]
        );
        assert_eq!(
            dop_reference(&dsd, 2, true),
            [0, 0x34, 0x12, 5, 0, 0xbc, 0x9a, 5, 0, 0x78, 0x56, 0xfa, 0, 0xf0, 0xde, 0xfa]
        );
    }

    #[test]
    fn containers_cover_multiple_frames_blocks_and_areas() {
        for bits in [16, 20, 24, 32] {
            for seektable in [false, true] {
                let fixture = flac(44100, bits, seektable);
                assert_eq!(&fixture.bytes[..4], b"fLaC");
                assert_eq!(fixture.pcm.len(), PCM_FRAMES * 2);
                assert_eq!(fixture.pcm[2] - fixture.pcm[0], 1 << (32 - bits));
            }
        }
        let dsd = dsd_pattern(2, DSF_BLOCK + 1);
        let dsf = dsf(DSD64, 2, &dsd, ((DSF_BLOCK + 1) * 8 - 1) as u64);
        assert_eq!(&dsf[..4], b"DSD ");
        assert_eq!(dsf.len(), 92 + 4 * DSF_BLOCK);
        let dff = dff(DSD128, 2, &dsd);
        assert_eq!(&dff[..4], b"FRM8");
        assert!(dff.ends_with(&dsd));
        let sacd = sacd();
        assert_eq!(&sacd[510 * SECTOR..][..8], b"SACDMTOC");
        assert_eq!(&sacd[520 * SECTOR..][..8], b"TWOCHTOC");
        assert_eq!(&sacd[524 * SECTOR..][..8], b"MULCHTOC");
    }
}
