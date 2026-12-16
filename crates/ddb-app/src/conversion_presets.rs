//! Durable local converter presets. Only reviewed typed settings are persisted.
use ddb_converter::{DitherMode, WavPreset, WavPresetBook, WavPresetEntry, WavPresetId};
use ddb_gtk4::files::{ConversionPreset, ConversionPresetEdit, DitherSetting, WavePreset};
use std::{fs, io, path::Path};

fn encoding(preset: WavePreset, dither: DitherSetting) -> io::Result<WavPreset> {
    let dither = match dither {
        DitherSetting::Off => DitherMode::Off,
        DitherSetting::Tpdf => DitherMode::Tpdf,
        DitherSetting::NoiseShaped => DitherMode::NoiseShaped,
    };
    match preset {
        WavePreset::Preserve if dither == DitherMode::Off => Ok(WavPreset::Preserve),
        WavePreset::Float32 if dither == DitherMode::Off => Ok(WavPreset::Float32),
        WavePreset::Pcm16 => Ok(WavPreset::Pcm16(dither)),
        WavePreset::Pcm24 => Ok(WavPreset::Pcm24(dither)),
        WavePreset::Pcm32 => Ok(WavPreset::Pcm32(dither)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Dither requires an integer WAVE preset",
        )),
    }
}

fn model(entry: WavPresetEntry<'_>) -> ConversionPreset {
    let (preset, dither) = match entry.preset {
        WavPreset::Preserve => (WavePreset::Preserve, DitherMode::Off),
        WavPreset::Pcm16(dither) => (WavePreset::Pcm16, dither),
        WavPreset::Pcm24(dither) => (WavePreset::Pcm24, dither),
        WavPreset::Pcm32(dither) => (WavePreset::Pcm32, dither),
        WavPreset::Float32 => (WavePreset::Float32, DitherMode::Off),
    };
    let dither = match dither {
        DitherMode::Off => DitherSetting::Off,
        DitherMode::Tpdf => DitherSetting::Tpdf,
        DitherMode::NoiseShaped => DitherSetting::NoiseShaped,
    };
    ConversionPreset {
        id: entry.id.raw(),
        name: entry.name.into(),
        preset,
        dither,
        readonly: entry.readonly,
    }
}

fn stale() -> io::Error {
    io::Error::other("These converter presets changed; reopen the preset list before editing")
}

fn read(store: &Path) -> io::Result<Option<WavPresetBook>> {
    match fs::symlink_metadata(store) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Converter preset storage is not a regular file",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let uri = store
        .to_str()
        .ok_or_else(|| io::Error::other("Invalid converter preset store path"))?;
    let (file, _) = ddb_vfs::open_local_with_metadata(uri)?;
    WavPresetBook::read(file).map(Some)
}

pub(crate) fn load(store: &Path) -> io::Result<Vec<ConversionPreset>> {
    Ok(read(store)?
        .unwrap_or_default()
        .entries()
        .map(model)
        .collect())
}

pub(crate) fn edit(
    store: &Path,
    action: ConversionPresetEdit,
) -> io::Result<(Vec<ConversionPreset>, u64)> {
    let previous = read(store)?;
    let mut book = previous.clone().unwrap_or_default();
    let checked = |book: &WavPresetBook, expected: &ConversionPreset| {
        let requested = WavPresetId::from_raw(expected.id);
        book.get(requested)
            .filter(|entry| model(*entry) == *expected)
            .map(|entry| (entry.id, entry.preset))
            .ok_or_else(stale)
    };
    let id = match action {
        ConversionPresetEdit::Add {
            name,
            preset,
            dither,
        } => book.create(&name, encoding(preset, dither)?)?,
        ConversionPresetEdit::Update {
            expected,
            name,
            preset,
            dither,
        } => {
            let (id, _) = checked(&book, &expected)?;
            book.update(id, &name, encoding(preset, dither)?)?;
            id
        }
        ConversionPresetEdit::Copy { expected, name } => {
            let (_, preset) = checked(&book, &expected)?;
            book.create(&name, preset)?
        }
        ConversionPresetEdit::Remove { expected } => {
            let (id, _) = checked(&book, &expected)?;
            book.remove(id)?;
            WavPresetId::STOCK
        }
    };
    let parent = store
        .parent()
        .ok_or_else(|| io::Error::other("Converter preset directory unavailable"))?;
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    book.write(staged.as_file_mut())?;
    staged.as_file().sync_all()?;
    // App requests are serialized. Refuse an observed external edit too;
    // this check and rename are not a cross-process compare-and-swap.
    if read(store)? != previous {
        return Err(stale());
    }
    if previous.is_none() {
        staged.persist_noclobber(store)
    } else {
        staged.persist(store)
    }
    .map_err(|error| error.error)?;
    Ok((book.entries().map(model).collect(), id.raw()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_the_stock_preset_and_reopens_the_committed_user_preset() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("settings/wave-presets");
        let stock = load(&path)?.remove(0);
        assert_eq!(stock.id, 0);
        assert!(stock.readonly);
        assert!(!path.exists());
        let (entries, first) = edit(
            &path,
            ConversionPresetEdit::Copy {
                expected: stock.clone(),
                name: "My named PCM render".into(),
            },
        )?;
        assert_ne!(first, stock.id);
        let before = entries[1].clone();
        let (new, same) = edit(
            &path,
            ConversionPresetEdit::Update {
                expected: before.clone(),
                name: "Portable 24".into(),
                preset: WavePreset::Pcm24,
                dither: DitherSetting::Tpdf,
            },
        )?;
        assert_eq!(first, same);
        assert_eq!(load(&path)?, new);
        let bytes = fs::read(&path)?;
        assert!(edit(&path, ConversionPresetEdit::Remove { expected: before }).is_err());
        assert!(edit(&path, ConversionPresetEdit::Remove { expected: stock }).is_err());
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(
            edit(
                &path,
                ConversionPresetEdit::Remove {
                    expected: new[1].clone()
                }
            )?
            .1,
            0
        );
        Ok(())
    }

    #[test]
    fn unreadable_format_is_not_overwritten() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("wave-presets");
        fs::write(&path, b"unknown format\n")?;
        assert!(edit(
            &path,
            ConversionPresetEdit::Add {
                name: "Never rewrite corrupted state".into(),
                preset: WavePreset::Preserve,
                dither: DitherSetting::Off,
            },
        )
        .is_err());
        assert_eq!(fs::read(path)?, b"unknown format\n");
        Ok(())
    }
}
