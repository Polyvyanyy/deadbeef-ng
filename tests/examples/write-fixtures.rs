use ddb_integration::fixtures::{self, CueEncoding};
use std::{env, fs, io, path::PathBuf};

fn main() -> io::Result<()> {
    let destination = env::args_os().nth(1).map(PathBuf::from).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: write-fixtures DIRECTORY",
        )
    })?;
    fs::create_dir(&destination)?;
    for (rate, bits) in [(44100, 16), (48000, 20), (96000, 24), (44100, 32)] {
        let flac = fixtures::flac(rate, bits, true);
        fs::write(destination.join(format!("{rate}-{bits}.flac")), flac.bytes)?;
        let raw: Vec<_> = flac.pcm.into_iter().flat_map(i32::to_le_bytes).collect();
        fs::write(destination.join(format!("{rate}-{bits}.s32le")), raw)?;
    }
    fs::write(
        destination.join("image.flac"),
        fixtures::flac(44100, 24, false).bytes,
    )?;
    for (name, encoding) in [
        ("utf8", CueEncoding::Utf8),
        ("cp1251", CueEncoding::Windows1251),
        ("gbk", CueEncoding::Gbk),
    ] {
        fs::write(
            destination.join(format!("{name}.cue")),
            fixtures::cue(encoding, true),
        )?;
    }
    for (rate, channels) in [(fixtures::DSD64, 2), (fixtures::DSD128, 6)] {
        let dsd = fixtures::dsd_pattern(channels, fixtures::DSF_BLOCK + 3);
        let valid_bits = (dsd.len() / channels * 8) as u64;
        fs::write(
            destination.join(format!("{rate}.dsf")),
            fixtures::dsf(rate, channels, &dsd, valid_bits),
        )?;
        fs::write(
            destination.join(format!("{rate}.dff")),
            fixtures::dff(rate, channels, &dsd),
        )?;
    }
    fs::write(destination.join("sacd.iso"), fixtures::sacd())?;
    Ok(())
}
