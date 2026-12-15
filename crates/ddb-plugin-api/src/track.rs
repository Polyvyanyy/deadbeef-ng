use std::{collections::BTreeMap, io, sync::Arc};

pub type TagMap = BTreeMap<String, Vec<String>>;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct TrackRange {
    pub start: u64,
    pub end: Option<u64>,
}

impl TrackRange {
    /// A half-open range in the decoder's native per-channel units.
    pub fn new(start: u64, end: Option<u64>) -> io::Result<Self> {
        if end.is_some_and(|end| end < start) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "reversed track range",
            ));
        }
        Ok(Self { start, end })
    }

    pub fn len(self) -> Option<u64> {
        self.end.and_then(|end| end.checked_sub(self.start))
    }

    pub fn is_empty(self) -> bool {
        self.len() == Some(0)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct TrackKey {
    pub uri: String,
    pub stream: Option<u32>,
    pub range: TrackRange,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CueRef {
    pub sheet_uri: String,
    pub number: u32,
    pub embedded: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Track {
    pub key: TrackKey,
    /// Unknown until probed when imported from a URI-only playlist.
    pub sample_rate: Option<u32>,
    pub tags: TagMap,
    pub cue: Option<CueRef>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct EntryId(pub u64);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PlaylistId(pub u64);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    /// Two playlist rows can represent one source but must have distinct IDs.
    pub id: EntryId,
    pub track: Arc<Track>,
}

pub trait PlaylistFormat: Send + Sync {
    fn extensions(&self) -> &[&str];
    fn import(&self, data: &[u8], origin: &str) -> io::Result<Vec<Track>>;
    fn export(&self, tracks: &[Track], destination: &str, relative: bool) -> io::Result<Vec<u8>>;
}

/// Describes actions presented by a built-in service without depending on a GUI toolkit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Action {
    pub id: &'static str,
    pub title: &'static str,
}

pub trait Service: Send + Sync {
    fn actions(&self) -> &[Action];
    fn invoke(&self, action: &str, tracks: &[Track]) -> io::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_lengths_do_not_include_the_exclusive_boundary() {
        assert_eq!(TrackRange::new(588, Some(1_176)).unwrap().len(), Some(588));
        assert!(TrackRange::new(588, Some(588)).unwrap().is_empty());
        assert!(TrackRange::new(588, Some(587)).is_err());
        assert_eq!(TrackRange::new(588, None).unwrap().len(), None);
    }
}
