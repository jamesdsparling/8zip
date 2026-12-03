//! Risk spike: a drag source that answers data requests only after the drop, DELAY seconds later.
use gtk::{gdk, gio, glib, prelude::*, subclass::prelude::*};
use std::{cell::Cell, future::Future, pin::Pin, rc::Rc, time::{Duration, Instant}};

#[derive(Default)]
pub struct Drag { dropped: Cell<bool>, cancelled: Cell<bool> }

mod imp {
    use super::*;
    use std::cell::RefCell;
    #[derive(Default)]
    pub struct Late { pub(crate) state: RefCell<Rc<Drag>> }
    #[glib::object_subclass]
    impl ObjectSubclass for Late {
        const NAME: &'static str = "LateProvider";
        type Type = super::Late;
        type ParentType = gdk::ContentProvider;
    }
    impl ObjectImpl for Late {}
    impl ContentProviderImpl for Late {
        fn formats(&self) -> gdk::ContentFormats { gdk::ContentFormats::new(&["text/uri-list"]) }
        fn write_mime_type_future(&self, mime: &str, stream: &gio::OutputStream, prio: glib::Priority)
            -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            let (state, stream, mime, t0) = (self.state.borrow().clone(), stream.clone(), mime.to_owned(), Instant::now());
            eprintln!("request {mime} dropped={}", state.dropped.get());
            Box::pin(async move {
                while !state.dropped.get() {
                    if state.cancelled.get() { return Err(glib::Error::new(gio::IOErrorEnum::Cancelled, "cancelled")); }
                    glib::timeout_future(Duration::from_millis(20)).await;
                }
                let delay = std::env::var("DELAY").ok().and_then(|d| d.parse().ok()).unwrap_or(0);
                glib::timeout_future(Duration::from_secs(delay)).await;
                let dir = std::path::PathBuf::from(std::env::var("SPIKE_DIR").unwrap());
                std::fs::create_dir_all(dir.join("folder")).unwrap();
                std::fs::write(dir.join("folder/inner.txt"), "inner").unwrap();
                std::fs::write(dir.join("late.txt"), "late").unwrap();
                let uris = ["late.txt", "folder"].map(|n| format!("{}\r\n", gio::File::for_path(dir.join(n)).uri())).concat();
                let r = stream.write_all_future(uris.into_bytes(), prio).await;
                eprintln!("answered after {:?}: {:?}", t0.elapsed(), r.as_ref().map(|_| ()).map_err(|e| e.1.to_string()));
                stream.close_future(prio).await
            })
        }
    }
}
glib::wrapper! { pub struct Late(ObjectSubclass<imp::Late>) @extends gdk::ContentProvider; }

fn main() -> glib::ExitCode {
    let app = gtk::Application::new(Some("dev.eightzip.Spike"), gio::ApplicationFlags::NON_UNIQUE);
    app.connect_activate(|app| {
        let label = gtk::Label::new(Some("DRAG ME"));
        let state = Rc::new(Drag::default());
        let source = gtk::DragSource::builder().actions(gdk::DragAction::COPY).build();
        let s = state.clone();
        source.connect_prepare(move |_, _, _| {
            s.dropped.set(false); s.cancelled.set(false);
            let p: Late = glib::Object::new();
            p.imp().state.replace(s.clone());
            Some(p.upcast())
        });
        let s = state.clone();
        source.connect_drag_begin(move |_, drag| {
            eprintln!("drag begin");
            let s = s.clone();
            drag.connect_drop_performed(move |_| { eprintln!("drop performed"); s.dropped.set(true) });
        });
        let s = state.clone();
        source.connect_drag_cancel(move |_, _, r| { eprintln!("drag cancel {r:?}"); s.cancelled.set(true); false });
        source.connect_drag_end(|_, _, _| eprintln!("drag end"));
        label.add_controller(source);
        gtk::ApplicationWindow::builder().application(app).title("spike").child(&label).build().present();
    });
    app.run()
}
