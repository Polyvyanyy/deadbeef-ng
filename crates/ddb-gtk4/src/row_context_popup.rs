//! Pointer-anchored placement for the track context popup.
use gtk::{gdk, glib, prelude::*};
use std::cell::RefCell;

const CONTENT_INSET: i32 = 8;
const EDGE: i32 = 6;
const CLASS: &str = "ddb-track-context";
const CSS: &str = "
popover.ddb-track-context > contents { padding: 4px; }
popover.ddb-track-context button {
    min-height: 24px;
    padding: 3px 9px;
    margin: 0;
}
";

thread_local! {
    static STYLED_DISPLAY: RefCell<Option<glib::WeakRef<gdk::Display>>> = const { RefCell::new(None) };
}

fn style(display: &gdk::Display) {
    STYLED_DISPLAY.with(|styled| {
        if styled
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade)
            .as_ref()
            == Some(display)
        {
            return;
        }
        let provider = gtk::CssProvider::new();
        provider.load_from_data(CSS);
        gtk::style_context_add_provider_for_display(
            display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        styled.replace(Some(display.downgrade()));
    });
}

// Positions are logical widget coordinates. A short window may scroll the
// contents instead of letting the last action fall outside the toplevel.
fn popup_anchor(left: i32, row_top: i32, window: (i32, i32), menu: (i32, i32)) -> (i32, i32) {
    let x = left.max(EDGE).min((window.0 - menu.0 - EDGE).max(EDGE));
    let top = row_top.max(EDGE).min((window.1 - menu.1 - EDGE).max(EDGE));
    (x, top + menu.1 / 2)
}

pub(super) fn is_open(list: &gtk::ListView) -> bool {
    let mut child = list.first_child();
    while let Some(widget) = child {
        if widget.is::<gtk::Popover>() && widget.has_css_class(CLASS) {
            return true;
        }
        child = widget.next_sibling();
    }
    false
}

pub(super) fn place(
    popup: &gtk::Popover,
    menu: &gtk::Box,
    cells: &gtk::Box,
    list: &gtk::ListView,
    click_x: f64,
    click_y: f64,
) {
    popup.set_has_arrow(false);
    // With no arrow and PositionType::Right, GTK centers the popover vertically
    // on pointing_to.y and starts its left edge at pointing_to.x + 1, so we
    // can place the top-left corner directly at the right-click coordinates.
    popup.set_position(gtk::PositionType::Right);
    popup.add_css_class(CLASS);
    popup.add_css_class("menu");
    popup.add_css_class("ddb-context-menu");
    style(&list.display());
    // Parenting to selected cells makes both this popup and its submenus
    // inherit the row's selection foreground on a popover background.
    // Parent to the list instead and translate the same visual anchor below.
    popup.set_parent(list);

    let mut child = menu.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Some(button) = widget.downcast_ref::<gtk::Button>() {
            button.add_css_class("ddb-menu-item");
            button.set_focus_on_click(false);
            if let Some(label) = button.child().and_downcast::<gtk::Label>() {
                label.set_xalign(0.0);
            }
        }
    }

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_focusable(false);
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_width(true);
    scroll.set_propagate_natural_height(true);
    scroll.set_child(Some(menu));
    popup.set_child(Some(&scroll));

    let geometry = cells
        .root()
        .and_downcast::<gtk::Window>()
        .and_then(|window| {
            let row = cells.compute_bounds(&window)?;
            let list_bounds = list.compute_bounds(&window)?;
            let pointer_x = row.x() + click_x as f32;
            let pointer_y = row.y() + click_y as f32;
            Some((window, list_bounds, pointer_x, pointer_y))
        });
    let (x, y) = match geometry {
        Some((window, list_bounds, pointer_x, pointer_y)) => {
            let size = (window.width(), window.height());
            let max_width = (size.0 - 2 * EDGE - CONTENT_INSET).max(1);
            let max_height = (size.1 - 2 * EDGE - CONTENT_INSET).max(1);
            scroll.set_max_content_width(max_width);
            scroll.set_max_content_height(max_height);
            let width = menu
                .measure(gtk::Orientation::Horizontal, -1)
                .1
                .min(max_width);
            let height = menu
                .measure(gtk::Orientation::Vertical, width)
                .1
                .min(max_height);
            let panel = (width + CONTENT_INSET, height + CONTENT_INSET);
            let (x, y) = popup_anchor(
                pointer_x.round() as i32,
                pointer_y.round() as i32,
                size,
                panel,
            );
            // GTK's popup reference rectangle uses coordinates of its parent.
            (
                x - list_bounds.x().round() as i32 - 1,
                y - list_bounds.y().round() as i32,
            )
        }
        None => cells.compute_bounds(list).map_or(
            (click_x.round() as i32, click_y.round() as i32),
            |row| {
                (
                    (row.x() + click_x as f32).round() as i32,
                    (row.y() + click_y as f32).round() as i32,
                )
            },
        ),
    };
    popup.set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, 1)));
}

#[cfg(test)]
mod tests {
    use super::popup_anchor;

    #[test]
    fn anchors_to_the_list_edge_and_prevents_bottom_clip() {
        assert_eq!(popup_anchor(12, 120, (1142, 560), (270, 280)), (12, 260));
        assert_eq!(popup_anchor(12, 524, (1142, 560), (270, 280)), (12, 414));
    }

    #[test]
    fn keeps_the_popup_visible_in_a_narrow_or_high_density_window() {
        assert_eq!(popup_anchor(440, 160, (571, 280), (260, 190)), (305, 179));
        assert_eq!(popup_anchor(0, 180, (571, 280), (559, 268)), (6, 140));
    }
}
