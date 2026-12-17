//! Bounded source facts, distinct from the current output or graph format.
#[cfg(feature = "gtk4")]
use ddb_plugin_api::Format;

pub(crate) fn average_file_kbps(bytes: u64, frames: u64, rate: u32) -> Option<u32> {
    if bytes == 0 || frames == 0 || rate == 0 {
        return None;
    }
    let denominator = u128::from(frames) * 1000;
    let numerator = u128::from(bytes) * 8 * u128::from(rate);
    let kbps = u32::try_from((numerator + denominator / 2) / denominator).ok()?;
    (kbps > 0).then_some(kbps)
}

#[cfg(feature = "gtk4")]
pub(crate) fn technical_fields(uri: &str, stream: Option<u32>) -> Vec<(String, String)> {
    if stream.is_some_and(|id| id != 0) {
        return Vec::new();
    }
    let Ok((mut source, metadata)) = ddb_vfs::open_local_with_metadata(uri) else {
        return Vec::new();
    };
    let size = metadata.len();
    let rows = |name: &str, format: Format, bits: u8| {
        vec![
            ("Source format".into(), name.into()),
            ("Source sample rate".into(), format!("{} Hz", format.rate)),
            ("Source channels".into(), format.channels.to_string()),
            ("Source precision".into(), format!("{bits}-bit")),
            ("Source file size".into(), format!("{size} bytes")),
        ]
    };
    match ddb_decoders::inspect_native_flac_source(source.as_mut()) {
        Ok(Some(info)) => {
            if let ddb_plugin_api::Encoding::S32 { valid_bits } = info.format.encoding {
                let mut fields = rows("FLAC", info.format, valid_bits);
                if let Some(kbps) = info
                    .total_frames
                    .and_then(|frames| average_file_kbps(size, frames, info.format.rate))
                {
                    fields.push(("Average whole-file bitrate".into(), format!("{kbps} kb/s")));
                }
                return fields;
            }
            return Vec::new();
        }
        Err(_) => return Vec::new(),
        Ok(None) => {}
    }
    #[cfg(feature = "dsd")]
    if let Ok(Some(info)) = ddb_dsd::inspect_dsf_source(source.as_mut()) {
        use ddb_plugin_api::BitOrder;
        let mut fields = rows("DSF (DSD)", info.format, info.bits_per_sample());
        let order = match info.storage_bit_order {
            BitOrder::LsbFirst => "LSB first",
            BitOrder::MsbFirst => "MSB first",
        };
        fields.push(("Bit order in file".into(), order.into()));
        fields.push((
            "Nominal DSD payload bitrate".into(),
            format!("{} bit/s", info.nominal_payload_bits_per_second()),
        ));
        return fields;
    }
    if let Ok(Some(kbps)) = ddb_decoders::mp3_header_bitrate(source.as_mut()) {
        return vec![
            ("Source format".into(), "MP3".into()),
            ("Nominal MPEG bitrate".into(), format!("{kbps} kb/s")),
            ("Source file size".into(), format!("{size} bytes")),
        ];
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn average_rate_is_whole_file_time_and_uses_wide_arithmetic() {
        assert_eq!(average_file_kbps(160_000, 48_000, 48_000), Some(1280));
        assert_eq!(average_file_kbps(1_620, 24_000, 48_000), Some(26));
        assert_eq!(average_file_kbps(1, 0, 48_000), None);
        assert_eq!(average_file_kbps(u64::MAX, 1, u32::MAX), None);
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn technical_fields_require_real_bounded_source_headers() -> std::io::Result<()> {
        use std::fs;
        let dir = tempfile::tempdir()?;
        let flac = dir.path().join("misleading.wav");
        fs::write(&flac, include_bytes!("../../../tests/fixtures/fixed.flac"))?;
        let fields = technical_fields(flac.to_str().unwrap(), None);
        assert!(fields
            .iter()
            .any(|(key, value)| key == "Source format" && value == "FLAC"));
        assert!(fields.iter().any(|(key, _)| key == "Source precision"));
        assert!(fields.iter().any(|(key, _)| key == "Source file size"));
        assert!(technical_fields(flac.to_str().unwrap(), Some(9)).is_empty());
        let bogus = dir.path().join("named.flac");
        fs::write(&bogus, b"not FLAC data")?;
        assert!(technical_fields(bogus.to_str().unwrap(), None).is_empty());
        Ok(())
    }
}
