use crate::{files::*, release_ui};
use std::sync::Arc;

pub(crate) async fn ask(
    service: Arc<dyn FileControl>,
    request: BatchThreeRequest,
) -> Result<BatchThreeReply, String> {
    match release_ui::request(service, ReleaseRequest::BatchThree(request)).await? {
        ReleaseReply::BatchThree(reply) => Ok(reply),
        _ => Err("The file service did not return the requested result.".into()),
    }
}

pub(crate) fn install_recent(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    notice: &gtk::Label,
) -> gtk::gio::Menu {
    use gtk::{gio, glib, prelude::*};
    use std::{
        cell::{Cell, RefCell},
        path::PathBuf,
        rc::Rc,
    };
    let menu = gio::Menu::new();
    let paths = Rc::new(RefCell::new(Vec::<PathBuf>::new()));
    let generation = Rc::new(Cell::new(0_u64));
    let refresh = Rc::new({
        let (menu, service, paths) = (menu.clone(), service.clone(), paths.clone());
        move || {
            let next = generation.get().wrapping_add(1);
            generation.set(next);
            let (menu, service, paths, generation) = (
                menu.clone(),
                service.clone(),
                paths.clone(),
                generation.clone(),
            );
            glib::spawn_future_local(async move {
                let reply = ask(service, BatchThreeRequest::RecentPlaylists).await;
                if generation.get() != next {
                    return;
                }
                menu.remove_all();
                match reply {
                    Ok(BatchThreeReply::RecentPlaylists(list)) => {
                        for (index, path) in list.iter().enumerate() {
                            let caption = path.display().to_string();
                            let item = gio::MenuItem::new(Some(&caption), None);
                            item.set_action_and_target_value(
                                Some("win.open-recent-playlist"),
                                Some(&(next, index as u32).to_variant()),
                            );
                            menu.append_item(&item);
                        }
                        if list.is_empty() {
                            menu.append(Some("No recent playlists"), None);
                        }
                        paths.replace(list);
                    }
                    _ => {
                        paths.borrow_mut().clear();
                        menu.append(Some("Recent playlists are unavailable"), None);
                    }
                }
            });
        }
    });
    let reload = refresh.clone();
    crate::chrome::action(window, "reload-recent-playlists", move || reload());
    let open = gio::SimpleAction::new(
        "open-recent-playlist",
        Some(glib::VariantTy::new("(tu)").expect("valid recent playlist target type")),
    );
    let notice = notice.downgrade();
    let expected = paths.clone();
    let epoch = {
        let menu = menu.clone();
        move |index: u32, generation: u64| {
            let index = i32::try_from(index).ok()?;
            if menu.n_items() <= index {
                return None;
            }
            let tuple = menu
                .item_attribute_value(index, "target", None)?
                .get::<(u64, u32)>()?;
            (tuple == (generation, index as u32)).then_some(index as usize)
        }
    };
    open.connect_activate(move |_, target| {
        let Some((generation, index)) = target.and_then(glib::Variant::get::<(u64, u32)>) else {
            return;
        };
        let Some(path) =
            epoch(index, generation).and_then(|index| expected.borrow().get(index).cloned())
        else {
            return;
        };
        let (service, notice, refresh) = (service.clone(), notice.clone(), refresh.clone());
        glib::spawn_future_local(async move {
            let reply = crate::files::ask(service, FileRequest::OpenPlaylist(path)).await;
            if let Some(notice) = notice.upgrade() {
                match reply {
                    Ok(FileReply::Done) => {
                        notice.set_text("");
                        refresh();
                    }
                    Err(error) => notice.set_text(&error),
                    _ => notice.set_text("Opening the recent playlist was not confirmed."),
                }
            }
        });
    });
    window.add_action(&open);
    let _ = gtk::prelude::WidgetExt::activate_action(window, "win.reload-recent-playlists", None);
    menu
}

pub(crate) async fn sacd_area(
    parent: gtk::Window,
    service: Arc<dyn FileControl>,
    target: Option<TrackActionTarget>,
) {
    use ddb_plugin_api::SacdAreaPreference::{self, Automatic, Multichannel, Stereo};
    use gtk::prelude::*;
    let saved = match ask(service.clone(), BatchThreeRequest::SacdAreaLoad).await {
        Ok(BatchThreeReply::SacdArea(area)) => area,
        Err(error) => {
            release_ui::report(&parent, "SACD Area", error).await;
            return;
        }
        _ => {
            release_ui::report(
                &parent,
                "SACD Area",
                "The current SACD area was not returned.".into(),
            )
            .await;
            return;
        }
    };
    let dialog = crate::modal::Modal::new(
        &parent,
        if target.is_some() {
            "SACD Area for This Track"
        } else {
            "SACD Area Preference"
        },
        420,
        190,
    );
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Apply", gtk::ResponseType::Apply);
    let area = dialog.content_area();
    area.set_margin_start(12);
    area.set_margin_end(12);
    area.set_margin_top(12);
    let choices: [SacdAreaPreference; 3] = [Automatic, Stereo, Multichannel];
    let selector = gtk::DropDown::from_strings(&["Automatic", "Stereo", "Multichannel"]);
    selector.set_selected(
        choices
            .iter()
            .position(|choice| *choice == saved)
            .unwrap_or(0) as u32,
    );
    area.append(&release_ui::selected_label(
        "SACD area (subject to availability on the disc)",
    ));
    area.append(&selector);
    let feedback = release_ui::selected_label("");
    area.append(&feedback);
    while dialog.run_future().await == gtk::ResponseType::Apply {
        let Some(choice) = choices.get(selector.selected() as usize).copied() else {
            continue;
        };
        let request = match target.clone() {
            Some(target) => BatchThreeRequest::SetTrackSacdArea {
                target,
                area: choice,
            },
            None => BatchThreeRequest::SacdAreaSave(choice),
        };
        match ask(service.clone(), request).await {
            Ok(BatchThreeReply::Done | BatchThreeReply::SacdArea(_)) => break,
            Err(error) => feedback.set_text(&error),
            _ => feedback.set_text("The service did not confirm the selected SACD area."),
        }
    }
    dialog.destroy();
}
