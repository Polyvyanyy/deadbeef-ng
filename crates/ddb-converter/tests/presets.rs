use ddb_converter::{DitherMode, WavPreset, WavPresetBook, WavPresetId};
use std::io::{self, ErrorKind};

fn serialize(book: &WavPresetBook) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    book.write(&mut bytes)?;
    Ok(bytes)
}

#[test]
fn named_presets_keep_exact_encoding_and_identity_on_reload() -> io::Result<()> {
    let mut book = WavPresetBook::default();
    let mut choices = vec![WavPreset::Preserve, WavPreset::Float32];
    for dither in [DitherMode::Off, DitherMode::Tpdf, DitherMode::NoiseShaped] {
        choices.extend([
            WavPreset::Pcm16(dither),
            WavPreset::Pcm24(dither),
            WavPreset::Pcm32(dither),
        ]);
    }
    let mut custom_ids = Vec::new();
    for (i, choice) in choices.iter().copied().enumerate() {
        let name = format!("Ночь / {i}: «音»?");
        custom_ids.push(book.create(&name, choice)?);
    }
    let all = serialize(&book)?;
    assert_eq!(book, WavPresetBook::read(all.as_slice())?);
    let id = custom_ids[0];
    book.update(id, "../New preset", WavPreset::Preserve)?;
    let removed = custom_ids.remove(1);
    book.remove(removed)?;
    let encoded = serialize(&book)?;
    let mut reloaded = WavPresetBook::read(encoded.as_slice())?;
    assert_eq!(book, reloaded);
    assert_eq!(encoded, serialize(&reloaded)?);
    assert_eq!(reloaded.entries().count(), 1 + custom_ids.len());
    assert_eq!(reloaded.get(id).unwrap().name, "../New preset");
    assert!(reloaded.get(removed).is_none());
    for (&id, choice) in custom_ids.iter().zip(
        choices
            .into_iter()
            .enumerate()
            .filter_map(|(i, choice)| (i != 1).then_some(choice)),
    ) {
        let reloaded_id = WavPresetId::from_raw(id.raw());
        assert_eq!(reloaded.get(reloaded_id).unwrap().preset, choice);
        assert!(!reloaded.get(reloaded_id).unwrap().readonly);
    }
    let replacement = reloaded.create("Float output", WavPreset::Float32)?;
    assert!(replacement.raw() > custom_ids.last().unwrap().raw());
    assert_ne!(replacement, removed);
    assert_eq!(
        reloaded.get(replacement).unwrap().preset,
        WavPreset::Float32
    );
    Ok(())
}

#[test]
fn stock_duplicate_and_invalid_mutations_do_not_change_book() -> io::Result<()> {
    let mut book = WavPresetBook::default();
    let stock = book.get(WavPresetId::STOCK).unwrap();
    assert!(stock.readonly);
    assert_eq!(stock.preset, WavPreset::Preserve);
    let stock_name = stock.name.to_owned();
    let first = book.create("Concert", WavPreset::Pcm24(DitherMode::Tpdf))?;
    let before = serialize(&book)?;
    let long_name = "я".repeat(65);
    for invalid in [
        "",
        " ",
        " x",
        "x ",
        "a\nb",
        "a\tb",
        "a\0b",
        "a\u{2028}b",
        "Concert",
        stock_name.as_str(),
        long_name.as_str(),
    ] {
        assert_eq!(
            book.create(invalid, WavPreset::Float32).unwrap_err().kind(),
            ErrorKind::InvalidInput,
            "{invalid:?}",
        );
    }
    assert!(book
        .update(first, &stock_name, WavPreset::Preserve)
        .is_err());
    assert!(book
        .update(WavPresetId::STOCK, "Other", WavPreset::Float32)
        .is_err());
    assert!(book.remove(WavPresetId::STOCK).is_err());
    let unknown = WavPresetId::from_raw(800);
    assert!(book.get(unknown).is_none());
    assert_eq!(
        book.remove(unknown).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(before, serialize(&book)?);
    Ok(())
}

#[test]
fn rejects_ambiguous_corrupt_and_legacy_stores_without_defaults() {
    let rejected = [
        "",
        "deadbeef-wave-presets-v2\t1\t0\n",
        "deadbeef-wave-presets-v1\t1\t0",
        "deadbeef-wave-presets-v1\t0\t0\n",
        "deadbeef-wave-presets-v1\t+1\t0\n",
        "deadbeef-wave-presets-v1\t01\t0\n",
        "deadbeef-wave-presets-v1\t1\t0\textra\n",
        "deadbeef-wave-presets-v1\t2\t1\n",
        "deadbeef-wave-presets-v1\t2\t0\n1\tpreserve\toff\tLate\n",
        "deadbeef-wave-presets-v1\t3\t2\n1\tpreserve\toff\tTwice\n",
        "deadbeef-wave-presets-v1\t2\t1\n1\tpreserve\toff\tTruncated",
        "deadbeef-wave-presets-v1\t2\t1\n0\tpreserve\toff\tStock\n",
        "deadbeef-wave-presets-v1\t2\t1\n2\tpreserve\toff\tOut of range\n",
        "deadbeef-wave-presets-v1\t2\t1\n1\tpreserve\toff\tWAVE (preserve PCM)\n",
        "deadbeef-wave-presets-v1\t3\t2\n1\tpreserve\toff\tFirst\n1\tpcm24\toff\tOther\n",
        "deadbeef-wave-presets-v1\t3\t2\n1\tpreserve\toff\tSame\n2\tpcm24\toff\tSame\n",
        "deadbeef-wave-presets-v1\t2\t1\n1\tpreserve\tnoise-shaped\tBad\n",
        "deadbeef-wave-presets-v1\t2\t1\n1\tfloat32\ttpdf\tBad\n",
        "deadbeef-wave-presets-v1\t2\t1\n1\tpcm24\tunknown\tBad\n",
        "deadbeef-wave-presets-v1\t2\t1\n1\tflac\toff\tFuture\n",
        "deadbeef-wave-presets-v1\t2\t1\n1\tpreserve\toff\tName\textra\n",
        "deadbeef-wave-presets-v1\t2\t1\n1\tpreserve\toff\tNul\0name\n",
        "deadbeef-wave-presets-v1\t2\t1\n1\tpreserve\toff\tName\r\n",
        "deadbeef-wave-presets-v1\t1\t0\n\n",
        "title Old preset\next wav\nencoder example %i %o\n",
    ];
    for input in rejected {
        assert_eq!(
            WavPresetBook::read(input.as_bytes()).unwrap_err().kind(),
            ErrorKind::InvalidData,
            "{input:?}",
        );
    }
    for bytes in [vec![b'x'; 64 * 1024 + 1], vec![0xff, b'\n']] {
        assert_eq!(
            WavPresetBook::read(bytes.as_slice()).unwrap_err().kind(),
            ErrorKind::InvalidData,
        );
    }
}

#[test]
fn bounds_book_and_persists_allocator_when_no_custom_presets_remain() -> io::Result<()> {
    let mut book = WavPresetBook::default();
    let mut ids = Vec::new();
    for i in 0..64 {
        ids.push(book.create(&format!("Preset {i}"), WavPreset::Preserve)?);
    }
    let full = serialize(&book)?;
    assert!(book.create("One more", WavPreset::Preserve).is_err());
    assert_eq!(full, serialize(&book)?);
    assert_eq!(book, WavPresetBook::read(full.as_slice())?);
    for id in ids.iter().copied() {
        book.remove(id)?;
    }
    let empty = serialize(&book)?;
    let mut reloaded = WavPresetBook::read(empty.as_slice())?;
    assert_eq!(reloaded.entries().count(), 1);
    let next = reloaded.create("Next", WavPreset::Preserve)?;
    assert!(next.raw() > ids.last().unwrap().raw());

    let max = b"deadbeef-wave-presets-v1\t18446744073709551615\t0\n";
    let mut exhausted = WavPresetBook::read(max.as_slice())?;
    assert!(exhausted.create("Overflow", WavPreset::Preserve).is_err());
    assert_eq!(serialize(&exhausted)?.as_slice(), max.as_slice());
    Ok(())
}
