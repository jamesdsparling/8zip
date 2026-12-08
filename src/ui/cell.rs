//! `NameCell`, the widget that shows an entry in a cell of the list: its icon and name, or the text of another column.

use super::{entry::Entry, keys::is_hidden};
use gtk::{glib, prelude::*, subclass::prelude::*};

glib::wrapper! {
    /// An icon and a label. Drags start from it (`Pane::add_drag`).
    pub struct NameCell(ObjectSubclass<imp::NameCell>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

impl NameCell {
    /// With `icon`, the icon and name of an entry; without, secondary text.
    pub(super) fn new(icon: bool) -> Self {
        let cell: Self = glib::Object::builder().property("spacing", 6).build();
        let label =
            gtk::Label::builder().xalign(0.0).hexpand(!icon).ellipsize(gtk::pango::EllipsizeMode::Middle).build();
        if icon {
            // As in Nautilus (`on_label_query_tooltip`), a name cut short shows in full in a tooltip.
            label.set_has_tooltip(true);
            label.connect_query_tooltip(|label, _, _, _, tooltip| {
                let cut = label.layout().is_ellipsized();
                if cut {
                    tooltip.set_text(Some(&label.text()));
                }
                cut
            });
            let image = gtk::Image::new();
            cell.append(&image);
            let _ = cell.imp().image.set(image);
        } else {
            label.add_css_class("secondary");
        }
        cell.append(&label);
        let _ = cell.imp().label.set(label);
        cell
    }

    /// Shows `entry`, with `text` aligned at `xalign`.
    pub(super) fn bind(&self, entry: &Entry, text: &str, xalign: f32) {
        if let Some(image) = self.imp().image.get() {
            image.set_from_gicon(&entry.icon());
            // Dimmed by the style when hidden files are shown, as in Nautilus.
            if is_hidden(&entry.name()) {
                image.add_css_class("hidden-file");
            } else {
                image.remove_css_class("hidden-file");
            }
        }
        let label = self.imp().label.get().expect("set in new");
        label.set_xalign(xalign);
        label.set_label(text);
    }
}

mod imp {
    use gtk::{glib, subclass::prelude::*};
    use std::cell::OnceCell;

    #[derive(Default)]
    pub struct NameCell {
        pub image: OnceCell<gtk::Image>,
        pub label: OnceCell<gtk::Label>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for NameCell {
        const NAME: &'static str = "EightZipNameCell";
        type Type = super::NameCell;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for NameCell {}
    impl WidgetImpl for NameCell {}
    impl BoxImpl for NameCell {}
}
