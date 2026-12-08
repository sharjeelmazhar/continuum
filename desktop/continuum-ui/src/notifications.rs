//! Notifications page: what is in the phone's notification shade, with dismiss, quick reply
//! and the notification's own buttons; plus pausing them all, or muting single apps, on this
//! computer (the daemon holds back their popups, the list here still shows them).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use adw::prelude::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use gtk::gio;
use serde::Deserialize;

use crate::ctx::{self, Ctx};

#[derive(Debug, Clone, Deserialize)]
struct Notification {
    key: String,
    #[serde(default)]
    pkg: String,
    #[serde(default)]
    app: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    time: i64,
    #[serde(default)]
    icon: String,
    #[serde(default)]
    reply: bool,
    #[serde(default)]
    actions: Vec<String>,
}

/// "Until I turn them back on" (the daemon's `FOREVER`).
const FOREVER: u64 = u64::MAX;
/// Menu value for "Until 8 AM", turned into seconds when chosen (menus can be old).
const MORNING: u64 = u64::MAX - 1;

fn seconds(v: u64) -> u64 {
    if v == MORNING { to_morning() } else { v }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct MutedApp {
    #[serde(default)]
    name: String,
    until: u64,
}

/// The daemon's `Mutes` JSON.
#[derive(Debug, Clone, Default, Deserialize)]
struct Mutes {
    #[serde(default)]
    paused_until: u64,
    #[serde(default)]
    apps: BTreeMap<String, MutedApp>,
}

impl Mutes {
    fn muted(&self, key: &str) -> Option<&MutedApp> {
        let now = glib::real_time() as u64 / 1_000_000;
        self.apps.get(key).filter(|m| m.until > now)
    }

    fn paused(&self) -> bool {
        self.paused_until > glib::real_time() as u64 / 1_000_000
    }
}

pub struct Notifications {
    ctx: Rc<Ctx>,
    pub widget: gtk::Box,
    stack: gtk::Stack,
    list: gtk::Box,
    /// Header button: pause all, and the muted apps.
    pub quiet: gtk::MenuButton,
    banner: adw::Banner,
    mutes: RefCell<Mutes>,
    /// Reloads when the next pause or mute runs out.
    expiry: RefCell<Option<glib::SourceId>>,
    /// Number shown next to "Notifications" in the sidebar.
    pub badge: gtk::Label,
    pub clear: gtk::Button,
}

pub fn build(ctx: &Rc<Ctx>) -> Rc<Notifications> {
    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    let list = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();
    let clamp = adw::Clamp::builder().maximum_size(720).child(&list).build();
    stack.add_named(
        &gtk::ScrolledWindow::builder()
            .child(&clamp)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build(),
        Some("list"),
    );
    stack.add_named(
        &ctx::status_page(
            "preferences-system-notifications-symbolic",
            "No Notifications",
            "New notifications on your phone show up here and on this computer.\n\nNothing showing up? Open Continuum on your phone and turn on Notifications under Features.",
        ),
        Some("empty"),
    );
    let clear = gtk::Button::builder()
        .label("Clear All")
        .visible(false)
        .build();
    let banner = adw::Banner::builder().button_label("Resume").build();
    banner.set_action_name(Some("quiet.pause"));
    banner.set_action_target_value(Some(&0u64.to_variant()));
    let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
    widget.append(&banner);
    widget.append(&stack);
    let quiet = gtk::MenuButton::builder()
        .icon_name("notifications-disabled-symbolic")
        .tooltip_text("Pause or Mute Notifications")
        .visible(false)
        .build();
    let page = Rc::new(Notifications {
        ctx: ctx.clone(),
        widget,
        stack,
        list,
        quiet,
        banner,
        mutes: RefCell::new(Mutes::default()),
        expiry: RefCell::new(None),
        badge: gtk::Label::builder()
            .css_classes(["badge"])
            .visible(false)
            .build(),
        clear: clear.clone(),
    });
    let weak = Rc::downgrade(&page);
    clear.connect_clicked(move |_| {
        let Some(page) = weak.upgrade() else { return };
        glib::spawn_future_local(async move {
            for key in keys(&page).await {
                command(
                    &page.ctx,
                    "notif.dismiss",
                    serde_json::json!({ "key": key }),
                )
                .await;
            }
        });
    });
    let actions = gio::SimpleActionGroup::new();
    let pause = gio::SimpleAction::new("pause", Some(glib::VariantTy::UINT64));
    {
        let weak = Rc::downgrade(&page);
        pause.connect_activate(move |_, v| {
            let (Some(page), Some(secs)) = (weak.upgrade(), v.and_then(|v| v.get::<u64>())) else {
                return;
            };
            let secs = seconds(secs);
            glib::spawn_future_local(async move {
                let Some(p) = page.ctx.proxy() else { return };
                match p.pause_notifications(secs).await {
                    Ok(()) if secs == 0 => page.ctx.toast("Phone notifications resumed"),
                    Ok(()) => page.ctx.toast(&format!(
                        "Phone notifications paused {}",
                        until_text(until(secs))
                    )),
                    Err(e) => page.ctx.toast(&ctx::dbus_error(e).text()),
                }
            });
        });
    }
    actions.add_action(&pause);
    // (app key, app label, seconds; 0 unmutes)
    let mute = gio::SimpleAction::new("mute", Some(glib::VariantTy::new("(sst)").unwrap()));
    {
        let weak = Rc::downgrade(&page);
        mute.connect_activate(move |_, v| {
            let (Some(page), Some((key, name, secs))) = (
                weak.upgrade(),
                v.and_then(|v| v.get::<(String, String, u64)>()),
            ) else {
                return;
            };
            let secs = seconds(secs);
            glib::spawn_future_local(async move {
                let Some(p) = page.ctx.proxy() else { return };
                match p.mute_app(&key, &name, secs).await {
                    Ok(()) if secs == 0 => page.ctx.toast(&format!("{name} unmuted")),
                    Ok(()) => page
                        .ctx
                        .toast(&format!("{name} muted {}", until_text(until(secs)))),
                    Err(e) => page.ctx.toast(&ctx::dbus_error(e).text()),
                }
            });
        });
    }
    actions.add_action(&mute);
    // The header button lives outside this page's widget: both get the actions.
    page.widget.insert_action_group("quiet", Some(&actions));
    page.quiet.insert_action_group("quiet", Some(&actions));
    page
}

/// Unix seconds `secs` from now (`FOREVER` stays).
fn until(secs: u64) -> u64 {
    if secs == FOREVER {
        FOREVER
    } else {
        (glib::real_time() as u64 / 1_000_000).saturating_add(secs)
    }
}

/// Seconds until the next 8 am.
fn to_morning() -> u64 {
    let Ok(now) = glib::DateTime::now_local() else {
        return 12 * 3600;
    };
    let today = glib::DateTime::new(
        &now.timezone(),
        now.year(),
        now.month(),
        now.day_of_month(),
        8,
        0,
        0.0,
    );
    let Ok(mut at) = today else {
        return 12 * 3600;
    };
    if at.to_unix() <= now.to_unix()
        && let Ok(next) = at.add_days(1)
    {
        at = next;
    }
    (at.to_unix() - now.to_unix()).max(60) as u64
}

/// "until 4:30 PM", "until Tuesday 8:00 AM" or "until you turn them back on".
fn until_text(until: u64) -> String {
    if until == FOREVER {
        return "until you turn them back on".into();
    }
    let (Ok(t), Ok(now)) = (
        glib::DateTime::from_unix_local(until.min(i64::MAX as u64) as i64),
        glib::DateTime::now_local(),
    ) else {
        return String::new();
    };
    let fmt = if t.ymd() == now.ymd() {
        "until %-l:%M %p"
    } else {
        "until %A %-l:%M %p"
    };
    t.format(fmt).map(|s| s.to_string()).unwrap_or_default()
}

/// The menu of the header button.
fn quiet_menu(m: &Mutes) -> gio::Menu {
    let menu = gio::Menu::new();
    let pause = gio::Menu::new();
    let item = |label: &str, secs: u64| {
        let i = gio::MenuItem::new(Some(label), None);
        i.set_action_and_target_value(Some("quiet.pause"), Some(&secs.to_variant()));
        i
    };
    if m.paused() {
        pause.append_item(&item("Resume Now", 0));
    }
    pause.append_item(&item("For 10 Minutes", 600));
    pause.append_item(&item("For 1 Hour", 3600));
    pause.append_item(&item("Until 8 AM", MORNING));
    pause.append_item(&item("Until I Turn Them Back On", FOREVER));
    let title = if m.paused() {
        format!("Paused {}", until_text(m.paused_until))
    } else {
        "Pause Phone Notifications".into()
    };
    menu.append_section(Some(&title), &pause);
    let now = glib::real_time() as u64 / 1_000_000;
    let muted = gio::Menu::new();
    for (key, app) in m.apps.iter().filter(|(_, a)| a.until > now) {
        let label = if app.until == FOREVER {
            format!("Unmute {}", app.name)
        } else {
            format!("Unmute {} (muted {})", app.name, until_text(app.until))
        };
        let i = gio::MenuItem::new(Some(&label), None);
        i.set_action_and_target_value(
            Some("quiet.mute"),
            Some(&(key.as_str(), app.name.as_str(), 0u64).to_variant()),
        );
        muted.append_item(&i);
    }
    if muted.n_items() > 0 {
        menu.append_section(Some("Muted Apps"), &muted);
    }
    menu
}

/// The menu of one notification (its ⋮ button and right-click).
fn card_menu(m: &Mutes, key: &str, name: &str) -> gio::Menu {
    let menu = gio::Menu::new();
    let item = |label: &str, secs: u64| {
        let i = gio::MenuItem::new(Some(label), None);
        i.set_action_and_target_value(Some("quiet.mute"), Some(&(key, name, secs).to_variant()));
        i
    };
    if let Some(app) = m.muted(key) {
        let section = gio::Menu::new();
        section.append_item(&item(&format!("Unmute {name}"), 0));
        let title = if app.until == FOREVER {
            format!("{name} is muted")
        } else {
            format!("{name} is muted {}", until_text(app.until))
        };
        menu.append_section(Some(&title), &section);
    } else {
        let section = gio::Menu::new();
        section.append_item(&item("For 1 Hour", 3600));
        section.append_item(&item("Until 8 AM", MORNING));
        section.append_item(&item("Always", FOREVER));
        menu.append_section(Some(&format!("Mute {name} on This Computer")), &section);
    }
    menu
}

async fn keys(page: &Notifications) -> Vec<String> {
    load(page).await.into_iter().map(|n| n.key).collect()
}

async fn load(page: &Notifications) -> Vec<Notification> {
    let (Some(p), Some(d)) = (page.ctx.proxy(), page.ctx.device()) else {
        return vec![];
    };
    p.list_notifications(&d.id)
        .await
        .ok()
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default()
}

async fn command(ctx: &Ctx, kind: &str, body: serde_json::Value) {
    let (Some(p), Some(d)) = (ctx.proxy(), ctx.device()) else {
        return;
    };
    if let Err(e) = p.command(&d.id, kind, &body.to_string()).await {
        ctx.toast(&ctx::dbus_error(e).text());
    }
}

/// Rebuilds the list from the daemon (on open, and on every notif.* event).
pub fn reload(page: &Rc<Notifications>) {
    let page = page.clone();
    glib::spawn_future_local(async move {
        let mut all = load(&page).await;
        all.sort_by_key(|n| std::cmp::Reverse(n.time));
        load_mutes(&page).await;
        ctx::clear_box(&page.list);
        for n in &all {
            page.list.append(&card(&page, n));
        }
        page.badge.set_label(&all.len().to_string());
        page.badge.set_visible(!all.is_empty());
        let showing = page
            .widget
            .parent()
            .and_downcast::<gtk::Stack>()
            .and_then(|s| s.visible_child_name());
        page.clear
            .set_visible(!all.is_empty() && showing.as_deref() == Some("notifications"));
        page.stack
            .set_visible_child_name(if all.is_empty() { "empty" } else { "list" });
    });
}

/// Fetches the paused/muted state and updates the header menu and banner.
async fn load_mutes(page: &Rc<Notifications>) {
    let m: Mutes = match page.ctx.proxy() {
        Some(p) => p
            .mutes()
            .await
            .ok()
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default(),
        None => Mutes::default(),
    };
    page.quiet.set_menu_model(Some(&quiet_menu(&m)));
    let paused = m.paused();
    page.banner.set_title(&format!(
        "Phone notifications won't pop up {}",
        until_text(m.paused_until)
    ));
    page.banner.set_revealed(paused);
    page.quiet.set_icon_name(if paused || !m.apps.is_empty() {
        "notifications-disabled-symbolic"
    } else {
        "preferences-system-notifications-symbolic"
    });
    // Run-out pauses and mutes: refresh the banner, bell and labels right then.
    let now = glib::real_time() as u64 / 1_000_000;
    let next = std::iter::once(m.paused_until)
        .chain(m.apps.values().map(|a| a.until))
        .filter(|&t| t > now && t != FOREVER)
        .min();
    *page.mutes.borrow_mut() = m;
    if let Some(old) = page.expiry.borrow_mut().take() {
        old.remove();
    }
    if let Some(t) = next {
        let wait = std::time::Duration::from_secs((t - now).min(86_400) + 1);
        let weak = Rc::downgrade(page);
        let id = glib::timeout_add_local_once(wait, move || {
            if let Some(page) = weak.upgrade() {
                page.expiry.borrow_mut().take();
                reload(&page);
            }
        });
        *page.expiry.borrow_mut() = Some(id);
    }
}

fn app_icon(n: &Notification) -> gtk::Widget {
    let texture = B64
        .decode(&n.icon)
        .ok()
        .and_then(|png| gtk::gdk::Texture::from_bytes(&glib::Bytes::from(&png)).ok());
    match texture {
        Some(t) => {
            let img = gtk::Image::from_paintable(Some(&t));
            img.set_pixel_size(28);
            img.upcast()
        }
        None => adw::Avatar::new(28, Some(&n.app), true).upcast(),
    }
}

fn card(page: &Rc<Notifications>, n: &Notification) -> gtk::Widget {
    let mute_key = if n.pkg.is_empty() { &n.app } else { &n.pkg };
    let name = if n.app.is_empty() { &n.title } else { &n.app };
    let muted = page.mutes.borrow().muted(mute_key).is_some();
    let menu = card_menu(&page.mutes.borrow(), mute_key, name);
    let app = gtk::Label::builder()
        .label(format!(
            "{} · {}{}",
            n.app,
            ctx::short_time(n.time),
            if muted { " · Muted" } else { "" }
        ))
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["dim-label", "caption"])
        .build();
    let dismiss = gtk::Button::builder()
        .icon_name("window-close-symbolic")
        .tooltip_text("Dismiss")
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular"])
        .build();
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let more = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text(format!("Mute {name}…"))
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular"])
        .menu_model(&menu)
        .build();
    top.append(&app_icon(n));
    top.append(&app);
    top.append(&more);
    top.append(&dismiss);
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(14)
        .margin_end(10)
        .build();
    content.append(&top);
    if !n.title.is_empty() {
        content.append(
            &gtk::Label::builder()
                .label(&n.title)
                .xalign(0.0)
                .wrap(true)
                .css_classes(["heading"])
                .margin_start(38)
                .build(),
        );
    }
    if !n.text.is_empty() {
        content.append(
            &gtk::Label::builder()
                .label(&n.text)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .selectable(true)
                .lines(6)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .margin_start(38)
                .build(),
        );
    }

    let ctx = page.ctx.clone();
    let key = n.key.clone();
    {
        let (ctx, key) = (ctx.clone(), key.clone());
        dismiss.connect_clicked(move |_| {
            let (ctx, key) = (ctx.clone(), key.clone());
            glib::spawn_future_local(async move {
                command(&ctx, "notif.dismiss", serde_json::json!({ "key": key })).await;
            });
        });
    }
    if !n.actions.is_empty() || n.reply {
        let buttons = gtk::Box::builder()
            .spacing(6)
            .margin_start(38)
            .margin_top(6)
            .build();
        for (i, title) in n.actions.iter().enumerate() {
            let b = gtk::Button::builder()
                .label(title)
                .css_classes(["pill", "small"])
                .build();
            let (ctx, key) = (ctx.clone(), key.clone());
            b.connect_clicked(move |_| {
                let (ctx, key) = (ctx.clone(), key.clone());
                glib::spawn_future_local(async move {
                    let body = serde_json::json!({ "key": key, "index": i });
                    command(&ctx, "notif.action", body).await;
                });
            });
            buttons.append(&b);
        }
        content.append(&buttons);
        if n.reply {
            let entry = gtk::Entry::builder()
                .placeholder_text("Reply…")
                .hexpand(true)
                .secondary_icon_name("mail-send-symbolic")
                .build();
            crate::autotext::attach(&entry);
            let send = {
                let (ctx, key) = (ctx.clone(), key.clone());
                move |e: &gtk::Entry| {
                    let text = e.text().trim().to_owned();
                    if text.is_empty() {
                        return;
                    }
                    e.set_text("");
                    let (ctx, key) = (ctx.clone(), key.clone());
                    glib::spawn_future_local(async move {
                        let body = serde_json::json!({ "key": key, "text": text });
                        command(&ctx, "notif.reply", body).await;
                        ctx.toast("Reply sent");
                    });
                }
            };
            let send2 = send.clone();
            entry.connect_activate(move |e| send(e));
            entry.connect_icon_press(move |e, _| send2(e));
            buttons.append(&entry);
        }
    }
    let frame = gtk::Box::builder()
        .css_classes(["card", "notif-card"])
        .build();
    frame.append(&content);
    content.set_hexpand(true);
    // Right-click (or long press) opens the same menu where the pointer is.
    let popup = gtk::PopoverMenu::from_model(Some(&menu));
    popup.set_has_arrow(false);
    popup.set_parent(&frame);
    let show = {
        let popup = popup.clone();
        move |x: f64, y: f64| {
            popup.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            popup.popup();
        }
    };
    let right = gtk::GestureClick::builder().button(3).build();
    {
        let show = show.clone();
        right.connect_pressed(move |_, _, x, y| show(x, y));
    }
    frame.add_controller(right);
    let long = gtk::GestureLongPress::builder().touch_only(true).build();
    long.connect_pressed(move |_, x, y| show(x, y));
    frame.add_controller(long);
    frame.connect_destroy(move |_| popup.unparent());
    frame.upcast()
}
