use crate::{write_path_with_alias_scope, Edit};
use ddb_plugin_api::{TagMap, Track, TrackRange};
use std::{collections::BTreeMap, io, path::Path};

/// A tag field as seen across all selected tracks.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum FieldValues {
    #[default]
    Absent,
    /// The same ordered list (including repeated values) in every track.
    Common(Vec<String>),
    /// Unequal values, or present only in part of the selection.
    Mixed,
}

/// Summarize canonical tag fields without producing an edit.
///
/// A missing result key is [`FieldValues::Absent`]. Empty lists are treated as
/// absent; a list containing an empty string is still a value. To save changes,
/// put only explicitly edited fields into [`Edit::tags`], not this summary.
pub fn common_values<'a>(
    selection: impl IntoIterator<Item = &'a TagMap>,
) -> BTreeMap<String, FieldValues> {
    let mut fields = BTreeMap::<&str, (usize, Option<&[String]>)>::new();
    let mut count = 0;
    for tags in selection {
        count += 1;
        for (field, values) in tags.iter().filter(|(_, values)| !values.is_empty()) {
            let (present, shared) = fields.entry(field).or_insert((0, Some(values)));
            *present += 1;
            if *shared != Some(values.as_slice()) {
                *shared = None;
            }
        }
    }
    fields
        .into_iter()
        .map(|(field, (present, shared))| {
            let values = match shared {
                Some(values) if present == count => FieldValues::Common(values.to_vec()),
                _ => FieldValues::Mixed,
            };
            (field.to_owned(), values)
        })
        .collect()
}

/// Apply an explicit tag or artwork edit to a whole local file.
///
/// The row must contain an absolute filesystem path. Resolve local file URIs
/// before calling this function. CUE subtracks, limited ranges, container
/// streams and other URIs are read-only here; shared-source edits need a
/// separate explicit operation. Changes are atomic per file, not per selection.
pub fn write_local_track(track: &Track, edit: &Edit) -> io::Result<()> {
    write_local_track_with_alias_scope(track, edit, false)
}

/// As above, while retaining alias provenance for a selection grouped by
/// canonical filename. DSF has no writer through a resolved alias.
pub fn write_local_track_with_alias_scope(
    track: &Track,
    edit: &Edit,
    includes_alias: bool,
) -> io::Result<()> {
    let path = Path::new(&track.key.uri);
    if track.cue.is_some()
        || track.key.stream.is_some()
        || track.key.range != TrackRange::default()
        || !path.is_absolute()
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "only whole local files support track tag editing",
        ));
    }
    if edit.tags.is_empty() && edit.artwork.is_none() {
        return Ok(());
    }
    write_path_with_alias_scope(path, edit, includes_alias)
}
