//! D-Bus API for the UI and other desktop clients (see `docs/design/02-continuumd.md`).

use std::sync::Arc;

use continuum_proto::message::{Message, NotifKey, UNPAIR};
use tokio::sync::broadcast::error::RecvError;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::object_server::SignalEmitter;
use zbus::{connection, interface};

use crate::notify::Notifier;
use crate::phone::Destination;
use crate::state::{Daemon, Event, PAIRING_TTL};
use crate::sysinfo;

pub const BUS_NAME: &str = "io.github.sharjeelmazhar.Continuum.Daemon";
pub const PATH: &str = "/io/github/sharjeelmazhar/Continuum/Daemon";
pub const IFACE: &str = "io.github.sharjeelmazhar.Continuum.Daemon1";

/// (id, name, type, connected, battery level or -1, charging)
pub type DeviceRow = (String, String, String, bool, i32, bool);

pub struct Api {
    daemon: Arc<Daemon>,
    /// zbus runs methods on its own executor; work that needs Tokio's timers goes here.
    rt: tokio::runtime::Handle,
}

impl Api {
    fn mutes_changed(&self) {
        self.daemon.emit(Event::Phone {
            device: String::new(),
            kind: "mutes.changed".into(),
            body: "{}".into(),
        });
    }

    async fn download(
        &self,
        id: &str,
        kind: &str,
        body: serde_json::Value,
        dest: Destination,
    ) -> zbus::fdo::Result<String> {
        let (daemon, id, kind) = (self.daemon.clone(), id.to_owned(), kind.to_owned());
        let path = self
            .on_tokio(async move {
                let r = daemon.fetch(&id, &kind, body, dest).await;
                // Also when it stopped: what is left of it takes room too.
                crate::cache::trim();
                r
            })
            .await?;
        Ok(path.to_string_lossy().into_owned())
    }

    async fn on_tokio<T: Send + 'static>(
        &self,
        f: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> zbus::fdo::Result<T> {
        self.rt
            .spawn(f)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
    }
}

#[interface(name = "io.github.sharjeelmazhar.Continuum.Daemon1")]
impl Api {
    fn list_devices(&self) -> Vec<DeviceRow> {
        self.daemon
            .list()
            .into_iter()
            .map(|s| {
                let ty = serde_json::to_value(s.device.device_type)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                let (level, charging) = s
                    .battery
                    .map_or((-1, false), |b| (i32::from(b.level), b.charging));
                (s.device.id, s.device.name, ty, s.connected, level, charging)
            })
            .collect()
    }

    /// Opens pairing for two minutes. Returns the QR link and its lifetime in seconds.
    fn start_pairing(&self) -> zbus::fdo::Result<(String, u32)> {
        // Still waiting for its port at start-up: a QR code now would carry port 0.
        if self.daemon.port.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return Err(zbus::fdo::Error::Failed(
                "Continuum is still starting. Try again in a few seconds.".into(),
            ));
        }
        let uri = self.daemon.start_pairing(sysinfo::lan_addresses());
        Ok((uri.to_uri(), PAIRING_TTL.as_secs() as u32))
    }

    fn cancel_pairing(&self) {
        self.daemon.cancel_pairing();
    }

    async fn unpair(&self, id: &str) -> zbus::fdo::Result<()> {
        let live = self
            .daemon
            .unpair(id)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if let Some(live) = live {
            let _ = live.tx.send(Message::new(UNPAIR)).await;
            live.kill.notify_one();
        }
        Ok(())
    }

    /// Sends files (absolute paths) to a paired device; queued if it isn't connected.
    /// Returns the transfer id.
    /// Folders go as a .zip each, made in the background (the id is then "").
    async fn send_files(&self, id: &str, paths: Vec<String>) -> zbus::fdo::Result<String> {
        let paths: Vec<std::path::PathBuf> = paths.into_iter().map(Into::into).collect();
        if !paths.iter().any(|p| p.is_dir()) {
            return self
                .daemon
                .send_files(id, paths)
                .await
                .map_err(zbus::fdo::Error::Failed);
        }
        let name = self
            .daemon
            .peer(id)
            .map(|p| p.0)
            .ok_or_else(|| zbus::fdo::Error::Failed("that device isn't paired".into()))?;
        let (daemon, id) = (self.daemon.clone(), id.to_owned());
        self.rt.spawn(async move {
            let root = crate::folders::outgoing_dir();
            let zipped =
                tokio::task::spawn_blocking(move || crate::folders::expand(paths, &root)).await;
            let result = match zipped {
                Ok(Ok(paths)) => daemon.send_files(&id, paths).await.map(drop),
                Ok(Err(e)) => Err(format!("couldn't pack the folder: {e}")),
                Err(e) => Err(e.to_string()),
            };
            if let Err(reason) = result {
                daemon.emit(Event::Transfer(crate::transfer::Progress::SendFailed {
                    device: name,
                    reason,
                }));
            }
        });
        Ok(String::new())
    }

    /// Shows a notification on a phone ("" = every connected phone that can): a bold `title`,
    /// a short explanation, and who sent it (`from`, e.g. "Claude Code"). Plain text. Returns
    /// the names of the phones that showed it; fails if none did.
    async fn ping(
        &self,
        id: &str,
        title: &str,
        text: &str,
        from: &str,
        urgent: bool,
    ) -> zbus::fdo::Result<Vec<String>> {
        let (daemon, id) = (self.daemon.clone(), id.to_owned());
        let body = serde_json::json!({
            "title": clamp(title, 120),
            "text": clamp(text, 2000),
            "from": clamp(from, 60),
            "urgent": urgent,
        });
        self.on_tokio(async move { daemon.ping(&id, body).await })
            .await
    }

    /// Replies to the phone notification behind one of our desktop notifications (its id from
    /// org.freedesktop.Notifications), with text typed into the notification itself. Used by
    /// the GNOME Shell extension; the notification closes.
    async fn reply_to_notification(&self, notification: u32, text: &str) -> zbus::fdo::Result<()> {
        let text = text.to_owned();
        self.on_tokio(async move {
            let n = crate::notify::NOTIFIER
                .get()
                .ok_or("desktop notifications are unavailable")?;
            n.reply_to(notification, &text).await
        })
        .await
    }

    /// Asks a phone for data (`photos.list`, `sms.threads`, `sms.send`, …; see PROTOCOL.md).
    /// `body` and the result are JSON objects. A failed request's error message is the text to
    /// show, or `permission` (the user has to allow access on the phone).
    async fn request(&self, id: &str, kind: &str, body: &str) -> zbus::fdo::Result<String> {
        let body =
            serde_json::from_str(body).map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))?;
        let (daemon, id, kind) = (self.daemon.clone(), id.to_owned(), kind.to_owned());
        let reply = self
            .on_tokio(async move { daemon.request(&id, &kind, body).await })
            .await?;
        Ok(reply.to_string())
    }

    /// Downloads a photo or video (MediaStore id) into the cache and returns its path.
    async fn fetch_photo(&self, id: &str, photo: i64) -> zbus::fdo::Result<String> {
        let dest = photo_dest(id, photo);
        if let Some(hit) = cached(&dest.dir, &dest.prefix) {
            return Ok(hit);
        }
        let body = serde_json::json!({ "id": photo });
        self.download(id, "photos.fetch", body, dest).await
    }

    /// Like `FetchPhoto`, for the photo viewer: gives up what an earlier `ViewPhoto` for this
    /// phone is still downloading (that call fails with `cancelled`).
    async fn view_photo(&self, id: &str, photo: i64) -> zbus::fdo::Result<String> {
        let dest = photo_dest(id, photo);
        if let Some(hit) = cached(&dest.dir, &dest.prefix) {
            self.daemon.stop_view(id);
            return Ok(hit);
        }
        let body = serde_json::json!({ "id": photo });
        let (daemon, id) = (self.daemon.clone(), id.to_owned());
        let path = self
            .on_tokio(async move {
                let r = daemon.fetch_for_view(&id, body, dest).await;
                // Also when it stopped: what is left of it takes room too.
                crate::cache::trim();
                r
            })
            .await?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// Saves a video or photo that was already downloaded to the download folder, as it is there
    /// (never overwriting). Returns where.
    async fn save_viewed(&self, id: &str, photo: i64) -> zbus::fdo::Result<String> {
        let dest = photo_dest(id, photo);
        let from = cached(&dest.dir, &dest.prefix)
            .ok_or_else(|| zbus::fdo::Error::Failed("it isn't on this computer any more".into()))?;
        let dir = self.daemon.transfers.dir().to_owned();
        self.on_tokio(async move {
            tokio::task::spawn_blocking(move || save_copy(from.as_ref(), &dest.prefix, &dir))
                .await
                .map_err(|e| e.to_string())?
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())
        })
        .await
    }

    /// The viewer closed or moved on: gives up what it was downloading.
    fn stop_view(&self, id: &str) {
        self.daemon.stop_view(id);
    }

    /// Downloads a file from the phone's storage (path relative to its root). With `save`, it
    /// goes to the download folder (never overwriting); otherwise into the cache, to open it.
    /// `version` (e.g. size and date from the listing) keeps a changed file from the cache.
    async fn fetch_file(
        &self,
        id: &str,
        path: &str,
        version: &str,
        save: bool,
    ) -> zbus::fdo::Result<String> {
        let key = format!("{path}\0{version}");
        let key =
            hex::encode(&ring::digest::digest(&ring::digest::SHA256, key.as_bytes()).as_ref()[..8]);
        let dir = sysinfo::cache_dir()
            .join("files")
            .join(hex_only(id))
            .join(key);
        let dest = Destination {
            dir: dir.clone(),
            prefix: String::new(),
        };
        let body = serde_json::json!({ "path": path });
        let cached = match cached(&dir, "") {
            Some(hit) => hit,
            None => self.download(id, "files.fetch", body, dest).await?,
        };
        if !save {
            return Ok(cached);
        }
        let target_dir = self.daemon.transfers.dir().to_owned();
        let name = std::path::Path::new(&cached)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let fail = |e: std::io::Error| zbus::fdo::Error::Failed(e.to_string());
        std::fs::create_dir_all(&target_dir).map_err(fail)?;
        let unique = continuum_proto::filename::unique(&name, |n| target_dir.join(n).exists());
        let target = target_dir.join(unique);
        std::fs::copy(&cached, &target).map_err(fail)?;
        Ok(target.to_string_lossy().into_owned())
    }

    /// Paused phone notifications and muted apps, as JSON: `{"paused_until": unix seconds
    /// (0 = not paused, 18446744073709551615 = until resumed), "apps": {key: {"name", "until"}}}`.
    fn mutes(&self) -> String {
        serde_json::to_string(&self.daemon.mutes.get()).unwrap_or_else(|_| "{}".into())
    }

    /// Holds back popups of every phone notification for `seconds` (u64::MAX: until resumed;
    /// 0: resume now). They still reach the Notifications page.
    fn pause_notifications(&self, seconds: u64) {
        self.daemon.mutes.pause(seconds);
        self.mutes_changed();
    }

    /// Mutes one phone app's popups for `seconds` (u64::MAX: until unmuted; 0: unmute). `app`
    /// is its package name (`pkg` of a notification) or, when that is empty, its label.
    fn mute_app(&self, app: &str, name: &str, seconds: u64) {
        self.daemon.mutes.mute(app, &clamp(name, 256), seconds);
        self.mutes_changed();
    }

    /// Current notifications on a phone, as a JSON array of `notif.posted` bodies (oldest first).
    fn list_notifications(&self, id: &str) -> String {
        serde_json::to_string(&self.daemon.notifications.list(id)).unwrap_or_else(|_| "[]".into())
    }

    /// Fire-and-forget commands with a JSON body: `notif.dismiss`, `notif.reply`,
    /// `notif.action`, `find.ring`, `find.stop`.
    async fn command(&self, id: &str, kind: &str, body: &str) -> zbus::fdo::Result<()> {
        let body =
            serde_json::from_str(body).map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))?;
        if kind == "notif.dismiss"
            && let Some(key) = serde_json::Value::get(&body, "key").and_then(|k| k.as_str())
            && self.daemon.notifications.removed(id, key)
        {
            self.daemon.emit(Event::Phone {
                device: id.to_owned(),
                kind: "notif.removed".into(),
                body: serde_json::json!({ "key": key }).to_string(),
            });
        }
        let replied = (kind == "notif.reply")
            .then(|| serde_json::Value::get(&body, "key").and_then(|k| k.as_str()))
            .flatten()
            .map(|k| {
                let text = serde_json::Value::get(&body, "text").and_then(|t| t.as_str());
                (k.to_owned(), text.unwrap_or_default().to_owned())
            });
        self.daemon
            .command(id, kind, body)
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        if let Some((key, text)) = replied {
            self.daemon.emit(Event::Phone {
                device: id.to_owned(),
                kind: "notif.replied".into(),
                body: serde_json::json!({ "key": key, "text": text }).to_string(),
            });
        }
        Ok(())
    }

    /// Starts mirroring the phone's screen. Returns a socket that delivers the stream: frames of
    /// a 4-byte big-endian length, then one H.264 access unit (Annex B). It closes when
    /// mirroring ends. `max` is the longest side in pixels (480-2560). The phone may first ask
    /// its user to allow it (`mirror.state` events tell the UI).
    async fn start_mirror(&self, id: &str, max: u32) -> zbus::fdo::Result<zbus::OwnedFd> {
        let (daemon, id) = (self.daemon.clone(), id.to_owned());
        let fd = self
            .on_tokio(async move { daemon.start_mirror(&id, max).await })
            .await?;
        Ok(fd.into())
    }

    /// Stops mirroring (also when it hasn't started yet).
    async fn stop_mirror(&self, id: &str) -> zbus::fdo::Result<()> {
        self.daemon.mirrors.cancel(id);
        self.daemon
            .command(id, "mirror.stop", serde_json::json!({}))
            .await
            .map_err(zbus::fdo::Error::Failed)
    }

    /// What a connected device can do (`photos`, `sms`, `notif`, `files`, `find`, …); empty
    /// when it isn't connected.
    fn device_caps(&self, id: &str) -> Vec<String> {
        self.daemon.caps(id)
    }

    /// Puts files on the desktop clipboard (Files, chat apps and editors paste them; the newest
    /// image also pastes as a picture). Only existing regular files are taken.
    fn copy_files(&self, paths: Vec<String>) -> zbus::fdo::Result<()> {
        let files: Vec<std::path::PathBuf> = paths
            .into_iter()
            .take(500)
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_file())
            .collect();
        if files.is_empty() {
            return Err(zbus::fdo::Error::InvalidArgs("no files".into()));
        }
        self.daemon.clip.files(files, false);
        Ok(())
    }

    /// The phone's "<manufacturer> <model>" ("" until it has said), for its picture.
    fn device_model(&self, id: &str) -> String {
        self.daemon.model(id)
    }

    /// Transfers in progress as JSON: `[{device, name, key, up, total, done, elapsed_ms, rate}]`.
    fn transfers(&self) -> String {
        serde_json::to_string(&crate::activity::ACTIVITY.list()).unwrap_or_else(|_| "[]".into())
    }

    /// Charging details: (watts or 0, fast charger, minutes to full or -1).
    fn battery_details(&self, id: &str) -> (u16, bool, i32) {
        self.daemon
            .list()
            .into_iter()
            .find(|s| s.device.id == id)
            .and_then(|s| s.battery)
            .map_or((0, false, -1), |b| (b.watts, b.fast, b.full_in))
    }

    #[zbus(property)]
    fn name(&self) -> String {
        self.daemon.name.clone()
    }

    #[zbus(signal)]
    async fn devices_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Something a phone reported: `notif.posted`, `notif.removed` or `sms.changed`.
    #[zbus(signal)]
    async fn phone_event(
        emitter: &SignalEmitter<'_>,
        id: &str,
        kind: &str,
        body: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn paired(emitter: &SignalEmitter<'_>, id: &str, name: &str) -> zbus::Result<()>;
}

/// Claims the bus name (fails if another daemon already runs) and forwards events as signals.
pub async fn run(daemon: Arc<Daemon>) -> zbus::Result<connection::Connection> {
    let mut events = daemon.events.subscribe();
    let names = daemon.clone();
    let conn = connection::Builder::session()
        .serve_at(
            PATH,
            Api {
                daemon,
                rt: tokio::runtime::Handle::current(),
            },
        )
        .build()
        .await?;
    // DO_NOT_QUEUE: a second daemon must fail instead of silently waiting for the name.
    match conn
        .request_name_with_flags(BUS_NAME, RequestNameFlags::DO_NOT_QUEUE)
        .await?
    {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {}
        _ => return Err(zbus::Error::NameTaken),
    }
    let emitter = SignalEmitter::new(&conn, PATH)?.into_owned();
    let notifier = Notifier::new(&conn, names.clone())
        .await
        .map_err(|e| tracing::warn!("desktop notifications unavailable: {e}"))
        .ok();
    if let Some(n) = &notifier {
        let _ = crate::notify::NOTIFIER.set(n.clone());
    }
    tokio::spawn(async move {
        loop {
            let res = match events.recv().await {
                Ok(Event::DevicesChanged) | Err(RecvError::Lagged(_)) => {
                    Api::devices_changed(&emitter).await
                }
                Ok(Event::Paired { id, name }) => Api::paired(&emitter, &id, &name).await,
                Ok(Event::Transfer(p)) => {
                    // Files from a phone are ready to paste right away (screenshots → chat).
                    if let crate::transfer::Progress::Finished { saved, .. } = &p {
                        // One picture (a screenshot) also goes as image data for chat apps; several
                        // stay plain files so file managers paste them all.
                        names.clip.files(saved.clone(), saved.len() == 1);
                    }
                    if let Some(n) = &notifier {
                        n.on_transfer(&p).await;
                    }
                    Ok(())
                }
                Ok(Event::Phone { device, kind, body }) => {
                    if let Some(n) = &notifier {
                        if kind == "notif.posted"
                            && let Ok(posted) = serde_json::from_str(&body)
                        {
                            let name = names.peer(&device).map(|p| p.0).unwrap_or_default();
                            n.on_phone_notification(&device, &name, &posted).await;
                        } else if kind == "notif.removed"
                            && let Ok(k) = serde_json::from_str::<NotifKey>(&body)
                        {
                            n.on_phone_notification_removed(&device, &k.key).await;
                        } else if kind == "notif.replied"
                            && let Ok(k) = serde_json::from_str::<NotifKey>(&body)
                        {
                            let text = serde_json::from_str::<serde_json::Value>(&body)
                                .ok()
                                .and_then(|v| v.get("text")?.as_str().map(str::to_owned))
                                .unwrap_or_default();
                            n.on_replied(&device, &k.key, &text).await;
                        }
                    }
                    Api::phone_event(&emitter, &device, &kind, &body).await
                }
                Err(RecvError::Closed) => return,
            };
            if let Err(e) = res {
                tracing::warn!("could not emit D-Bus signal: {e}");
            }
        }
    });
    Ok(conn)
}

/// At most `max` characters.
fn clamp(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Device ids are hex; anything else never reaches a path.
fn hex_only(id: &str) -> String {
    id.chars()
        .filter(char::is_ascii_hexdigit)
        .take(64)
        .collect()
}

/// A download finished earlier: a file in `dir` whose name starts with `prefix` (partial
/// downloads are hidden `.download-*` files and never match).
pub(crate) fn photo_dest(id: &str, photo: i64) -> Destination {
    Destination {
        dir: sysinfo::cache_dir().join("photos").join(hex_only(id)),
        prefix: format!("{photo}-"),
    }
}

/// Copies a cached file into `dir` under its own name (without the cache's `prefix`). Under a
/// temporary name until it is complete.
fn save_copy(
    from: &std::path::Path,
    prefix: &str,
    dir: &std::path::Path,
) -> std::io::Result<std::path::PathBuf> {
    let name = from
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = name.strip_prefix(prefix).unwrap_or(&name);
    std::fs::create_dir_all(dir)?;
    let part = dir.join(format!(".{}{name}.part", std::process::id()));
    let done = std::fs::copy(from, &part).and_then(|_| {
        let target = dir.join(continuum_proto::filename::unique(name, |n| {
            dir.join(n).exists()
        }));
        std::fs::rename(&part, &target).map(|()| target)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// A file already in the cache; finding it counts as using it.
pub(crate) fn cached(dir: &std::path::Path, prefix: &str) -> Option<String> {
    let hit = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(prefix) && !name.starts_with('.')
        })
        .map(|e| e.path())?;
    crate::cache::touch(&hit);
    Some(hit.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_keeps_the_name_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("42-VID_1.mp4");
        std::fs::write(&from, b"video").unwrap();
        let to = dir.path().join("Downloads/Continuum");
        let a = save_copy(&from, "42-", &to).unwrap();
        let b = save_copy(&from, "42-", &to).unwrap();
        assert_eq!(a, to.join("VID_1.mp4"));
        assert_ne!(a, b);
        assert_eq!(std::fs::read(&b).unwrap(), b"video");
        // Nothing half-finished, and the cached one is still there.
        assert_eq!(std::fs::read_dir(&to).unwrap().count(), 2);
        assert!(from.exists());
        assert!(save_copy(&dir.path().join("42-gone.mp4"), "42-", &to).is_err());
        assert_eq!(std::fs::read_dir(&to).unwrap().count(), 2);
    }
}
