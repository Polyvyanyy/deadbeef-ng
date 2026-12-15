use ddb_plugin_api::{BitOrder, DsdWord, Encoding, Format, WireEncoding, WireFormat};
use std::io::{self, ErrorKind};

fn bad(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn widths(encoding: WireEncoding) -> io::Result<(usize, usize)> {
    use WireEncoding::*;
    Ok(match encoding {
        Dop24PackedLe => (2, 3),
        DopS32Le => (2, 4),
        NativeDsd { word, .. } => match word {
            DsdWord::U8 => (1, 1),
            DsdWord::U16Be | DsdWord::U16Le => (2, 2),
            DsdWord::U32Be | DsdWord::U32Le => (4, 4),
        },
        _ => return Err(bad("not a DSD transport")),
    })
}

pub fn transport_format(source: Format, encoding: WireEncoding) -> io::Result<WireFormat> {
    source.validate()?;
    let divisor = 8 * widths(encoding)?.0 as u32;
    if source.encoding != Encoding::DsdMsb || source.rate % divisor != 0 {
        return Err(bad("DSD input has no exact transport rate"));
    }
    Ok(WireFormat {
        channels: source.channels,
        rate: source.rate / divisor,
        channel_mask: source.channel_mask,
        encoding,
    })
}

/// Pack complete channel groups. The caller retains marker phase between calls
/// and supplies idle bits for padding at EOF if necessary.
pub fn pack(format: WireFormat, src: &[u8], dst: &mut [u8], marker: &mut u8) -> io::Result<usize> {
    let (input, output) = widths(format.encoding)?;
    let ch = usize::from(format.channels);
    if ch == 0 || src.len() % (ch * input) != 0 {
        return Err(bad("partial DSD transport group"));
    }
    let frames = src.len() / (ch * input);
    if dst.len() / (ch * output) < frames {
        return Err(bad("DSD transport output too small"));
    }
    let dop = matches!(
        format.encoding,
        WireEncoding::Dop24PackedLe | WireEncoding::DopS32Le
    );
    if dop && !matches!(*marker, 0x05 | 0xfa) {
        return Err(bad("invalid DoP marker"));
    }
    for (source, frame) in src
        .chunks_exact(ch * input)
        .zip(dst.chunks_exact_mut(ch * output))
    {
        for (c, out) in frame.chunks_exact_mut(output).enumerate() {
            match format.encoding {
                WireEncoding::Dop24PackedLe => {
                    out.copy_from_slice(&[source[c + ch], source[c], *marker])
                }
                WireEncoding::DopS32Le => {
                    out.copy_from_slice(&[0, source[c + ch], source[c], *marker])
                }
                WireEncoding::NativeDsd { word, order } => {
                    let le = matches!(word, DsdWord::U16Le | DsdWord::U32Le);
                    for (i, b) in out.iter_mut().enumerate() {
                        let time = if le { output - i - 1 } else { i };
                        let data = source[time * ch + c];
                        *b = if order == BitOrder::LsbFirst {
                            data.reverse_bits()
                        } else {
                            data
                        };
                    }
                }
                _ => return Err(bad("not a DSD transport")),
            }
        }
        if dop {
            *marker = !*marker;
        }
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: Format = Format {
        rate: 2_822_400,
        channels: 2,
        channel_mask: 3,
        encoding: Encoding::DsdMsb,
    };

    #[test]
    fn dop_widths_and_phase() {
        let f = transport_format(SRC, WireEncoding::DopS32Le).unwrap();
        assert_eq!(f.rate, 176_400);
        let a = [0x12, 0x9a, 0x34, 0xbc, 0x56, 0xde, 0x78, 0xf0];
        let mut out = [0; 16];
        let mut phase = 5;
        pack(f, &a[..4], &mut out[..8], &mut phase).unwrap();
        pack(f, &a[4..], &mut out[8..], &mut phase).unwrap();
        assert_eq!(
            out,
            [0, 0x34, 0x12, 5, 0, 0xbc, 0x9a, 5, 0, 0x78, 0x56, 0xfa, 0, 0xf0, 0xde, 0xfa]
        );
        let f = transport_format(SRC, WireEncoding::Dop24PackedLe).unwrap();
        let mut out = [0; 12];
        pack(f, &a, &mut out, &mut phase).unwrap();
        assert_eq!(
            out,
            [0x34, 0x12, 5, 0xbc, 0x9a, 5, 0x78, 0x56, 0xfa, 0xf0, 0xde, 0xfa]
        );
    }
    #[test]
    fn native_bit_and_byte_order() {
        let f = transport_format(
            SRC,
            WireEncoding::NativeDsd {
                word: DsdWord::U16Le,
                order: BitOrder::LsbFirst,
            },
        )
        .unwrap();
        let mut out = [0; 4];
        pack(f, &[0x12, 0x69, 0x34, 0x69], &mut out, &mut 0).unwrap();
        assert_eq!(out, [0x2c, 0x48, 0x96, 0x96]);
    }
}
