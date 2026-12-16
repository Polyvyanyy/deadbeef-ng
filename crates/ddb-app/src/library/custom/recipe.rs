//! Exact on-disk kind and render plan for a custom query record.
use super::{compile, invalid};
use crate::library::{
    folders::FolderFormat,
    stock::{self, FOLDER_DEFAULT_LEAF, FOLDER_MARKER},
};
use ddb_core::tf::Program;
use ddb_medialib::{CustomPreset, MAX_CUSTOM_LEVELS};
use serde_json::Value;
use std::{io, sync::Arc};

pub(super) const ORDINARY_VERSION: u64 = 1;
pub(super) const STRUCTURAL_VERSION: u64 = 2;
const FOLDER_NATIVE: &str = "folder-native";
const FOLDER_TF: &str = "folder-tf";

#[derive(Clone)]
pub(super) enum Recipe {
    Title {
        definition: CustomPreset,
        programs: Arc<[Program]>,
    },
    NativeFolder,
    FormattedFolder {
        levels: Vec<String>,
        format: Arc<FolderFormat>,
    },
}

pub(super) enum FolderPlan<'a> {
    Native,
    Formatted(&'a FolderFormat),
}

impl Recipe {
    fn title(name: &str, expressions: Vec<String>) -> io::Result<Self> {
        let definition = CustomPreset::new(name, expressions)?;
        let programs = compile(&definition)?.into();
        Ok(Self::Title {
            definition,
            programs,
        })
    }

    fn native_folder(name: &str) -> io::Result<Self> {
        check_folder_name(name)?;
        Ok(Self::NativeFolder)
    }

    fn formatted_folder(name: &str, expressions: Vec<String>) -> io::Result<Self> {
        check_folder_name(name)?;
        let stock::Recipe::FolderTree(levels) = stock::Recipe::checked(expressions)? else {
            return Err(invalid(
                "A folder recipe must start with the exact folder-tree level",
            ));
        };
        let format = Arc::new(FolderFormat::compile(&levels, FOLDER_DEFAULT_LEAF)?);
        Ok(Self::FormattedFolder { levels, format })
    }

    pub(super) fn from_editor(name: &str, expressions: Vec<String>) -> io::Result<Self> {
        if expressions
            .first()
            .is_some_and(|level| level == FOLDER_MARKER)
        {
            Self::formatted_folder(name, expressions)
        } else {
            Self::title(name, expressions)
        }
    }

    pub(super) fn from_stock(name: &str, recipe: &stock::Recipe) -> io::Result<Self> {
        match recipe {
            stock::Recipe::NativeDefault(stock::Slot::Folders) => Self::native_folder(name),
            stock::Recipe::FolderTree(_) => Self::formatted_folder(name, recipe.expressions()),
            _ => Self::title(name, recipe.expressions()),
        }
    }

    pub(super) fn load(name: &str, row: &Value, version: u64) -> io::Result<Self> {
        match row.get("kind") {
            None => Self::title(name, read_expressions(row)?),
            Some(kind) if version == STRUCTURAL_VERSION => match kind.as_str() {
                Some(FOLDER_NATIVE) if row.get("expressions").is_none() => {
                    Self::native_folder(name)
                }
                Some(FOLDER_TF) => Self::formatted_folder(name, read_expressions(row)?),
                _ => Err(invalid("Invalid saved custom library query recipe")),
            },
            _ => Err(invalid("Invalid saved custom library query recipe")),
        }
    }

    pub(super) fn renamed(&self, name: &str) -> io::Result<Self> {
        match self {
            Self::Title { definition, .. } => Self::title(name, definition.expressions().to_vec()),
            _ => {
                check_folder_name(name)?;
                Ok(self.clone())
            }
        }
    }

    pub(super) fn wire_kind(&self) -> Option<&'static str> {
        match self {
            Self::Title { .. } => None,
            Self::NativeFolder => Some(FOLDER_NATIVE),
            Self::FormattedFolder { .. } => Some(FOLDER_TF),
        }
    }

    pub(super) fn expressions(&self) -> Vec<String> {
        match self {
            Self::Title { definition, .. } => definition.expressions().to_vec(),
            Self::NativeFolder => stock::Slot::Folders.template(),
            Self::FormattedFolder { levels, .. } => std::iter::once(FOLDER_MARKER.to_owned())
                .chain(levels.iter().cloned())
                .collect(),
        }
    }

    pub(super) fn title_plan(&self) -> io::Result<(&CustomPreset, &[Program])> {
        let Self::Title {
            definition,
            programs,
        } = self
        else {
            return Err(invalid("Browse this preset as a directory tree"));
        };
        Ok((definition, programs))
    }

    pub(super) fn folder_plan(&self) -> io::Result<FolderPlan<'_>> {
        match self {
            Self::NativeFolder => Ok(FolderPlan::Native),
            Self::FormattedFolder { format, .. } => Ok(FolderPlan::Formatted(format)),
            Self::Title { .. } => Err(invalid("This custom preset does not show a directory tree")),
        }
    }
}

fn check_folder_name(name: &str) -> io::Result<()> {
    // Reuse the existing native name bounds and reserved-name policy only.
    CustomPreset::new(name, vec!["%title%".into()]).map(|_| ())
}

fn read_expressions(row: &Value) -> io::Result<Vec<String>> {
    let malformed = || invalid("Invalid saved library query expressions");
    row.get("expressions")
        .and_then(Value::as_array)
        .filter(|values| values.len() <= MAX_CUSTOM_LEVELS)
        .ok_or_else(malformed)?
        .iter()
        .map(|value| value.as_str().map(str::to_owned).ok_or_else(malformed))
        .collect()
}
