//! Native playlist clipboard. No text/path fallback or media I/O.
use crate::{
    chrome,
    files::{ask, FileControl, FileReply, FileRequest},
};
use ddb_core::{
    playlist_export::{ExportFormat, ExportScope, ExportTarget, OmissionPolicy, PlaylistExport},
    playlist_paste::{PastePosition, PasteTarget, CLIPBOARD_MAX_BYTES, NATIVE_PLAYLIST_MIME},
    Snapshot, TabSnapshot,
};
use ddb_plugin_api::EntryId;
use gtk::{gdk, gio, glib, prelude::*};
use std::{
    cell::Cell,
    future::{poll_fn, Future},
    rc::Rc,
    sync::Arc,
    task::Poll,
    time::Duration,
};

const CHUNK: usize = 64 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Scope {
    pub tab: TabSnapshot,
    pub selected: Option<EntryId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Action {
    Copy,
    PasteBefore,
    PasteEnd,
}

fn export(scope: Scope) -> Result<Vec<u8>, String> {
    let id = scope.tab.id;
    // This selection comes from the visible GTK list instance. It is not an
    // instruction to mutate the live player's selection or playlist.
    let snapshot = Snapshot {
        active: Some(id),
        tabs: Arc::from([TabSnapshot {
            selected: Arc::from(scope.selected.into_iter().collect::<Vec<_>>()),
            ..scope.tab
        }]),
        ..Default::default()
    };
    let clipboard = PlaylistExport::capture(&snapshot, Some(id), ExportScope::Selected)
        .and_then(|capture| {
            capture.encode(
                ExportFormat::Json,
                ExportTarget::Clipboard,
                OmissionPolicy::Refuse,
            )
        })
        .map_err(|error| error.to_string())?;
    if clipboard.bytes.len() > CLIPBOARD_MAX_BYTES {
        return Err("The selected playlist data is too large for the clipboard.".into());
    }
    Ok(clipboard.bytes)
}

async fn read_native(clipboard: &gdk::Clipboard, timeout: Duration) -> Result<Arc<[u8]>, String> {
    let mut read = std::pin::pin!(async {
        let (stream, mime) = clipboard
            .read_future(&[NATIVE_PLAYLIST_MIME], glib::Priority::DEFAULT)
            .await
            .map_err(|_| "The clipboard does not offer native DeaDBeeF playlist tracks.")?;
        if mime.as_str() != NATIVE_PLAYLIST_MIME {
            return Err("The clipboard did not return native DeaDBeeF playlist tracks.");
        }
        let mut bytes = Vec::new();
        loop {
            // At the cap, read one byte to disambiguate EOF from an oversized
            // transfer. No more than the fixed cap is retained.
            let ask_for = CHUNK.min(CLIPBOARD_MAX_BYTES - bytes.len() + 1);
            let chunk = stream
                .read_bytes_future(ask_for, glib::Priority::DEFAULT)
                .await
                .map_err(|_| "Could not read the playlist data from the clipboard.")?;
            if chunk.is_empty() {
                return if bytes.is_empty() {
                    Err("The native playlist clipboard data is empty.")
                } else {
                    Ok(Arc::from(bytes))
                };
            }
            if chunk.len() > CLIPBOARD_MAX_BYTES - bytes.len() {
                return Err("The native playlist clipboard data exceeds 4 MiB.");
            }
            bytes.extend_from_slice(&chunk);
        }
    });
    let mut deadline = glib::timeout_future(timeout);
    let result = poll_fn(|context| match read.as_mut().poll(context) {
        Poll::Ready(result) => Poll::Ready(result),
        Poll::Pending if deadline.as_mut().poll(context).is_ready() => {
            Poll::Ready(Err("The clipboard did not respond in time."))
        }
        Poll::Pending => Poll::Pending,
    })
    .await;
    // Dropping a pending GIO future also cancels the underlying read.
    result.map_err(str::to_owned)
}

pub(crate) struct Actions {
    owner: glib::WeakRef<gtk::ApplicationWindow>,
    notice: glib::WeakRef<gtk::Label>,
    service: Arc<dyn FileControl>,
    busy: Cell<bool>,
}

impl Actions {
    pub(crate) fn new(
        window: &gtk::ApplicationWindow,
        notice: &gtk::Label,
        service: Arc<dyn FileControl>,
    ) -> Rc<Self> {
        Rc::new(Self {
            owner: window.downgrade(),
            notice: notice.downgrade(),
            service,
            busy: Cell::new(false),
        })
    }

    fn notify(&self, message: &str) {
        if let Some(notice) = self.notice.upgrade() {
            notice.set_label(message);
        }
    }

    pub(crate) fn activate(self: &Rc<Self>, action: Action, scope: Option<Scope>) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let Some(scope) = scope else {
            self.notify("Show the active playlist and wait for its rows to load.");
            return;
        };
        if action != Action::PasteEnd && scope.selected.is_none() {
            self.notify(match action {
                Action::Copy => "Select one playlist track to copy.",
                Action::PasteBefore => {
                    "Select a track to paste before, or choose Paste Tracks at End."
                }
                Action::PasteEnd => unreachable!(),
            });
            return;
        }
        if self.busy.replace(true) {
            self.notify("Wait for the current playlist clipboard operation.");
            return;
        }
        let clipboard = gtk::prelude::WidgetExt::display(&owner).clipboard();
        let action_set = self.clone();
        let session = owner.downgrade();
        drop(owner);
        glib::MainContext::default().spawn_local(async move {
            let result = perform(
                action,
                scope,
                &clipboard,
                &session,
                action_set.service.clone(),
            )
            .await;
            action_set.busy.set(false);
            if let Some(message) = result.transpose() {
                match message {
                    Ok(message) => action_set.notify(&message),
                    Err(reason) => action_set.notify(&reason),
                }
            }
        });
    }

    pub(crate) fn install(
        self: &Rc<Self>,
        window: &gtk::ApplicationWindow,
        captured: impl Fn() -> Option<Scope> + 'static,
    ) {
        let captured = Rc::new(captured);
        for (name, action) in [
            ("playlist-copy", Action::Copy),
            ("playlist-paste-before", Action::PasteBefore),
            ("playlist-paste-end", Action::PasteEnd),
        ] {
            let actions = self.clone();
            let captured = captured.clone();
            chrome::action(window, name, move || actions.activate(action, captured()));
        }
    }
}

async fn perform(
    action: Action,
    scope: Scope,
    clipboard: &gdk::Clipboard,
    window: &glib::WeakRef<gtk::ApplicationWindow>,
    service: Arc<dyn FileControl>,
) -> Result<Option<String>, String> {
    if action == Action::Copy {
        let bytes = gio::spawn_blocking(move || export(scope))
            .await
            .map_err(|_| "Could not prepare the selected track for the clipboard.")??;
        if window.upgrade().is_none_or(|window| !window.is_visible()) {
            return Ok(None);
        }
        let provider =
            gdk::ContentProvider::for_bytes(NATIVE_PLAYLIST_MIME, &glib::Bytes::from_owned(bytes));
        clipboard
            .set_content(Some(&provider))
            .map_err(|_| "Could not place the selected track on the clipboard.")?;
        return Ok(Some("Copied one track as native playlist data.".to_owned()));
    }
    let position = match action {
        Action::PasteBefore => {
            PastePosition::Before(scope.selected.ok_or("Select a track to paste before.")?)
        }
        Action::PasteEnd => PastePosition::End,
        Action::Copy => unreachable!(),
    };
    let target = PasteTarget::capture(&scope.tab, position).map_err(|error| error.to_string())?;
    let bytes = read_native(clipboard, READ_TIMEOUT).await?;
    if window.upgrade().is_none_or(|window| !window.is_visible()) {
        return Ok(None);
    }
    match ask(
        service,
        FileRequest::ClipboardPaste {
            target,
            mime: NATIVE_PLAYLIST_MIME.to_owned(),
            bytes,
        },
    )
    .await?
    {
        FileReply::ClipboardPasted { rows: 1 } => Ok(Some("Pasted one playlist track.".into())),
        FileReply::ClipboardPasted { rows } if rows > 1 => {
            Ok(Some(format!("Pasted {rows} playlist tracks.")))
        }
        _ => Err("The player did not confirm the playlist paste.".into()),
    }
}

fn shortcut(key: gdk::Key, state: gdk::ModifierType) -> Option<Action> {
    let mods = state & gtk::accelerator_get_default_mod_mask();
    let control = gdk::ModifierType::CONTROL_MASK;
    let shifted = control | gdk::ModifierType::SHIFT_MASK;
    match (key.to_lower(), mods) {
        (gdk::Key::c, mods) if mods == control => Some(Action::Copy),
        (gdk::Key::v, mods) if mods == control => Some(Action::PasteBefore),
        (gdk::Key::v, mods) if mods == shifted => Some(Action::PasteEnd),
        _ => None,
    }
}

/// Clipboard keys exist only on this list and its descendants, never the
/// window action map or the sibling search entry.
pub(crate) fn install_shortcuts(list: &gtk::ListView, handler: impl Fn(Action) + 'static) {
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    controller.connect_key_pressed(move |_, key, _, modifiers| {
        if let Some(action) = shortcut(key, modifiers) {
            handler(action);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    list.add_controller(controller);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{
        playlist_paste::PastePreview, smart_playlist::Definition, Command, Control, Player,
    };
    use ddb_plugin_api::{CueRef, Track, TrackKey, TrackRange};
    use std::collections::BTreeMap;

    fn cue(number: u32) -> Track {
        let start = if number == 1 { 0 } else { 24_000 };
        Track {
            key: TrackKey {
                uri: "/synthetic/shared.wav".into(),
                stream: None,
                range: TrackRange::new(start, Some(start + 24_000)).unwrap(),
            },
            sample_rate: Some(48_000),
            tags: BTreeMap::from([
                ("title".into(), vec![format!("Track {number}")]),
                ("artist".into(), vec!["Alma".into(), "Ruth".into()]),
            ]),
            cue: Some(CueRef {
                sheet_uri: "/synthetic/shared.cue".into(),
                number,
                embedded: false,
            }),
        }
    }

    fn setup() -> (Arc<Player>, Scope) {
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: vec![cue(1), cue(2)],
            })
            .unwrap();
        let tab_data = player.snapshot().tabs[0].clone();
        player
            .apply(Command::Select {
                tab,
                entries: vec![tab_data.entries[0].id],
            })
            .unwrap();
        let selected = Some(tab_data.entries[1].id);
        let tab = player.snapshot().tabs[0].clone();
        (player, Scope { tab, selected })
    }

    struct Service(Arc<Player>);

    impl FileControl for Service {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            let FileRequest::ClipboardPaste {
                target,
                mime,
                bytes,
            } = request
            else {
                return Err("Unexpected request".into());
            };
            let preview = PastePreview::parse(&mime, &bytes).map_err(|error| error.to_string())?;
            self.0
                .paste_playlist(&target, &preview)
                .map(|ids| FileReply::ClipboardPasted { rows: ids.len() })
                .map_err(|error| error.to_string())
        }
    }

    #[test]
    fn native_copy_uses_displayed_cue_occurrence_instead_of_core_selection() {
        let (_player, scope) = setup();
        assert_ne!(scope.selected, scope.tab.selected.first().copied());
        let bytes = export(scope).unwrap();
        assert_eq!(
            PastePreview::parse(NATIVE_PLAYLIST_MIME, &bytes)
                .unwrap()
                .tracks(),
            [cue(2)]
        );
    }

    #[test]
    fn actual_native_clipboard_preserves_exact_rows_undo_queue_and_refusals() {
        if std::env::var("DDB_TEST_PLAYLIST_CLIPBOARD_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_rs.playlist_clipboard_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let owner = gtk::ApplicationWindow::new(&app);
        owner.present();
        let weak = owner.downgrade();
        let clipboard = gtk::prelude::WidgetExt::display(&owner).clipboard();
        let control = gdk::ModifierType::CONTROL_MASK;
        assert_eq!(shortcut(gdk::Key::C, control), Some(Action::Copy));
        assert_eq!(shortcut(gdk::Key::v, control), Some(Action::PasteBefore));
        assert_eq!(
            shortcut(gdk::Key::V, control | gdk::ModifierType::SHIFT_MASK),
            Some(Action::PasteEnd)
        );
        assert_eq!(
            shortcut(gdk::Key::v, control | gdk::ModifierType::ALT_MASK),
            None
        );

        let (player, visible) = setup();
        let service: Arc<dyn FileControl> = Arc::new(Service(player.clone()));
        let originals = visible.tab.entries.clone();
        let anchor = originals[0].id;
        player.enqueue(&[originals[1].id]).unwrap();
        let context = glib::MainContext::default();
        context.block_on(async {
            clipboard.set_text("Private test sentinel");
            let failed = Scope {
                tab: visible.tab.clone(),
                selected: None,
            };
            assert!(
                perform(Action::Copy, failed, &clipboard, &weak, service.clone())
                    .await
                    .is_err()
            );
            assert_eq!(
                clipboard.read_text_future().await.unwrap().as_deref(),
                Some("Private test sentinel")
            );
            let denied = Scope {
                tab: visible.tab.clone(),
                selected: Some(anchor),
            };
            assert!(perform(
                Action::PasteBefore,
                denied,
                &clipboard,
                &weak,
                service.clone()
            )
            .await
            .unwrap_err()
            .contains("does not offer native"));
            assert_eq!(player.snapshot().tabs[0].entries.as_ref(), &*originals);

            assert_eq!(
                perform(Action::Copy, visible, &clipboard, &weak, service.clone())
                    .await
                    .unwrap()
                    .as_deref(),
                Some("Copied one track as native playlist data.")
            );
            assert!(clipboard.formats().contain_mime_type(NATIVE_PLAYLIST_MIME));
            assert!(!clipboard.formats().contain_mime_type("text/plain"));
            let scope = || Scope {
                tab: player.snapshot().tabs[0].clone(),
                selected: Some(anchor),
            };
            let stale = scope();
            assert_eq!(
                perform(
                    Action::PasteBefore,
                    scope(),
                    &clipboard,
                    &weak,
                    service.clone()
                )
                .await
                .unwrap()
                .as_deref(),
                Some("Pasted one playlist track.")
            );
            let after = player.snapshot();
            let rows = &after.tabs[0].entries;
            assert_eq!(rows.len(), 3);
            assert_eq!(*rows[0].track, cue(2));
            assert_ne!(rows[0].id, originals[1].id);
            assert_eq!(rows[1..], *originals);
            assert_eq!(after.queue.as_ref(), &[originals[1].id]);

            assert!(perform(
                Action::PasteBefore,
                stale,
                &clipboard,
                &weak,
                service.clone()
            )
            .await
            .unwrap_err()
            .contains("destination changed"));
            assert_eq!(player.snapshot().tabs[0].entries.as_ref(), &**rows);
            player.apply(Command::Undo).unwrap();
            let undone = player.snapshot();
            assert_eq!(undone.tabs[0].entries.as_ref(), &*originals);
            assert_eq!(undone.queue.as_ref(), &[originals[1].id]);

            let smart = player
                .create_smart_tab(Definition::new("Smart witness", r#"genre HAS "Jazz""#).unwrap())
                .unwrap();
            let snapshot = player.snapshot();
            let computed = snapshot.tabs.iter().find(|tab| tab.id == smart).unwrap();
            let denied = Scope {
                tab: computed.clone(),
                selected: None,
            };
            let why = perform(Action::PasteEnd, denied, &clipboard, &weak, service)
                .await
                .unwrap_err();
            assert!(why.to_lowercase().contains("smart"), "{why}");
            assert!(player
                .snapshot()
                .tabs
                .iter()
                .find(|tab| tab.id == smart)
                .unwrap()
                .entries
                .is_empty());

            let over = gdk::ContentProvider::for_bytes(
                NATIVE_PLAYLIST_MIME,
                &glib::Bytes::from_owned(vec![b' '; CLIPBOARD_MAX_BYTES + 1]),
            );
            clipboard.set_content(Some(&over)).unwrap();
            assert!(read_native(&clipboard, READ_TIMEOUT)
                .await
                .unwrap_err()
                .contains("exceeds 4 MiB"));
        });
        owner.close();
    }
}
