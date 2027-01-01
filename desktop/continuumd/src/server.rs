//! TLS listener and per-connection protocol handling (see `docs/PROTOCOL.md`).

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use continuum_proto::clipboard::Assembler;
use continuum_proto::frame::{FrameDecoder, encode};
use continuum_proto::identity::{Fingerprint, fingerprint};
use continuum_proto::message::{
    self as m, BatteryStatus, ClipboardPart, DataHello, ErrorBody, Hello, Message, NotifKey,
    PairAccept, PairReject, PairRequest, PhoneNotification, Presence, ShareAccept, ShareOffer,
    ShareReject, ShareResult,
};
use continuum_proto::pairing::verify_proof;
use continuum_proto::{PROTOCOL_VERSION, tls};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::keepalive::{Keepalive, PROBE_QUIET, PROBE_TIMEOUT, Pace, deadline};
use crate::state::{Daemon, Event, Live};
use crate::store::PairedDevice;
use crate::transfer::Progress;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const PAIR_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Open connections at once (sessions, file and photo transfers, handshakes in progress).
const MAX_CONNECTIONS: usize = 128;

/// Accepts connections forever.
pub async fn serve(daemon: Arc<Daemon>, listener: TcpListener) -> std::io::Result<()> {
    let config = tls::server_config(&daemon.identity).map_err(std::io::Error::other)?;
    let acceptor = TlsAcceptor::from(Arc::new(config));
    // A flood of connections from the network can't use up memory or tasks.
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (tcp, addr) = listener.accept().await?;
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            debug!("too many connections; dropped {addr}");
            continue;
        };
        let (daemon, acceptor) = (daemon.clone(), acceptor.clone());
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(e) = handle(daemon, acceptor, tcp, addr).await {
                debug!("connection from {addr} ended: {e}");
            }
        });
    }
}

struct Reader<R> {
    rd: R,
    dec: FrameDecoder,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Reader<R> {
    fn new(rd: R) -> Self {
        Self {
            rd,
            dec: FrameDecoder::new(),
            buf: vec![0; 16 * 1024],
        }
    }

    async fn next(&mut self, wait: Duration) -> Result<Message, String> {
        self.next_within(wait)
            .await?
            .ok_or_else(|| "timed out".to_owned())
    }

    /// The next message, or `None` if nothing complete arrived within `wait`. Cancel-safe:
    /// bytes already read stay in the decoder.
    async fn next_within(&mut self, wait: Duration) -> Result<Option<Message>, String> {
        loop {
            if let Some(msg) = self.dec.next_message().map_err(|e| e.to_string())? {
                return Ok(Some(msg));
            }
            let Ok(read) = timeout(wait, self.rd.read(&mut self.buf)).await else {
                return Ok(None);
            };
            let n = read.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("closed by peer".into());
            }
            self.dec.push(&self.buf[..n]);
        }
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(mut wr: W, mut rx: mpsc::Receiver<Message>) {
    while let Some(msg) = rx.recv().await {
        let Ok(bytes) = encode(&msg) else { continue };
        if wr.write_all(&bytes).await.is_err() {
            return;
        }
    }
    let _ = wr.shutdown().await;
}

async fn handle(
    daemon: Arc<Daemon>,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    addr: SocketAddr,
) -> Result<(), String> {
    let _ = tcp.set_nodelay(true);
    let stream = timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp))
        .await
        .map_err(|_| "TLS handshake timed out".to_owned())?
        .map_err(|e| format!("TLS handshake failed: {e}"))?;
    let fp = match stream.get_ref().1.peer_certificates() {
        Some([cert, ..]) => fingerprint(cert),
        _ => return Err("no client certificate".into()),
    };

    let (device, mut reader, tx, first) = match daemon.paired_by_fp(&fp) {
        Some(device) => {
            // Read the first frame on the whole stream: a data connection needs both directions.
            let mut whole = Reader::new(stream);
            let first = whole.next(HANDSHAKE_TIMEOUT).await?;
            if first.kind == m::DATA_HELLO {
                return data_connection(&daemon, &device, first, whole).await;
            }
            let (rd, wr) = tokio::io::split(whole.rd);
            let reader = Reader {
                rd,
                dec: whole.dec,
                buf: whole.buf,
            };
            let (tx, rx) = mpsc::channel(64);
            tokio::spawn(write_loop(wr, rx));
            if first.kind == m::PAIR_REQUEST {
                // Paired with another computer in between, now back with a new code: pair again
                // (same one-time secret and proof as a first pairing).
                let device = pair(&daemon, first, &tx, fp, addr.ip()).await?;
                (device, reader, tx, None)
            } else {
                (device, reader, tx, Some(first))
            }
        }
        None => {
            let (rd, wr) = tokio::io::split(stream);
            let mut reader = Reader::new(rd);
            let (tx, rx) = mpsc::channel(64);
            tokio::spawn(write_loop(wr, rx));
            let msg = reader.next(PAIR_REQUEST_TIMEOUT).await?;
            let device = pair(&daemon, msg, &tx, fp, addr.ip()).await?;
            (device, reader, tx, None)
        }
    };

    let first = match first {
        Some(m) => m,
        None => reader.next(HANDSHAKE_TIMEOUT).await?,
    };
    if first.kind != m::HELLO {
        return Err(format!("expected hello, got {}", first.kind));
    }
    let hello: Hello = first.body().map_err(|e| e.to_string())?;
    let ours = Hello {
        v: PROTOCOL_VERSION,
        id: daemon.identity.device_id(),
        name: daemon.name.clone(),
        device_type: daemon.device_type,
        caps: m::CAPS.iter().map(|c| (*c).to_owned()).collect(),
        model: String::new(),
    };
    send(&tx, Message::with_body(m::HELLO, &ours)).await?;

    let conn = daemon.next_conn_id();
    let kill = Arc::new(Notify::new());
    let keepalive = Arc::new(Keepalive::default());
    let can_receive = hello.caps.iter().any(|c| c == m::CAP_SHARE_RECEIVE);
    daemon.connected(
        &device.id,
        Live {
            conn,
            battery: None,
            tx: tx.clone(),
            kill: kill.clone(),
            gone: tokio::sync::watch::Sender::new(()),
            caps: hello.caps,
            keepalive: keepalive.clone(),
        },
        addr.ip(),
        &hello.model,
    );
    info!(
        "{} connected from {} (protocol v{})",
        device.name,
        addr.ip(),
        hello.v
    );
    tokio::spawn(crate::prefetch::gallery(daemon.clone(), device.id.clone()));
    // Files queued while it was away (or interrupted) go out now.
    for offer in daemon.outbox.pending(&device.id) {
        if !can_receive {
            daemon.outbox.finish(&device.id, &offer.transfer_id, true);
            daemon.emit(Event::Transfer(Progress::SendFailed {
                device: device.name.clone(),
                reason: format!("update Continuum on {} to send files to it", device.name),
            }));
            continue;
        }
        send(&tx, Message::with_body(m::SHARE_OFFER, &offer)).await?;
    }

    let result = session(&daemon, &device, &mut reader, &tx, &kill, &keepalive).await;
    daemon.disconnected(&device.id, conn);
    info!("{} disconnected", device.name);
    if result.is_err() {
        // Lost (not closed on purpose): the phone may sit in a long reconnect wait.
        tokio::spawn(crate::wake::after_drop(
            daemon.clone(),
            device.id.clone(),
            addr.ip(),
        ));
    }
    result
}

/// A data connection for a file transfer: raw bytes follow the `data.hello` frame, towards
/// us (the phone is sending) or from us (we are sending; the phone opened it to receive).
async fn data_connection<S: AsyncRead + AsyncWrite + Unpin>(
    daemon: &Arc<Daemon>,
    device: &PairedDevice,
    first: Message,
    mut reader: Reader<S>,
) -> Result<(), String> {
    let token = first.body::<DataHello>().map_err(|e| e.to_string())?.token;
    if let Some(result) = daemon
        .outbox
        .stream(&device.id, &token, &mut reader.rd)
        .await
    {
        match &result {
            Ok(n) => {
                info!("sent {n} bytes to {}", device.name);
                // Wait for the phone to close first, so the last bytes can't be lost to a reset.
                let mut sink = [0u8; 512];
                let _ = timeout(Duration::from_secs(120), async {
                    while matches!(reader.rd.read(&mut sink).await, Ok(n) if n > 0) {}
                })
                .await;
            }
            Err(e) => warn!("sending to {} failed: {e}", device.name),
        }
        let _ = reader.rd.shutdown().await;
        return result.map(|_| ());
    }
    let leftover = std::io::Cursor::new(reader.dec.take_remaining());
    let mut stream = leftover.chain(&mut reader.rd);
    if let Some(sink) = daemon.mirrors.take(&device.id, &token) {
        info!("mirroring {}", device.name);
        let result = crate::mirror::pipe(&mut stream, sink).await;
        match &result {
            Ok(n) => info!("mirroring {} ended ({} MB)", device.name, n >> 20),
            Err(e) => warn!("mirroring {} ended: {e}", device.name),
        }
        let _ = reader.rd.shutdown().await;
        return result.map(|_| ());
    }
    // A download from the phone's storage or gallery, streamed raw. The reply with its size
    // comes on the control connection and may still be on its way.
    for _ in 0..50 {
        match daemon.requests.take_raw(&device.id, &token) {
            crate::phone::TakeRaw::Ready(f) => {
                let started = std::time::Instant::now();
                let result = crate::phone::receive_raw(*f, &mut stream).await;
                match &result {
                    Ok(()) => info!(
                        "downloaded from {} in {:.1} s",
                        device.name,
                        started.elapsed().as_secs_f64()
                    ),
                    Err(e) if e == "cancelled" => {}
                    Err(e) => warn!("download from {} failed: {e}", device.name),
                }
                let _ = reader.rd.shutdown().await;
                return result;
            }
            crate::phone::TakeRaw::NotYet => tokio::time::sleep(Duration::from_millis(100)).await,
            crate::phone::TakeRaw::Unknown => break,
        }
    }
    let events = daemon.clone();
    let result = daemon
        .transfers
        .receive(&device.id, &token, &mut stream, |p| {
            events.emit(Event::Transfer(p))
        })
        .await;
    match &result {
        Ok(()) => info!("received files from {}", device.name),
        Err(e) => warn!("transfer from {} failed: {e}", device.name),
    }
    // Closing our side (close_notify) tells the sender everything was read.
    let _ = reader.rd.shutdown().await;
    result
}

async fn pair(
    daemon: &Daemon,
    msg: Message,
    tx: &mpsc::Sender<Message>,
    fp: Fingerprint,
    ip: IpAddr,
) -> Result<PairedDevice, String> {
    let reject = |reason: &str| {
        Message::with_body(
            m::PAIR_REJECT,
            &PairReject {
                reason: reason.to_owned(),
            },
        )
    };
    if msg.kind == m::HELLO {
        // A phone that still thinks it's paired (we removed it): tell it, so it can forget us.
        send(tx, reject("this phone is not paired with this computer")).await?;
        return Err("unpaired device sent hello".into());
    }
    if msg.kind != m::PAIR_REQUEST {
        return Err(format!("unpaired device sent {}", msg.kind));
    }
    let req: PairRequest = msg.body().map_err(|e| e.to_string())?;
    let secret = match daemon.pairing_secret(ip) {
        Ok(s) => s,
        Err(reason) => {
            send(tx, reject(reason)).await?;
            return Err(reason.into());
        }
    };
    if !verify_proof(&secret, &daemon.identity.fingerprint(), &fp, &req.proof) {
        daemon.record_pair_failure(ip);
        warn!("pairing attempt from {ip} with a wrong proof");
        send(
            tx,
            reject("this QR code doesn't belong to this computer; scan it again"),
        )
        .await?;
        return Err("wrong pairing proof".into());
    }
    let dev = daemon
        .complete_pairing(&fp, m::clean_name(&req.name), req.device_type)
        .map_err(|e| format!("could not save pairing: {e}"))?;
    let accept = PairAccept {
        id: daemon.identity.device_id(),
        name: daemon.name.clone(),
        device_type: daemon.device_type,
    };
    send(tx, Message::with_body(m::PAIR_ACCEPT, &accept)).await?;
    info!("paired with {} ({})", dev.name, dev.id);
    Ok(dev)
}

async fn session<R: AsyncRead + Unpin>(
    daemon: &Daemon,
    device: &PairedDevice,
    reader: &mut Reader<R>,
    tx: &mpsc::Sender<Message>,
    kill: &Notify,
    keepalive: &Keepalive,
) -> Result<(), String> {
    let mut clip = Assembler::default();
    let mut pace = Pace::Fast;
    let mut last_rx = Instant::now();
    let mut next_ping = last_rx + pace.ping_every();
    // Set when the user acted at the slow pace: the phone must answer by then.
    let mut probe_until: Option<Instant> = None;
    loop {
        let now = Instant::now();
        // The user just asked for something: unless the phone spoke a moment ago, check at
        // once that it is still there, so a dead link is dropped (and the phone nudged to
        // reconnect) within seconds instead of at the idle timeout.
        if keepalive.take_probe() && now.duration_since(last_rx) > PROBE_QUIET {
            let _ = tx.try_send(Message::new(m::PING));
            probe_until.get_or_insert(now + PROBE_TIMEOUT);
            next_ping = now + Pace::Fast.ping_every();
        }
        let want = Pace::choose(keepalive.presence(), daemon.busy(&device.id));
        if want != pace {
            debug!("{}: keepalive {:?} -> {:?}", device.name, pace, want);
            if want == Pace::Fast {
                // Quiet for long at the slow pace is fine: give the phone a probe's time to
                // answer instead of timing out at once.
                last_rx = last_rx.max(
                    now.checked_sub(want.timeout() - PROBE_TIMEOUT)
                        .unwrap_or(now),
                );
            }
            pace = want;
            next_ping = next_ping.min(now + pace.ping_every());
        }
        let until = deadline(last_rx, pace, probe_until);
        if now >= until {
            return Err("timed out".into());
        }
        if now >= next_ping {
            // A full queue means frames are going out anyway.
            let _ = tx.try_send(Message::new(m::PING));
            next_ping = now + pace.ping_every();
        }
        let wait = until.min(next_ping).saturating_duration_since(now);
        let msg = tokio::select! {
            msg = reader.next_within(wait) => match msg? {
                Some(msg) => msg,
                None => continue,
            },
            _ = kill.notified() => return Ok(()),
            _ = keepalive.wake.notified() => continue,
        };
        last_rx = Instant::now();
        probe_until = None;
        match msg.kind.as_str() {
            m::PING => send(tx, Ok(Message::new(m::PONG))).await?,
            m::PONG | m::ERROR => {}
            m::PRESENCE => match msg.body::<Presence>() {
                Ok(p) => {
                    debug!("{} presence: active={}", device.name, p.active);
                    keepalive.set_presence(p.active);
                }
                Err(_) => warn!("{} sent an invalid presence", device.name),
            },
            m::BATTERY_STATUS => match msg.body::<BatteryStatus>() {
                Ok(mut b) if b.level <= 100 => {
                    b.watts = b.watts.min(240);
                    if !(0..=24 * 60).contains(&b.full_in) {
                        b.full_in = -1;
                    }
                    debug!(
                        "{} battery {}%{}",
                        device.name,
                        b.level,
                        if b.charging { " (charging)" } else { "" }
                    );
                    daemon.set_battery(&device.id, b);
                }
                _ => warn!("{} sent an invalid battery.status", device.name),
            },
            m::SHARE_OFFER => {
                let reply = match msg.body::<ShareOffer>() {
                    Ok(offer) => {
                        let id = offer.transfer_id.clone();
                        info!("{} offers {} file(s)", device.name, offer.files.len());
                        match daemon
                            .transfers
                            .prepare(&device.id, &device.name, offer, tx.clone())
                        {
                            Ok(accept) => Message::with_body(m::SHARE_ACCEPT, &accept),
                            Err(reason) => Message::with_body(
                                m::SHARE_REJECT,
                                &ShareReject {
                                    transfer_id: id,
                                    reason,
                                },
                            ),
                        }
                    }
                    Err(e) => Message::with_body(
                        m::ERROR,
                        &ErrorBody {
                            code: "bad_offer".into(),
                            msg: e.to_string(),
                        },
                    ),
                };
                send(tx, reply).await?;
            }
            m::SHARE_ACCEPT => match msg.body::<ShareAccept>() {
                Ok(a) => match daemon.outbox.accepted(&device.id, a) {
                    Ok(files) => daemon.emit(Event::Transfer(Progress::Sending {
                        device: device.name.clone(),
                        files,
                    })),
                    Err(e) => warn!("{}: {e}", device.name),
                },
                Err(e) => warn!("{} sent an invalid share.accept: {e}", device.name),
            },
            m::SHARE_REJECT => {
                if let Ok(r) = msg.body::<ShareReject>()
                    && daemon
                        .outbox
                        .finish(&device.id, &r.transfer_id, true)
                        .is_some()
                {
                    daemon.emit(Event::Transfer(Progress::SendFailed {
                        device: device.name.clone(),
                        reason: r.reason,
                    }));
                }
            }
            m::SHARE_RESULT => {
                let Ok(r) = msg.body::<ShareResult>() else {
                    continue;
                };
                let Some(done) = daemon.outbox.finish(&device.id, &r.transfer_id, r.ok) else {
                    continue;
                };
                if r.ok {
                    daemon.emit(Event::Transfer(Progress::Sent {
                        device: device.name.clone(),
                        names: done.names,
                    }));
                } else if let Some(offer) = done.retry {
                    // The phone keeps what it verified, so the next attempt resumes.
                    info!("sending to {} failed, retrying: {:?}", device.name, r.error);
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        let _ = send(&tx, Message::with_body(m::SHARE_OFFER, &offer)).await;
                    });
                } else {
                    daemon.emit(Event::Transfer(Progress::SendFailed {
                        device: device.name.clone(),
                        reason: r.error.unwrap_or_else(|| "unknown error".into()),
                    }));
                }
            }
            m::CLIPBOARD => match msg.body::<ClipboardPart>() {
                Ok(p) => {
                    if let Some(c) = clip.push(p) {
                        debug!("{} copied {} ({} bytes)", device.name, c.mime, c.data.len());
                        daemon.clip.from_device(c);
                    }
                }
                Err(e) => warn!("{} sent an invalid clipboard part: {e}", device.name),
            },
            kind if kind.ends_with(".reply") || kind == m::PHOTOS_PART => {
                daemon.requests.deliver(&device.id, msg);
            }
            m::NOTIF_POSTED => match msg.body::<PhoneNotification>().map(|n| n.sanitized()) {
                Ok(Some(n)) if m::DESKTOP_MIRROR_APPS.contains(&n.pkg.as_str()) => {}
                Ok(Some(mut n)) => {
                    daemon.notifications.fill_icon(&mut n);
                    // Apps repost unchanged notifications (e.g. all chats on each new message).
                    if !daemon.notifications.posted(&device.id, n.clone()) {
                        n.silent = true;
                    }
                    let body = serde_json::to_string(&n).unwrap_or_default();
                    daemon.emit(Event::Phone {
                        device: device.id.clone(),
                        kind: msg.kind,
                        body,
                    });
                }
                _ => warn!("{} sent an invalid notif.posted", device.name),
            },
            m::NOTIF_REMOVED => {
                if let Ok(k) = msg.body::<NotifKey>()
                    && daemon.notifications.removed(&device.id, &k.key)
                {
                    let body = serde_json::to_string(&k).unwrap_or_default();
                    daemon.emit(Event::Phone {
                        device: device.id.clone(),
                        kind: msg.kind,
                        body,
                    });
                }
            }
            m::MIRROR_STATE => {
                // Only the fields the UI reads, so nothing else from the phone passes through.
                let state = msg.body.get("state").and_then(|s| s.as_str()).unwrap_or("");
                if !state.is_empty()
                    && state.len() <= 32
                    && state.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                {
                    let control = msg.body.get("control").and_then(|c| c.as_bool()) == Some(true);
                    daemon.emit(Event::Phone {
                        device: device.id.clone(),
                        kind: msg.kind,
                        body: serde_json::json!({ "state": state, "control": control }).to_string(),
                    });
                }
            }
            m::MIRROR_REQUEST => open_mirror_window(&device.id),
            m::SMS_CHANGED => daemon.emit(Event::Phone {
                device: device.id.clone(),
                kind: msg.kind,
                body: "{}".into(),
            }),
            m::UNPAIR => {
                info!("{} removed the pairing", device.name);
                daemon.unpair(&device.id).map_err(|e| e.to_string())?;
                return Ok(());
            }
            other => {
                let body = ErrorBody {
                    code: "unsupported".into(),
                    msg: format!("unknown type {other}"),
                };
                send(tx, Message::with_body(m::ERROR, &body)).await?;
            }
        }
    }
}

async fn send(
    tx: &mpsc::Sender<Message>,
    msg: Result<Message, continuum_proto::ProtoError>,
) -> Result<(), String> {
    let msg = msg.map_err(|e| e.to_string())?;
    tx.send(msg)
        .await
        .map_err(|_| "connection closed".to_owned())
}

/// A window may open for a well-formed device id once per 5 seconds.
fn mirror_request_allowed(
    last: &mut std::collections::HashMap<String, std::time::Instant>,
    device: &str,
    now: std::time::Instant,
) -> bool {
    if device.is_empty() || !device.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    if last
        .get(device)
        .is_some_and(|t| now.duration_since(*t) < std::time::Duration::from_secs(5))
    {
        return false;
    }
    last.insert(device.to_string(), now);
    true
}

/// Opens Phone Mirroring for `device` (asked from the phone's Quick Settings tile). At most one
/// window start per phone every few seconds, so a phone can't flood the desktop with windows.
fn open_mirror_window(device: &str) {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;
    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let mut last = LAST.get_or_init(Default::default).lock().unwrap();
    if !mirror_request_allowed(&mut last, device, Instant::now()) {
        return;
    }
    drop(last);
    // The UI sits next to the daemon (/usr/bin, ~/.local/bin, target/…).
    let ui = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("continuum-ui")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| "continuum-ui".into());
    match std::process::Command::new(ui)
        .args(["--mirror", device])
        .stdin(std::process::Stdio::null())
        .spawn()
    {
        // Reap it when it closes.
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => tracing::warn!("can't open Phone Mirroring: {e}"),
    }
}

#[cfg(test)]
mod mirror_request_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn one_window_per_phone_every_few_seconds() {
        let mut last = Default::default();
        let t = Instant::now();
        assert!(mirror_request_allowed(&mut last, "ab12", t));
        assert!(!mirror_request_allowed(
            &mut last,
            "ab12",
            t + Duration::from_secs(2)
        ));
        assert!(mirror_request_allowed(
            &mut last,
            "cd34",
            t + Duration::from_secs(2)
        ));
        assert!(mirror_request_allowed(
            &mut last,
            "ab12",
            t + Duration::from_secs(6)
        ));
        assert!(!mirror_request_allowed(&mut last, "../x", t));
        assert!(!mirror_request_allowed(&mut last, "", t));
    }
}
