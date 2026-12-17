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

pub(crate) mod codecs {
    use ddb_gtk4::files::{
        CodecAvailability, CodecPreset, CodecPresetEdit, ConversionCodec as Codec, WavePreset,
    };
    use serde_json::{json, Value};
    use std::{
        env, fs,
        io::{self, Read, Write},
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };

    const MAX_BYTES: u64 = 128 * 1024;

    pub fn executable(program: &Path) -> Option<PathBuf> {
        let usable = |path: &Path| {
            fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        };
        if program.is_absolute() {
            return usable(program).then(|| program.to_owned());
        }
        if program.components().count() != 1 {
            return None;
        }
        env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
            .filter(|folder| folder.is_absolute())
            .map(|folder| folder.join(program))
            .find(|path| usable(path))
    }

    fn details(codec: &Codec) -> Option<(&Path, Option<&'static str>)> {
        let (program, package) = match codec {
            Codec::Wave(_) => return None,
            Codec::Flac => ("flac", "flac"),
            Codec::Mp3V0 | Codec::Mp3Cbr320 => ("lame", "lame"),
            Codec::Opus => ("opusenc", "opus-tools"),
            Codec::Vorbis => ("oggenc", "vorbis-tools"),
            Codec::AacM4a | Codec::Alac => ("ffmpeg", "ffmpeg-free"),
            Codec::WavPack => ("wavpack", "wavpack"),
            Codec::Command { program, .. } => return Some((program, None)),
        };
        Some((Path::new(program), Some(package)))
    }

    pub fn extension(codec: &Codec) -> &str {
        match codec {
            Codec::Wave(_) => "wav",
            Codec::Flac => "flac",
            Codec::Mp3V0 | Codec::Mp3Cbr320 => "mp3",
            Codec::Opus => "opus",
            Codec::Vorbis => "ogg",
            Codec::AacM4a | Codec::Alac => "m4a",
            Codec::WavPack => "wv",
            Codec::Command { extension, .. } => extension,
        }
    }

    fn availability(codec: &Codec) -> CodecAvailability {
        match details(codec) {
            Some((program, package)) if executable(program).is_none() => {
                CodecAvailability::Missing {
                    program: program.display().to_string(),
                    package: package.map(str::to_owned),
                }
            }
            _ => CodecAvailability::Available,
        }
    }

    fn preset(id: &str, name: &str, codec: Codec, readonly: bool) -> CodecPreset {
        CodecPreset {
            id: id.into(),
            name: name.into(),
            availability: availability(&codec),
            codec,
            readonly,
        }
    }

    fn builtins() -> Vec<CodecPreset> {
        [
            (
                "wav",
                "WAV / RF64 (preserve)",
                Codec::Wave(WavePreset::Preserve),
            ),
            (
                "wav16",
                "WAV / RF64 (16-bit)",
                Codec::Wave(WavePreset::Pcm16),
            ),
            (
                "wav24",
                "WAV / RF64 (24-bit)",
                Codec::Wave(WavePreset::Pcm24),
            ),
            (
                "wav32",
                "WAV / RF64 (32-bit)",
                Codec::Wave(WavePreset::Pcm32),
            ),
            (
                "wavf32",
                "WAV / RF64 (float32)",
                Codec::Wave(WavePreset::Float32),
            ),
            ("flac", "FLAC", Codec::Flac),
            ("mp3-v0", "MP3 V0", Codec::Mp3V0),
            ("mp3-320", "MP3 320 kbps", Codec::Mp3Cbr320),
            ("opus", "Opus", Codec::Opus),
            ("vorbis", "Ogg Vorbis", Codec::Vorbis),
            ("aac", "AAC (M4A)", Codec::AacM4a),
            ("alac", "ALAC (M4A)", Codec::Alac),
            ("wavpack", "WavPack", Codec::WavPack),
        ]
        .into_iter()
        .map(|(id, name, codec)| preset(id, name, codec, true))
        .collect()
    }

    fn invalid() -> io::Error {
        io::Error::other("Invalid custom codec preset")
    }

    fn validate(name: &str, codec: &Codec) -> io::Result<()> {
        if name.trim().is_empty() || name.len() > 100 || name.chars().any(char::is_control) {
            return Err(invalid());
        }
        let Codec::Command {
            program,
            args,
            extension,
        } = codec
        else {
            return Err(io::Error::other(
                "Custom presets run a direct encoder command",
            ));
        };
        if program.as_os_str().is_empty()
            || (!program.is_absolute() && program.components().count() != 1)
            || extension.is_empty()
            || extension.len() > 8
            || !extension.bytes().all(|b| b.is_ascii_alphanumeric())
            || args.len() > 64
            || args
                .iter()
                .any(|arg| arg.len() > 1024 || arg.contains('\0'))
            || args.iter().filter(|arg| arg.as_str() == "{input}").count() != 1
            || args.iter().filter(|arg| arg.as_str() == "{output}").count() != 1
        {
            return Err(io::Error::other(
                "Use an executable and one {input} and {output} argument with a simple extension",
            ));
        }
        Ok(())
    }

    fn load_custom(path: &Path) -> io::Result<Vec<CodecPreset>> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        if file.metadata()?.len() > MAX_BYTES {
            return Err(invalid());
        }
        let records: Vec<Value> = serde_json::from_reader(file.take(MAX_BYTES))?;
        let mut ids = std::collections::HashSet::new();
        records
            .into_iter()
            .map(|record| {
                let text = |key: &str| record[key].as_str().ok_or_else(invalid);
                let id = text("id")?;
                if id.len() != 36
                    || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                    || !ids.insert(id.to_owned())
                {
                    return Err(invalid());
                }
                let name = text("name")?;
                let args = record["args"]
                    .as_array()
                    .ok_or_else(invalid)?
                    .iter()
                    .map(|v| v.as_str().map(str::to_owned).ok_or_else(invalid))
                    .collect::<io::Result<_>>()?;
                let codec = Codec::Command {
                    program: PathBuf::from(text("program")?),
                    args,
                    extension: text("extension")?.to_owned(),
                };
                validate(name, &codec)?;
                Ok(preset(id, name, codec, false))
            })
            .collect()
    }

    fn save_custom(path: &Path, presets: &[CodecPreset]) -> io::Result<()> {
        let parent = path.parent().ok_or_else(invalid)?;
        fs::create_dir_all(parent)?;
        let records = presets.iter().map(|entry| match &entry.codec {
            Codec::Command { program, args, extension } => Ok(json!({
                "id": entry.id, "name": entry.name, "program": program.to_str().ok_or_else(invalid)?,
                "args": args, "extension": extension,
            })),
            _ => Err(invalid()),
        }).collect::<io::Result<Vec<_>>>()?;
        let bytes = serde_json::to_vec_pretty(&records)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        staged.write_all(&bytes)?;
        staged.as_file().sync_all()?;
        staged.persist(path)?;
        Ok(())
    }

    fn uuid() -> io::Result<String> {
        let mut bytes = [0; 16];
        fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        bytes[6] = (bytes[6] & 0xf) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let mut text = String::new();
        for (i, b) in bytes.into_iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                text.push('-');
            }
            use std::fmt::Write;
            write!(&mut text, "{b:02x}").map_err(io::Error::other)?;
        }
        Ok(text)
    }

    pub fn load(path: &Path) -> io::Result<Vec<CodecPreset>> {
        let mut result = builtins();
        result.extend(load_custom(path)?);
        Ok(result)
    }

    pub fn save(path: &Path, edit: CodecPresetEdit) -> io::Result<()> {
        validate(&edit.name, &edit.codec)?;
        let mut entries = load_custom(path)?;
        if let Some(id) = edit.existing_id {
            let slot = entries
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(invalid)?;
            *slot = preset(&id, &edit.name, edit.codec, false);
        } else {
            entries.push(preset(&uuid()?, &edit.name, edit.codec, false));
        }
        save_custom(path, &entries)
    }

    pub fn remove(path: &Path, id: &str) -> io::Result<()> {
        let mut presets = load_custom(path)?;
        let position = presets
            .iter()
            .position(|p| p.id == id)
            .ok_or_else(invalid)?;
        presets.remove(position);
        save_custom(path, &presets)
    }

    pub fn command(
        codec: &Codec,
        input: &Path,
        output: &Path,
    ) -> io::Result<Option<std::process::Command>> {
        let Some((program, package)) = details(codec) else {
            return Ok(None);
        };
        let executable = executable(program).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                match package {
                    Some(package) => {
                        format!("Encoder {} not found; install {package}", program.display())
                    }
                    None => format!("Encoder {} not found", program.display()),
                },
            )
        })?;
        let mut command = std::process::Command::new(executable);
        match codec {
            Codec::Wave(_) => (),
            Codec::Flac => {
                command.args(["--silent", "-o"]).arg(output).arg(input);
            }
            Codec::Mp3V0 => {
                command.args(["--silent", "-V0"]).arg(input).arg(output);
            }
            Codec::Mp3Cbr320 => {
                command
                    .args(["--silent", "-b", "320"])
                    .arg(input)
                    .arg(output);
            }
            Codec::Opus => {
                command.arg("--quiet").arg(input).arg(output);
            }
            Codec::Vorbis => {
                command.args(["-Q", "-o"]).arg(output).arg(input);
            }
            Codec::AacM4a | Codec::Alac => {
                command
                    .args(["-nostdin", "-v", "error", "-i"])
                    .arg(input)
                    .args([
                        "-map",
                        "0:a:0",
                        "-c:a",
                        if matches!(codec, Codec::Alac) {
                            "alac"
                        } else {
                            "aac"
                        },
                    ])
                    .arg(output);
            }
            Codec::WavPack => {
                command.args(["-q", "-o"]).arg(output).arg(input);
            }
            Codec::Command { args, .. } => {
                for arg in args {
                    match arg.as_str() {
                        "{input}" => {
                            command.arg(input);
                        }
                        "{output}" => {
                            command.arg(output);
                        }
                        _ => {
                            command.arg(arg);
                        }
                    }
                }
            }
        }
        Ok(Some(command))
    }
}
