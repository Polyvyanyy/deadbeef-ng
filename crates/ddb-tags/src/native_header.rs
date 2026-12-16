//! Bounded native audio header probes. These do not read tags or samples.
use crate::dsf;
use std::io::{self, Read, Seek, SeekFrom};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeAudioHeader {
    Flac { sample_rate: u32 },
    Dsf { sample_rate: u32 },
}

/// Inspect the mandatory native FLAC STREAMINFO or DSF header chunks and
/// restore the input cursor. No tag or artwork lengths are followed. This is
/// not an integrity check or evidence that the rest of the file will decode.
pub fn inspect_native_audio_header<R: Read + Seek>(
    source: &mut R,
) -> io::Result<Option<NativeAudioHeader>> {
    let initial = source.stream_position()?;
    let result = inspect_from_start(source);
    source.seek(SeekFrom::Start(initial))?;
    result
}

fn inspect_from_start(source: &mut (impl Read + Seek)) -> io::Result<Option<NativeAudioHeader>> {
    source.rewind()?;
    let mut magic = [0; 4];
    match source.read_exact(&mut magic) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    match &magic {
        b"fLaC" => {
            flac_rate(source).map(|sample_rate| Some(NativeAudioHeader::Flac { sample_rate }))
        }
        b"DSD " => dsf::sample_rate(source)
            .map(|rate| rate.map(|sample_rate| NativeAudioHeader::Dsf { sample_rate })),
        _ => Ok(None),
    }
}

fn malformed_flac() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid FLAC STREAMINFO")
}

fn flac_rate(source: &mut impl Read) -> io::Result<u32> {
    let mut block = [0; 4];
    source.read_exact(&mut block)?;
    if block[0] & 0x7f != 0 || block[1..] != [0, 0, 34] {
        return Err(malformed_flac());
    }
    let mut info = [0; 34];
    source.read_exact(&mut info)?;
    let minimum = u16::from_be_bytes([info[0], info[1]]);
    let maximum = u16::from_be_bytes([info[2], info[3]]);
    let fields = u64::from_be_bytes(info[10..18].try_into().map_err(|_| malformed_flac())?);
    let sample_rate = (fields >> 44) as u32;
    let bits_per_sample = ((fields >> 36) & 31) + 1;
    if minimum < 16 || maximum < minimum || sample_rate == 0 || bits_per_sample < 4 {
        return Err(malformed_flac());
    }
    Ok(sample_rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct HeaderOnly {
        source: Cursor<Vec<u8>>,
        readable_until: u64,
        bytes_read: usize,
    }

    impl HeaderOnly {
        fn new(bytes: Vec<u8>, readable_until: u64) -> Self {
            Self {
                source: Cursor::new(bytes),
                readable_until,
                bytes_read: 0,
            }
        }
    }

    impl Read for HeaderOnly {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            assert!(
                self.source.position() + out.len() as u64 <= self.readable_until,
                "the probe tried to read past the audio header"
            );
            let read = self.source.read(out)?;
            self.bytes_read += read;
            Ok(read)
        }
    }

    impl Seek for HeaderOnly {
        fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
            self.source.seek(seek)
        }
    }

    #[test]
    fn flac_reads_only_streaminfo_even_when_more_blocks_are_announced() -> io::Result<()> {
        let mut data = include_bytes!("../../../tests/fixtures/fixed.flac").to_vec();
        data[4] &= 0x7f;
        data[42..46].copy_from_slice(&[0x84, 0xff, 0xff, 0xff]);
        let mut source = HeaderOnly::new(data, 42);
        source.seek(SeekFrom::Start(9))?;
        assert!(matches!(
            inspect_native_audio_header(&mut source)?,
            Some(NativeAudioHeader::Flac { sample_rate: 1.. })
        ));
        assert_eq!(source.bytes_read, 42);
        assert_eq!(source.stream_position()?, 9);

        source.source.get_mut()[5..8].copy_from_slice(&[0xff; 3]);
        source.bytes_read = 0;
        assert_eq!(
            inspect_native_audio_header(&mut source).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(source.bytes_read, 8);
        assert_eq!(source.stream_position()?, 9);
        Ok(())
    }

    #[test]
    fn dsf_reuses_the_header_without_reading_an_announced_id3_tag() -> io::Result<()> {
        let mut data = vec![0; 128];
        data[..4].copy_from_slice(b"DSD ");
        data[4..12].copy_from_slice(&28u64.to_le_bytes());
        data[12..20].copy_from_slice(&128u64.to_le_bytes());
        data[20..28].copy_from_slice(&96u64.to_le_bytes());
        data[28..32].copy_from_slice(b"fmt ");
        data[32..40].copy_from_slice(&52u64.to_le_bytes());
        data[52..56].copy_from_slice(&2u32.to_le_bytes());
        data[56..60].copy_from_slice(&2_822_400u32.to_le_bytes());
        data[64..72].copy_from_slice(&16u64.to_le_bytes());
        data[80..84].copy_from_slice(b"data");
        data[84..92].copy_from_slice(&16u64.to_le_bytes());
        data[96..106].copy_from_slice(b"ID3\x04\0\0\x7f\x7f\x7f\x7f");
        let mut source = HeaderOnly::new(data, 92);
        source.seek(SeekFrom::Start(7))?;
        assert_eq!(
            inspect_native_audio_header(&mut source)?,
            Some(NativeAudioHeader::Dsf {
                sample_rate: 2_822_400
            })
        );
        assert_eq!(source.bytes_read, 96);
        assert_eq!(source.stream_position()?, 7);
        Ok(())
    }
}
