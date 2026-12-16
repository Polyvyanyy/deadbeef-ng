//! A bounded whitelist of local player shortcuts, independent of global desktop services.
use ddb_core::{Control, PlaybackStatus};
use gtk::{gdk, glib, prelude::*};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::BTreeSet, fmt, rc::Rc, sync::Arc};

pub const MAX_BINDINGS: usize = 32;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyAction {
    PlayPause,
    Play,
    Pause,
    Stop,
    Previous,
    Next,
    JumpToCurrentTrack,
    OpenFiles,
    AddFiles,
    OpenPlaylist,
    NewPlaylist,
    SavePlaylist,
    SavePlaylistAs,
    ClosePlaylist,
    Find,
    Undo,
    Redo,
    SelectAll,
    DeselectAll,
    InvertSelection,
    RemoveMarked,
    CropToMarked,
    SortCustom,
    SortByDate,
    RandomizePlaylist,
    TrackProperties,
    TrackSpectrogram,
    Equalizer,
    Preferences,
}

impl HotkeyAction {
    pub(crate) const ALL: [Self; 29] = [
        Self::PlayPause,
        Self::Play,
        Self::Pause,
        Self::Stop,
        Self::Previous,
        Self::Next,
        Self::JumpToCurrentTrack,
        Self::OpenFiles,
        Self::AddFiles,
        Self::OpenPlaylist,
        Self::NewPlaylist,
        Self::SavePlaylist,
        Self::SavePlaylistAs,
        Self::ClosePlaylist,
        Self::Find,
        Self::Undo,
        Self::Redo,
        Self::SelectAll,
        Self::DeselectAll,
        Self::InvertSelection,
        Self::RemoveMarked,
        Self::CropToMarked,
        Self::SortCustom,
        Self::SortByDate,
        Self::RandomizePlaylist,
        Self::TrackProperties,
        Self::TrackSpectrogram,
        Self::Equalizer,
        Self::Preferences,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::PlayPause => "Play / Pause",
            Self::Play => "Play",
            Self::Pause => "Pause",
            Self::Stop => "Stop",
            Self::Previous => "Previous track",
            Self::Next => "Next track",
            Self::JumpToCurrentTrack => "Jump to current track",
            Self::OpenFiles => "Open File(s)…",
            Self::AddFiles => "Add files…",
            Self::OpenPlaylist => "Open playlist…",
            Self::NewPlaylist => "New playlist",
            Self::SavePlaylist => "Save playlist",
            Self::SavePlaylistAs => "Save playlist as…",
            Self::ClosePlaylist => "Close playlist",
            Self::Find => "Find in playlist…",
            Self::Undo => "Undo playlist edit",
            Self::Redo => "Redo playlist edit",
            Self::SelectAll => "Select all tracks",
            Self::DeselectAll => "Deselect all tracks",
            Self::InvertSelection => "Invert playlist selection",
            Self::RemoveMarked => "Remove marked tracks…",
            Self::CropToMarked => "Keep marked tracks…",
            Self::SortCustom => "Sort by custom title format…",
            Self::SortByDate => "Sort playlist by date",
            Self::RandomizePlaylist => "Randomize playlist order",
            Self::TrackProperties => "Track properties…",
            Self::TrackSpectrogram => "Track spectrogram…",
            Self::Equalizer => "Equalizer…",
            Self::Preferences => "Preferences…",
        }
    }

    fn detailed_action(self) -> &'static str {
        match self {
            Self::PlayPause => "win.play-pause",
            Self::Play => "win.play",
            Self::Pause => "win.pause",
            Self::Stop => "win.stop",
            Self::Previous => "win.previous",
            Self::Next => "win.next",
            Self::JumpToCurrentTrack => "win.jump-to-current-track",
            Self::OpenFiles => "win.open-media",
            Self::AddFiles => "win.add-files",
            Self::OpenPlaylist => "win.open-playlist",
            Self::NewPlaylist => "win.new-playlist",
            Self::SavePlaylist => "win.save-playlist",
            Self::SavePlaylistAs => "win.save-playlist-as",
            Self::ClosePlaylist => "win.close-playlist",
            Self::Find => "win.find-playlist-legacy",
            Self::Undo => "win.undo-playlist",
            Self::Redo => "win.redo-playlist",
            Self::SelectAll => "win.playlist-select-all",
            Self::DeselectAll => "win.playlist-deselect-all",
            Self::InvertSelection => "win.playlist-invert-selection",
            Self::RemoveMarked => "win.remove-marked-tracks",
            Self::CropToMarked => "win.crop-marked-tracks",
            Self::SortCustom => "win.sort-playlist-custom",
            Self::SortByDate => "win.sort-playlist-date",
            Self::RandomizePlaylist => "win.sort-playlist-random",
            Self::TrackProperties => "win.track-properties",
            Self::TrackSpectrogram => "win.track-spectrogram",
            Self::Equalizer => "win.equalizer",
            Self::Preferences => "win.preferences",
        }
    }

    fn supports_context(self, context: HotkeyContext) -> bool {
        match context {
            HotkeyContext::PlayerWindow | HotkeyContext::Playlist => true,
            HotkeyContext::SelectedTracks => matches!(
                self,
                Self::RemoveMarked
                    | Self::CropToMarked
                    | Self::TrackProperties
                    | Self::TrackSpectrogram
            ),
            HotkeyContext::CurrentPlaylist => matches!(
                self,
                Self::Find
                    | Self::SavePlaylist
                    | Self::SavePlaylistAs
                    | Self::ClosePlaylist
                    | Self::SelectAll
                    | Self::DeselectAll
                    | Self::InvertSelection
                    | Self::SortCustom
                    | Self::SortByDate
                    | Self::RandomizePlaylist
            ),
            HotkeyContext::NowPlaying => matches!(
                self,
                Self::PlayPause | Self::Pause | Self::Stop | Self::JumpToCurrentTrack
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyContext {
    PlayerWindow,
    Playlist,
    SelectedTracks,
    CurrentPlaylist,
    NowPlaying,
}

impl HotkeyContext {
    pub(crate) const ALL: [Self; 5] = [
        Self::PlayerWindow,
        Self::Playlist,
        Self::SelectedTracks,
        Self::CurrentPlaylist,
        Self::NowPlaying,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::PlayerWindow => "Player window",
            Self::Playlist => "Playlist focus",
            Self::SelectedTracks => "Selected track(s)",
            Self::CurrentPlaylist => "Current playlist",
            Self::NowPlaying => "Now playing",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyKey {
    Letter(char),
    Digit(u8),
    Function(u8),
    Space,
    Left,
    Right,
    Up,
    Down,
    Enter,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct KeyCombination {
    pub key: HotkeyKey,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl KeyCombination {
    pub(crate) fn from_event(key: gdk::Key, state: gdk::ModifierType) -> Option<Self> {
        use gdk::ModifierType as M;
        let state = state & gtk::accelerator_get_default_mod_mask();
        if (state - (M::CONTROL_MASK | M::ALT_MASK | M::SHIFT_MASK)).bits() != 0 {
            return None;
        }
        let lower = key.to_lower();
        let key = match lower {
            gdk::Key::space => HotkeyKey::Space,
            gdk::Key::Left => HotkeyKey::Left,
            gdk::Key::Right => HotkeyKey::Right,
            gdk::Key::Up => HotkeyKey::Up,
            gdk::Key::Down => HotkeyKey::Down,
            gdk::Key::Return | gdk::Key::KP_Enter => HotkeyKey::Enter,
            key => {
                const FUNCTION: [gdk::Key; 12] = [
                    gdk::Key::F1,
                    gdk::Key::F2,
                    gdk::Key::F3,
                    gdk::Key::F4,
                    gdk::Key::F5,
                    gdk::Key::F6,
                    gdk::Key::F7,
                    gdk::Key::F8,
                    gdk::Key::F9,
                    gdk::Key::F10,
                    gdk::Key::F11,
                    gdk::Key::F12,
                ];
                if let Some(index) = FUNCTION.iter().position(|&candidate| candidate == key) {
                    HotkeyKey::Function((index + 1) as u8)
                } else {
                    let letter = key.to_unicode()?;
                    if letter.is_ascii_lowercase() {
                        HotkeyKey::Letter(letter)
                    } else if letter.is_ascii_digit() {
                        HotkeyKey::Digit(letter as u8 - b'0')
                    } else {
                        return None;
                    }
                }
            }
        };
        Some(Self {
            key,
            ctrl: state.contains(M::CONTROL_MASK),
            alt: state.contains(M::ALT_MASK),
            shift: state.contains(M::SHIFT_MASK),
        })
    }

    pub(crate) fn validate(self) -> Result<(), String> {
        let supported = match self.key {
            HotkeyKey::Letter(value) => value.is_ascii_lowercase(),
            HotkeyKey::Digit(value) => value <= 9,
            HotkeyKey::Function(value) => (1..=12).contains(&value),
            _ => true,
        };
        if !supported {
            return Err("Unsupported shortcut key.".into());
        }
        if !self.ctrl && !self.alt && !matches!(self.key, HotkeyKey::Function(_)) {
            return Err(
                "Use Ctrl or Alt with this key. Function keys can be used on their own.".into(),
            );
        }
        let reserved = match self.key {
            // Existing player accelerators and common editing/clipboard keys.
            HotkeyKey::Letter(
                'a' | 'c' | 'f' | 'o' | 'p' | 'q' | 's' | 't' | 'v' | 'w' | 'x' | 'y' | 'z',
            ) => self.ctrl && !self.alt,
            HotkeyKey::Enter => self.alt && !self.ctrl,
            // Common help/menu actions, including those supplied by the platform.
            HotkeyKey::Function(1 | 10) => !self.ctrl && !self.alt,
            _ => false,
        };
        if reserved {
            return Err(format!(
                "{self} is reserved for existing player or text actions."
            ));
        }
        Ok(())
    }
}

impl fmt::Display for KeyCombination {
    fn fmt(&self, text: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (set, label) in [
            (self.ctrl, "Ctrl+"),
            (self.alt, "Alt+"),
            (self.shift, "Shift+"),
        ] {
            if set {
                text.write_str(label)?;
            }
        }
        match self.key {
            HotkeyKey::Letter(letter) => write!(text, "{}", letter.to_ascii_uppercase()),
            HotkeyKey::Digit(number) => write!(text, "{number}"),
            HotkeyKey::Function(number) => write!(text, "F{number}"),
            HotkeyKey::Space => text.write_str("Space"),
            HotkeyKey::Left => text.write_str("Left"),
            HotkeyKey::Right => text.write_str("Right"),
            HotkeyKey::Up => text.write_str("Up"),
            HotkeyKey::Down => text.write_str("Down"),
            HotkeyKey::Enter => text.write_str("Enter"),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HotkeyBinding {
    pub combination: KeyCombination,
    pub action: HotkeyAction,
    pub context: HotkeyContext,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HotkeysSnapshot {
    pub bindings: Vec<HotkeyBinding>,
    pub warning: Option<String>,
}

pub fn defaults() -> Vec<HotkeyBinding> {
    fn binding(
        key: HotkeyKey,
        ctrl: bool,
        alt: bool,
        action: HotkeyAction,
        context: HotkeyContext,
    ) -> HotkeyBinding {
        HotkeyBinding {
            combination: KeyCombination {
                key,
                ctrl,
                alt,
                shift: false,
            },
            action,
            context,
        }
    }
    vec![
        binding(
            HotkeyKey::Space,
            true,
            false,
            HotkeyAction::PlayPause,
            HotkeyContext::PlayerWindow,
        ),
        binding(
            HotkeyKey::Function(8),
            false,
            false,
            HotkeyAction::Stop,
            HotkeyContext::PlayerWindow,
        ),
        binding(
            HotkeyKey::Left,
            false,
            true,
            HotkeyAction::Previous,
            HotkeyContext::Playlist,
        ),
        binding(
            HotkeyKey::Right,
            false,
            true,
            HotkeyAction::Next,
            HotkeyContext::Playlist,
        ),
        binding(
            HotkeyKey::Letter('j'),
            true,
            false,
            HotkeyAction::JumpToCurrentTrack,
            HotkeyContext::PlayerWindow,
        ),
    ]
}

pub fn validate(bindings: &[HotkeyBinding]) -> Result<(), String> {
    if bindings.len() > MAX_BINDINGS {
        return Err(format!("Use no more than {MAX_BINDINGS} local shortcuts."));
    }
    let mut combinations = BTreeSet::new();
    for binding in bindings {
        binding.combination.validate()?;
        if !binding.action.supports_context(binding.context) {
            return Err(format!(
                "{} does not apply to the {} context.",
                binding.action.label(),
                binding.context.label()
            ));
        }
        // Window bindings also apply when a playlist owns focus.
        if !combinations.insert(binding.combination) {
            return Err(format!(
                "{} is already assigned to a local shortcut.",
                binding.combination
            ));
        }
    }
    Ok(())
}

/// Pure storage codecs, safe to use on the file worker without initializing GTK.
pub fn encode(bindings: &[HotkeyBinding]) -> Result<serde_json::Value, String> {
    validate(bindings)?;
    serde_json::to_value(bindings).map_err(|error| error.to_string())
}

pub fn decode(value: &serde_json::Value) -> Result<Vec<HotkeyBinding>, String> {
    let Some(rows) = value.as_array() else {
        return Err("Invalid local shortcut list.".into());
    };
    if rows.len() > MAX_BINDINGS {
        return Err(format!("Use no more than {MAX_BINDINGS} local shortcuts."));
    }
    let bindings: Vec<HotkeyBinding> = serde_json::from_value(value.clone())
        .map_err(|_| "Invalid local shortcut binding.".to_owned())?;
    validate(&bindings)?;
    Ok(bindings)
}

#[derive(Clone)]
pub(crate) struct Runtime(Rc<RefCell<Vec<HotkeyBinding>>>);

impl Runtime {
    pub(crate) fn new(bindings: Vec<HotkeyBinding>) -> Self {
        Self(Rc::new(RefCell::new(if validate(&bindings).is_ok() {
            bindings
        } else {
            defaults()
        })))
    }

    pub(crate) fn matches(&self, bindings: &[HotkeyBinding]) -> bool {
        self.0.borrow().as_slice() == bindings
    }

    pub(crate) fn replace(&self, bindings: Vec<HotkeyBinding>) {
        self.0.replace(bindings);
    }

    pub(crate) fn install(&self, owner: &gtk::ApplicationWindow, player: Arc<dyn Control>) {
        let listener = gtk::EventControllerKey::new();
        listener.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = owner.downgrade();
        let runtime = self.clone();
        listener.connect_key_pressed(move |_, key, _, modifiers| {
            let (Some(owner), Some(key)) =
                (weak.upgrade(), KeyCombination::from_event(key, modifiers))
            else {
                return glib::Propagation::Proceed;
            };
            let focus = gtk::prelude::GtkWindowExt::focus(&owner);
            let Some(playlist) = classify_focus(focus) else {
                return glib::Propagation::Proceed;
            };
            let action = runtime
                .0
                .borrow()
                .iter()
                .find(|binding| binding.combination == key)
                .copied();
            if let Some(binding) = action {
                let permitted = match binding.context {
                    HotkeyContext::PlayerWindow => true,
                    HotkeyContext::Playlist => playlist,
                    HotkeyContext::SelectedTracks => {
                        playlist && active_marks_or_tab(player.as_ref(), true)
                    }
                    HotkeyContext::CurrentPlaylist => active_marks_or_tab(player.as_ref(), false),
                    HotkeyContext::NowPlaying => {
                        let playing = player.snapshot().playhead;
                        playing.entry.is_some() && playing.status != PlaybackStatus::Stopped
                    }
                };
                let action = binding.action.detailed_action();
                if permitted
                    && owner
                        .lookup_action(action.trim_start_matches("win."))
                        .is_some_and(|action| {
                            action.is_enabled() && action.parameter_type().is_none()
                        })
                    && gtk::prelude::WidgetExt::activate_action(&owner, action, None).is_ok()
                {
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        owner.add_controller(listener);
    }
}

fn active_marks_or_tab(player: &dyn Control, require_marks: bool) -> bool {
    let state = player.snapshot();
    state
        .tabs
        .iter()
        .any(|tab| Some(tab.id) == state.active && (!require_marks || !tab.selected.is_empty()))
}

fn classify_focus(mut focus: Option<gtk::Widget>) -> Option<bool> {
    let mut playlist = false;
    while let Some(widget) = focus.take() {
        if widget.is::<gtk::Editable>()
            || widget.is::<gtk::TextView>()
            || widget.is::<gtk::Popover>()
            || widget.is::<gtk::DropDown>()
        {
            return None;
        }
        playlist |= widget.is::<gtk::ListView>() && widget.has_css_class("ddb-playlist");
        focus = widget.parent();
    }
    Some(playlist)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_to_current_uses_the_legacy_editable_local_default() {
        let bindings = decode(&encode(&defaults()).unwrap()).unwrap();
        let jump = bindings
            .iter()
            .find(|binding| binding.action == HotkeyAction::JumpToCurrentTrack)
            .unwrap();
        assert_eq!(jump.combination.key, HotkeyKey::Letter('j'));
        assert!(jump.combination.ctrl && !jump.combination.alt && !jump.combination.shift);
        assert_eq!(jump.context, HotkeyContext::PlayerWindow);
        assert_eq!(jump.action.detailed_action(), "win.jump-to-current-track");
    }

    #[test]
    fn added_local_actions_are_serializable_and_only_allow_real_scopes() {
        let mut binding = defaults()[0];
        binding.action = HotkeyAction::SortCustom;
        binding.context = HotkeyContext::CurrentPlaylist;
        assert_eq!(decode(&encode(&[binding]).unwrap()).unwrap(), vec![binding]);
        assert_eq!(binding.action.detailed_action(), "win.sort-playlist-custom");
        binding.context = HotkeyContext::NowPlaying;
        assert!(validate(&[binding]).unwrap_err().contains("does not apply"));

        binding.action = HotkeyAction::TrackProperties;
        binding.context = HotkeyContext::SelectedTracks;
        assert!(validate(&[binding]).is_ok());
        binding.action = HotkeyAction::OpenFiles;
        assert!(validate(&[binding]).is_err());
        binding.context = HotkeyContext::PlayerWindow;
        assert!(validate(&[binding]).is_ok());
        assert_eq!(binding.action.detailed_action(), "win.open-media");

        let unique: BTreeSet<_> = HotkeyAction::ALL
            .iter()
            .map(|action| action.detailed_action())
            .collect();
        assert_eq!(unique.len(), HotkeyAction::ALL.len());
    }

    #[test]
    fn local_shortcut_codec_keeps_empty_defaults_and_rejects_conflicts() {
        assert_eq!(decode(&encode(&defaults()).unwrap()).unwrap(), defaults());
        assert!(decode(&encode(&[]).unwrap()).unwrap().is_empty());
        let mut duplicate = defaults();
        let mut binding = duplicate[0];
        binding.context = HotkeyContext::Playlist;
        duplicate.push(binding);
        assert!(validate(&duplicate)
            .unwrap_err()
            .contains("already assigned"));
        for reserved in ['a', 'c', 'f', 'p', 'v', 'x', 'z'] {
            binding.combination.key = HotkeyKey::Letter(reserved);
            assert!(validate(&[binding]).unwrap_err().contains("reserved"));
        }
        binding.combination = KeyCombination {
            key: HotkeyKey::Letter('a'),
            ctrl: false,
            alt: false,
            shift: false,
        };
        assert!(validate(&[binding]).is_err());
        assert!(decode(&serde_json::json!({"action":"run something"})).is_err());
        assert!(validate(&vec![binding; MAX_BINDINGS + 1]).is_err());
    }
}
