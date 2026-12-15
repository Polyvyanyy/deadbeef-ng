//! Durable settings for existing CUE discovery and local charset overrides.
use crate::{config::Preferences, CueCharset, CuePreference, ImportOptions};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::{Component, Path, PathBuf},
};

const COMPONENT: &str = "cue";
const KEY: &str = "import_v1";
const MAX_PATTERNS: usize = 32;
const MAX_PATTERN_BYTES: usize = 128;
const MAX_CHARSETS: usize = 128;
const MAX_PATH_BYTES: usize = 4096;
const MAX_LABEL_BYTES: usize = 64;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// Case-insensitive filename globs for automatic discovery, not explicit opens.
/// An allow match overrides a deny match; a nonempty allow list excludes others.
/// '*' and '?' are wildcards. All other characters are literal.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CueDiscoveryRules {
    allow: Vec<String>,
    deny: Vec<String>,
}

impl CueDiscoveryRules {
    pub fn new(allow: Vec<String>, deny: Vec<String>) -> io::Result<Self> {
        for patterns in [&allow, &deny] {
            if patterns.len() > MAX_PATTERNS {
                return Err(invalid("at most 32 patterns per CUE discovery list"));
            }
            if patterns.iter().any(|pattern| {
                pattern.is_empty()
                    || pattern.len() > MAX_PATTERN_BYTES
                    || pattern.contains('/')
                    || pattern.chars().any(char::is_control)
            }) {
                return Err(invalid(
                    "CUE discovery patterns must be filenames up to 128 bytes",
                ));
            }
        }
        Ok(Self { allow, deny })
    }

    pub fn allow(&self) -> &[String] {
        &self.allow
    }

    pub fn deny(&self) -> &[String] {
        &self.deny
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CueImportPreferences {
    pub preference: CuePreference,
    pub auto_pair: bool,
    pub rules: CueDiscoveryRules,
    charsets: BTreeMap<String, CueCharset>,
}

impl Default for CueImportPreferences {
    fn default() -> Self {
        let options = ImportOptions::default();
        Self {
            preference: options.cue,
            auto_pair: options.auto_pair,
            rules: CueDiscoveryRules::default(),
            charsets: BTreeMap::new(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Stored {
    preference: CuePreference,
    auto_pair: bool,
    allow: Vec<String>,
    deny: Vec<String>,
    charsets: BTreeMap<String, String>,
}

impl Default for Stored {
    fn default() -> Self {
        let options = ImportOptions::default();
        Self {
            preference: options.cue,
            auto_pair: options.auto_pair,
            allow: Vec::new(),
            deny: Vec::new(),
            charsets: BTreeMap::new(),
        }
    }
}

fn sheet_key(sheet: &Path) -> io::Result<&str> {
    let key = sheet
        .to_str()
        .filter(|text| text.len() <= MAX_PATH_BYTES && !text.chars().any(char::is_control))
        .ok_or_else(|| invalid("CUE charset path exceeds 4096 bytes or is not valid UTF-8 text"))?;
    if !sheet.is_absolute()
        || !sheet
            .extension()
            .and_then(|part| part.to_str())
            .is_some_and(|part| part.eq_ignore_ascii_case("cue"))
        || sheet
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
        || sheet.components().collect::<PathBuf>().as_os_str() != sheet.as_os_str()
    {
        return Err(invalid(
            "CUE charset requires an exact absolute local .cue path",
        ));
    }
    Ok(key)
}

impl CueImportPreferences {
    /// Read the CUE settings without opening any sheet or changing other preferences.
    /// A missing component/key uses the legacy auto-discovery defaults.
    pub fn from_preferences(prefs: &Preferences) -> io::Result<Self> {
        let Some(value) = prefs.components.get(COMPONENT).and_then(|map| map.get(KEY)) else {
            return Ok(Self::default());
        };
        // Preferences already holds JSON values. Reject oversized collections
        // before allocating a second copy for the typed settings.
        if ["allow", "deny"].into_iter().any(|key| {
            value
                .get(key)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|v| {
                    v.len() > MAX_PATTERNS
                        || v.iter()
                            .any(|p| p.as_str().is_some_and(|s| s.len() > MAX_PATTERN_BYTES))
                })
        }) || value
            .get("charsets")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|v| {
                v.len() > MAX_CHARSETS
                    || v.iter().any(|(p, label)| {
                        p.len() > MAX_PATH_BYTES
                            || label.as_str().is_some_and(|s| s.len() > MAX_LABEL_BYTES)
                    })
            })
        {
            return Err(invalid_data("CUE import settings exceed size limits"));
        }
        let stored = Stored::deserialize(value).map_err(invalid_data)?;
        let mut result = Self {
            preference: stored.preference,
            auto_pair: stored.auto_pair,
            rules: CueDiscoveryRules::new(stored.allow, stored.deny).map_err(invalid_data)?,
            charsets: BTreeMap::new(),
        };
        for (sheet, label) in stored.charsets {
            let codec = CueCharset::named(&label).map_err(invalid_data)?;
            result
                .set_charset(Path::new(&sheet), codec)
                .map_err(invalid_data)?;
        }
        Ok(result)
    }

    /// Stage the validated settings in Preferences; the caller controls when to save.
    pub fn write_to(&self, prefs: &mut Preferences) -> io::Result<()> {
        let stored = Stored {
            preference: self.preference,
            auto_pair: self.auto_pair,
            allow: self.rules.allow.clone(),
            deny: self.rules.deny.clone(),
            charsets: self
                .charsets
                .iter()
                .filter_map(|(sheet, codec)| {
                    codec.label().map(|label| (sheet.clone(), label.to_owned()))
                })
                .collect(),
        };
        prefs.set(
            Some(COMPONENT),
            KEY,
            serde_json::to_value(stored).map_err(io::Error::other)?,
        );
        Ok(())
    }

    /// Use the exact canonical path returned by local CUE import or reload.
    /// No filename, directory, alias or embedded-sheet fallback is performed.
    pub fn charset_for(&self, sheet: &Path) -> CueCharset {
        sheet
            .to_str()
            .and_then(|key| self.charsets.get(key).copied())
            .unwrap_or(CueCharset::AUTO)
    }

    /// Set a checked charset for this canonical local sidecar path, or remove its
    /// override with AUTO. Validation is lexical and does not resolve aliases,
    /// check existence, or bind the setting to an inode.
    pub fn set_charset(&mut self, sheet: &Path, codec: CueCharset) -> io::Result<()> {
        let key = sheet_key(sheet)?;
        if codec == CueCharset::AUTO {
            self.charsets.remove(key);
        } else {
            if self.charsets.len() >= MAX_CHARSETS && !self.charsets.contains_key(key) {
                return Err(invalid("at most 128 CUE charset overrides"));
            }
            self.charsets.insert(key.to_owned(), codec);
        }
        Ok(())
    }

    /// Configure only the CUE choices on the existing importer options.
    /// Archive enablement and fixed PREGAP playback behavior are unchanged.
    pub fn apply_to(&self, options: &mut ImportOptions) {
        options.cue = self.preference;
        options.auto_pair = self.auto_pair;
        options.allow_cue.clone_from(&self.rules.allow);
        options.deny_cue.clone_from(&self.rules.deny);
        options.encodings = self
            .charsets
            .iter()
            .filter_map(|(sheet, codec)| {
                codec
                    .label()
                    .map(|label| (PathBuf::from(sheet), label.to_owned()))
            })
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{import_media_paths, ProbedSource};
    use serde_json::json;
    use std::fs;

    #[test]
    fn missing_settings_match_the_importer_and_round_trip_preserves_unrelated_settings(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("portable/preferences.json");
        let mut prefs = Preferences::default();
        prefs.set(None, "resume", json!(true));
        prefs.set(Some(COMPONENT), "other_key", json!({"unrelated": 2}));
        prefs.set(Some("archive"), "enabled", json!(false));

        let legacy = CueImportPreferences::from_preferences(&prefs)?;
        let mut actual = ImportOptions::default();
        legacy.apply_to(&mut actual);
        assert_eq!(actual.cue, CuePreference::ExternalFirst);
        assert!(actual.auto_pair && actual.archives);
        assert!(
            actual.allow_cue.is_empty()
                && actual.deny_cue.is_empty()
                && actual.encodings.is_empty()
        );

        let sheet = Path::new("/synthetic/set one/album.CUE");
        let mut config = CueImportPreferences {
            preference: CuePreference::EmbeddedFirst,
            auto_pair: false,
            rules: CueDiscoveryRules::new(vec!["live *.cue".to_owned()], vec!["*".to_owned()])?,
            ..legacy
        };
        config.set_charset(sheet, CueCharset::named("cp1251")?)?;
        config.write_to(&mut prefs)?;
        assert_eq!(
            prefs.components[COMPONENT][KEY]["charsets"][sheet.to_str().unwrap()],
            "windows-1251"
        );
        prefs.save(&path)?;
        let mut reopened = Preferences::load(&path)?;
        assert_eq!(reopened.core["resume"], json!(true));
        assert_eq!(reopened.components["archive"]["enabled"], json!(false));
        assert_eq!(
            reopened.components[COMPONENT]["other_key"],
            json!({"unrelated": 2})
        );
        let mut restored = CueImportPreferences::from_preferences(&reopened)?;
        assert_eq!(restored, config);
        assert_eq!(
            restored.charset_for(Path::new("/synthetic/set two/album.CUE")),
            CueCharset::AUTO
        );
        restored.set_charset(sheet, CueCharset::AUTO)?;
        restored.write_to(&mut reopened)?;
        assert_eq!(reopened.components[COMPONENT][KEY]["charsets"], json!({}));
        Ok(())
    }

    #[test]
    fn rejects_invalid_settings_instead_of_silently_falling_back() -> io::Result<()> {
        for invalid in [
            json!({"preference": "auto"}),
            json!({"auto_pair": "yes"}),
            json!({"allow": ["directory/*.cue"]}),
            json!({"deny": ["a\n.cue"]}),
            json!({"allow": vec!["*"; MAX_PATTERNS + 1]}),
            json!({"deny": ["x".repeat(MAX_PATTERN_BYTES + 1)]}),
            json!({"charsets": {"https://example.invalid/a.cue": "gbk"}}),
            json!({"charsets": {"zip:/tmp/a.zip!/a.cue": "gbk"}}),
            json!({"charsets": {"/synthetic/../a.cue": "gbk"}}),
            json!({"charsets": {"/synthetic/a.flac": "gbk"}}),
            json!({"charsets": {"/synthetic/a.cue": "replacement"}}),
            json!({"charsets": {"/synthetic/a.cue": "x".repeat(MAX_LABEL_BYTES + 1)}}),
            json!({"charsets": (0..MAX_CHARSETS + 1).map(|i| (format!("/synthetic/{i}.cue"), "utf-8")).collect::<BTreeMap<_, _>>()}),
        ] {
            let mut prefs = Preferences::default();
            prefs.set(Some(COMPONENT), KEY, invalid);
            let before = prefs.clone();
            assert_eq!(
                CueImportPreferences::from_preferences(&prefs)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(prefs, before);
        }

        let mut config = CueImportPreferences::default();
        let codec = CueCharset::named("gb2312")?;
        let path = Path::new("/synthetic/album.cue");
        config.set_charset(path, codec)?;
        assert_eq!(config.charset_for(path), codec);
        assert_eq!(
            config.charset_for(Path::new("/synthetic/./album.cue")),
            CueCharset::AUTO
        );
        assert!(config
            .set_charset(Path::new("/synthetic//album.cue"), codec)
            .is_err());
        assert!(config
            .set_charset(Path::new("/synthetic/album.cue/"), codec)
            .is_err());
        assert_eq!(config.charset_for(path), codec);
        Ok(())
    }

    #[test]
    fn persisted_choices_match_real_discovery_and_exact_local_decode() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let make = |name| -> io::Result<(PathBuf, PathBuf)> {
            let base = dir.path().join(name);
            fs::create_dir(&base)?;
            let image = base.join("album.flac");
            let cue = base.join("album.cue");
            fs::write(&image, b"fixture")?;
            fs::write(&cue, b"FILE album.flac WAVE\nTRACK 01 AUDIO\n  TITLE \"\xc0\"\n  INDEX 01 00:00:00\nTRACK 02 AUDIO\n  PREGAP 00:00:02\n  INDEX 00 00:00:74\n  INDEX 01 00:01:00\n")?;
            Ok((image, fs::canonicalize(cue)?))
        };
        let (image, cue) = make("one")?;
        let (other_image, other_cue) = make("two")?;
        let probe = |_: &str| {
            Ok(ProbedSource {
                sample_rate: 44_100,
                total_frames: Some(88_200),
            })
        };
        let mut config = CueImportPreferences {
            rules: CueDiscoveryRules::new(vec!["A?BUM.CUE".into()], vec!["*".into()])?,
            ..CueImportPreferences::default()
        };
        let (latin, cyrillic) = (
            CueCharset::named("windows-1252")?,
            CueCharset::named("cp1251")?,
        );
        config.set_charset(&cue, latin)?;
        config.set_charset(&other_cue, cyrillic)?;
        let mut prefs = Preferences::default();
        config.write_to(&mut prefs)?;
        let mut loaded = CueImportPreferences::from_preferences(&prefs)?;
        let mut options = ImportOptions {
            archives: false,
            ..ImportOptions::default()
        };
        loaded.apply_to(&mut options);
        assert!(!options.archives);
        for (input, title) in [(&image, "À"), (&other_image, "А")] {
            let found = import_media_paths(std::slice::from_ref(input), &options, &probe)?;
            assert_eq!(found.tracks.len(), 2);
            assert_eq!(found.tracks[0].tags["title"], [title]);
            assert_eq!(found.tracks[0].key.range.end, Some(43_512));
            assert_eq!(found.tracks[1].key.range.start, 44_100);
            assert_eq!(found.cue_plans[1].pregap_frames, 1_176);
            assert_eq!(
                found.cue_plans[1].index00.as_ref().unwrap().range.start,
                43_512
            );
        }

        loaded.rules = CueDiscoveryRules::new(Vec::new(), vec!["*".into()])?;
        loaded.apply_to(&mut options);
        assert!(
            import_media_paths(&[image.clone(), other_image], &options, &probe)?
                .cue_plans
                .is_empty()
        );
        let explicit = import_media_paths(&[cue], &options, &probe)?;
        assert_eq!(explicit.tracks[0].tags["title"], ["À"]);

        loaded.rules = CueDiscoveryRules::default();
        loaded.auto_pair = false;
        loaded.apply_to(&mut options);
        assert!(import_media_paths(&[image], &options, &probe)?
            .cue_plans
            .is_empty());
        Ok(())
    }
}
