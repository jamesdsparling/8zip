use eightzip::lazyfs::remove_tree;
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    ops::ControlFlow,
    path::PathBuf,
    rc::Rc,
};
use ui::{Shared, Window};

mod ui;

const APP_ID: &str = "dev.eightzip.EightZip";

/// The command-line options that extract an archive next to itself, and the hints that pass them to the running
/// instance: by the usual rule (see `Window::extract_to`), or each top-level item by itself.
const EXTRACT_HERE: &str = "extract-here";
const EXTRACT_ALL_HERE: &str = "extract-all-here";

fn main() -> glib::ExitCode {
    let app = adw::Application::new(Some(APP_ID), gio::ApplicationFlags::HANDLES_OPEN);
    let shared = Rc::new(Shared {
        app: app.clone(),
        mount: RefCell::default(),
        drags: Cell::default(),
        running: Cell::default(),
        opened: RefCell::default(),
        copied: RefCell::default(),
    });
    let s = shared.clone();
    let error = Rc::new(RefCell::new(None));
    let e = error.clone();
    app.connect_startup(move |app| *e.borrow_mut() = ui::startup(app, &s));
    let s = shared.clone();
    let present = move |file: Option<&gio::File>, extract_here: Option<bool>| {
        let w = Window::new(&s);
        if let Some(e) = &*error.borrow() {
            w.toast(e);
        }
        if let Some(file) = file {
            w.open(file.clone(), PathBuf::new(), extract_here);
        }
        w.window.present();
    };
    let p = present.clone();
    app.connect_activate(move |_| p(None, None));
    app.connect_open(move |_, files, hint| {
        let extract_here = [EXTRACT_HERE, EXTRACT_ALL_HERE].iter().position(|h| hint == *h).map(|i| i == 1);
        files.iter().for_each(|f| present(Some(f), extract_here));
    });
    for (name, short, text) in [
        (EXTRACT_HERE, b'x', "Extract an archive next to itself: one item as it is, several in a new folder"),
        (EXTRACT_ALL_HERE, b'X', "Extract every item of an archive next to the archive, with no new folder"),
    ] {
        let short = glib::Char::from(short);
        app.add_main_option(name, short, glib::OptionFlags::NONE, glib::OptionArg::Filename, text, Some("ARCHIVE"));
    }
    app.connect_handle_local_options(|app, options| {
        let Some((hint, path)) = [EXTRACT_HERE, EXTRACT_ALL_HERE]
            .into_iter()
            .find_map(|h| options.lookup::<PathBuf>(h).ok().flatten().map(|p| (h, p)))
        else {
            return ControlFlow::Continue(());
        };
        if let Err(e) = app.register(gio::Cancellable::NONE) {
            eprintln!("{e}");
            return ControlFlow::Break(glib::ExitCode::FAILURE);
        }
        // The window this opens keeps the application running.
        app.open(&[gio::File::for_path(path)], hint);
        ControlFlow::Break(glib::ExitCode::SUCCESS)
    });
    let code = app.run();
    if shared.mount.take().is_some() {
        let _ = remove_tree(&Shared::cache());
    }
    code
}
