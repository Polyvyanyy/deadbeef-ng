//! Named WAVE settings. Callers choose and atomically publish the store file.
use crate::{bad, DitherMode, WavPreset};
use std::{
    io::{self, ErrorKind, Read, Write},
    str,
};

const VERSION: &str = "deadbeef-wave-presets-v1";
const MAX_BYTES: usize = 64 * 1024;
const MAX_PRESETS: usize = 64;
const MAX_NAME_BYTES: usize = 128;
const STOCK_NAME: &str = "WAVE (preserve PCM)";

/// An opaque preset identity, independent of its name and list position.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WavPresetId(u64);

impl WavPresetId {
    /// The single built-in preset. It cannot be saved over or removed.
    pub const STOCK: Self = Self(0);

    /// Reconstruct an ID supplied by the caller; look it up before using it.
    pub fn from_raw(value: u64) -> Self {
        Self(value)
    }

    pub fn raw(self) -> u64 {
        self.0
    }
}

/// One visible entry. User names are display text, never filesystem paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WavPresetEntry<'a> {
    pub id: WavPresetId,
    pub name: &'a str,
    pub preset: WavPreset,
    pub readonly: bool,
}

const STOCK: WavPresetEntry<'static> = WavPresetEntry {
    id: WavPresetId::STOCK,
    name: STOCK_NAME,
    preset: WavPreset::Preserve,
    readonly: true,
};

#[derive(Clone, Debug, Eq, PartialEq)]
struct UserPreset {
    id: WavPresetId,
    name: String,
    preset: WavPreset,
}

impl UserPreset {
    fn entry(&self) -> WavPresetEntry<'_> {
        WavPresetEntry {
            id: self.id,
            name: &self.name,
            preset: self.preset,
            readonly: false,
        }
    }
}

/// Validated local WAVE profiles with a built-in, read-only default.
///
/// Use the default book only when no store exists. Read errors must be shown
/// to the user instead of silently falling back and overwriting their presets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WavPresetBook {
    next_id: u64,
    custom: Vec<UserPreset>,
}

impl Default for WavPresetBook {
    fn default() -> Self {
        Self {
            next_id: 1,
            custom: Vec::new(),
        }
    }
}

impl WavPresetBook {
    /// The built-in default first, followed by custom entries in saved order.
    pub fn entries(&self) -> impl Iterator<Item = WavPresetEntry<'_>> + '_ {
        std::iter::once::<WavPresetEntry<'_>>(STOCK)
            .chain(self.custom.iter().map(UserPreset::entry))
    }

    /// Unknown identities are not interchangeable with the built-in default.
    pub fn get(&self, id: WavPresetId) -> Option<WavPresetEntry<'_>> {
        self.entries().find(|entry| entry.id == id)
    }

    /// Create a user preset with an exact, unique display name.
    pub fn create(&mut self, name: &str, preset: WavPreset) -> io::Result<WavPresetId> {
        if self.custom.len() == MAX_PRESETS {
            return Err(bad("too many WAVE presets"));
        }
        self.check_name(name, None)?;
        let id = WavPresetId(self.next_id);
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| bad("WAVE preset identifiers exhausted"))?;
        self.custom.push(UserPreset {
            id,
            name: name.to_owned(),
            preset,
        });
        Ok(id)
    }

    pub fn update(&mut self, id: WavPresetId, name: &str, preset: WavPreset) -> io::Result<()> {
        let index = self.custom_index(id)?;
        self.check_name(name, Some(id))?;
        let entry = &mut self.custom[index];
        entry.name = name.to_owned();
        entry.preset = preset;
        Ok(())
    }

    pub fn remove(&mut self, id: WavPresetId) -> io::Result<()> {
        let index = self.custom_index(id)?;
        self.custom.remove(index);
        Ok(())
    }

    fn custom_index(&self, id: WavPresetId) -> io::Result<usize> {
        if id == WavPresetId::STOCK {
            return Err(bad("the built-in WAVE preset is read-only"));
        }
        self.custom
            .iter()
            .position(|entry| entry.id == id)
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "unknown WAVE preset"))
    }

    fn check_name(&self, name: &str, except: Option<WavPresetId>) -> io::Result<()> {
        if name.is_empty()
            || name.len() > MAX_NAME_BYTES
            || name.trim() != name
            || name
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(bad("invalid WAVE preset name"));
        }
        if name == STOCK_NAME
            || self
                .custom
                .iter()
                .any(|entry| Some(entry.id) != except && entry.name == name)
        {
            return Err(bad("duplicate WAVE preset name"));
        }
        Ok(())
    }

    /// Read a bounded UTF-8 table. Unknown versions, rows or settings are errors.
    pub fn read(source: impl Read) -> io::Result<Self> {
        let mut bytes = Vec::new();
        source.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("WAVE preset store is too large"));
        }
        let text = str::from_utf8(&bytes)
            .map_err(|_| invalid("WAVE preset store is not UTF-8"))?
            .strip_suffix('\n')
            .ok_or_else(|| invalid("incomplete WAVE preset store"))?;
        let mut lines = text.split('\n');
        let mut header = lines.next().unwrap_or_default().split('\t');
        if header.next() != Some(VERSION) {
            return Err(invalid("unsupported WAVE preset store version"));
        }
        let next_id = number(header.next()).filter(|&id| id != 0);
        let count = number(header.next()).filter(|&n| n <= MAX_PRESETS as u64);
        let (Some(next_id), Some(count), None) = (next_id, count, header.next()) else {
            return Err(invalid("invalid WAVE preset store header"));
        };
        let mut book = Self {
            next_id,
            custom: Vec::with_capacity(count as usize),
        };
        for line in lines {
            if book.custom.len() == count as usize {
                return Err(invalid("unexpected WAVE preset record"));
            }
            let mut fields = line.split('\t');
            let id = number(fields.next())
                .filter(|&id| id != 0 && id < next_id)
                .map(WavPresetId)
                .ok_or_else(|| invalid("invalid WAVE preset identifier"))?;
            let preset = decode_preset(fields.next(), fields.next())
                .ok_or_else(|| invalid("unsupported WAVE preset encoding or dither"))?;
            let (Some(name), None) = (fields.next(), fields.next()) else {
                return Err(invalid("invalid WAVE preset record"));
            };
            book.check_name(name, None)
                .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
            if book.get(id).is_some() {
                return Err(invalid("duplicate WAVE preset identifier"));
            }
            book.custom.push(UserPreset {
                id,
                name: name.to_owned(),
                preset,
            });
        }
        if book.custom.len() != count as usize {
            return Err(invalid("incomplete WAVE preset store"));
        }
        Ok(book)
    }

    /// Stage the validated book in a caller-provided writer. Callers must not
    /// write directly to the last good store: sync and publish a separate file.
    pub fn write(&self, mut target: impl Write) -> io::Result<()> {
        writeln!(target, "{VERSION}\t{}\t{}", self.next_id, self.custom.len())?;
        for entry in &self.custom {
            let (encoding, dither) = encode_preset(entry.preset);
            writeln!(
                target,
                "{}\t{encoding}\t{dither}\t{}",
                entry.id.0, entry.name
            )?;
        }
        Ok(())
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn number(field: Option<&str>) -> Option<u64> {
    let field = field?;
    if field.is_empty()
        || (field.len() > 1 && field.starts_with('0'))
        || !field.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    field.parse().ok()
}

fn encode_preset(preset: WavPreset) -> (&'static str, &'static str) {
    let (encoding, dither) = match preset {
        WavPreset::Preserve => ("preserve", DitherMode::Off),
        WavPreset::Float32 => ("float32", DitherMode::Off),
        WavPreset::Pcm16(dither) => ("pcm16", dither),
        WavPreset::Pcm24(dither) => ("pcm24", dither),
        WavPreset::Pcm32(dither) => ("pcm32", dither),
    };
    let dither = match dither {
        DitherMode::Off => "off",
        DitherMode::Tpdf => "tpdf",
        DitherMode::NoiseShaped => "noise-shaped",
    };
    (encoding, dither)
}

fn decode_preset(encoding: Option<&str>, dither: Option<&str>) -> Option<WavPreset> {
    let dither = match dither? {
        "off" => DitherMode::Off,
        "tpdf" => DitherMode::Tpdf,
        "noise-shaped" => DitherMode::NoiseShaped,
        _ => return None,
    };
    match encoding? {
        "preserve" if dither == DitherMode::Off => Some(WavPreset::Preserve),
        "float32" if dither == DitherMode::Off => Some(WavPreset::Float32),
        "pcm16" => Some(WavPreset::Pcm16(dither)),
        "pcm24" => Some(WavPreset::Pcm24(dither)),
        "pcm32" => Some(WavPreset::Pcm32(dither)),
        _ => None,
    }
}
