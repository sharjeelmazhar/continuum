//! End-to-end tests: a fake phone talks to a real daemon over TLS on loopback.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use continuum_proto::frame::{FrameDecoder, encode};
use continuum_proto::identity::Identity;
use continuum_proto::message::{
    self as m, BatteryStatus, DeviceType, Hello, Message, PairAccept, PairRequest,
};
use continuum_proto::pairing::{PairUri, proof};
use continuum_proto::tls;
use continuumd::state::{Daemon, Event};
use continuumd::store::Store;
use continuumd::transfer::Progress;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

struct Desktop {
    daemon: Arc<Daemon>,
    port: u16,
    _dir: tempfile::TempDir,
}

async fn desktop() -> Desktop {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().to_path_buf()).unwrap();
    let identity = store.identity().unwrap();
    let daemon = Daemon::new(
        store,
        identity,
        "Test Desktop".into(),
        DeviceType::Desktop,
        dir.path().join("Downloads"),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    daemon.port.store(port, Ordering::Relaxed);
    tokio::spawn(continuumd::server::serve(daemon.clone(), listener));
    Desktop {
        daemon,
        port,
        _dir: dir,
    }
}

struct Phone {
    stream: TlsStream<TcpStream>,
    dec: FrameDecoder,
}

impl Phone {
    async fn connect(id: &Identity, d: &Desktop) -> Self {
        let cfg = tls::client_config(id, d.daemon.identity.fingerprint()).unwrap();
        let tcp = TcpStream::connect(("127.0.0.1", d.port)).await.unwrap();
        let stream = TlsConnector::from(Arc::new(cfg))
            .connect(ServerName::try_from("continuum.invalid").unwrap(), tcp)
            .await
            .unwrap();
        Self {
            stream,
            dec: FrameDecoder::new(),
        }
    }

    async fn send(&mut self, msg: Message) {
        self.stream.write_all(&encode(&msg).unwrap()).await.unwrap();
    }

    /// Next message, or `None` if the daemon closed the connection.
    async fn recv(&mut self) -> Option<Message> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(msg) = self.dec.next_message().unwrap() {
                // The desktop's keep-alive pings can land anywhere; tests don't care.
                if msg.kind == m::PING {
                    continue;
                }
                return Some(msg);
            }
            let n = tokio::time::timeout(Duration::from_secs(5), self.stream.read(&mut buf))
                .await
                .expect("recv timed out")
                .ok()?;
            if n == 0 {
                return None;
            }
            self.dec.push(&buf[..n]);
        }
    }

    async fn pair(&mut self, id: &Identity, uri: &PairUri) -> Message {
        let req = PairRequest {
            name: "Pixel 8".into(),
            device_type: DeviceType::Phone,
            proof: hex::encode(proof(&uri.secret, &uri.fp, &id.fingerprint())),
        };
        self.send(Message::with_body(m::PAIR_REQUEST, &req).unwrap())
            .await;
        self.recv().await.expect("reply to pair.request")
    }

    async fn hello(&mut self, id: &Identity) -> Hello {
        self.hello_caps(id, &["battery"]).await
    }

    async fn hello_caps(&mut self, id: &Identity, caps: &[&str]) -> Hello {
        let h = Hello {
            v: 1,
            id: id.device_id(),
            name: "Pixel 8".into(),
            device_type: DeviceType::Phone,
            caps: caps.iter().map(|c| (*c).to_owned()).collect(),
            model: "Google Pixel 8\u{7}".into(),
        };
        self.send(Message::with_body(m::HELLO, &h).unwrap()).await;
        let reply = self.recv().await.expect("hello reply");
        assert_eq!(reply.kind, m::HELLO);
        reply.body().unwrap()
    }
}

async fn eventually(mut check: impl FnMut() -> bool) {
    for _ in 0..100 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not reached");
}

#[tokio::test]
async fn pair_report_battery_then_reconnect_without_pairing() {
    let d = desktop().await;
    let phone_id = Identity::generate().unwrap();
    let uri = PairUri::parse(&d.daemon.start_pairing(vec!["127.0.0.1".into()]).to_uri()).unwrap();
    assert_eq!(uri.port, d.port);

    let mut p = Phone::connect(&phone_id, &d).await;
    let accept = p.pair(&phone_id, &uri).await;
    assert_eq!(accept.kind, m::PAIR_ACCEPT);
    let accept: PairAccept = accept.body().unwrap();
    assert_eq!(accept.id, d.daemon.identity.device_id());
    assert_eq!(p.hello(&phone_id).await.name, "Test Desktop");

    p.send(
        Message::with_body(
            m::BATTERY_STATUS,
            &BatteryStatus {
                level: 77,
                charging: true,
                watts: 18,
                fast: true,
                full_in: 40,
            },
        )
        .unwrap(),
    )
    .await;
    eventually(|| {
        d.daemon
            .list()
            .first()
            .is_some_and(|s| s.connected && s.battery.as_ref().is_some_and(|b| b.level == 77))
    })
    .await;
    p.send(Message::new(m::PING)).await;
    assert_eq!(p.recv().await.unwrap().kind, m::PONG);
    assert_eq!(d.daemon.list()[0].device.name, "Pixel 8");
    // The model is kept for the device picture, control characters stripped.
    assert_eq!(
        d.daemon.model(&d.daemon.list()[0].device.id),
        "Google Pixel 8"
    );

    drop(p);
    eventually(|| !d.daemon.list()[0].connected).await;

    // Paired now: hello works straight away, and pairing data persisted.
    let mut p = Phone::connect(&phone_id, &d).await;
    p.hello(&phone_id).await;
    eventually(|| d.daemon.list()[0].connected).await;
}

#[tokio::test]
async fn phone_paired_elsewhere_in_between_can_pair_again() {
    // Paired with this computer, then with another one (this computer still lists the phone),
    // now back with a new code from this computer: it must pair again, not be dropped.
    let d = desktop().await;
    let phone_id = Identity::generate().unwrap();
    let uri = d.daemon.start_pairing(vec![]);
    let mut p = Phone::connect(&phone_id, &d).await;
    assert_eq!(p.pair(&phone_id, &uri).await.kind, m::PAIR_ACCEPT);
    drop(p);

    // Pairing closed: refused with a reason (not a silent drop), still paired as before.
    let mut p = Phone::connect(&phone_id, &d).await;
    assert_eq!(p.pair(&phone_id, &uri).await.kind, m::PAIR_REJECT);
    drop(p);

    // A new code, but the phone proves an old one: refused.
    d.daemon.start_pairing(vec![]);
    let mut p = Phone::connect(&phone_id, &d).await;
    assert_eq!(p.pair(&phone_id, &uri).await.kind, m::PAIR_REJECT);
    drop(p);

    // The right new code: paired again, then the session runs.
    let fresh = d.daemon.start_pairing(vec![]);
    let mut p = Phone::connect(&phone_id, &d).await;
    assert_eq!(p.pair(&phone_id, &fresh).await.kind, m::PAIR_ACCEPT);
    assert_eq!(p.hello(&phone_id).await.name, "Test Desktop");
    eventually(|| d.daemon.list().len() == 1 && d.daemon.list()[0].connected).await;
}

#[tokio::test]
async fn secret_is_single_use() {
    let d = desktop().await;
    let uri = d.daemon.start_pairing(vec![]);
    let first = Identity::generate().unwrap();
    assert_eq!(
        Phone::connect(&first, &d)
            .await
            .pair(&first, &uri)
            .await
            .kind,
        m::PAIR_ACCEPT
    );
    let second = Identity::generate().unwrap();
    assert_eq!(
        Phone::connect(&second, &d)
            .await
            .pair(&second, &uri)
            .await
            .kind,
        m::PAIR_REJECT
    );
    assert_eq!(d.daemon.list().len(), 1);
}

#[tokio::test]
async fn unknown_device_cannot_skip_pairing() {
    let d = desktop().await;
    d.daemon.start_pairing(vec![]);
    let stranger = Identity::generate().unwrap();
    let mut p = Phone::connect(&stranger, &d).await;
    let h = Hello {
        v: 1,
        id: stranger.device_id(),
        name: "x".into(),
        device_type: DeviceType::Phone,
        caps: vec![],
        model: String::new(),
    };
    p.send(Message::with_body(m::HELLO, &h).unwrap()).await;
    assert_eq!(p.recv().await.unwrap().kind, m::PAIR_REJECT);
    assert!(p.recv().await.is_none(), "connection must be closed");
    assert!(d.daemon.list().is_empty());
}

#[tokio::test]
async fn wrong_proofs_are_rejected_then_rate_limited() {
    let d = desktop().await;
    let uri = d.daemon.start_pairing(vec![]);
    let attacker = Identity::generate().unwrap();
    let mut guess = uri.clone();
    guess.secret = [7; 16];
    for _ in 0..5 {
        let reply = Phone::connect(&attacker, &d)
            .await
            .pair(&attacker, &guess)
            .await;
        assert_eq!(reply.kind, m::PAIR_REJECT);
    }
    // Even the right secret is refused from this address for a minute.
    let reply = Phone::connect(&attacker, &d)
        .await
        .pair(&attacker, &uri)
        .await;
    assert_eq!(reply.kind, m::PAIR_REJECT);
    assert!(reply.body.to_string().contains("too many"));
    assert!(d.daemon.list().is_empty());
}

#[tokio::test]
async fn pairing_closed_means_reject() {
    let d = desktop().await;
    let uri = d.daemon.start_pairing(vec![]);
    d.daemon.cancel_pairing();
    let id = Identity::generate().unwrap();
    assert_eq!(
        Phone::connect(&id, &d).await.pair(&id, &uri).await.kind,
        m::PAIR_REJECT
    );
}

#[tokio::test]
async fn phone_can_unpair_and_unknown_types_get_an_error() {
    let d = desktop().await;
    let uri = d.daemon.start_pairing(vec![]);
    let id = Identity::generate().unwrap();
    let mut p = Phone::connect(&id, &d).await;
    p.pair(&id, &uri).await;
    p.hello(&id).await;
    p.send(Message::new("future.thing")).await;
    let err = p.recv().await.unwrap();
    assert_eq!(err.kind, m::ERROR);
    p.send(Message::new(m::UNPAIR)).await;
    assert!(p.recv().await.is_none());
    eventually(|| d.daemon.list().is_empty()).await;
}

#[tokio::test]
async fn oversized_frame_closes_connection() {
    let d = desktop().await;
    let uri = d.daemon.start_pairing(vec![]);
    let id = Identity::generate().unwrap();
    let mut p = Phone::connect(&id, &d).await;
    p.pair(&id, &uri).await;
    p.hello(&id).await;
    p.stream.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
    assert!(p.recv().await.is_none());
    eventually(|| !d.daemon.list()[0].connected).await;
}

#[tokio::test]
async fn startup_nudge_reaches_disconnected_phone_at_last_address() {
    let d = desktop().await;
    let uri = d.daemon.start_pairing(vec![]);
    let id = Identity::generate().unwrap();
    let mut p = Phone::connect(&id, &d).await;
    p.pair(&id, &uri).await;
    p.hello(&id).await;
    eventually(|| d.daemon.list()[0].connected).await;
    assert!(
        d.daemon.wake_targets().is_empty(),
        "connected phones need no nudge"
    );
    assert_eq!(
        d.daemon.list()[0].device.last_ip.as_deref(),
        Some("127.0.0.1")
    );
    drop(p);
    eventually(|| !d.daemon.list()[0].connected).await;

    let phone_udp = tokio::net::UdpSocket::bind(("127.0.0.1", continuum_proto::DEFAULT_PORT))
        .await
        .unwrap();
    tokio::spawn(continuumd::wake::announce(d.daemon.clone()));
    let mut buf = [0u8; 128];
    let (n, _) = tokio::time::timeout(Duration::from_secs(3), phone_udp.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let expected = format!(
        "{}{}",
        continuumd::wake::PREFIX,
        d.daemon.identity.device_id()
    );
    assert_eq!(&buf[..n], expected.as_bytes());
}

// ---------- file transfer ----------

use continuum_proto::message::{
    DataHello, FileMeta, ShareAccept, ShareOffer, ShareReject, ShareResult,
};

fn sha(data: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .to_vec()
}

fn data_of(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

async fn paired_phone(d: &Desktop) -> (Identity, Phone) {
    let uri = d.daemon.start_pairing(vec![]);
    let id = Identity::generate().unwrap();
    let mut p = Phone::connect(&id, d).await;
    p.pair(&id, &uri).await;
    p.hello(&id).await;
    (id, p)
}

async fn offer(p: &mut Phone, tid: &str, files: &[(&str, usize)]) -> Message {
    let offer = ShareOffer {
        transfer_id: tid.into(),
        files: files
            .iter()
            .map(|(n, s)| FileMeta {
                name: (*n).into(),
                size: *s as u64,
                mime: String::new(),
            })
            .collect(),
    };
    p.send(Message::with_body(m::SHARE_OFFER, &offer).unwrap())
        .await;
    p.recv().await.unwrap()
}

async fn data_conn(id: &Identity, d: &Desktop, token: &str) -> Phone {
    let mut c = Phone::connect(id, d).await;
    c.send(
        Message::with_body(
            m::DATA_HELLO,
            &DataHello {
                token: token.into(),
            },
        )
        .unwrap(),
    )
    .await;
    c
}

async fn result(p: &mut Phone) -> ShareResult {
    let msg = p.recv().await.unwrap();
    assert_eq!(msg.kind, m::SHARE_RESULT);
    msg.body().unwrap()
}

fn downloads(d: &Desktop) -> std::path::PathBuf {
    d.daemon.transfers.dir().to_path_buf()
}

const TID: &str = "0123456789abcdef0123456789abcdef";

#[tokio::test]
async fn files_arrive_verified_with_safe_names() {
    let d = desktop().await;
    let (id, mut p) = paired_phone(&d).await;
    let (a, b) = (data_of(300_000, 1), data_of(5, 2));
    let accept: ShareAccept = offer(
        &mut p,
        TID,
        &[("photo.jpg", a.len()), ("../../.bashrc", b.len())],
    )
    .await
    .body()
    .unwrap();
    assert_eq!(accept.offsets, [0, 0]);
    let mut c = data_conn(&id, &d, &accept.token).await;
    for f in [&a, &b] {
        c.stream.write_all(f).await.unwrap();
        c.stream.write_all(&sha(f)).await.unwrap();
    }
    let r = result(&mut p).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.saved, ["photo.jpg", "bashrc"]);
    assert_eq!(std::fs::read(downloads(&d).join("photo.jpg")).unwrap(), a);
    assert_eq!(std::fs::read(downloads(&d).join("bashrc")).unwrap(), b);
    assert!(!downloads(&d).parent().unwrap().join(".bashrc").exists());

    // Same token again: refused.
    let mut again = data_conn(&id, &d, &accept.token).await;
    again.stream.write_all(&a).await.unwrap();
    assert!(again.recv().await.is_none());
}

// Two threads: on one, the phone's 12 MB write could starve the daemon's handshake of the
// resumed connection (the real daemon is multi-threaded).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_transfer_resumes_from_checkpoint() {
    let d = desktop().await;
    let (id, mut p) = paired_phone(&d).await;
    let big = data_of(20 << 20, 7);
    let accept: ShareAccept = offer(&mut p, TID, &[("video.mp4", big.len())])
        .await
        .body()
        .unwrap();
    let mut c = data_conn(&id, &d, &accept.token).await;
    c.stream.write_all(&big[..10 << 20]).await.unwrap();
    c.stream.shutdown().await.unwrap();
    drop(c);
    assert!(!result(&mut p).await.ok);

    let accept: ShareAccept = offer(&mut p, TID, &[("video.mp4", big.len())])
        .await
        .body()
        .unwrap();
    let from = accept.offsets[0] as usize;
    assert!(
        from >= continuumd::transfer::CHECKPOINT_BYTES as usize && from <= 10 << 20,
        "resume offset {from}"
    );
    let mut c = data_conn(&id, &d, &accept.token).await;
    c.stream.write_all(&big[from..]).await.unwrap();
    c.stream.write_all(&sha(&big)).await.unwrap();
    assert!(result(&mut p).await.ok);
    assert_eq!(std::fs::read(downloads(&d).join("video.mp4")).unwrap(), big);
    assert_eq!(
        std::fs::read_dir(downloads(&d).join(".partial"))
            .unwrap()
            .count(),
        0,
        "partials cleaned up"
    );
}

#[tokio::test]
async fn damaged_file_is_rejected_and_not_saved() {
    let d = desktop().await;
    let (id, mut p) = paired_phone(&d).await;
    let f = data_of(1000, 3);
    let accept: ShareAccept = offer(&mut p, TID, &[("doc.pdf", f.len())])
        .await
        .body()
        .unwrap();
    let mut c = data_conn(&id, &d, &accept.token).await;
    c.stream.write_all(&f).await.unwrap();
    c.stream.write_all(&[0u8; 32]).await.unwrap();
    let r = result(&mut p).await;
    assert!(!r.ok && r.error.unwrap().contains("damaged"));
    assert!(!downloads(&d).join("doc.pdf").exists());
}

#[tokio::test]
async fn same_name_never_overwrites() {
    let d = desktop().await;
    let (id, mut p) = paired_phone(&d).await;
    for (n, tid) in [(1u8, TID), (2u8, "fedcba9876543210fedcba9876543210")] {
        let f = data_of(10, n);
        let accept: ShareAccept = offer(&mut p, tid, &[("a.txt", f.len())])
            .await
            .body()
            .unwrap();
        let mut c = data_conn(&id, &d, &accept.token).await;
        c.stream.write_all(&f).await.unwrap();
        c.stream.write_all(&sha(&f)).await.unwrap();
        assert!(result(&mut p).await.ok);
    }
    assert_eq!(
        std::fs::read(downloads(&d).join("a.txt")).unwrap(),
        data_of(10, 1)
    );
    assert_eq!(
        std::fs::read(downloads(&d).join("a (2).txt")).unwrap(),
        data_of(10, 2)
    );
}

#[tokio::test]
async fn bad_offers_are_rejected() {
    let d = desktop().await;
    let (_, mut p) = paired_phone(&d).await;
    assert_eq!(
        offer(&mut p, "nothex", &[("a", 1)]).await.kind,
        m::SHARE_REJECT
    );
    assert_eq!(offer(&mut p, TID, &[]).await.kind, m::SHARE_REJECT);
    let huge = offer(&mut p, TID, &[("a", usize::MAX / 2)]).await;
    assert_eq!(huge.kind, m::SHARE_REJECT);
    assert!(huge.body.to_string().contains("space"));
}

#[tokio::test]
async fn sender_closing_right_after_last_byte_loses_nothing() {
    // Regression: unread TLS session tickets made the phone's close() reset the connection.
    let d = desktop().await;
    let (id, mut p) = paired_phone(&d).await;
    let f = data_of(3 << 20, 9);
    let accept: ShareAccept = offer(&mut p, TID, &[("last.bin", f.len())])
        .await
        .body()
        .unwrap();
    let mut c = data_conn(&id, &d, &accept.token).await;
    c.stream.write_all(&f).await.unwrap();
    c.stream.write_all(&sha(&f)).await.unwrap();
    c.stream.flush().await.unwrap();
    // Close the TCP socket at once, without TLS close_notify and without reading anything.
    let (tcp, _) = c.stream.into_inner();
    drop(tcp);
    let r = result(&mut p).await;
    assert!(r.ok, "{r:?}");
}

async fn next_progress(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> Progress {
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("no transfer event")
            .unwrap();
        if let Event::Transfer(p) = ev {
            return p;
        }
    }
}

#[tokio::test]
async fn desktop_sends_files_to_phone_resuming_and_queueing() {
    let d = desktop().await;
    let mut events = d.daemon.events.subscribe();
    let uri = d.daemon.start_pairing(vec![]);
    let id = Identity::generate().unwrap();
    let dev = id.device_id();
    let mut p = Phone::connect(&id, &d).await;
    p.pair(&id, &uri).await;
    p.hello_caps(&id, &["battery", m::CAP_SHARE_RECEIVE]).await;

    let data = data_of(700_000, 9);
    let src = d._dir.path().join("report.pdf");
    std::fs::write(&src, &data).unwrap();
    assert!(
        d.daemon
            .send_files(&dev, vec![d._dir.path().into()])
            .await
            .is_err()
    );
    assert!(
        d.daemon
            .send_files("nope", vec![src.clone()])
            .await
            .is_err()
    );

    let tid = d.daemon.send_files(&dev, vec![src.clone()]).await.unwrap();
    let msg = p.recv().await.unwrap();
    assert_eq!(msg.kind, m::SHARE_OFFER);
    let offer: ShareOffer = msg.body().unwrap();
    assert_eq!(offer.transfer_id, tid);
    assert_eq!(offer.files[0].name, "report.pdf");
    assert_eq!(offer.files[0].size, data.len() as u64);

    // The phone already has the first 100 bytes from an earlier attempt.
    let token = "ab".repeat(16);
    let accept = ShareAccept {
        transfer_id: tid.clone(),
        token: token.clone(),
        offsets: vec![100],
    };
    p.send(Message::with_body(m::SHARE_ACCEPT, &accept).unwrap())
        .await;
    assert!(matches!(
        next_progress(&mut events).await,
        Progress::Sending { files: 1, .. }
    ));
    let mut c = data_conn(&id, &d, &token).await;
    let mut got = vec![0u8; data.len() - 100 + 32];
    c.stream.read_exact(&mut got).await.unwrap();
    assert_eq!(&got[..data.len() - 100], &data[100..]);
    assert_eq!(&got[data.len() - 100..], sha(&data));
    drop(c);
    let ok = ShareResult {
        transfer_id: tid.clone(),
        ok: true,
        saved: vec!["report.pdf".into()],
        error: None,
    };
    p.send(Message::with_body(m::SHARE_RESULT, &ok).unwrap())
        .await;
    assert_eq!(
        next_progress(&mut events).await,
        Progress::Sent {
            device: "Pixel 8".into(),
            names: vec!["report.pdf".into()]
        }
    );

    // Phone away: the job waits and is offered when it connects again.
    drop(p);
    eventually(|| !d.daemon.list()[0].connected).await;
    let tid2 = d.daemon.send_files(&dev, vec![src]).await.unwrap();
    assert!(matches!(
        next_progress(&mut events).await,
        Progress::SendQueued { .. }
    ));
    let mut p = Phone::connect(&id, &d).await;
    p.hello_caps(&id, &[m::CAP_SHARE_RECEIVE]).await;
    let offer: ShareOffer = p.recv().await.unwrap().body().unwrap();
    assert_eq!(offer.transfer_id, tid2);
    // A phone that can't receive is told so instead of getting offers.
    let reject = ShareReject {
        transfer_id: tid2,
        reason: "storage full".into(),
    };
    p.send(Message::with_body(m::SHARE_REJECT, &reject).unwrap())
        .await;
    assert!(
        matches!(next_progress(&mut events).await, Progress::SendFailed { reason, .. } if reason == "storage full")
    );
}

#[tokio::test]
async fn old_phone_without_receive_capability_is_refused() {
    let d = desktop().await;
    let (id, _p) = paired_phone(&d).await;
    let err = d
        .daemon
        .send_files(&id.device_id(), vec![d._dir.path().join("x")])
        .await
        .unwrap_err();
    assert!(err.contains("update Continuum"), "{err}");
}

#[tokio::test]
async fn notifications_from_desktop_mirroring_apps_are_dropped() {
    let d = desktop().await;
    let phone_id = Identity::generate().unwrap();
    let uri = PairUri::parse(&d.daemon.start_pairing(vec!["127.0.0.1".into()]).to_uri()).unwrap();
    let mut p = Phone::connect(&phone_id, &d).await;
    p.pair(&phone_id, &uri).await;
    p.hello(&phone_id).await;
    for (key, pkg) in [("k1", "org.kde.kdeconnect_tp"), ("k2", "com.whatsapp")] {
        let body = serde_json::json!({ "key": key, "pkg": pkg, "app": "x", "title": "Hi", "text": "there" });
        p.send(Message {
            kind: m::NOTIF_POSTED.into(),
            body,
        })
        .await;
    }
    let id = d.daemon.list()[0].device.id.clone();
    eventually(|| !d.daemon.notifications.list(&id).is_empty()).await;
    // Only WhatsApp's: KDE Connect shows our own notifications, so mirroring it would loop.
    let keys: Vec<String> = d
        .daemon
        .notifications
        .list(&id)
        .into_iter()
        .map(|n| n.key)
        .collect();
    assert_eq!(keys, ["k2"]);
}

impl Phone {
    /// Next frame including pings, or `None` if nothing came within `wait`.
    async fn frame_within(&mut self, wait: Duration) -> Option<Message> {
        let mut buf = [0u8; 4096];
        let until = tokio::time::Instant::now() + wait;
        loop {
            if let Some(msg) = self.dec.next_message().unwrap() {
                return Some(msg);
            }
            let n = tokio::time::timeout_at(until, self.stream.read(&mut buf))
                .await
                .ok()?
                .ok()?;
            if n == 0 {
                return None;
            }
            self.dec.push(&buf[..n]);
        }
    }
}

#[tokio::test]
async fn idle_phone_gets_slow_pings_and_a_probe_when_the_user_acts() {
    let d = desktop().await;
    let uri = d.daemon.start_pairing(vec![]);
    let id = Identity::generate().unwrap();
    let mut p = Phone::connect(&id, &d).await;
    p.pair(&id, &uri).await;
    let hello = p.hello_caps(&id, &["battery", "find"]).await;
    assert!(hello.caps.iter().any(|c| c == m::CAP_PRESENCE));
    p.send(Message::with_body(m::PRESENCE, &m::Presence { active: false }).unwrap())
        .await;
    // At most one more ping from the fast pace, then quiet (slow pings are 30 s apart).
    if let Some(msg) = p.frame_within(Duration::from_secs(4)).await {
        assert_eq!(msg.kind, m::PING);
    }
    p.send(Message::new(m::PONG)).await;
    assert!(p.frame_within(Duration::from_secs(5)).await.is_none());
    assert!(d.daemon.list()[0].connected);

    // The user rings the phone: it gets the command and a ping it must answer quickly.
    let dev = d.daemon.list()[0].device.id.clone();
    d.daemon
        .command(&dev, "find.ring", serde_json::json!({}))
        .await
        .unwrap();
    let mut kinds = vec![];
    while let Some(msg) = p.frame_within(Duration::from_secs(1)).await {
        kinds.push(msg.kind);
    }
    assert!(kinds.iter().any(|k| k == "find.ring"), "{kinds:?}");
    assert!(kinds.iter().any(|k| k == m::PING), "{kinds:?}");
    // No answer: the phone counts as gone within seconds, not after the slow timeout.
    let started = std::time::Instant::now();
    eventually_within(Duration::from_secs(8), || !d.daemon.list()[0].connected).await;
    assert!(started.elapsed() < Duration::from_secs(6));
}

async fn eventually_within(limit: Duration, mut check: impl FnMut() -> bool) {
    let until = std::time::Instant::now() + limit;
    while std::time::Instant::now() < until {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("condition not reached");
}

/// The phone's side of one raw download: answers the next `files.fetch` with `size` bytes from
/// where the desktop has them already, and opens the data connection. Returns that and `from`.
async fn answer_fetch(id: &Identity, d: &Desktop, p: &mut Phone, size: usize) -> (Phone, usize) {
    let ask = loop {
        let msg = p.recv().await.expect("files.fetch");
        if msg.kind == "files.fetch" {
            break msg.body;
        }
    };
    let from = ask.get("from").and_then(|f| f.as_u64()).unwrap_or(0);
    p.send(Message {
        kind: "files.fetch.reply".into(),
        body: serde_json::json!({
            "req": ask["req"], "name": "big.bin", "size": size,
            "parts": size.div_ceil(512 * 1024), "raw": true, "from": from,
        }),
    })
    .await;
    let data = data_conn(id, d, ask["token"].as_str().unwrap()).await;
    (data, from as usize)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_download_is_noticed_and_goes_on_even_if_the_file_changed() {
    let d = desktop().await;
    let (id, _old) = paired_phone(&d).await;
    let caps = [m::CAP_FILES, m::CAP_FETCH_RAW];
    let dir = tempfile::tempdir().unwrap();
    let fetch = || {
        let (daemon, device) = (d.daemon.clone(), id.device_id());
        let dest = continuumd::phone::Destination {
            dir: dir.path().to_owned(),
            prefix: String::new(),
        };
        let body = serde_json::json!({ "path": "big.bin" });
        tokio::spawn(async move { daemon.fetch(&device, "files.fetch", body, dest).await })
    };
    let (old, new) = (data_of(3_000_000, 1), data_of(3_000_000, 2));

    // The phone's main connection ends and the data connection goes silent without closing.
    let mut p = Phone::connect(&id, &d).await;
    p.hello_caps(&id, &caps).await;
    let job = fetch();
    let (mut data, from) = answer_fetch(&id, &d, &mut p, old.len()).await;
    assert_eq!(from, 0);
    data.stream.write_all(&old[..2_000_000]).await.unwrap();
    data.stream.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(p);
    let got = tokio::time::timeout(Duration::from_secs(12), job)
        .await
        .expect("noticed soon")
        .unwrap();
    assert_eq!(got.unwrap_err(), "the phone disconnected");
    drop(data);

    // Back again, but the file is another one of the same size: found out, then all of it.
    let mut p = Phone::connect(&id, &d).await;
    p.hello_caps(&id, &caps).await;
    eventually(|| std::fs::read_dir(dir.path()).unwrap().count() == 1).await;
    let job = fetch();
    for expected in [2_000_000, 0] {
        let (mut data, from) = answer_fetch(&id, &d, &mut p, new.len()).await;
        assert_eq!(from, expected);
        data.stream.write_all(&new[from..]).await.unwrap();
        data.stream.write_all(&sha(&new)).await.unwrap();
        data.stream.flush().await.unwrap();
    }
    let path = job.await.unwrap().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), new);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
