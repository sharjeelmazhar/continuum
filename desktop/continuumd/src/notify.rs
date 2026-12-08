//! Desktop notifications for transfers (freedesktop Notifications over D-Bus), with
//! "Open" and "Show in Files" actions.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use zbus::Variant as Value;
use zbus::{Connection, proxy};

use crate::state::Daemon;
use crate::transfer::Progress;
use continuum_proto::message::PhoneNotification;

const APP_ID: &str = "io.github.sharjeelmazhar.Continuum";

#[proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;

    fn close_notification(&self, id: u32) -> zbus::Result<()>;

    fn get_capabilities(&self) -> zbus::Result<Vec<String>>;

    /// KDE Plasma: text typed into a notification's inline reply field.
    #[zbus(signal)]
    fn notification_replied(&self, id: u32, text: &str) -> zbus::Result<()>;

    /// reason 2 = dismissed by the user.
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: &str) -> zbus::Result<()>;

    /// Sent just before `ActionInvoked`, so the window we open can take the focus.
    #[zbus(signal)]
    fn activation_token(&self, id: u32, activation_token: &str) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.FileManager1",
    default_service = "org.freedesktop.FileManager1",
    default_path = "/org/freedesktop/FileManager1"
)]
trait FileManager1 {
    fn show_items(&self, uris: &[&str], startup_id: &str) -> zbus::Result<()>;
}

pub struct Notifier {
    conn: Connection,
    proxy: NotificationsProxy<'static>,
    /// Notification id → files it is about, for its action buttons.
    files: Mutex<HashMap<u32, Vec<PathBuf>>>,
    /// Device name → its "Receiving…" notification, replaced when the transfer ends.
    in_progress: Mutex<HashMap<String, u32>>,
    /// "device/key" of a phone notification → our popup for it.
    phone: Mutex<HashMap<String, u32>>,
    /// Popup → (device id, phone notification key), for its Reply and action buttons.
    popups: Mutex<HashMap<u32, (String, String)>>,
    /// Popup (or its "muted" confirmation) → (mute key, app label), for Mute and Undo.
    muting: Mutex<HashMap<u32, (String, String)>>,
    tokens: Mutex<HashMap<u32, String>>,
    /// Live progress notifications we opened for transfers (closed when they end); 0 while a
    /// share's own notification shows the progress.
    live: Mutex<HashMap<String, u32>>,
    /// Notifications the server closed (the user cleared them, "Clear all", expired): a running
    /// transfer's progress comes back as one new notification instead of replacing a gone one.
    closed: Mutex<std::collections::HashSet<u32>>,
    /// "device/key" → when the user replied to it from the desktop, and the texts its echo may
    /// show (the text before, the reply): the app's repost of them doesn't pop up again.
    replied: Mutex<HashMap<String, (std::time::Instant, Vec<String>)>>,
    /// "device/key" → the text of our popup for it.
    texts: Mutex<HashMap<String, String>>,
    daemon: Arc<Daemon>,
}

/// The running notifier, for D-Bus callers (the GNOME Shell extension's inline reply).
pub static NOTIFIER: std::sync::OnceLock<Arc<Notifier>> = std::sync::OnceLock::new();

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Notifier {
    pub async fn new(conn: &Connection, daemon: Arc<Daemon>) -> zbus::Result<Arc<Self>> {
        let proxy = NotificationsProxy::new(conn).await?;
        let me = Arc::new(Self {
            conn: conn.clone(),
            proxy: proxy.clone(),
            files: Mutex::new(HashMap::new()),
            in_progress: Mutex::new(HashMap::new()),
            phone: Mutex::new(HashMap::new()),
            popups: Mutex::new(HashMap::new()),
            muting: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            live: Mutex::new(HashMap::new()),
            closed: Mutex::new(Default::default()),
            replied: Mutex::new(HashMap::new()),
            texts: Mutex::new(HashMap::new()),
            daemon,
        });
        let mut replies = proxy.receive_notification_replied().await?;
        let weak = Arc::downgrade(&me);
        tokio::spawn(async move {
            while let Some(signal) = replies.next().await {
                if let (Ok(args), Some(me)) = (signal.args(), weak.upgrade()) {
                    let _ = me.reply_to(args.id, args.text).await;
                }
            }
        });
        let mut closed = proxy.receive_notification_closed().await?;
        let weak = Arc::downgrade(&me);
        tokio::spawn(async move {
            while let Some(signal) = closed.next().await {
                let (Ok(args), Some(me)) = (signal.args(), weak.upgrade()) else {
                    continue;
                };
                let mut c = locked(&me.closed);
                if c.len() > 500 {
                    c.clear();
                }
                c.insert(args.id);
            }
        });
        let weak = Arc::downgrade(&me);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(PROGRESS_EVERY);
            loop {
                tick.tick().await;
                let Some(me) = weak.upgrade() else { break };
                me.update_progress().await;
            }
        });
        let mut tokens = proxy.receive_activation_token().await?;
        let weak = Arc::downgrade(&me);
        tokio::spawn(async move {
            while let Some(signal) = tokens.next().await {
                if let (Ok(args), Some(me)) = (signal.args(), weak.upgrade()) {
                    let mut g = locked(&me.tokens);
                    if g.len() > 50 {
                        g.clear();
                    }
                    g.insert(args.id, args.activation_token.to_owned());
                }
            }
        });
        let mut actions = proxy.receive_action_invoked().await?;
        let weak = Arc::downgrade(&me);
        tokio::spawn(async move {
            while let Some(signal) = actions.next().await {
                let (Ok(args), Some(me)) = (signal.args(), weak.upgrade()) else {
                    continue;
                };
                let files = me
                    .files
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&args.id)
                    .cloned();
                if let Some(files) = files {
                    me.act(args.action_key, &files).await;
                } else if matches!(args.action_key, "mute" | "mute-always" | "unmute") {
                    me.mute_action(args.id, args.action_key).await;
                } else {
                    me.phone_action(args.id, args.action_key).await;
                }
            }
        });
        Ok(me)
    }

    async fn act(&self, action: &str, files: &[PathBuf]) {
        match (action, files) {
            ("show", _) => {
                let uris: Vec<String> = files.iter().map(|p| file_uri(p)).collect();
                let uris: Vec<&str> = uris.iter().map(String::as_str).collect();
                if let Ok(fm) = FileManager1Proxy::new(&self.conn).await
                    && fm.show_items(&uris, "").await.is_ok()
                {
                    return;
                }
                if let Some(dir) = files.first().and_then(|p| p.parent()) {
                    open(dir);
                }
            }
            (_, [one]) => open(one),
            (_, many) => {
                if let Some(dir) = many.first().and_then(|p| p.parent()) {
                    open(dir);
                }
            }
        }
    }

    async fn show(
        &self,
        replaces: u32,
        summary: &str,
        body: &str,
        actions: &[&str],
    ) -> Option<u32> {
        let hints = HashMap::from([("desktop-entry", Value::from(APP_ID))]);
        self.proxy
            .notify(
                "Continuum",
                replaces,
                APP_ID,
                summary,
                body,
                actions,
                hints,
                -1,
            )
            .await
            .ok()
    }

    /// Keeps one quiet notification per running transfer (in the notification list, no popup)
    /// up to date: "45% · 60 MB of 188 MB · 8.1 MB/s · 15 s left". Cleared by the user, it
    /// comes back with the next update while the transfer runs (one notification, never more).
    pub(crate) async fn update_progress(&self) {
        let rows = crate::activity::ACTIVITY.list();
        if rows.is_empty() && locked(&self.live).is_empty() {
            return;
        }
        let names: HashMap<String, String> = self
            .daemon
            .list()
            .into_iter()
            .map(|s| (s.device.id, s.device.name))
            .collect();
        let mut seen = Vec::new();
        for r in rows {
            let device = names.get(&r.device).cloned().unwrap_or_default();
            // Shares already have a "Receiving…"/"Sending…" notification: update that one.
            let share_key = if r.up {
                format!("send:{device}")
            } else {
                device.clone()
            };
            let key = format!("{}:{}:{}", r.up, r.device, r.name);
            seen.push(key.clone());
            let mine = locked(&self.live).get(&key).copied().unwrap_or(0);
            let theirs = locked(&self.in_progress).get(&share_key).copied();
            let summary = if r.up {
                format!("Sending {} to {device}", r.name)
            } else {
                format!("Receiving {} from {device}", r.name)
            };
            let body = progress_text(r.done, r.total, r.rate);
            let mut current = theirs.unwrap_or(mine);
            if current != 0 && locked(&self.closed).remove(&current) {
                // Gone from the screen: show it again as a new one.
                current = 0;
            }
            // Always keep the id the server returns: it opens a new notification (new id) when
            // the old one is gone, and replacing a gone id again would add one every update.
            let Some(id) = self.show_quiet(current, &summary, &body).await else {
                continue;
            };
            if theirs.is_some() {
                locked(&self.in_progress).insert(share_key, id);
                // Owned by the share: it becomes "Sent …"/"Received …", never closed here.
                locked(&self.live).insert(key, 0);
            } else {
                locked(&self.live).insert(key, id);
            }
        }
        let gone: Vec<u32> = {
            let mut live = locked(&self.live);
            let ids = live
                .iter()
                .filter(|(k, id)| !seen.contains(k) && **id != 0)
                .map(|(_, id)| *id)
                .collect();
            live.retain(|k, _| seen.contains(k));
            ids
        };
        for id in gone {
            let _ = self.proxy.close_notification(id).await;
        }
    }

    /// Low urgency: listed in the notification menu, no popup, and no sound on updates.
    async fn show_quiet(&self, replaces: u32, summary: &str, body: &str) -> Option<u32> {
        let hints = HashMap::from([
            ("desktop-entry", Value::from(APP_ID)),
            ("urgency", Value::from(0u8)),
            ("suppress-sound", Value::from(true)),
        ]);
        self.proxy
            .notify("Continuum", replaces, APP_ID, summary, body, &[], hints, 0)
            .await
            .ok()
    }

    fn take_in_progress(&self, key: &str) -> u32 {
        self.in_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)
            .unwrap_or(0)
    }

    /// The notification server has a reply field of its own (KDE Plasma). Asked each time: the
    /// server may have started (or changed) after us.
    async fn inline_reply(&self) -> bool {
        self.proxy
            .get_capabilities()
            .await
            .is_ok_and(|c| c.iter().any(|c| c == "inline-reply"))
    }

    /// Answers the phone notification behind our popup `id` with `text` (typed into the
    /// popup itself: KDE's reply field or the GNOME Shell extension's).
    pub async fn reply_to(&self, id: u32, text: &str) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("nothing to send".into());
        }
        let (device, key) = locked(&self.popups)
            .get(&id)
            .cloned()
            .ok_or("that notification is gone")?;
        let text: String = text.chars().take(5000).collect();
        let body = serde_json::json!({ "key": key, "text": text });
        self.daemon.command(&device, "notif.reply", body).await?;
        self.daemon.emit(crate::state::Event::Phone {
            device,
            kind: "notif.replied".into(),
            body: serde_json::json!({ "key": key, "text": text }).to_string(),
        });
        Ok(())
    }

    /// A button on a phone notification's popup: Reply, one of the phone's own buttons, or
    /// the popup itself (opens the Notifications page).
    async fn phone_action(&self, id: u32, action: &str) {
        let Some((device, key)) = locked(&self.popups).get(&id).cloned() else {
            return;
        };
        let token = locked(&self.tokens).remove(&id);
        if action == "reply" || action == "inline-reply" {
            self.activate_app(
                "quick-reply",
                Some(&format!("{device}\n{key}")),
                token,
                true,
            )
            .await;
        } else if let Some(i) = action
            .strip_prefix("act")
            .and_then(|i| i.parse::<u32>().ok())
        {
            let body = serde_json::json!({ "key": key, "index": i });
            if let Err(e) = self.daemon.command(&device, "notif.action", body).await {
                tracing::info!("notification action failed: {e}");
            }
        } else {
            self.activate_app("select-device", Some(&device), token.clone(), false)
                .await;
            self.activate_app("show-page", Some("notifications"), token, false)
                .await;
        }
    }

    /// Mute buttons: "Mute 1 Hour" on a phone popup, then "Undo" / "Mute Always" on the
    /// confirmation that replaces it.
    async fn mute_action(&self, id: u32, action: &str) {
        let Some((key, name)) = locked(&self.muting).get(&id).cloned() else {
            return;
        };
        let mutes = &self.daemon.mutes;
        let (summary, body, buttons): (String, &str, &[&str]) = match action {
            "mute" => {
                mutes.mute(&key, &name, MUTE_BUTTON.as_secs());
                (
                    format!("{name} muted for 1 hour"),
                    "Its phone notifications won't pop up on this computer. They still show in Continuum.",
                    &["unmute", "Undo", "mute-always", "Mute Always"],
                )
            }
            "mute-always" => {
                mutes.mute(&key, &name, crate::mutes::FOREVER);
                (
                    format!("{name} muted"),
                    "Until you unmute it in Continuum → Notifications.",
                    &["unmute", "Undo"],
                )
            }
            _ => {
                mutes.mute(&key, &name, 0);
                (format!("{name} unmuted"), "", &[])
            }
        };
        self.mutes_changed();
        let hints = HashMap::from([
            ("desktop-entry", Value::from(APP_ID)),
            ("transient", Value::from(true)),
            ("urgency", Value::from(0u8)),
        ]);
        let shown = self
            .proxy
            .notify(
                "Continuum",
                0,
                APP_ID,
                &summary,
                body,
                buttons,
                hints,
                if buttons.is_empty() { 3000 } else { -1 },
            )
            .await;
        if let Ok(new) = shown {
            let mut m = locked(&self.muting);
            if m.len() > 500 {
                m.clear();
            }
            m.insert(new, (key, name));
        }
    }

    /// Tells the app (Notifications page) that the paused/muted state changed.
    pub fn mutes_changed(&self) {
        self.daemon.emit(crate::state::Event::Phone {
            device: String::new(),
            kind: "mutes.changed".into(),
            body: "{}".into(),
        });
    }

    /// Runs an action of the Continuum app (org.gtk.Actions), starting the app if needed;
    /// with `background`, a freshly started app shows no main window.
    async fn activate_app(
        &self,
        action: &str,
        param: Option<&str>,
        token: Option<String>,
        background: bool,
    ) {
        let params: Vec<Value<'_>> = param.map(Value::from).into_iter().collect();
        let mut platform = HashMap::<&str, Value<'_>>::new();
        if let Some(t) = &token {
            platform.insert("activation-token", Value::from(t.as_str()));
        }
        for attempt in 0..40 {
            let call = self
                .conn
                .call_method(
                    Some(APP_ID),
                    "/io/github/sharjeelmazhar/Continuum",
                    Some("org.gtk.Actions"),
                    "Activate",
                    &(action, &params, &platform),
                )
                .await;
            if call.is_ok() {
                return;
            }
            if attempt == 0 {
                let ui = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("continuum-ui")))
                    .filter(|p| p.exists())
                    .map(PathBuf::into_os_string)
                    .unwrap_or_else(|| "continuum-ui".into());
                let mut cmd = std::process::Command::new(ui);
                if background {
                    cmd.env("CONTINUUM_BACKGROUND", "1");
                }
                if let Some(t) = &token {
                    cmd.env("XDG_ACTIVATION_TOKEN", t);
                }
                if cmd.spawn().is_err() {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }

    /// The user answered a phone notification from the desktop: its popup goes away, and so
    /// does the app's repost with the reply in it.
    pub async fn on_replied(&self, device: &str, key: &str, reply: &str) {
        let slot = format!("{device}/{key}");
        let before = locked(&self.texts).get(&slot).cloned().unwrap_or_default();
        {
            let mut r = locked(&self.replied);
            r.retain(|_, (t, _)| t.elapsed() < REPLY_ECHO);
            r.insert(
                slot,
                (
                    std::time::Instant::now(),
                    vec![before, reply.trim().to_owned()],
                ),
            );
        }
        self.on_phone_notification_removed(device, key).await;
    }

    /// Closes our popup for a phone notification that went away on the phone.
    pub async fn on_phone_notification_removed(&self, device: &str, key: &str) {
        let id = self
            .phone
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&format!("{device}/{key}"));
        if let Some(id) = id {
            locked(&self.popups).remove(&id);
            let _ = self.proxy.close_notification(id).await;
        }
    }

    /// Pops up a notification that arrived on a phone (not the ones it lists after connecting,
    /// nor unchanged reposts), replacing our earlier popup for the same one.
    pub async fn on_phone_notification(
        &self,
        device_id: &str,
        device: &str,
        n: &PhoneNotification,
    ) {
        if n.own {
            // Answered on the phone (or by us): the desktop copy has done its job.
            self.on_phone_notification_removed(device_id, &n.key).await;
            return;
        }
        if n.silent || !self.daemon.mutes.allows(&n.pkg, &n.app) {
            return;
        }
        let slot = format!("{device_id}/{}", n.key);
        if locked(&self.replied)
            .get(&slot)
            .is_some_and(|(t, echoes)| t.elapsed() < REPLY_ECHO && is_echo(echoes, &n.text))
        {
            return;
        }
        let replaces = self
            .phone
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&slot)
            .copied()
            .unwrap_or(0);
        let icon = app_icon(n).unwrap_or_else(|| APP_ID.to_owned());
        let summary = match (n.app.as_str(), n.title.as_str()) {
            (app, "") => app.to_owned(),
            (_, title) => title.to_owned(),
        };
        let body = format!(
            "{} · {}\n{}",
            glib_escape(&n.app),
            glib_escape(device),
            glib_escape(&n.text)
        );
        let mut hints = HashMap::from([("desktop-entry", Value::from(APP_ID))]);
        let mut actions = vec!["default".to_owned(), "Open".to_owned()];
        if n.reply && self.inline_reply().await {
            // Plasma shows a reply field right in the notification.
            actions.extend(["inline-reply".to_owned(), "Reply".to_owned()]);
            hints.insert("x-kde-reply-placeholder-text", Value::from("Reply…"));
            hints.insert("x-kde-reply-submit-button-text", Value::from("Send"));
        } else if n.reply {
            // GNOME: our Shell extension turns this button into a reply field.
            actions.extend(["reply".to_owned(), "Reply".to_owned()]);
        }
        for (i, title) in n.actions.iter().enumerate() {
            actions.extend([format!("act{i}"), title.clone()]);
        }
        // GNOME shows the first three buttons: Mute stays among them.
        let at = 2 + 2 * ((actions.len() - 2) / 2).min(2);
        actions.splice(at..at, ["mute".to_owned(), "Mute 1 Hour".to_owned()]);
        let actions: Vec<&str> = actions.iter().map(String::as_str).collect();
        if let Ok(id) = self
            .proxy
            .notify(
                "Continuum",
                replaces,
                &icon,
                &summary,
                &body,
                &actions,
                hints,
                -1,
            )
            .await
        {
            {
                let mut p = locked(&self.popups);
                if p.len() > 500 {
                    p.clear();
                }
                p.insert(id, (device_id.to_owned(), n.key.clone()));
            }
            {
                let mut m = locked(&self.muting);
                if m.len() > 500 {
                    m.clear();
                }
                let label = if n.app.is_empty() { &summary } else { &n.app };
                m.insert(id, (crate::mutes::app_key(&n.pkg, &n.app), label.clone()));
            }
            tracing::debug!("popup {id} for {slot}");
            {
                let mut t = locked(&self.texts);
                if t.len() > 500 {
                    t.clear();
                }
                t.insert(slot.clone(), n.text.clone());
            }
            let mut g = locked(&self.phone);
            if g.len() > 500 {
                g.clear();
            }
            g.insert(slot, id);
        }
    }

    pub async fn on_transfer(&self, p: &Progress) {
        match p {
            Progress::Started {
                device,
                files,
                bytes,
            } => {
                let summary = if *files == 1 {
                    format!("Receiving a file from {device}")
                } else {
                    format!("Receiving {files} files from {device}")
                };
                if let Some(id) = self.show(0, &summary, &human_size(*bytes), &[]).await {
                    self.in_progress
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(device.clone(), id);
                }
            }
            Progress::Finished { device, saved } => {
                let replaces = self
                    .in_progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(device)
                    .unwrap_or(0);
                let summary = match saved.as_slice() {
                    [one] => format!(
                        "Received {}",
                        one.file_name()
                            .map(|n| n.to_string_lossy())
                            .unwrap_or_default()
                    ),
                    many => format!("Received {} files", many.len()),
                };
                let folder = saved
                    .first()
                    .and_then(|p| p.parent())
                    .map(|d| d.display().to_string())
                    .unwrap_or_default();
                // Bodies are markup: names from the phone are escaped.
                let body = format!(
                    "From {} · saved in {}",
                    glib_escape(device),
                    glib_escape(&folder)
                );
                let actions = ["default", "Open", "open", "Open", "show", "Show in Files"];
                if let Some(id) = self.show(replaces, &summary, &body, &actions).await {
                    self.files
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(id, saved.clone());
                }
            }
            Progress::SendQueued { device } => {
                self.show(
                    0,
                    &format!("Will send to {device} when it connects"),
                    "Files go out automatically as soon as the phone is back on this network.",
                    &[],
                )
                .await;
            }
            Progress::Sending { device, files } => {
                let summary = if *files == 1 {
                    format!("Sending a file to {device}")
                } else {
                    format!("Sending {files} files to {device}")
                };
                let replaces = self.take_in_progress(&format!("send:{device}"));
                if let Some(id) = self.show(replaces, &summary, "", &[]).await {
                    self.in_progress
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(format!("send:{device}"), id);
                }
            }
            Progress::Sent { device, names } => {
                let replaces = self.take_in_progress(&format!("send:{device}"));
                let summary = match names.as_slice() {
                    [one] => format!("Sent {one}"),
                    many => format!("Sent {} files", many.len()),
                };
                self.show(
                    replaces,
                    &summary,
                    &format!("To {} · in Downloads/Continuum", glib_escape(device)),
                    &[],
                )
                .await;
            }
            Progress::SendFailed { device, reason } => {
                let replaces = self.take_in_progress(&format!("send:{device}"));
                self.show(
                    replaces,
                    &format!("Couldn't send files to {device}"),
                    &glib_escape(reason),
                    &[],
                )
                .await;
            }
            Progress::Failed { device, reason } => {
                let replaces = self
                    .in_progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(device)
                    .unwrap_or(0);
                self.show(
                    replaces,
                    &format!("Couldn't receive files from {device}"),
                    &glib_escape(reason),
                    &[],
                )
                .await;
            }
        }
    }
}

/// Where the icon of the phone app `pkg` is cached.
pub fn icon_path(pkg: &str) -> Option<std::path::PathBuf> {
    let name: String = pkg
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_')
        .collect();
    let name = name.trim_start_matches('.');
    if name.is_empty() {
        return None;
    }
    Some(
        crate::sysinfo::cache_dir()
            .join("icons")
            .join(format!("{name}.png")),
    )
}

/// Saves the app icon the phone sent (once per app) and returns its path. Newer phones send
/// each app's icon once per connection: then the saved one is used.
fn app_icon(n: &PhoneNotification) -> Option<String> {
    use base64::Engine;
    let path = icon_path(&n.pkg)?;
    if n.icon.is_empty() {
        return path.exists().then(|| path.to_string_lossy().into_owned());
    }
    if !path.exists() {
        let png = base64::engine::general_purpose::STANDARD
            .decode(&n.icon)
            .ok()?;
        if !png.starts_with(b"\x89PNG") {
            return None;
        }
        std::fs::create_dir_all(path.parent()?).ok()?;
        crate::store::write_atomic(&path, &png).ok()?;
    }
    Some(path.to_string_lossy().into_owned())
}

/// Notification bodies may contain markup; phone text is shown as plain text.
fn glib_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn open(path: &Path) {
    let opened = std::process::Command::new("gio")
        .arg("open")
        .arg(path)
        .spawn()
        .is_ok();
    if !opened {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

/// `file://` URI with everything but unreserved characters and `/` percent-encoded.
pub(crate) fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// How long a popup's "Mute 1 Hour" button mutes its app.
const MUTE_BUTTON: std::time::Duration = std::time::Duration::from_secs(3600);
const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
/// After a reply from the desktop, how long the phone's repost of that chat (unchanged, or
/// showing the reply) stays quiet. A new message from the other person always shows. Phones
/// from 0.5.12 also mark such reposts `own` and clear them themselves.
const REPLY_ECHO: std::time::Duration = std::time::Duration::from_secs(20);

/// Whether a phone notification's new text only repeats what was there before the reply, or
/// the reply itself (some apps show "You: reply").
fn is_echo(echoes: &[String], text: &str) -> bool {
    let text = text.trim();
    echoes
        .iter()
        .filter(|e| !e.is_empty())
        .any(|e| text == e || text.ends_with(&format!(": {e}")))
}

/// "45% · 60 MB of 188 MB · 8.1 MB/s · 15 s left": the speed of the last few seconds and the
/// time left at that speed, once it can be measured.
pub(crate) fn progress_text(done: u64, total: u64, rate: u64) -> String {
    let pct = (u128::from(done) * 100)
        .checked_div(u128::from(total))
        .unwrap_or(0)
        .min(100);
    let mut s = format!("{pct}% · {} of {}", human_size(done), human_size(total));
    if total > 0 && done >= total {
        s.push_str(" · finishing");
    } else if rate > 0 {
        let left = total.saturating_sub(done).div_ceil(rate);
        s.push_str(&format!(" · {}/s", human_size(rate)));
        if left < 100 * 3600 {
            s.push_str(&format!(" · {} left", time_left(left)));
        }
    }
    s
}

fn time_left(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs} s"),
        60..=3599 => format!("{} min {} s", secs / 60, secs % 60),
        _ => format!("{} h {} min", secs / 3600, secs / 60 % 60),
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} bytes");
    }
    let mut v = bytes as f64;
    let mut unit = "";
    for u in UNITS {
        v /= 1000.0;
        unit = u;
        if v < 1000.0 {
            break;
        }
    }
    format!("{v:.1} {unit}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_repost_of_the_old_text_or_the_reply_is_an_echo() {
        let echoes = vec!["Are you coming?".to_owned(), "Yes".to_owned()];
        assert!(super::is_echo(&echoes, "Are you coming?"));
        assert!(super::is_echo(&echoes, "Yes"));
        assert!(super::is_echo(&echoes, "You: Yes"));
        assert!(!super::is_echo(&echoes, "Great, see you"));
        assert!(!super::is_echo(&echoes, "Yes please, bring cake"));
        // Nothing known before (popup never shown): only the reply counts.
        assert!(!super::is_echo(&[String::new(), "ok".into()], ""));
    }

    use super::*;

    #[test]
    fn uris_and_sizes() {
        assert_eq!(
            file_uri(Path::new("/home/u/My File#1.jpg")),
            "file:///home/u/My%20File%231.jpg"
        );
        assert_eq!(human_size(512), "512 bytes");
        assert_eq!(human_size(1_500_000), "1.5 MB");
        assert_eq!(human_size(4_200_000_000), "4.2 GB");
    }

    #[test]
    fn progress_bodies() {
        assert_eq!(progress_text(0, 0, 0), "0% · 0 bytes of 0 bytes");
        assert_eq!(
            progress_text(60_000_000, 188_000_000, 8_100_000),
            "31% · 60.0 MB of 188.0 MB · 8.1 MB/s · 16 s left"
        );
        // Not measured yet or stalled: no speed, no made-up time.
        assert_eq!(
            progress_text(60_000_000, 188_000_000, 0),
            "31% · 60.0 MB of 188.0 MB"
        );
        // All bytes there, being checked.
        assert_eq!(
            progress_text(5_000, 5_000, 0),
            "100% · 5.0 KB of 5.0 KB · finishing"
        );
        // Huge sizes don't overflow.
        assert!(progress_text(u64::MAX / 2, u64::MAX, 1).starts_with("49% · "));
        // A crawl doesn't promise days: speed only.
        assert!(progress_text(0, 1_000_000_000, 10).ends_with("10 bytes/s"));
        assert!(progress_text(1, 7_200_000_000, 1_000_000).ends_with("2 h 0 min left"));
    }
}
