//! Editing the preview never changes the notification permission.
use crate::preferences::{note, row};
use ddb_desktop::notification_format::Templates;
use gtk::prelude::*;

pub(crate) struct Fields {
    title: gtk::Entry,
    body: gtk::Entry,
    section: gtk::Expander,
}

impl Fields {
    pub(crate) fn add(page: &gtk::Box, values: &Templates) -> Self {
        let section = gtk::Expander::new(Some("Notification text"));
        let grid = gtk::Grid::builder()
            .column_spacing(12)
            .row_spacing(8)
            .margin_top(8)
            .margin_start(18)
            .build();
        let entry = |index, label: &str, text: &str, hint: &str| {
            let field = gtk::Entry::builder()
                .text(text)
                .placeholder_text(hint)
                .build();
            row(&grid, index, label, &field);
            field
        };
        let title = entry(0, "Title", &values.title, "%title%");
        let body = entry(1, "Body", &values.body, "%artist% · %album%");
        let preview = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .lines(4)
            .max_width_chars(48)
            .xalign(0.0)
            .build();
        row(&grid, 2, "Example", &preview);
        let help = note("Use track tags and Title Formatting. $crlf() starts a new line in the body. Blank fields use defaults. Save and restart to apply. The example stays in this window.");
        grid.attach(&help, 0, 3, 2, 1);
        section.set_child(Some(&grid));
        page.append(&section);
        let fields = Self {
            title,
            body,
            section,
        };
        let weak_title = fields.title.downgrade();
        let weak_body = fields.body.downgrade();
        let refresh = move |_: &gtk::Entry| {
            if let (Some(title), Some(body)) = (weak_title.upgrade(), weak_body.upgrade()) {
                let draft = Templates {
                    title: title.text().into(),
                    body: body.text().into(),
                };
                match draft.preview() {
                    Ok(sample) => {
                        preview.remove_css_class("error");
                        preview.set_label(&format!("{}\n{}", sample.title, sample.body));
                    }
                    Err(message) => {
                        preview.add_css_class("error");
                        preview.set_label(&message);
                    }
                }
            }
        };
        refresh(&fields.title);
        fields.title.connect_changed(refresh.clone());
        fields.body.connect_changed(refresh);
        fields
    }

    pub(crate) fn values(&self) -> Templates {
        Templates {
            title: self.title.text().into(),
            body: self.body.text().into(),
        }
    }

    pub(crate) fn reveal(&self) {
        self.section.set_expanded(true);
    }
}
