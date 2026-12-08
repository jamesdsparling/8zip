//! The context menus of the list (context.ui), placed as in Nautilus (`nautilus-files-view.c`, `nautilus-list-base.c`):
//! right-clicking an item shows the selection menu, after selecting the item unless it is selected already; right-clicking
//! blank space shows the background menu, with nothing selected. The Menu key and Shift+F10 show the one that fits the
//! selection (see `keys::KEYS`), at the focused row.

use super::{list::item_of, pane::Pane};
use adw::prelude::*;
use eightzip::lazyfs::Kind;
use gtk::{gdk, gio, glib, graphene};
use std::rc::Rc;

/// The menus of context.ui, and the names of their popovers among the children of the list.
const SELECTION_MENU: &str = "selection-menu";
const BACKGROUND_MENU: &str = "background-menu";

/// A popover of `menu` from context.ui, in `view`.
fn popover(builder: &gtk::Builder, menu: &str, view: &gtk::ColumnView) {
    let model: gio::MenuModel = builder.object(menu).expect("context.ui has the menus");
    let popover = gtk::PopoverMenu::from_model(Some(&model));
    popover.set_widget_name(menu);
    // Inside the list, so that the actions that act only while it has the focus (Copy) stay enabled.
    popover.set_parent(view);
    popover.set_has_arrow(false);
    popover.set_halign(gtk::Align::Start);
    // As in Nautilus, the list takes the focus back.
    let v = view.downgrade();
    popover.connect_closed(move |_| {
        if let Some(v) = v.upgrade() {
            v.grab_focus();
        }
    });
    let p = popover.downgrade();
    view.connect_destroy(move |_| {
        if let Some(p) = p.upgrade() {
            p.unparent();
        }
    });
}

impl Pane {
    /// Adds the context menus, their actions `open-with`, `extract-to` and `context-menu`, and the right click on blank
    /// space. `add_context_click` adds that on items.
    pub(super) fn add_context_menus(self: &Rc<Self>) {
        let builder = gtk::Builder::from_string(include_str!("context.ui"));
        for menu in [SELECTION_MENU, BACKGROUND_MENU] {
            popover(&builder, menu, &self.view);
        }
        let entry = |name: &str, run: fn(&Rc<Self>)| {
            let p = Rc::downgrade(self);
            gio::ActionEntry::builder(name)
                .activate(move |_: &adw::ApplicationWindow, _, _| {
                    if let Some(p) = p.upgrade() {
                        run(&p);
                    }
                })
                .build()
        };
        self.window.add_action_entries([
            entry("open-with", Pane::open_with),
            entry("extract-to", Pane::extract_to_chosen),
            entry("context-menu", Pane::context_menu_at_focus),
        ]);
        // Open With… is for one file, as the app chooser shows the applications for one type.
        let p = Rc::downgrade(self);
        let enable = move || {
            let Some(p) = p.upgrade() else { return };
            let one_file = matches!(&p.selected_items().collect::<Vec<_>>()[..], [i] if i.kind == Kind::File);
            if let Some(a) = p.window.lookup_action("open-with").and_downcast::<gio::SimpleAction>() {
                a.set_enabled(one_file);
            }
        };
        enable();
        self.selection.connect_selection_changed(move |_, _, _| enable());
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        click.connect_pressed(glib::clone!(
            #[weak(rename_to = p)]
            self,
            move |click, _, x, y| {
                click.set_state(gtk::EventSequenceState::Claimed);
                p.view.grab_focus();
                p.selection.unselect_all();
                p.pop_up(false, Some((x, y)));
            }
        ));
        self.view.add_controller(click);
    }

    /// The right click on the item of `cell`, whose row shows `widget`.
    pub(super) fn add_context_click(self: &Rc<Self>, widget: &impl IsA<gtk::Widget>, cell: &gtk::ListItem) {
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        let (p, c, w) = (Rc::downgrade(self), cell.downgrade(), widget.upcast_ref().downgrade());
        click.connect_pressed(move |click, _, x, y| {
            let (Some(p), Some(cell), Some(w)) = (p.upgrade(), c.upgrade(), w.upgrade()) else { return };
            click.set_state(gtk::EventSequenceState::Claimed);
            if !cell.is_selected() {
                p.selection.select_item(cell.position(), true);
            }
            p.view.grab_focus();
            let point = w.compute_point(&p.view, &graphene::Point::new(x as f32, y as f32));
            p.pop_up(true, point.map(|q| (q.x() as f64, q.y() as f64)));
        });
        widget.add_controller(click);
    }

    /// Shows the selection menu, or with `items` false the background menu, pointing at `at` in the list, or else at
    /// the focused row.
    fn pop_up(&self, items: bool, at: Option<(f64, f64)>) {
        let name = if items { SELECTION_MENU } else { BACKGROUND_MENU };
        let mut child = self.view.first_child();
        let popover = loop {
            match child {
                Some(c) if c.widget_name() == name => break c,
                Some(c) => child = c.next_sibling(),
                None => return,
            }
        };
        let Ok(popover) = popover.downcast::<gtk::PopoverMenu>() else { return };
        let rect = match at {
            Some((x, y)) => gdk::Rectangle::new(x as i32, y as i32, 0, 0),
            None => self.focused_row().unwrap_or(gdk::Rectangle::new(0, 0, 0, 0)),
        };
        popover.set_pointing_to(Some(&rect));
        popover.popup();
    }

    /// The bounds in the list of the row that has the focus.
    fn focused_row(&self) -> Option<gdk::Rectangle> {
        let focus = gtk::prelude::GtkWindowExt::focus(&self.window)?;
        // The rows are inside the list's own children, which have the focus themselves in an empty folder.
        if focus.parent().is_none_or(|p| p == *self.view.upcast_ref::<gtk::Widget>()) || !focus.is_ancestor(&self.view)
        {
            return None;
        }
        let bounds = focus.compute_bounds(&self.view)?;
        let (x, y, w, h) = (bounds.x(), bounds.y(), bounds.width(), bounds.height());
        Some(gdk::Rectangle::new(x as i32, y as i32, w as i32, h as i32))
    }

    /// The Menu key and Shift+F10: the selection menu at the focused row, or the background menu with nothing selected.
    fn context_menu_at_focus(self: &Rc<Self>) {
        self.pop_up(!self.selection.selection().is_empty(), None);
    }

    /// Open With… on the selected file.
    fn open_with(self: &Rc<Self>) {
        let set = self.selection.selection();
        let Some(item) = (set.size() == 1).then(|| item_of(self.selection.item(set.nth(0)))).flatten() else { return };
        if item.kind == Kind::File {
            glib::spawn_future_local(self.clone().launch_with(item.path));
        }
    }
}
