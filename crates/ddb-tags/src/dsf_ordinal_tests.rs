use super::*;
use crate::{read_path, write_path, TagMap};
use id3::TagLike;

const META: usize = 92 + 2 * 4096;

fn synchsafe(n: u32) -> [u8; 4] {
    let offsets = [21, 14, 7, 0];
    offsets.map(|shift| ((n >> shift) & 127) as u8)
}

fn picture_free_dsf(version: u8, frames: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut audio = b"DSD ".to_vec();
    for n in [28_u64, 0, META as u64] {
        audio.extend_from_slice(&n.to_le_bytes());
    }
    audio.extend_from_slice(b"fmt ");
    audio.extend_from_slice(&52_u64.to_le_bytes());
    for n in [1_u32, 0, 2, 2, 2_822_400, 1] {
        audio.extend_from_slice(&n.to_le_bytes());
    }
    audio.extend_from_slice(&32_768_u64.to_le_bytes());
    audio.extend_from_slice(&4096_u32.to_le_bytes());
    audio.extend_from_slice(&0_u32.to_le_bytes());
    audio.extend_from_slice(b"data");
    audio.extend_from_slice(&8204_u64.to_le_bytes());
    audio.extend([0x69, 0x96, 0x57, 0xa6].into_iter().cycle().take(4096));
    audio.extend([0x26, 0x39, 0x99, 0xd2].into_iter().cycle().take(4096));
    assert_eq!(audio.len(), META);
    let mut tag = Vec::new();
    for &(id, value) in frames {
        tag.extend_from_slice(id);
        let size = u32::try_from(value.len() + 1).unwrap();
        tag.extend_from_slice(&if version == 3 {
            size.to_be_bytes()
        } else {
            synchsafe(size)
        });
        tag.extend_from_slice(&[0, 0, 0]);
        tag.extend_from_slice(value);
    }
    tag.extend_from_slice(&[0; 17]);
    audio.extend_from_slice(b"ID3");
    audio.extend_from_slice(&[version, 0, 0]);
    audio.extend_from_slice(&synchsafe(tag.len().try_into().unwrap()));
    audio.extend_from_slice(&tag);
    let file_length = audio.len() as u64;
    audio[12..20].copy_from_slice(&file_length.to_le_bytes());
    audio
}

fn standard(version: u8, track: &[u8], disc: &[u8]) -> Vec<u8> {
    // A frame length >127 distinguishes the v2.3 and v2.4 size encodings.
    let extended = format!("KEEP_UNRELATED\0{}", "independent-".repeat(13));
    picture_free_dsf(
        version,
        &[
            (b"TIT2", b"Unchanged title"),
            (b"TPOS", disc),
            (b"TXXX", extended.as_bytes()),
            (b"TRCK", track),
            (b"TPE2", b"Unchanged album artist"),
        ],
    )
}

fn edit(key: &str, value: Option<&str>) -> Edit {
    Edit {
        tags: TagMap::from([(
            key.to_owned(),
            value.into_iter().map(str::to_owned).collect(),
        )]),
        ..Edit::default()
    }
}

fn check_fields(path: &Path, fields: &[(&str, &str)]) -> io::Result<()> {
    let metadata = read_path(path, &Options::default())?;
    assert_eq!(metadata.sample_rate, Some(2_822_400));
    assert_eq!(metadata.channels, Some(2));
    assert_eq!(metadata.duration_millis, 11);
    for &(key, value) in fields {
        assert_eq!(metadata.tags[key], [value]);
    }
    Ok(())
}

#[test]
fn dsf_v23_and_v24_number_and_total_edits_keep_other_frames_and_audio_byte_exact() -> io::Result<()>
{
    let dir = tempfile::tempdir()?;
    for (version, begin, numbered, original_number, original_total) in [
        (3, b"03/012".as_slice(), b"4/012".as_slice(), "03", "012"),
        (4, b"3/12".as_slice(), b"4/12".as_slice(), "3", "12"),
    ] {
        let path = dir.path().join(format!("numbering-{version}.dsf"));
        let initial = standard(version, begin, b"1/2");
        fs::write(&path, &initial)?;
        write_path(&path, &edit("track", Some(original_number)))?;
        assert_eq!(fs::read(&path)?, initial);
        check_fields(
            &path,
            &[
                ("track", original_number),
                ("numtracks", original_total),
                ("disc", "1"),
                ("numdiscs", "2"),
            ],
        )?;

        write_path(&path, &edit("track", Some("4")))?;
        assert_eq!(fs::read(&path)?, standard(version, numbered, b"1/2"));
        check_fields(&path, &[("track", "4"), ("numtracks", original_total)])?;

        write_path(&path, &edit("disc", Some("2")))?;
        assert_eq!(fs::read(&path)?, standard(version, numbered, b"2/2"));
        write_path(&path, &edit("numtracks", Some("14")))?;
        assert_eq!(fs::read(&path)?, standard(version, b"4/14", b"2/2"));
        write_path(&path, &edit("numdiscs", None))?;
        let changed = fs::read(&path)?;
        assert_eq!(changed, standard(version, b"4/14", b"2"));
        assert_eq!(&changed[28..META], &initial[28..META]);
        assert_eq!(
            u64::from_le_bytes(changed[20..28].try_into().unwrap()),
            META as u64
        );
        check_fields(
            &path,
            &[
                ("track", "4"),
                ("numtracks", "14"),
                ("disc", "2"),
                ("title", "Unchanged title"),
                ("album artist", "Unchanged album artist"),
            ],
        )?;
        assert!(!read_path(&path, &Options::default())?
            .tags
            .contains_key("numdiscs"));
    }
    Ok(())
}

#[test]
fn dsf_ordinal_edit_rejects_unsupported_or_ambiguous_inputs_without_replacing_file(
) -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ambiguous.dsf");
    for version in [3, 4] {
        let again = edit("track", Some("4"));
        let malformed = picture_free_dsf(version, &[(b"TRCK", b"3/12/17")]);
        let duplicate = picture_free_dsf(version, &[(b"TRCK", b"3/12"), (b"TRCK", b"5/18")]);
        let alias = picture_free_dsf(
            version,
            &[(b"TRCK", b"3/12"), (b"TXXX", b"TRACKTOTAL\x0019")],
        );
        let mut flagged = standard(version, b"3/12", b"1/2");
        flagged[META + 5] = 0x80;
        let mut suffix = standard(version, b"3/12", b"1/2");
        suffix.push(0xab);
        let len = suffix.len() as u64;
        suffix[12..20].copy_from_slice(&len.to_le_bytes());
        for bytes in [malformed, duplicate, alias, flagged, suffix] {
            fs::write(&path, &bytes)?;
            assert!(write_path(&path, &again).is_err());
            assert_eq!(fs::read(&path)?, bytes);
        }
        let missing_disc = picture_free_dsf(version, &[(b"TRCK", b"3/12")]);
        fs::write(&path, &missing_disc)?;
        assert!(write_path(&path, &edit("numdiscs", Some("2"))).is_err());
        assert!(write_path(&path, &edit("track", None)).is_err());
        assert!(write_path(&path, &edit("track", Some("4/12"))).is_err());
        let mut duplicate_edit = edit("track", Some("4"));
        duplicate_edit
            .tags
            .insert("tracknumber".into(), vec!["5".into()]);
        assert!(write_path(&path, &duplicate_edit).is_err());
        assert_eq!(fs::read(&path)?, missing_disc);

        // Clearing both sides is explicit enough to remove the physical frame.
        let mut clear = edit("track", None);
        clear.tags.insert("numtracks".into(), Vec::new());
        write_path(&path, &clear)?;
        assert_eq!(fs::read(&path)?, picture_free_dsf(version, &[]));
    }
    Ok(())
}

#[test]
fn dsf_ordinal_and_title_can_be_explicitly_saved_together_on_plain_tags() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("mixed.dsf");
    let original = standard(3, b"3/12", b"1/2");
    fs::write(&path, &original)?;
    let mut mixed = edit("track", Some("4"));
    mixed
        .tags
        .insert("title".into(), vec!["Explicit title edit".into()]);
    write_path(&path, &mixed)?;
    check_fields(
        &path,
        &[
            ("track", "4"),
            ("numtracks", "12"),
            ("disc", "1"),
            ("numdiscs", "2"),
            ("title", "Explicit title edit"),
            ("album artist", "Unchanged album artist"),
        ],
    )?;
    let result = fs::read(&path)?;
    assert_eq!(&result[28..META], &original[28..META]);
    // Independent ID3 accessor checks the physical joined values rather than
    // relying on the new TagMap projector.
    let raw = Tag::read_from2(io::Cursor::new(&result[META..])).map_err(id3_err)?;
    assert_eq!(
        raw.get("TRCK").and_then(|f| f.content().text()),
        Some("4/12")
    );
    assert_eq!(
        raw.get("TPOS").and_then(|f| f.content().text()),
        Some("1/2")
    );
    assert_eq!(
        raw.extended_texts().next().unwrap().description,
        "KEEP_UNRELATED"
    );
    Ok(())
}

#[test]
fn dsf_ordinal_number_can_be_added_without_inventing_a_total() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("absent.dsf");
    let mut original = picture_free_dsf(4, &[]);
    original.truncate(META);
    original[12..20].copy_from_slice(&(META as u64).to_le_bytes());
    original[20..28].fill(0);
    fs::write(&path, &original)?;
    write_path(&path, &edit("track", Some("5")))?;
    let changed = fs::read(&path)?;
    assert_eq!(&changed[28..META], &original[28..META]);
    let raw = Tag::read_from2(io::Cursor::new(&changed[META..])).map_err(id3_err)?;
    assert_eq!(raw.get("TRCK").and_then(|f| f.content().text()), Some("5"));
    assert!(raw.get("TPOS").is_none());
    let actual = read_path(&path, &Options::default())?.tags;
    assert_eq!(actual["track"], ["5"]);
    assert!(!actual.contains_key("numtracks"));
    Ok(())
}

#[test]
fn guarded_dsf_save_refuses_equal_metadata_replacement_and_cleans_its_stage() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, UNIX_EPOCH};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("track.dsf");
    let external = dir.path().join("external-edit.dsf");
    let original = standard(4, b"3/12", b"1/2");
    let incoming = standard(4, b"9/12", b"1/2");
    fs::write(&path, &original)?;
    fs::write(&external, &incoming)?;
    let time = UNIX_EPOCH + Duration::from_secs(2000);
    fs::File::open(&path)?.set_modified(time)?;
    fs::File::open(&external)?.set_modified(time)?;
    let before = fs::metadata(&path)?;
    let source = LocalAudio::open(&path)?;
    let outcome = source.replace_streamed_checked(
        |_, stage| {
            stage.write_all(&standard(4, b"4/12", b"1/2"))?;
            // Ordinary out-of-band edit, wholly inside the synthetic fixture.
            fs::rename(&external, &path)
        },
        || Ok(()),
    );
    let after = fs::metadata(&path)?;
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified()?, after.modified()?);
    assert_ne!(before.ino(), after.ino());
    assert!(outcome.is_err());
    assert_eq!(fs::read(&path)?, incoming);
    assert_eq!(fs::read_dir(dir.path())?.count(), 1, "no abandoned stage");
    Ok(())
}

#[test]
fn guarded_dsf_save_refuses_in_place_edits_and_a_changed_parent() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let parent = dir.path().join("album");
    let moved = dir.path().join("moved-album");
    fs::create_dir(&parent)?;
    let path = parent.join("track.dsf");
    let original = standard(4, b"3/12", b"1/2");
    let incoming = standard(4, b"9/12", b"1/2");
    let output = standard(4, b"4/12", b"1/2");
    fs::write(&path, &original)?;

    let source = LocalAudio::open(&path)?;
    assert!(source
        .replace_streamed_checked(
            |_, stage| {
                stage.write_all(&output)?;
                fs::write(&path, &incoming)
            },
            || Ok(())
        )
        .is_err());
    assert_eq!(fs::read(&path)?, incoming);
    assert_eq!(fs::read_dir(&parent)?.count(), 1);

    let source = LocalAudio::open(&path)?;
    assert!(source
        .replace_streamed_checked(
            |_, stage| {
                stage.write_all(&output)?;
                fs::rename(&parent, &moved)?;
                fs::create_dir(&parent)?;
                fs::write(&path, &original)
            },
            || Ok(())
        )
        .is_err());
    assert_eq!(fs::read(&path)?, original);
    assert_eq!(fs::read(moved.join("track.dsf"))?, incoming);
    assert_eq!(fs::read_dir(parent)?.count(), 1);
    assert_eq!(
        fs::read_dir(moved)?.count(),
        1,
        "old directory has no abandoned stage"
    );
    Ok(())
}
