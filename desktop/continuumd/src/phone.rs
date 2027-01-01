//! The phone as a data source: requests with replies (photos, messages), photo downloads and
//! the list of the phone's current notifications (see "Requests" in `docs/PROTOCOL.md`).

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use continuum_proto::message::{Message, PhoneNotification, PhotoFetchReply, PhotoPart};
use serde_json::Value;
use tokio::sync::oneshot;

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// A download fails when no part arrives for this long.
pub const FETCH_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The same once the phone's main connection is gone.
pub const FETCH_UNLINKED_TIMEOUT: Duration = Duration::from_secs(4);
pub const MAX_FETCH_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const PART_BYTES: u64 = 512 * 1024;
/// Notifications kept per device; the oldest go first.
const MAX_NOTIFICATIONS: usize = 200;

/// Where a download goes: `<dir>/<prefix><name the phone gave>`.
#[derive(Debug, Clone)]
pub struct Destination {
    pub dir: PathBuf,
    pub prefix: String,
}

/// The bytes that arrived aren't the file the phone has (it changed, or an earlier part is bad).
pub const DAMAGED: &str = "the file was damaged on the way";

/// Less than this isn't worth keeping of a download that stopped.
const RESUME_MIN: u64 = 1024 * 1024;

/// The hidden file a download is written to (`.download-<req>.<prefix><size>.part`). Dropped
/// before the download is complete, it is kept as `.resume.<prefix><size>.part` if the phone can
/// send the rest later, and removed otherwise. Only one download can have it: taking it up again
/// renames it back.
struct Partial {
    path: PathBuf,
    keep_as: Option<PathBuf>,
}

impl Partial {
    fn new(dest: &Destination, req: u32, size: u64, resumable: bool) -> Self {
        let id = format!("{}{size}", dest.prefix);
        Self {
            path: dest.dir.join(format!(".download-{req}.{id}.part")),
            keep_as: resumable.then(|| dest.dir.join(format!(".resume.{id}.part"))),
        }
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let len = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
        let have = len(&self.path);
        match &self.keep_as {
            // Whatever got furthest stays.
            Some(to) if have >= RESUME_MIN && have > len(to) => {
                let _ = std::fs::rename(&self.path, to);
            }
            // Also after success, when it has its real name by now.
            _ => {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// What an earlier try of the same download left.
struct Resume {
    partial: Partial,
    have: u64,
    size: u64,
}

/// Stopped downloads for `dest`: where, and how big the whole file is.
fn leftovers(dest: &Destination) -> Vec<(PathBuf, u64)> {
    let start = format!(".resume.{}", dest.prefix);
    std::fs::read_dir(&dest.dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let size = name.strip_prefix(&start)?.strip_suffix(".part")?;
            Some((e.path(), size.parse().ok()?))
        })
        .collect()
}

/// Takes over the leftover of an earlier try, if there is one.
fn take_up(dest: &Destination, req: u32) -> Option<Resume> {
    leftovers(dest).into_iter().find_map(|(path, size)| {
        let partial = Partial::new(dest, req, size, true);
        // Fails if another download of the same file was quicker.
        std::fs::rename(&path, &partial.path).ok()?;
        let mut have = std::fs::metadata(&partial.path).ok()?.len();
        if have >= size && size > 0 {
            // Only the check at the end was missing: the last byte comes again, and then that.
            have = size - 1;
            let file = File::options().write(true).open(&partial.path).ok()?;
            file.set_len(have).ok()?;
        }
        // In use again: cleaning up the cache leaves it alone.
        crate::cache::touch(&partial.path);
        (have > 0).then_some(Resume {
            partial,
            have,
            size,
        })
    })
}

/// After a crash or power cut: what was being downloaded then can be resumed too. Only before
/// the first download starts.
pub fn recover_partials(cache: &Path) {
    let dirs = |d: PathBuf| {
        std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
    };
    let photos = dirs(cache.join("photos"));
    let files = dirs(cache.join("files")).flat_map(|d| dirs(d).collect::<Vec<_>>());
    for dir in photos.chain(files) {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name
                .strip_prefix(".download-")
                .and_then(|n| n.split_once('.'))
                .filter(|(_, id)| id.ends_with(".part"));
            if let Some((_, id)) = id {
                let _ = std::fs::rename(e.path(), dir.join(format!(".resume.{id}")));
            }
        }
    }
}

/// A download in progress: written to a hidden partial file, renamed when complete.
struct Download {
    meta: PhotoFetchReply,
    file: File,
    partial: Partial,
    written: u64,
    track: crate::activity::Handle,
}

// Few live at once, so the size difference between variants doesn't matter.
#[allow(clippy::large_enum_variant)]
enum Pending {
    Reply {
        device: String,
        tx: oneshot::Sender<Message>,
    },
    Fetch {
        device: String,
        dest: Destination,
        download: Option<Download>,
        progress: Arc<AtomicU64>,
        tx: oneshot::Sender<Result<PathBuf, String>>,
        /// Set when the phone may stream the bytes raw on a data connection with this token.
        token: Option<String>,
        /// What is here already, offered to the phone.
        resume: Option<Resume>,
    },
}

/// A raw download whose data connection has arrived (see [`Requests::take_raw`]).
pub struct RawFetch {
    dest: Destination,
    download: Download,
    progress: Arc<AtomicU64>,
    tx: oneshot::Sender<Result<PathBuf, String>>,
}

pub enum TakeRaw {
    Ready(Box<RawFetch>),
    /// The token is ours but the reply with the size hasn't been read yet.
    NotYet,
    Unknown,
}

impl Pending {
    fn device(&self) -> &str {
        match self {
            Self::Reply { device, .. } | Self::Fetch { device, .. } => device,
        }
    }
}

#[derive(Default)]
pub struct Requests {
    next: AtomicU32,
    pending: Mutex<HashMap<u32, Pending>>,
}

/// What the caller waits on after registering a request.
pub enum Waiter {
    Reply(oneshot::Receiver<Message>),
    /// The finished file, and a counter that moves with every part (for the idle timeout).
    Fetch(oneshot::Receiver<Result<PathBuf, String>>, Arc<AtomicU64>),
}

impl Requests {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Pending>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a request to `device` and returns its `req` id. With `dest`, the reply is a
    /// download (`*.fetch`) saved there.
    pub fn register(&self, device: &str, dest: Option<Destination>) -> (u32, Waiter) {
        self.register_with(device, dest, None)
    }

    /// Like [`register`](Self::register) for a download the phone may stream raw on a data
    /// connection opened with `token`.
    pub fn register_with(
        &self,
        device: &str,
        dest: Option<Destination>,
        token: Option<String>,
    ) -> (u32, Waiter) {
        let req = self.next.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let (pending, waiter) = match dest {
            Some(dest) => {
                let (tx, rx) = oneshot::channel();
                let progress = Arc::new(AtomicU64::new(0));
                // Only raw downloads can start in the middle.
                let resume = token.as_ref().and_then(|_| take_up(&dest, req));
                (
                    Pending::Fetch {
                        device: device.to_owned(),
                        dest,
                        download: None,
                        progress: progress.clone(),
                        tx,
                        token,
                        resume,
                    },
                    Waiter::Fetch(rx, progress),
                )
            }
            None => {
                let (tx, rx) = oneshot::channel();
                (
                    Pending::Reply {
                        device: device.to_owned(),
                        tx,
                    },
                    Waiter::Reply(rx),
                )
            }
        };
        self.lock().insert(req, pending);
        (req, waiter)
    }

    /// How much of download `req` is here already, and the size the whole file had.
    pub fn resume_point(&self, req: u32) -> Option<(u64, u64)> {
        match self.lock().get(&req) {
            Some(Pending::Fetch {
                resume: Some(r), ..
            }) => Some((r.have, r.size)),
            _ => None,
        }
    }

    /// A request or download to `device` is waiting for its answer.
    pub fn has_pending(&self, device: &str) -> bool {
        self.lock().values().any(|p| match p {
            Pending::Reply { device: d, .. } | Pending::Fetch { device: d, .. } => d == device,
        })
    }

    /// The connection to `device` dropped: everything waiting on it fails now ("the phone
    /// disconnected") instead of at its timeout. Partial downloads stay for resuming.
    pub fn fail_device(&self, device: &str) {
        self.lock().retain(|_, p| p.device() != device);
    }

    /// Forgets request `req` (if it is still waiting) when the returned guard is dropped.
    pub fn cancel_on_drop(&self, req: u32) -> impl Drop + '_ {
        struct Guard<'a>(&'a Requests, u32);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.cancel(self.1);
            }
        }
        Guard(self, req)
    }

    pub fn cancel(&self, req: u32) {
        self.lock().remove(&req);
    }

    /// Hands over the raw download `device` opened a data connection for. Only that device's
    /// own token, once, and only after its reply said how big the file is.
    pub fn take_raw(&self, device: &str, token: &str) -> TakeRaw {
        let mut g = self.lock();
        let Some(req) = g.iter().find_map(|(req, p)| match p {
            Pending::Fetch {
                device: d,
                token: Some(t),
                ..
            } if d == device && t == token => Some(*req),
            _ => None,
        }) else {
            return TakeRaw::Unknown;
        };
        if let Some(Pending::Fetch { download, .. }) = g.get(&req)
            && !download.as_ref().is_some_and(|d| d.meta.raw)
        {
            return TakeRaw::NotYet;
        }
        match g.remove(&req) {
            Some(Pending::Fetch {
                dest,
                download: Some(download),
                progress,
                tx,
                ..
            }) => TakeRaw::Ready(Box::new(RawFetch {
                dest,
                download,
                progress,
                tx,
            })),
            _ => TakeRaw::Unknown,
        }
    }

    /// Routes a `*.reply` or `photos.part` from `device`. Anything that doesn't match an open
    /// request from that device (late, forged, inconsistent) is dropped.
    pub fn deliver(&self, device: &str, msg: Message) {
        let Some(req) = msg
            .body
            .get("req")
            .and_then(Value::as_u64)
            .and_then(|r| u32::try_from(r).ok())
        else {
            return;
        };
        let mut g = self.lock();
        if g.get(&req).is_none_or(|p| p.device() != device) {
            return;
        }
        match g.remove(&req) {
            Some(Pending::Reply { tx, .. }) => {
                let _ = tx.send(msg);
            }
            Some(Pending::Fetch {
                device: d,
                dest,
                mut download,
                progress,
                tx,
                token,
                mut resume,
            }) => {
                progress.fetch_add(1, Ordering::Relaxed);
                match step(
                    &d,
                    &dest,
                    req,
                    &mut download,
                    &mut resume,
                    &msg,
                    token.is_some(),
                ) {
                    Ok(Some(path)) => {
                        let _ = tx.send(Ok(path));
                    }
                    Ok(None) => {
                        g.insert(
                            req,
                            Pending::Fetch {
                                device: d,
                                dest,
                                download,
                                progress,
                                tx,
                                token,
                                resume,
                            },
                        );
                    }
                    Err(e) => {
                        // Before the caller hears of it and tries again.
                        drop((download, resume));
                        let _ = tx.send(Err(e));
                    }
                }
            }
            None => {}
        }
    }
}

/// One step of a download: the `*.fetch.reply`, then its parts in order. Returns the final
/// path once the last part is written.
fn step(
    device: &str,
    dest: &Destination,
    req: u32,
    download: &mut Option<Download>,
    resume: &mut Option<Resume>,
    msg: &Message,
    raw_allowed: bool,
) -> Result<Option<PathBuf>, String> {
    let Some(d) = download else {
        let r: PhotoFetchReply = msg.body().map_err(|e| e.to_string())?;
        if let Some(e) = r.error {
            return Err(e);
        }
        if r.raw && (!raw_allowed || r.size == 0) {
            return Err("the phone sent an inconsistent file".into());
        }
        if r.size > MAX_FETCH_BYTES || u64::from(r.parts) != r.size.div_ceil(PART_BYTES) {
            return Err("the phone sent an inconsistent file".into());
        }
        std::fs::create_dir_all(&dest.dir).map_err(|e| e.to_string())?;
        let (partial, file) = match resume.take() {
            Some(old) if r.from > 0 => {
                if !r.raw || (r.from, r.size) != (old.have, old.size) {
                    return Err("the phone sent an inconsistent file".into());
                }
                let file = File::options()
                    .read(true)
                    .append(true)
                    .open(&old.partial.path)
                    .map_err(|e| e.to_string())?;
                (old.partial, file)
            }
            None if r.from > 0 => return Err("the phone sent an inconsistent file".into()),
            // From the start: an older phone, or the file changed. Our leftover is dropped.
            old => {
                if let Some(mut old) = old {
                    old.partial.keep_as = None;
                }
                let partial = Partial::new(dest, req, r.size, r.raw);
                let file = File::create(&partial.path).map_err(|e| e.to_string())?;
                (partial, file)
            }
        };
        let track =
            crate::activity::ACTIVITY.start_download(device, &r.name, &dest.prefix, r.size, r.from);
        let r_from = r.from;
        *download = Some(Download {
            meta: r,
            file,
            partial,
            written: r_from,
            track,
        });
        return finish_if_done(dest, download);
    };
    if d.meta.raw {
        return Err("the phone sent parts for a raw download".into());
    }
    let p: PhotoPart = msg.body().map_err(|e| e.to_string())?;
    let bytes = B64.decode(p.data).map_err(|e| e.to_string())?;
    let left = d.meta.size - d.written;
    if u64::from(p.part) != d.written / PART_BYTES || bytes.len() as u64 != left.min(PART_BYTES) {
        return Err("the phone sent a part out of order".into());
    }
    d.file.write_all(&bytes).map_err(|e| e.to_string())?;
    d.written += bytes.len() as u64;
    d.track.add(bytes.len() as u64);
    finish_if_done(dest, download)
}

fn finish_if_done(
    dest: &Destination,
    download: &mut Option<Download>,
) -> Result<Option<PathBuf>, String> {
    let Some(d) = download else { return Ok(None) };
    if d.written < d.meta.size {
        return Ok(None);
    }
    d.file.sync_all().map_err(|e| e.to_string())?;
    let name = continuum_proto::filename::sanitize(&d.meta.name);
    let path = dest.dir.join(format!("{}{name}", dest.prefix));
    std::fs::rename(&d.partial.path, &path).map_err(|e| e.to_string())?;
    for (old, _) in leftovers(dest) {
        let _ = std::fs::remove_file(old);
    }
    Ok(Some(path))
}

/// Reads a raw download from its data connection: exactly the missing bytes, then the SHA-256 of
/// the whole file. The file is kept only if both check out; if the connection is lost, what came
/// stays for the next try.
pub async fn receive_raw<R: AsyncRead + Unpin>(f: RawFetch, stream: &mut R) -> Result<(), String> {
    let RawFetch {
        dest,
        download,
        progress,
        mut tx,
    } = f;
    let result = tokio::select! {
        r = read_raw(&dest, download, &progress, stream) => r,
        // Nobody wants it any more. Closing the connection makes the phone stop sending.
        _ = tx.closed() => Err("cancelled".to_owned()),
    };
    let _ = tx.send(result.clone().map(|p| p.unwrap_or_default()));
    result.map(|_| ())
}

async fn read_raw<R: AsyncRead + Unpin>(
    dest: &Destination,
    d: Download,
    progress: &AtomicU64,
    stream: &mut R,
) -> Result<Option<PathBuf>, String> {
    const CHUNK: usize = 1024 * 1024;
    let mut download = Some(d);
    let d = download.as_mut().expect("just set");
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    if d.written > 0 {
        let (path, have) = (d.partial.path.clone(), d.written);
        hash = tokio::task::spawn_blocking(move || hash_start(&path, have))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
    }
    let mut buf = vec![0u8; CHUNK];
    while d.written < d.meta.size {
        let want = (d.meta.size - d.written).min(CHUNK as u64) as usize;
        let n = stream
            .read(&mut buf[..want])
            .await
            .map_err(|_| "the connection to the phone was lost".to_owned())?;
        if n == 0 {
            return Err("the phone stopped sending".into());
        }
        if let Err(e) = d.file.write_all(&buf[..n]) {
            // Most likely the disk is full: a leftover would keep it full.
            d.partial.keep_as = None;
            return Err(e.to_string());
        }
        hash.update(&buf[..n]);
        d.written += n as u64;
        d.track.add(n as u64);
        progress.fetch_add(1, Ordering::Relaxed);
    }
    let mut sum = [0u8; 32];
    stream
        .read_exact(&mut sum)
        .await
        .map_err(|_| "the phone didn't finish the file".to_owned())?;
    if hash.finish().as_ref() != sum {
        // Nothing of it can be trusted: the next try starts over.
        d.partial.keep_as = None;
        return Err(DAMAGED.into());
    }
    finish_if_done(dest, &mut download)
}

/// The hash of the first `len` bytes, to go on with.
fn hash_start(path: &Path, len: u64) -> std::io::Result<ring::digest::Context> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut file = File::open(path)?.take(len);
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(hash),
            n => hash.update(&buf[..n]),
        }
    }
}

/// Current phone notifications per device, newest last.
#[derive(Default)]
pub struct Notifications {
    by_device: Mutex<HashMap<String, Vec<PhoneNotification>>>,
    /// App icons (base64 PNG) by package: newer phones send each one once per connection.
    icons: Mutex<HashMap<String, String>>,
}

/// App icons kept in memory (each at most 64 KiB of base64).
const MAX_ICONS: usize = 256;

impl Notifications {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<PhoneNotification>>> {
        self.by_device.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remembers the app icon a notification carries, or fills in the one sent before (in
    /// memory, else the copy saved on disk by the popups).
    pub fn fill_icon(&self, n: &mut PhoneNotification) {
        if n.pkg.is_empty() {
            return;
        }
        let mut icons = self.icons.lock().unwrap_or_else(|e| e.into_inner());
        if !n.icon.is_empty() {
            if icons.len() >= MAX_ICONS && !icons.contains_key(&n.pkg) {
                icons.clear();
            }
            icons.insert(n.pkg.clone(), n.icon.clone());
            return;
        }
        if let Some(icon) = icons.get(&n.pkg) {
            n.icon = icon.clone();
            return;
        }
        use base64::Engine;
        let saved = crate::notify::icon_path(&n.pkg)
            .and_then(|p| std::fs::read(p).ok())
            .filter(|png| png.starts_with(b"\x89PNG") && png.len() <= 48 * 1024);
        if let Some(png) = saved {
            n.icon = base64::engine::general_purpose::STANDARD.encode(png);
            if icons.len() >= MAX_ICONS {
                icons.clear();
            }
            icons.insert(n.pkg.clone(), n.icon.clone());
        }
    }

    /// Stores it; true if it's new or its title or text changed (worth popping up).
    pub fn posted(&self, device: &str, n: PhoneNotification) -> bool {
        let mut g = self.lock();
        let list = g.entry(device.to_owned()).or_default();
        let changed = list
            .iter()
            .find(|o| o.key == n.key)
            .is_none_or(|o| o.title != n.title || o.text != n.text);
        list.retain(|o| o.key != n.key);
        list.push(n);
        if list.len() > MAX_NOTIFICATIONS {
            list.remove(0);
        }
        changed
    }

    /// True if it was there.
    pub fn removed(&self, device: &str, key: &str) -> bool {
        let mut g = self.lock();
        let Some(list) = g.get_mut(device) else {
            return false;
        };
        let before = list.len();
        list.retain(|o| o.key != key);
        list.len() != before
    }

    /// The phone resends everything after connecting.
    pub fn clear(&self, device: &str) {
        self.lock().remove(device);
    }

    pub fn list(&self, device: &str) -> Vec<PhoneNotification> {
        self.lock().get(device).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(kind: &str, body: Value) -> Message {
        Message {
            kind: kind.into(),
            body,
        }
    }

    #[tokio::test]
    async fn replies_reach_only_their_request() {
        let r = Requests::default();
        let (req, w) = r.register("phone", None);
        let Waiter::Reply(rx) = w else { panic!() };
        // Another device can't answer for it, nor can a wrong id.
        r.deliver(
            "other",
            reply("sms.threads.reply", serde_json::json!({"req": req})),
        );
        r.deliver(
            "phone",
            reply("x.reply", serde_json::json!({"req": req + 1})),
        );
        r.deliver(
            "phone",
            reply(
                "sms.threads.reply",
                serde_json::json!({"req": req, "threads": []}),
            ),
        );
        assert_eq!(rx.await.unwrap().kind, "sms.threads.reply");
        assert!(r.lock().is_empty());
    }

    fn dest(dir: &tempfile::TempDir) -> Option<Destination> {
        Some(Destination {
            dir: dir.path().to_owned(),
            prefix: "7-".into(),
        })
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn raw_reply(req: u32, size: u64) -> Message {
        reply(
            "files.fetch.reply",
            serde_json::json!({ "req": req, "name": "big.bin", "mime": "", "size": size,
                "parts": size.div_ceil(PART_BYTES), "raw": true }),
        )
    }

    fn with_hash(data: &[u8]) -> Vec<u8> {
        let mut v = data.to_vec();
        v.extend_from_slice(ring::digest::digest(&ring::digest::SHA256, data).as_ref());
        v
    }

    #[tokio::test]
    async fn raw_download_lands_after_size_and_hash_check() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let (req, w) = r.register_with("phone", dest(&dir), Some(TOKEN.into()));
        let Waiter::Fetch(rx, _) = w else { panic!() };
        // Data connection before the reply: wait.
        assert!(matches!(r.take_raw("phone", TOKEN), TakeRaw::NotYet));
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        r.deliver("phone", raw_reply(req, data.len() as u64));
        // Another device can't use the token.
        assert!(matches!(r.take_raw("other", TOKEN), TakeRaw::Unknown));
        let TakeRaw::Ready(f) = r.take_raw("phone", TOKEN) else {
            panic!()
        };
        // Single use.
        assert!(matches!(r.take_raw("phone", TOKEN), TakeRaw::Unknown));
        receive_raw(*f, &mut &with_hash(&data)[..]).await.unwrap();
        let path = rx.await.unwrap().unwrap();
        assert_eq!(path, dir.path().join("7-big.bin"));
        assert_eq!(std::fs::read(path).unwrap(), data);
    }

    #[tokio::test]
    async fn cancelled_raw_download_stops_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let (req, w) = r.register_with("phone", dest(&dir), Some(TOKEN.into()));
        r.deliver("phone", raw_reply(req, 5_000_000));
        let TakeRaw::Ready(f) = r.take_raw("phone", TOKEN) else {
            panic!()
        };
        // The phone sent a little and is still sending.
        let (mut phone, mut computer) = tokio::io::duplex(1 << 16);
        tokio::io::AsyncWriteExt::write_all(&mut phone, &[1u8; 1000])
            .await
            .unwrap();
        let receiving = tokio::spawn(async move { receive_raw(*f, &mut computer).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!receiving.is_finished());
        // The viewer finds its progress by the photo's id.
        let moving = || {
            let rows = crate::activity::ACTIVITY.list();
            rows.iter().any(|r| r.key == "7-" && r.total == 5_000_000)
        };
        assert!(moving());
        drop(w);
        assert_eq!(receiving.await.unwrap().unwrap_err(), "cancelled");
        assert!(!moving());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// Sends `bytes` for a raw download and then hangs up; returns the result.
    async fn attempt(
        r: &Requests,
        dir: &tempfile::TempDir,
        size: u64,
        from: u64,
        bytes: &[u8],
    ) -> (Option<(u64, u64)>, Result<PathBuf, String>) {
        let (req, w) = r.register_with("phone", dest(dir), Some(TOKEN.into()));
        let Waiter::Fetch(rx, _) = w else { panic!() };
        let point = r.resume_point(req);
        let mut meta = raw_reply(req, size);
        meta.body["from"] = from.into();
        r.deliver("phone", meta);
        if let TakeRaw::Ready(f) = r.take_raw("phone", TOKEN) {
            let _ = receive_raw(*f, &mut &bytes[..]).await;
        }
        (point, rx.await.unwrap())
    }

    fn names(dir: &tempfile::TempDir) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn stopped_download_goes_on_where_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let data: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
        let all = with_hash(&data);
        let size = data.len() as u64;
        // The connection drops twice.
        let (point, got) = attempt(&r, &dir, size, 0, &all[..2_000_000]).await;
        assert!(point.is_none() && got.is_err());
        assert_eq!(names(&dir), [".resume.7-5000000.part"]);
        let (point, got) = attempt(&r, &dir, size, 2_000_000, &all[2_000_000..3_500_000]).await;
        assert_eq!(point, Some((2_000_000, size)));
        assert!(got.is_err());
        let (point, got) = attempt(&r, &dir, size, 3_500_000, &all[3_500_000..]).await;
        assert_eq!(point, Some((3_500_000, size)));
        assert_eq!(std::fs::read(got.unwrap()).unwrap(), data);
        assert_eq!(names(&dir), ["7-big.bin"]);
    }

    #[tokio::test]
    async fn complete_leftover_only_needs_its_check() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let data = vec![5u8; 2_000_000];
        let all = with_hash(&data);
        let size = data.len() as u64;
        // Everything arrived, but not the hash.
        let _ = attempt(&r, &dir, size, 0, &data).await;
        assert_eq!(names(&dir), [".resume.7-2000000.part"]);
        let (point, got) = attempt(&r, &dir, size, size - 1, &all[data.len() - 1..]).await;
        assert_eq!(point, Some((size - 1, size)));
        assert_eq!(std::fs::read(got.unwrap()).unwrap(), data);
        assert_eq!(names(&dir), ["7-big.bin"]);
    }

    #[tokio::test]
    async fn changed_files_and_older_phones_start_over() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let data = vec![9u8; 3_000_000];
        let all = with_hash(&data);
        let size = data.len() as u64;
        // Same size, other content: the hash finds it, and nothing of it is used again.
        let _ = attempt(&r, &dir, size, 0, &vec![1u8; 2_000_000]).await;
        let (_, got) = attempt(&r, &dir, size, 2_000_000, &all[2_000_000..]).await;
        assert!(got.unwrap_err().contains("damaged"));
        assert!(names(&dir).is_empty());
        // A phone that ignores the offer sends everything.
        let _ = attempt(&r, &dir, size, 0, &all[..2_000_000]).await;
        let (point, got) = attempt(&r, &dir, size, 0, &all).await;
        assert!(point.is_some());
        assert_eq!(std::fs::read(got.unwrap()).unwrap(), data);
        assert_eq!(names(&dir), ["7-big.bin"]);
        // One that claims a start we didn't offer is refused.
        let other = tempfile::tempdir().unwrap();
        let (_, got) = attempt(&r, &other, size, 2_000_000, &all[2_000_000..]).await;
        assert!(got.unwrap_err().contains("inconsistent"));
        assert!(names(&other).is_empty());
    }

    #[tokio::test]
    async fn leftovers_survive_errors_and_power_cuts() {
        let cache = tempfile::tempdir().unwrap();
        let photos = cache.path().join("photos/ab");
        std::fs::create_dir_all(&photos).unwrap();
        // The computer went off in the middle.
        std::fs::write(
            photos.join(".download-3.7-5000000.part"),
            vec![1; 2_000_000],
        )
        .unwrap();
        recover_partials(cache.path());
        let to = || Destination {
            dir: photos.clone(),
            prefix: "7-".into(),
        };
        let kept = photos.join(".resume.7-5000000.part");
        assert!(kept.exists());
        let r = Requests::default();
        // Another photo doesn't get it, nor a second download at the same time.
        let other = Destination {
            prefix: "77-".into(),
            ..to()
        };
        let (a, _wa) = r.register_with("phone", Some(other), Some(TOKEN.into()));
        assert_eq!(r.resume_point(a), None);
        let (b, _wb) = r.register_with("phone", Some(to()), Some(TOKEN.into()));
        assert_eq!(r.resume_point(b), Some((2_000_000, 5_000_000)));
        let (c, _wc) = r.register_with("phone", Some(to()), Some(TOKEN.into()));
        assert_eq!(r.resume_point(c), None);
        // The phone is busy, or gone before it answered: still there.
        r.deliver(
            "phone",
            reply("x.reply", serde_json::json!({"req": b, "error": "busy"})),
        );
        assert!(kept.exists());
        let (d, _wd) = r.register_with("phone", Some(to()), Some(TOKEN.into()));
        assert!(r.resume_point(d).is_some() && !kept.exists());
        r.fail_device("phone");
        assert!(kept.exists());
    }

    #[tokio::test]
    async fn damaged_raw_download_is_thrown_away() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let (req, w) = r.register_with("phone", dest(&dir), Some(TOKEN.into()));
        let Waiter::Fetch(rx, _) = w else { panic!() };
        let data = vec![7u8; 1000];
        r.deliver("phone", raw_reply(req, 1000));
        let TakeRaw::Ready(f) = r.take_raw("phone", TOKEN) else {
            panic!()
        };
        let mut bytes = with_hash(&data);
        bytes[10] ^= 1;
        assert!(receive_raw(*f, &mut &bytes[..]).await.is_err());
        assert!(rx.await.unwrap().is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn raw_reply_without_a_token_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let (req, w) = r.register("phone", dest(&dir));
        let Waiter::Fetch(rx, _) = w else { panic!() };
        r.deliver("phone", raw_reply(req, 1000));
        assert!(rx.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn download_streams_parts_to_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let (req, w) = r.register("phone", dest(&dir));
        let Waiter::Fetch(rx, progress) = w else {
            panic!()
        };
        let bytes: Vec<u8> = (0..(PART_BYTES as usize + 10)).map(|i| i as u8).collect();
        let meta = serde_json::json!({"req": req, "name": "../a.mp4", "mime": "video/mp4", "size": bytes.len(), "parts": 2});
        r.deliver("phone", reply("photos.fetch.reply", meta));
        for (i, chunk) in bytes.chunks(PART_BYTES as usize).enumerate() {
            let p = serde_json::json!({"req": req, "part": i, "data": B64.encode(chunk)});
            r.deliver("phone", reply("photos.part", p));
        }
        let path = rx.await.unwrap().unwrap();
        assert_eq!(path, dir.path().join("7-a.mp4"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(progress.load(Ordering::Relaxed), 3);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn empty_file_finishes_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let (req, w) = r.register("phone", dest(&dir));
        let Waiter::Fetch(rx, _) = w else { panic!() };
        let meta = serde_json::json!({"req": req, "name": "e.txt", "size": 0, "parts": 0});
        r.deliver("phone", reply("files.fetch.reply", meta));
        assert_eq!(std::fs::read(rx.await.unwrap().unwrap()).unwrap(), b"");
    }

    #[tokio::test]
    async fn bad_downloads_fail_and_leave_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let r = Requests::default();
        let (req, w) = r.register("phone", dest(&dir));
        let Waiter::Fetch(rx, _) = w else { panic!() };
        let meta = serde_json::json!({"req": req, "name": "a", "mime": "image/png", "size": 10, "parts": 1});
        r.deliver("phone", reply("photos.fetch.reply", meta));
        let p = serde_json::json!({"req": req, "part": 0, "data": B64.encode([0u8; 11])});
        r.deliver("phone", reply("photos.part", p));
        assert!(rx.await.unwrap().is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        // Too big, or a part count that doesn't match the size.
        for (size, parts) in [(MAX_FETCH_BYTES + 1, 8193), (10, 2)] {
            let (req, w) = r.register("phone", dest(&dir));
            let Waiter::Fetch(rx, _) = w else { panic!() };
            let meta = serde_json::json!({"req": req, "size": size, "parts": parts});
            r.deliver("phone", reply("photos.fetch.reply", meta));
            assert!(rx.await.unwrap().is_err());
        }

        let (req, w) = r.register("phone", dest(&dir));
        let Waiter::Fetch(rx, _) = w else { panic!() };
        r.deliver(
            "phone",
            reply(
                "photos.fetch.reply",
                serde_json::json!({"req": req, "error": "permission"}),
            ),
        );
        assert_eq!(rx.await.unwrap().unwrap_err(), "permission");
    }

    #[test]
    fn notifications_replace_and_cap() {
        let n = Notifications::default();
        let mk = |key: &str, title: &str| PhoneNotification {
            key: key.into(),
            pkg: String::new(),
            app: String::new(),
            title: title.into(),
            text: String::new(),
            time: 0,
            icon: String::new(),
            reply: false,
            actions: vec![],
            silent: false,
            own: false,
        };
        assert!(n.posted("p", mk("a", "1")));
        assert!(!n.posted("p", mk("a", "1")));
        assert!(n.posted("p", mk("a", "2")));
        assert_eq!(n.list("p").len(), 1);
        assert_eq!(n.list("p")[0].title, "2");
        assert!(n.removed("p", "a"));
        assert!(!n.removed("p", "a"));
        for i in 0..=MAX_NOTIFICATIONS {
            n.posted("p", mk(&i.to_string(), ""));
        }
        assert_eq!(n.list("p").len(), MAX_NOTIFICATIONS);
        assert_eq!(n.list("p")[0].key, "1");
    }

    #[test]
    fn icons_sent_once_are_filled_in() {
        let n = Notifications::default();
        let mk = |icon: &str| PhoneNotification {
            key: "k".into(),
            pkg: "com.example.never.installed.zz".into(),
            app: String::new(),
            title: "t".into(),
            text: String::new(),
            time: 0,
            icon: icon.into(),
            reply: false,
            actions: vec![],
            silent: false,
            own: false,
        };
        let mut first = mk("aWNvbg==");
        n.fill_icon(&mut first);
        assert_eq!(first.icon, "aWNvbg==");
        let mut later = mk("");
        n.fill_icon(&mut later);
        assert_eq!(later.icon, "aWNvbg==");
        let mut unknown = PhoneNotification {
            pkg: "com.example.other.zz".into(),
            ..mk("")
        };
        n.fill_icon(&mut unknown);
        assert!(unknown.icon.is_empty());
    }
}
