//! Keep the FLAC VORBIS_COMMENT vendor separate from physical ENCODER fields.
use super::error;
use lofty::{
    config::ParseOptions,
    file::AudioFile,
    flac::FlacFile,
    tag::{ItemKey, Tag},
};
use std::io::{self, Read, Seek};

pub(crate) fn remove_projected_vendor(
    source: &mut (impl Read + Seek),
    tag: &mut Tag,
) -> io::Result<()> {
    if !tag
        .items()
        .any(|item| item.key() == &ItemKey::EncoderSoftware)
    {
        return Ok(());
    }
    // Lofty's generic Tag projects the vendor as EncoderSoftware when no
    // physical ENCODER exists. The generic writer emits that item as a comment,
    // even though the FLAC writer separately preserves the original vendor.
    source.rewind()?;
    let native = FlacFile::read_from(
        source,
        ParseOptions::new()
            .read_properties(false)
            .read_cover_art(false),
    )
    .map_err(error)?;
    if !native.vorbis_comments().is_some_and(|comments| {
        comments
            .items()
            .any(|(key, _)| key.eq_ignore_ascii_case("ENCODER"))
    }) {
        tag.retain(|item| item.key() != &ItemKey::EncoderSoftware);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{write_path, Edit, TagMap};
    use std::{fs, path::Path};

    const VENDOR: &str = "Synthetic FLAC vendor";

    fn fixture(encoder: Option<&str>) -> Vec<u8> {
        let mut streaminfo = [0; 34];
        streaminfo[..4].copy_from_slice(&[0, 16, 0, 16]);
        streaminfo[10..18].copy_from_slice(&((44_100u64 << 44) | (15 << 36)).to_be_bytes());
        let mut bytes = b"fLaC\0\0\0\x22".to_vec();
        bytes.extend(streaminfo);
        let mut comments = Vec::new();
        let mut put = |text: &str| {
            comments.extend((text.len() as u32).to_le_bytes());
            comments.extend(text.as_bytes());
        };
        put(VENDOR);
        comments.extend((2 + u32::from(encoder.is_some())).to_le_bytes());
        for text in ["TITLE=Before", "QA_MARKER=Unchanged"]
            .into_iter()
            .map(str::to_owned)
            .chain(encoder.map(|value| format!("eNcOdEr={value}")))
        {
            comments.extend((text.len() as u32).to_le_bytes());
            comments.extend(text.as_bytes());
        }
        bytes.push(4);
        bytes.extend(&((comments.len() as u32).to_be_bytes()[1..]));
        bytes.extend(comments);
        bytes.extend([0x81, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    fn edit(path: &Path, key: &str, values: &[&str]) -> io::Result<()> {
        write_path(
            path,
            &Edit {
                tags: TagMap::from([(
                    key.to_owned(),
                    values.iter().map(|s| (*s).to_owned()).collect(),
                )]),
                ..Default::default()
            },
        )
    }

    fn comments(path: &Path) -> io::Result<(String, TagMap)> {
        let mut file = fs::File::open(path)?;
        let native = FlacFile::read_from(
            &mut file,
            ParseOptions::new()
                .read_properties(false)
                .read_cover_art(false),
        )
        .map_err(error)?;
        let tag = native.vorbis_comments().expect("physical FLAC comments");
        let mut fields = TagMap::new();
        for (key, value) in tag.items() {
            fields
                .entry(key.to_ascii_uppercase())
                .or_default()
                .push(value.to_owned());
        }
        Ok((tag.vendor().to_owned(), fields))
    }

    #[test]
    fn unrelated_edit_does_not_turn_flac_vendor_into_an_encoder_comment() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("reference.flac");
        for encoder in [None, Some(VENDOR), Some("Physical encoder")] {
            fs::write(&path, fixture(encoder))?;
            edit(&path, "title", &["After"])?;
            let (vendor, fields) = comments(&path)?;
            assert_eq!(vendor, VENDOR);
            assert_eq!(fields["TITLE"], ["After"]);
            assert_eq!(fields["QA_MARKER"], ["Unchanged"]);
            assert_eq!(
                fields
                    .get("ENCODER")
                    .map(|values| values.iter().map(String::as_str).collect::<Vec<_>>()),
                encoder.map(|value| vec![value]),
            );
        }
        Ok(())
    }

    #[test]
    fn explicit_encoder_edits_do_not_edit_the_flac_vendor() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("explicit.flac");
        fs::write(&path, fixture(None))?;
        edit(&path, "encoder", &["First", "Second"])?;
        let (vendor, fields) = comments(&path)?;
        assert_eq!(vendor, VENDOR);
        assert_eq!(fields["ENCODER"], ["First", "Second"]);
        edit(&path, "encoder", &[])?;
        let (vendor, fields) = comments(&path)?;
        assert_eq!(vendor, VENDOR);
        assert!(!fields.contains_key("ENCODER"));
        assert_eq!(fields["TITLE"], ["Before"]);
        Ok(())
    }
}
