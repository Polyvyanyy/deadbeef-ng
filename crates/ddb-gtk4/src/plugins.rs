//! Read-only inventory of compiled Rust modules, with links to real settings pages.
use crate::{
    files::{
        ask, FileControl, FileReply, FileRequest, PluginInfo, PluginInventory, PluginSettingsPage,
    },
    preferences::{heading, scroll_page},
};
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

#[derive(Default)]
pub(crate) struct SettingsLinks(Vec<(PluginSettingsPage, glib::WeakRef<gtk::Widget>)>);

impl SettingsLinks {
    pub(crate) fn append(
        &mut self,
        notebook: &gtk::Notebook,
        kind: PluginSettingsPage,
        body: &gtk::Box,
    ) {
        let scroller = scroll_page(body);
        let widget: &gtk::Widget = scroller.upcast_ref();
        self.0.push((kind, widget.downgrade()));
        notebook.append_page(&scroller, Some(&gtk::Label::new(Some(page_name(kind)))));
    }

    fn find(&self, kind: PluginSettingsPage) -> Option<gtk::Widget> {
        self.0
            .iter()
            .find(|(candidate, _)| *candidate == kind)
            .and_then(|(_, page)| page.upgrade())
    }
}

fn page_name(kind: PluginSettingsPage) -> &'static str {
    match kind {
        PluginSettingsPage::Sound => "Sound",
        PluginSettingsPage::Playback => "Playback",
        PluginSettingsPage::Dsp => "DSP",
        PluginSettingsPage::Interface => "GUI/Misc",
        PluginSettingsPage::Library => "Media Library",
        PluginSettingsPage::Network => "Network",
    }
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .build()
}

fn interior() -> gtk::Box {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_start(10);
    body.set_margin_end(10);
    body.set_margin_top(8);
    body.set_margin_bottom(8);
    body
}

fn license_text(inventory: &PluginInventory) -> String {
    let mut content = format!(
        "DeaDBeeF Rust project {}\nProject license: {}",
        inventory.version, inventory.license_expression
    );
    if !inventory.mit_license.is_empty() {
        content.push_str("\n\nMIT\n\n");
        content.push_str(&inventory.mit_license);
    }
    if !inventory.apache_license.is_empty() {
        content.push_str("\n\nApache License 2.0\n\n");
        content.push_str(&inventory.apache_license);
    }
    content
}

struct Page {
    notebook: glib::WeakRef<gtk::Notebook>,
    outer_page: glib::WeakRef<gtk::ScrolledWindow>,
    service: Arc<dyn FileControl>,
    links: SettingsLinks,
    modules: RefCell<Vec<PluginInfo>>,
    target: Cell<Option<PluginSettingsPage>>,
    loaded: Cell<bool>,
    loading: Cell<bool>,
    list: gtk::ListBox,
    workspace: gtk::Box,
    status: gtk::Label,
    retry: gtk::Button,
    spinner: gtk::Spinner,
    detail: gtk::Stack,
    version: gtk::Label,
    description: gtk::Label,
    connection: gtk::Label,
    selected_name: gtk::Label,
    configuration: gtk::StackPage,
    open_settings: gtk::Button,
    license: gtk::TextBuffer,
}

impl Page {
    fn load(self: &Rc<Self>) {
        if self.loaded.get() || self.loading.replace(true) {
            return;
        }
        self.retry.set_visible(false);
        self.spinner.set_spinning(true);
        self.status.set_label("Reading the module inventory…");
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service, FileRequest::PluginInventory).await;
            let Some(page) = weak.upgrade() else {
                return;
            };
            page.loading.set(false);
            page.spinner.set_spinning(false);
            match reply {
                Ok(FileReply::PluginInventory(data)) => page.populate(data),
                Ok(_) => page.error("No module inventory was returned."),
                Err(reason) => page.error(&reason),
            }
        });
    }

    fn error(&self, reason: &str) {
        self.status
            .set_label(&format!("Couldn't list modules: {reason}"));
        self.retry.set_visible(true);
    }

    fn populate(&self, inventory: PluginInventory) {
        self.loaded.set(true);
        self.version
            .set_label(&format!("DeaDBeeF Rust project {}", inventory.version));
        self.license.set_text(&license_text(&inventory));
        let count = inventory.modules.len();
        if count == 0 {
            self.status.set_label("No compiled modules were reported.");
            return;
        }
        self.status.set_label(&format!(
            "{count} compiled Rust {}. Listing a module does not check its runtime services.",
            if count == 1 { "module" } else { "modules" },
        ));
        self.modules.replace(inventory.modules);
        for module in &*self.modules.borrow() {
            let row = gtk::ListBoxRow::new();
            let text = interior();
            text.set_spacing(3);
            let name = gtk::Label::builder()
                .label(&module.name)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            name.add_css_class("heading");
            let subtitle = gtk::Label::builder()
                .label(&module.category)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            subtitle.add_css_class("dim-label");
            text.append(&name);
            text.append(&subtitle);
            row.set_tooltip_text(Some(&module.name));
            row.set_child(Some(&text));
            self.list.append(&row);
        }
        self.workspace.set_visible(true);
        self.list.select_row(self.list.row_at_index(0).as_ref());
    }

    fn select(&self, row: Option<&gtk::ListBoxRow>) {
        let modules = self.modules.borrow();
        let Some(module) = row.and_then(|row| modules.get(row.index() as usize)) else {
            return;
        };
        self.detail.set_visible_child_name("info");
        self.selected_name.set_label(&module.name);
        let startup = if module.startup_output {
            "\nSelected at startup; connection not verified."
        } else {
            ""
        };
        self.connection.set_label(&format!(
            "Module: {} · {}\nAvailability: compiled into this application.{startup}",
            module.id, module.category,
        ));
        self.description.set_label(&module.info);
        let config = module
            .settings
            .filter(|kind| self.links.find(*kind).is_some());
        self.target.set(config);
        self.configuration.set_visible(config.is_some());
        if let Some(kind) = config {
            self.open_settings
                .set_label(&format!("Open {} Settings", page_name(kind)));
        }
    }

    fn open_settings(&self) {
        let Some(notebook) = self.notebook.upgrade() else {
            return;
        };
        if let Some(page) = self.target.get().and_then(|kind| self.links.find(kind)) {
            if let Some(index) = notebook.page_num(&page) {
                notebook.set_current_page(Some(index));
            }
        }
    }
}

pub(crate) fn append_page(
    notebook: &gtk::Notebook,
    service: Arc<dyn FileControl>,
    links: SettingsLinks,
) {
    let content = interior();
    content.set_vexpand(true);
    let status = label("");
    status.set_hexpand(true);
    let retry = gtk::Button::with_label("Retry");
    retry.set_visible(false);
    let spinner = gtk::Spinner::new();
    let upper = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    upper.append(&spinner);
    upper.append(&status);
    upper.append(&retry);
    content.append(&upper);

    let workspace = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    workspace.set_visible(false);
    workspace.set_vexpand(true);
    content.append(&workspace);
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.add_css_class("boxed-list");
    list.update_property(&[gtk::accessible::Property::Label("Compiled modules")]);
    let index = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .width_request(185)
        .min_content_width(185)
        .min_content_height(110)
        .hexpand(false)
        .child(&list)
        .build();
    workspace.append(&index);

    {
        let idx_weak = index.downgrade();
        let last_width = std::cell::Cell::new(0);
        workspace.add_tick_callback(move |box_w, _| {
            let w = box_w.width();
            if w > 0 && (w - last_width.get()).abs() >= 4 {
                last_width.set(w);
                if let Some(idx) = idx_weak.upgrade() {
                    let target = (185 + ((w - 580).max(0) * 28 / 100)).clamp(185, 340);
                    if idx.width_request() != target {
                        idx.set_width_request(target);
                        idx.set_min_content_width(target);
                    }
                }
            }
            gtk::glib::ControlFlow::Continue
        });
    }

    let right = gtk::Box::new(gtk::Orientation::Vertical, 6);
    right.set_hexpand(true);
    workspace.append(&right);
    let selected_name = heading("");
    selected_name.set_wrap(true);
    selected_name.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    right.append(&selected_name);
    let detail = gtk::Stack::builder()
        .vexpand(true)
        .vhomogeneous(false)
        .hhomogeneous(false)
        .build();
    let switcher = gtk::StackSwitcher::builder().stack(&detail).build();
    switcher.set_halign(gtk::Align::Start);
    right.append(&switcher);
    right.append(&detail);

    let info = interior();
    let version = label("");
    version.add_css_class("dim-label");
    let connection = label("");
    let description = label("");
    info.append(&version);
    info.append(&connection);
    info.append(&description);
    detail.add_titled(&scroll_page(&info), Some("info"), "Info");

    let words = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(8)
        .right_margin(8)
        .build();
    words.update_property(&[gtk::accessible::Property::Label("Project license text")]);
    let license = words.buffer();
    let license_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .has_frame(true)
        .child(&words)
        .build();
    detail.add_titled(&license_scroll, Some("license"), "License");

    let config = interior();
    config.append(&label("Open the existing preferences for this module."));
    let open_settings = gtk::Button::with_label("Open Settings");
    open_settings.add_css_class("ddb-pill-btn");
    open_settings.set_halign(gtk::Align::Start);
    config.append(&open_settings);
    let configuration = detail.add_titled(&config, Some("configuration"), "Configuration");
    configuration.set_visible(false);

    let outer_page = scroll_page(&content);
    notebook.append_page(&outer_page, Some(&gtk::Label::new(Some("Plugins"))));
    let page = Rc::new(Page {
        notebook: notebook.downgrade(),
        outer_page: outer_page.downgrade(),
        service,
        links,
        modules: RefCell::default(),
        target: Cell::new(None),
        loaded: Cell::new(false),
        loading: Cell::new(false),
        list,
        workspace,
        status,
        retry,
        spinner,
        detail,
        version,
        description,
        connection,
        selected_name,
        configuration,
        open_settings,
        license,
    });
    let weak = Rc::downgrade(&page);
    page.list.connect_row_selected(move |_, row| {
        if let Some(page) = weak.upgrade() {
            page.select(row);
        }
    });
    let weak = Rc::downgrade(&page);
    page.open_settings.connect_clicked(move |_| {
        if let Some(page) = weak.upgrade() {
            page.open_settings();
        }
    });
    let weak = Rc::downgrade(&page);
    page.retry.connect_clicked(move |_| {
        if let Some(page) = weak.upgrade() {
            page.load();
        }
    });
    notebook.connect_switch_page(move |_, visible, _| {
        if page
            .outer_page
            .upgrade()
            .as_ref()
            .map(gtk::ScrolledWindow::upcast_ref)
            == Some(visible)
        {
            page.load();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };

    fn fixture() -> PluginInventory {
        PluginInventory {
            modules: vec![
                PluginInfo {
                    id: "ddb-output-null".into(),
                    name: "Test Null output".into(),
                    category: "Output".into(),
                    info: "An isolated software output.".into(),
                    settings: Some(PluginSettingsPage::Sound),
                    startup_output: true,
                },
                PluginInfo {
                    id: "ddb-tags".into(),
                    name: "Tags".into(),
                    category: "Metadata".into(),
                    info: "Reads local tags.".into(),
                    settings: None,
                    startup_output: false,
                },
                PluginInfo {
                    id: "ddb-medialib".into(),
                    name: "Media library".into(),
                    category: "Library".into(),
                    info: "Fixture used to check links absent from this window.".into(),
                    settings: Some(PluginSettingsPage::Library),
                    startup_output: false,
                },
            ],
            version: "0.1.0-test".into(),
            license_expression: "MIT OR Apache-2.0".into(),
            mit_license: "Synthetic MIT license text".into(),
            apache_license: "Synthetic Apache license text".into(),
        }
    }

    #[derive(Default)]
    struct Service(AtomicUsize);

    impl FileControl for Service {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            assert!(matches!(request, FileRequest::PluginInventory));
            if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                Err("synthetic service unavailable".into())
            } else {
                Ok(FileReply::PluginInventory(fixture()))
            }
        }
    }

    fn widgets<T: IsA<gtk::Widget> + glib::object::Cast>(root: &gtk::Widget) -> Vec<T> {
        let mut list = root
            .clone()
            .downcast::<T>()
            .ok()
            .into_iter()
            .collect::<Vec<_>>();
        let mut child = root.first_child();
        while let Some(widget) = child.take() {
            child = widget.next_sibling();
            list.extend(widgets::<T>(&widget));
        }
        list
    }

    fn drive(mut ready: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(6);
        while !ready() {
            while context.pending() {
                context.iteration(false);
            }
            assert!(Instant::now() < deadline, "plugin inventory did not update");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn both_project_licenses_are_displayed_without_synthesizing_their_text() {
        let inventory = fixture();
        let notice = license_text(&inventory);
        assert!(notice.contains(&inventory.license_expression));
        assert!(notice.contains(&inventory.mit_license));
        assert!(notice.contains(&inventory.apache_license));
    }

    #[test]
    fn gtk_plugins_lists_compiled_modules_retries_and_opens_only_actual_settings() {
        if std::env::var("DDB_TEST_PLUGINS_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let service = Arc::new(Service::default());
        let notebook = gtk::Notebook::new();
        let mut links = SettingsLinks::default();
        let ds = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let sound = gtk::Box::new(gtk::Orientation::Vertical, 0);
        links.append(&notebook, PluginSettingsPage::Dsp, &ds);
        links.append(&notebook, PluginSettingsPage::Sound, &sound);
        super::append_page(&notebook, service.clone(), links);
        let window = gtk::Window::builder()
            .child(&notebook)
            .default_width(690)
            .default_height(480)
            .build();
        window.present();
        let plugins = notebook.nth_page(Some(2)).unwrap();
        assert_eq!(
            notebook.tab_label_text(&plugins).as_deref(),
            Some("Plugins")
        );
        assert_eq!(service.0.load(Ordering::Relaxed), 0);
        let button = |name: &str| {
            widgets::<gtk::Button>(&plugins)
                .into_iter()
                .find(|button| button.label().as_deref() == Some(name))
                .unwrap()
        };
        let contains = |snippet: &str| {
            widgets::<gtk::Label>(&plugins)
                .iter()
                .any(|label| label.text().contains(snippet))
        };
        notebook.set_current_page(Some(2));
        let retry = button("Retry");
        drive(|| retry.is_visible());
        assert!(contains("synthetic service unavailable"));
        retry.emit_clicked();
        let list = widgets::<gtk::ListBox>(&plugins).pop().unwrap();
        drive(|| list.row_at_index(2).is_some());
        assert!(contains("3 compiled Rust modules"));
        assert!(contains("Selected at startup; connection not verified."));
        assert!(contains("An isolated software output."));
        let detail = widgets::<gtk::Stack>(&plugins).pop().unwrap();
        let config = detail.child_by_name("configuration").unwrap();
        assert!(detail.page(&config).is_visible());

        detail.set_visible_child_name("license");
        let license = widgets::<gtk::TextView>(&plugins).pop().unwrap();
        assert!(!license.is_editable());
        let doc = license.buffer();
        let (start, end) = doc.bounds();
        assert_eq!(doc.text(&start, &end, false), license_text(&fixture()));

        detail.set_visible_child_name("configuration");
        button("Open Sound Settings").emit_clicked();
        assert_eq!(notebook.current_page(), Some(1));
        notebook.set_current_page(Some(2));
        assert_eq!(service.0.load(Ordering::Relaxed), 2);
        list.select_row(list.row_at_index(1).as_ref());
        assert_eq!(detail.visible_child_name().as_deref(), Some("info"));
        assert!(contains("Reads local tags."));
        assert!(!detail.page(&config).is_visible());
        list.select_row(list.row_at_index(2).as_ref());
        assert!(
            !detail.page(&config).is_visible(),
            "unmounted page has no link"
        );

        window.close();
    }
}
