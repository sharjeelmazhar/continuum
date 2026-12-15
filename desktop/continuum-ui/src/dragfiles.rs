//! Dragging files that are still on the phone: a content provider that offers a file list
//! right away and hands it over once the downloads behind it finish. GTK turns the list into
//! `text/uri-list` (Files, chat apps, browsers) and the document portal's format (Flatpak apps).

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use gtk::gdk::prelude::*;
use gtk::gdk::subclass::prelude::*;
use gtk::{gdk, gio, glib};

/// The files, or why they couldn't be fetched (shown as is).
/// Run when a drop has to wait for downloads.
type OnWait = Box<dyn Fn(Files)>;

pub type Files = Shared<LocalBoxFuture<'static, Result<Vec<PathBuf>, String>>>;

mod imp {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    pub struct LazyFiles {
        pub files: RefCell<Option<Files>>,
        /// Called when a drop has to wait for downloads, with the wait to watch.
        pub on_wait: RefCell<Option<OnWait>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LazyFiles {
        const NAME: &'static str = "ContinuumLazyFiles";
        type Type = super::LazyFiles;
        type ParentType = gdk::ContentProvider;
    }

    impl ObjectImpl for LazyFiles {}

    impl ContentProviderImpl for LazyFiles {
        fn formats(&self) -> gdk::ContentFormats {
            gdk::ContentFormats::for_type(gdk::FileList::static_type()).union_serialize_mime_types()
        }

        fn write_mime_type_future(
            &self,
            mime_type: &str,
            stream: &gio::OutputStream,
            io_priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            let Some(files) = self.files.borrow().clone() else {
                return Box::pin(async { Err(failed("nothing to drop")) });
            };
            if files.peek().is_none()
                && let Some(f) = self.on_wait.borrow().as_ref()
            {
                f(files.clone());
            }
            let (mime, stream) = (mime_type.to_owned(), stream.clone());
            Box::pin(async move {
                let paths = files.await.map_err(|e| failed(&e))?;
                let value = file_list(&paths).to_value();
                gdk::content_serialize_future(&stream, &mime, &value, io_priority).await
            })
        }

        /// Drops inside this app ask for the value directly; only finished downloads count.
        fn value(&self, type_: glib::Type) -> Result<glib::Value, glib::Error> {
            match self.files.borrow().as_ref().and_then(|f| f.peek().cloned()) {
                Some(Ok(paths)) if type_ == gdk::FileList::static_type() => {
                    Ok(file_list(&paths).to_value())
                }
                _ => Err(failed("not ready")),
            }
        }
    }
}

glib::wrapper! {
    pub struct LazyFiles(ObjectSubclass<imp::LazyFiles>) @extends gdk::ContentProvider;
}

impl LazyFiles {
    /// `files` should already be running (see [`start`]) so a quick drop finds them ready.
    pub fn new(files: Files, on_wait: impl Fn(Files) + 'static) -> Self {
        let p: Self = glib::Object::new();
        p.imp().files.replace(Some(files));
        p.imp().on_wait.replace(Some(Box::new(on_wait)));
        p
    }
}

/// Starts `fut` now on the main loop and returns a handle any number of drops can await.
pub fn start(fut: impl Future<Output = Result<Vec<PathBuf>, String>> + 'static) -> Files {
    let shared = fut.boxed_local().shared();
    glib::spawn_future_local(shared.clone().map(|_| ()));
    shared
}

fn file_list(paths: &[PathBuf]) -> gdk::FileList {
    let files: Vec<gio::File> = paths.iter().map(gio::File::for_path).collect();
    gdk::FileList::from_array(&files)
}

fn failed(msg: &str) -> glib::Error {
    glib::Error::new(gio::IOErrorEnum::Failed, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_files_as_uri_list_once_ready() {
        if gtk::init().is_err() {
            return; // no display
        }
        let dir = std::env::temp_dir().join(format!("dragfiles-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("IMG 1.jpg");
        std::fs::write(&a, b"x").unwrap();
        let files = start(std::future::ready(Ok(vec![a.clone()])));
        let p = LazyFiles::new(files, |_| {});
        assert!(p.formats().contain_mime_type("text/uri-list"));
        let ctx = glib::MainContext::default();
        let out = gio::MemoryOutputStream::new_resizable();
        ctx.block_on(p.write_mime_type_future("text/uri-list", &out, glib::Priority::DEFAULT))
            .unwrap();
        out.close(gio::Cancellable::NONE).unwrap();
        let text = String::from_utf8(out.steal_as_bytes().to_vec()).unwrap();
        assert!(text.contains("IMG%201.jpg"), "{text}");
        assert!(p.value(gdk::FileList::static_type()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);

        let bad = LazyFiles::new(start(std::future::ready(Err("offline".into()))), |_| {});
        let out = gio::MemoryOutputStream::new_resizable();
        let e = ctx
            .block_on(bad.write_mime_type_future("text/uri-list", &out, glib::Priority::DEFAULT))
            .unwrap_err();
        assert!(e.message().contains("offline"));
    }
}
