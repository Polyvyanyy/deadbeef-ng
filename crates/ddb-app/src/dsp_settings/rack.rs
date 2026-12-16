//! Explicit ordered rack stored separately from each effect's validated settings.
//! Absence preserves the historical per-effect opt-in behavior; an empty array
//! is an explicit empty chain, not an instruction to restore defaults.
use ddb_core::config::Preferences;
use std::io;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RackStage {
    GraphicEq,
    ParametricEq,
    Fir,
    Bs2b,
}

impl RackStage {
    fn key(self) -> &'static str {
        match self {
            Self::GraphicEq => "graphic_eq",
            Self::ParametricEq => "parametric_eq",
            Self::Fir => "fir",
            Self::Bs2b => "bs2b",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Some(match key {
            "graphic_eq" => Self::GraphicEq,
            "parametric_eq" => Self::ParametricEq,
            "fir" => Self::Fir,
            "bs2b" => Self::Bs2b,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Rack(Vec<RackStage>);

impl Rack {
    const LIMIT: usize = 4;
    const COMPONENT: &'static str = "dsp";
    const KEY: &'static str = "rack";

    pub(crate) fn new(stages: Vec<RackStage>) -> io::Result<Self> {
        if stages.len() > Self::LIMIT
            || stages
                .iter()
                .enumerate()
                .any(|(index, stage)| stages[..index].contains(stage))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A DSP effect can appear only once in the chain",
            ));
        }
        Ok(Self(stages))
    }

    pub(crate) fn stages(&self) -> &[RackStage] {
        &self.0
    }

    pub(crate) fn load(prefs: &Preferences) -> io::Result<Option<Self>> {
        let Some(value) = prefs
            .components
            .get(Self::COMPONENT)
            .and_then(|component| component.get(Self::KEY))
        else {
            return Ok(None);
        };
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid saved DSP chain");
        let array = value.as_array().ok_or_else(invalid)?;
        if array.len() > Self::LIMIT {
            return Err(invalid());
        }
        let stages = array
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .and_then(RackStage::from_key)
                    .ok_or_else(invalid)
            })
            .collect::<io::Result<Vec<_>>>()?;
        Self::new(stages).map(Some)
    }

    #[cfg(test)]
    pub(crate) fn store(prefs: &mut Preferences, rack: Option<&Self>) {
        if let Some(rack) = rack {
            prefs.set(
                Some(Self::COMPONENT),
                Self::KEY,
                rack.stages()
                    .iter()
                    .map(|stage| stage.key())
                    .collect::<Vec<_>>()
                    .into(),
            );
        } else if let Some(component) = prefs.components.get_mut(Self::COMPONENT) {
            component.remove(Self::KEY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_empty_and_legacy_are_distinct_and_order_survives_roundtrip() -> io::Result<()> {
        use RackStage::*;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("preferences.json");
        let mut prefs = Preferences::default();
        prefs.set(Some("dsp"), "fir_wav", "/synthetic/example.wav".into());
        assert_eq!(Rack::load(&prefs)?, None);

        let rack = Rack::new(vec![Fir, GraphicEq, Bs2b, ParametricEq])?;
        Rack::store(&mut prefs, Some(&rack));
        prefs.save(&path)?;
        let mut loaded = Preferences::load(&path)?;
        assert_eq!(Rack::load(&loaded)?.as_ref(), Some(&rack));
        let empty = Rack::new(Vec::new())?;
        Rack::store(&mut loaded, Some(&empty));
        assert_eq!(Rack::load(&loaded)?, Some(empty));
        Rack::store(&mut loaded, None);
        assert_eq!(Rack::load(&loaded)?, None);
        assert_eq!(
            loaded.components["dsp"]["fir_wav"].as_str(),
            Some("/synthetic/example.wav")
        );
        assert!(Rack::new(vec![GraphicEq, GraphicEq]).is_err());
        loaded.set(Some("dsp"), "rack", vec!["fir", "bogus"].into());
        assert!(Rack::load(&loaded).is_err());
        Ok(())
    }
}
