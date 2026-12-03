//! Risk spike: drag real paths on a lazy FUSE mount, contents arrive DELAY seconds after the drop.
use eightzip::lazyfs::*;
use gtk::{gdk, gio, glib, prelude::*};
use std::{path::PathBuf, time::{Duration, SystemTime}};

fn main() -> glib::ExitCode {
    let app = gtk::Application::new(Some("dev.eightzip.Spike"), gio::ApplicationFlags::NON_UNIQUE);
    let base = PathBuf::from(std::env::var("SPIKE_DIR").unwrap());
    let lazy = std::rc::Rc::new(LazyFs::mount(&PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap()).join("8zip")).unwrap());
    app.connect_activate(move |app| {
        let label = gtk::Label::new(Some("DRAG ME"));
        let source = gtk::DragSource::builder().actions(gdk::DragAction::COPY).build();
        let payload = Payload::new(base.join("data"));
        let (l, p) = (lazy.clone(), payload.clone());
        source.connect_prepare(move |_, _, _| {
            let f = |path: &str, n| Item { path: path.into(), kind: Kind::File, size: Some(n), mtime: SystemTime::now(), executable: false };
            let dir = l.publish(&[f("late.txt", 4), f("folder/inner.txt", 5)], &p);
            let dir = std::env::var("REAL").map(PathBuf::from).unwrap_or(dir); // control: existing files
            let uris = ["late.txt", "folder"].map(|n| format!("{}\r\n", gio::File::for_path(dir.join(n)).uri())).concat();
            Some(gdk::ContentProvider::for_bytes("text/uri-list", &glib::Bytes::from_owned(uris.into_bytes())))
        });
        source.connect_drag_begin(move |_, drag| {
            let p = payload.clone();
            drag.connect_drop_performed(move |_| {
                eprintln!("drop performed");
                p.set(Phase::Extracting);
                let p = p.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(std::env::var("DELAY").unwrap().parse().unwrap()));
                    std::fs::create_dir_all(p.data.join("folder")).unwrap();
                    std::fs::write(p.data.join("late.txt"), "late").unwrap();
                    std::fs::write(p.data.join("folder/inner.txt"), "inner").unwrap();
                    p.set(Phase::Ready);
                });
            });
        });
        source.connect_drag_cancel(|_, _, r| { eprintln!("drag cancel {r:?}"); false });
        source.connect_drag_end(|_, _, _| eprintln!("drag end"));
        label.add_controller(source);
        gtk::ApplicationWindow::builder().application(app).title("spike").child(&label).build().present();
    });
    app.run()
}
