//! Messages page: the phone's SMS conversations on the left, the open one as chat bubbles on
//! the right, and a box to reply or start a new conversation.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use serde::Deserialize;

use crate::ctx::{self, Ctx, ReqError};

#[derive(Debug, Clone, Deserialize)]
struct Thread {
    thread: i64,
    #[serde(default)]
    address: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    date: i64,
    #[serde(default)]
    unread: u32,
    #[serde(default)]
    out: bool,
    /// Base64 JPEG of the contact's photo.
    #[serde(default)]
    photo: String,
}

impl Thread {
    fn title(&self) -> &str {
        if self.name.is_empty() {
            &self.address
        } else {
            &self.name
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Sms {
    #[serde(default)]
    body: String,
    #[serde(default)]
    date: i64,
    #[serde(default)]
    out: bool,
    #[serde(default)]
    status: String,
}

/// Someone in the phone's contacts, for a new message.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Contact {
    #[serde(default)]
    name: String,
    number: String,
}

#[derive(Deserialize)]
struct ContactsReply {
    contacts: Vec<Contact>,
}

#[derive(Deserialize)]
struct ThreadsReply {
    threads: Vec<Thread>,
}

#[derive(Deserialize)]
struct MessagesReply {
    messages: Vec<Sms>,
}

/// The conversation on the right: an existing thread, or a new one to a number.
#[derive(Debug, Clone, PartialEq)]
struct Open {
    thread: Option<i64>,
    address: String,
    title: String,
}

pub struct Messages {
    ctx: Rc<Ctx>,
    pub widget: gtk::Stack,
    list: gtk::ListBox,
    threads: RefCell<Vec<Thread>>,
    open: RefCell<Option<Open>>,
    chat_title: adw::WindowTitle,
    bubbles: gtk::Box,
    chat_scroll: gtk::ScrolledWindow,
    chat_stack: gtk::Stack,
    entry: gtk::Entry,
    send: gtk::Button,
    generation: Cell<u64>,
    /// The next list to arrive is the first since a fresh start (it opens the newest thread).
    first_load: Cell<bool>,
    /// Ignore row selection while the list is being rebuilt.
    rebuilding: Cell<bool>,
}

pub fn build(ctx: &Rc<Ctx>) -> Rc<Messages> {
    let widget = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(["navigation-sidebar", "threads"])
        .build();
    // A small compose button in the list's header, like a mail or chat app.
    let new_button = gtk::Button::builder()
        .icon_name(ctx::icon(&[
            "chat-message-new-symbolic",
            "document-edit-symbolic",
        ]))
        .tooltip_text("New message")
        .css_classes(["flat", "circular"])
        .valign(gtk::Align::Center)
        .build();
    let header = gtk::Box::builder()
        .spacing(6)
        .margin_top(6)
        .margin_bottom(2)
        .margin_start(14)
        .margin_end(8)
        .build();
    header.append(
        &gtk::Label::builder()
            .label("Conversations")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading", "dim-label"])
            .build(),
    );
    header.append(&new_button);
    let left = gtk::Box::new(gtk::Orientation::Vertical, 0);
    left.append(&header);
    left.append(
        &gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build(),
    );
    left.set_width_request(240);
    left.add_css_class("thread-pane");

    let chat_title = adw::WindowTitle::new("", "");
    let bubbles = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(16)
        .margin_end(16)
        .valign(gtk::Align::End)
        .build();
    let clamp = adw::Clamp::builder()
        .maximum_size(760)
        .child(&bubbles)
        .build();
    let chat_scroll = gtk::ScrolledWindow::builder()
        .child(&clamp)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .build();
    let entry = gtk::Entry::builder()
        .placeholder_text("Text message")
        .hexpand(true)
        .max_length(5000)
        .build();
    crate::autotext::attach(&entry);
    let send = gtk::Button::builder()
        .icon_name("mail-send-symbolic")
        .tooltip_text("Send")
        .css_classes(["circular", "suggested-action"])
        .sensitive(false)
        .build();
    let composer = gtk::Box::builder()
        .spacing(8)
        .margin_top(8)
        .margin_bottom(12)
        .margin_start(16)
        .margin_end(16)
        .build();
    composer.append(&entry);
    composer.append(&send);
    let title_bar = gtk::CenterBox::builder()
        .center_widget(&chat_title)
        .margin_top(8)
        .margin_bottom(8)
        .build();
    let chat = gtk::Box::new(gtk::Orientation::Vertical, 0);
    chat.append(&title_bar);
    chat.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    chat.append(&chat_scroll);
    chat.append(&composer);
    let chat_stack = gtk::Stack::new();
    chat_stack.add_named(
        &ctx::status_page(
            ctx::icon(&["chat-bubble-text-symbolic", "mail-unread-symbolic"]),
            "Your Messages",
            "Pick a conversation, or start a new one.",
        ),
        Some("none"),
    );
    chat_stack.add_named(&chat, Some("chat"));
    chat_stack.set_hexpand(true);

    // Drag the divider to make the conversation list wider or narrower; remembered.
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&left)
        .end_child(&chat_stack)
        .resize_start_child(false)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .position(saved_split().unwrap_or(300))
        .build();
    split.connect_position_notify(|p| save_split(p.position()));
    widget.add_named(&split, Some("main"));
    widget.add_named(
        &gtk::Spinner::builder()
            .spinning(true)
            .width_request(32)
            .height_request(32)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build(),
        Some("loading"),
    );

    let page = Rc::new(Messages {
        ctx: ctx.clone(),
        widget,
        list: list.clone(),
        threads: RefCell::default(),
        open: RefCell::default(),
        chat_title,
        bubbles,
        chat_scroll,
        chat_stack,
        entry: entry.clone(),
        send: send.clone(),
        generation: Cell::new(0),
        first_load: Cell::new(false),
        rebuilding: Cell::new(false),
    });

    {
        let page = Rc::downgrade(&page);
        list.connect_row_selected(move |_, row| {
            let (Some(page), Some(row)) = (page.upgrade(), row) else {
                return;
            };
            if page.rebuilding.get() {
                return;
            }
            let t = page.threads.borrow().get(row.index() as usize).cloned();
            if let Some(t) = t {
                let open = Open {
                    thread: Some(t.thread),
                    address: t.address.clone(),
                    title: t.title().to_owned(),
                };
                show_conversation(&page, open);
            }
        });
    }
    {
        let send = send.clone();
        entry.connect_changed(move |e| send.set_sensitive(!e.text().trim().is_empty()));
    }
    for activate in [Some(&entry), None] {
        let page = Rc::downgrade(&page);
        let go = move || {
            if let Some(page) = page.upgrade() {
                send_message(&page);
            }
        };
        match activate {
            Some(e) => {
                e.connect_activate(move |_| go());
            }
            None => {
                send.connect_clicked(move |_| go());
            }
        }
    }
    {
        let page = Rc::downgrade(&page);
        new_button.connect_clicked(move |_| {
            if let Some(page) = page.upgrade() {
                new_conversation(&page);
            }
        });
    }
    page
}

/// Reloads the conversation list (and the open conversation).
pub fn reload(page: &Rc<Messages>, from_scratch: bool) {
    if from_scratch {
        page.open.replace(None);
        page.chat_stack.set_visible_child_name("none");
        page.widget.set_visible_child_name("loading");
        page.first_load.set(true);
    }
    page.generation.set(page.generation.get() + 1);
    let generation = page.generation.get();
    let page = page.clone();
    glib::spawn_future_local(async move {
        let result = page
            .ctx
            .request_patient("sms.threads", serde_json::json!({ "limit": 100 }))
            .await
            .and_then(|v| {
                serde_json::from_value::<ThreadsReply>(v)
                    .map_err(|e| ReqError::Other(e.to_string()))
            });
        if page.generation.get() != generation {
            return;
        }
        match result {
            Ok(r) => {
                let first_load = page.first_load.replace(false);
                fill_threads(&page, r.threads, first_load);
                page.widget.set_visible_child_name("main");
                let open = page.open.borrow().clone();
                if let Some(open) = open {
                    load_conversation(&page, open, false);
                }
            }
            Err(e) => {
                let status = ctx::error_page(&e, "Messages");
                if let Some(old) = page.widget.child_by_name("status") {
                    page.widget.remove(&old);
                }
                page.widget.add_named(&status, Some("status"));
                page.widget.set_visible_child_name("status");
            }
        }
    });
}

/// Where the open conversation is in a fresh list: by thread id, else by number (a new
/// conversation gets its thread id once its first message is saved; one deleted and started
/// again gets a new id).
fn find_open(open: &Open, threads: &[Thread]) -> Option<usize> {
    threads
        .iter()
        .position(|t| open.thread == Some(t.thread))
        .or_else(|| {
            threads
                .iter()
                .position(|t| same_number(&open.address, &t.address))
        })
}

/// What happens to the open conversation when the list reloads.
#[derive(Debug, PartialEq)]
enum AfterReload {
    /// Still there (at this row).
    Keep(usize),
    /// Deleted, archived or trashed on the phone: close it.
    Gone,
    /// Nothing to change (nothing open, or a new conversation not sent yet).
    Same,
}

fn after_reload(open: Option<&Open>, threads: &[Thread]) -> AfterReload {
    let Some(open) = open else {
        return AfterReload::Same;
    };
    match find_open(open, threads) {
        Some(i) => AfterReload::Keep(i),
        None if open.thread.is_some() => AfterReload::Gone,
        None => AfterReload::Same,
    }
}

fn fill_threads(page: &Rc<Messages>, threads: Vec<Thread>, first_load: bool) {
    page.rebuilding.set(true);
    page.list.remove_all();
    for t in &threads {
        page.list.append(&thread_row(t));
    }
    let open = page.open.borrow().clone();
    match after_reload(open.as_ref(), &threads) {
        AfterReload::Keep(i) => {
            if let Some(row) = page.list.row_at_index(i as i32) {
                page.list.select_row(Some(&row));
            }
            if let Some(o) = open {
                page.open.replace(Some(Open {
                    thread: Some(threads[i].thread),
                    ..o
                }));
            }
        }
        AfterReload::Gone => {
            page.open.replace(None);
            ctx::clear_box(&page.bubbles);
            page.entry.set_text("");
            page.chat_stack.set_visible_child_name("none");
        }
        AfterReload::Same => {}
    }
    // Like a chat app: open the newest conversation right away, but only on the first load,
    // never later (a half-typed text must not end up in another conversation).
    let auto_open = first_load && page.open.borrow().is_none() && !threads.is_empty();
    *page.threads.borrow_mut() = threads;
    page.rebuilding.set(false);
    if auto_open && let Some(row) = page.list.row_at_index(0) {
        page.list.select_row(Some(&row));
    }
}

fn same_number(a: &str, b: &str) -> bool {
    let digits = |s: &str| -> String { s.chars().filter(char::is_ascii_digit).collect() };
    let (a, b) = (digits(a), digits(b));
    // Ignore country prefixes: compare the last 9 digits.
    !a.is_empty() && a.len().min(b.len()) >= 6 && {
        let n = a.len().min(b.len()).min(9);
        a[a.len() - n..] == b[b.len() - n..]
    }
}

fn split_file() -> std::path::PathBuf {
    glib::user_config_dir()
        .join("continuum")
        .join("messages-split")
}

fn saved_split() -> Option<i32> {
    std::fs::read_to_string(split_file())
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn save_split(position: i32) {
    let path = split_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, position.to_string());
}

/// The contact's photo from the phone, if it sent one.
fn contact_photo(t: &Thread) -> Option<gtk::gdk::Texture> {
    use base64::Engine;
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(&t.photo)
        .ok()?;
    gtk::gdk::Texture::from_bytes(&glib::Bytes::from(&jpeg)).ok()
}

fn thread_row(t: &Thread) -> gtk::ListBoxRow {
    let avatar = adw::Avatar::new(40, Some(t.title()), !t.name.is_empty());
    if let Some(photo) = contact_photo(t) {
        avatar.set_custom_image(Some(&photo));
    }
    let name = gtk::Label::builder()
        .label(t.title())
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .hexpand(true)
        .css_classes(["heading"])
        .build();
    let time = gtk::Label::builder()
        .label(ctx::short_time(t.date))
        .css_classes(["dim-label", "caption"])
        .build();
    let snippet = gtk::Label::builder()
        .label(if t.out {
            format!("You: {}", t.snippet)
        } else {
            t.snippet.clone()
        })
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .css_classes(if t.unread > 0 {
            vec!["unread"]
        } else {
            vec!["dim-label"]
        })
        .build();
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    top.append(&name);
    top.append(&time);
    let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bottom.append(&snippet);
    snippet.set_hexpand(true);
    if t.unread > 0 {
        bottom.append(
            &gtk::Label::builder()
                .label(t.unread.to_string())
                .valign(gtk::Align::Center)
                .halign(gtk::Align::End)
                .css_classes(["badge"])
                .build(),
        );
    }
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.append(&top);
    text.append(&bottom);
    let row = gtk::Box::builder()
        .spacing(12)
        .margin_top(8)
        .margin_bottom(8)
        .margin_start(4)
        .margin_end(4)
        .build();
    row.append(&avatar);
    row.append(&text);
    gtk::ListBoxRow::builder().child(&row).build()
}

fn show_conversation(page: &Rc<Messages>, open: Open) {
    // A draft belongs to its conversation: don't carry it over to another one.
    let same = page
        .open
        .borrow()
        .as_ref()
        .is_some_and(|o| o.thread == open.thread && o.address == open.address);
    if !same {
        page.entry.set_text("");
    }
    page.chat_title.set_title(&open.title);
    page.chat_title.set_subtitle(if open.title == open.address {
        ""
    } else {
        &open.address
    });
    page.chat_stack.set_visible_child_name("chat");
    ctx::clear_box(&page.bubbles);
    page.open.replace(Some(open.clone()));
    page.entry.grab_focus();
    load_conversation(page, open, true);
}

fn load_conversation(page: &Rc<Messages>, open: Open, scroll: bool) {
    let Some(thread) = open.thread else { return };
    let page = page.clone();
    glib::spawn_future_local(async move {
        let body = serde_json::json!({ "thread": thread, "before": 0, "limit": 100 });
        let result = page
            .ctx
            .request_patient("sms.messages", body)
            .await
            .and_then(|v| {
                serde_json::from_value::<MessagesReply>(v)
                    .map_err(|e| ReqError::Other(e.to_string()))
            });
        if page.open.borrow().as_ref().and_then(|o| o.thread) != Some(thread) {
            return;
        }
        match result {
            Ok(r) => {
                ctx::clear_box(&page.bubbles);
                let mut last_date = 0;
                for m in &r.messages {
                    // A time line when more than an hour passed since the previous message.
                    if m.date - last_date > 3_600_000 {
                        page.bubbles.append(
                            &gtk::Label::builder()
                                .label(ctx::long_time(m.date))
                                .css_classes(["dim-label", "caption"])
                                .margin_top(10)
                                .margin_bottom(4)
                                .build(),
                        );
                    }
                    last_date = m.date;
                    page.bubbles.append(&bubble(m));
                }
                if scroll || at_bottom(&page.chat_scroll) {
                    scroll_to_end(&page.chat_scroll);
                }
            }
            Err(e) => page.ctx.toast(&e.text()),
        }
    });
}

fn bubble(m: &Sms) -> gtk::Widget {
    let label = gtk::Label::builder()
        .label(&m.body)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .selectable(true)
        .max_width_chars(48)
        .css_classes(["bubble", if m.out { "out" } else { "in" }])
        .halign(if m.out {
            gtk::Align::End
        } else {
            gtk::Align::Start
        })
        .tooltip_text(ctx::long_time(m.date))
        .build();
    if !m.out || m.status == "sent" || m.status.is_empty() {
        return label.upcast();
    }
    let note = gtk::Label::builder()
        .label(match m.status.as_str() {
            "failed" => "Not sent",
            _ => "Sending…",
        })
        .halign(gtk::Align::End)
        .css_classes(if m.status == "failed" {
            vec!["error", "caption"]
        } else {
            vec!["dim-label", "caption"]
        })
        .build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
    b.append(&label);
    b.append(&note);
    b.upcast()
}

fn at_bottom(s: &gtk::ScrolledWindow) -> bool {
    let a = s.vadjustment();
    a.value() + a.page_size() >= a.upper() - 40.0
}

fn scroll_to_end(s: &gtk::ScrolledWindow) {
    let s = s.clone();
    // After layout, so the new height is known.
    glib::timeout_add_local_once(Duration::from_millis(50), move || {
        let a = s.vadjustment();
        a.set_value(a.upper());
    });
}

fn send_message(page: &Rc<Messages>) {
    let text = page.entry.text().trim().to_owned();
    let Some(open) = page.open.borrow().clone() else {
        return;
    };
    if text.is_empty() {
        return;
    }
    page.send.set_sensitive(false);
    page.entry.set_sensitive(false);
    // Shown at once; the phone's copy replaces it when the list reloads.
    page.bubbles.append(&bubble(&Sms {
        body: text.clone(),
        date: glib::real_time() / 1000,
        out: true,
        status: "sending".into(),
    }));
    scroll_to_end(&page.chat_scroll);
    let page = page.clone();
    glib::spawn_future_local(async move {
        let body = serde_json::json!({ "address": open.address, "body": text });
        let result = page.ctx.request("sms.send", body).await;
        page.entry.set_sensitive(true);
        match result {
            Ok(_) => {
                page.entry.set_text("");
                page.entry.grab_focus();
                // sms.changed reloads too; this covers phones that report late.
                glib::timeout_future(Duration::from_millis(1500)).await;
                reload(&page, false);
            }
            Err(e) => {
                page.send.set_sensitive(true);
                page.ctx.toast(&format!("Couldn't send: {}", e.text()));
                if open.thread.is_none() {
                    ctx::clear_box(&page.bubbles);
                }
                load_conversation(&page, open, true);
            }
        }
    });
}

/// A typed phone number (digits, an optional leading +), if the text is one.
fn as_number(text: &str) -> Option<String> {
    let text = text.trim();
    let ok = text
        .chars()
        .all(|c| c.is_ascii_digit() || " +-().".contains(c));
    let number: String = text
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '+')
        .collect();
    let digits = number.chars().filter(char::is_ascii_digit).count();
    (ok && digits >= 3 && !number[1..].contains('+')).then_some(number)
}

/// Conversations whose name or number matches what was typed (at most `max`).
fn matching(threads: &[Thread], query: &str, max: usize) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let digits: String = q.chars().filter(char::is_ascii_digit).collect();
    threads
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            t.name.to_lowercase().contains(&q)
                || (digits.len() >= 3
                    && t.address
                        .chars()
                        .filter(char::is_ascii_digit)
                        .collect::<String>()
                        .contains(&digits))
                || (as_number(&q).is_some() && same_number(&t.address, &q))
        })
        .map(|(i, _)| i)
        .take(max)
        .collect()
}

fn select_thread(page: &Rc<Messages>, i: usize) {
    if let Some(row) = page.list.row_at_index(i as i32) {
        page.list.select_row(Some(&row));
    }
}

/// Opens the conversation with a number: the one there is, or a new one.
fn write_to(page: &Rc<Messages>, number: &str, name: &str) {
    let existing = page
        .threads
        .borrow()
        .iter()
        .position(|t| same_number(&t.address, number));
    if let Some(i) = existing {
        select_thread(page, i);
        return;
    }
    page.list.unselect_all();
    show_conversation(
        page,
        Open {
            thread: None,
            address: number.to_owned(),
            title: if name.is_empty() { number } else { name }.to_owned(),
        },
    );
}

/// Contacts to offer below the conversations already found.
fn new_people(contacts: Vec<Contact>, threads: &[Thread], max: usize) -> Vec<Contact> {
    contacts
        .into_iter()
        .filter(|c| !threads.iter().any(|t| same_number(&t.address, &c.number)))
        .take(max)
        .collect()
}

/// Asks the phone for contacts matching what was typed; none if it can't (an older app, no
/// contacts access): a number still works.
async fn find_contacts(page: &Messages, query: &str) -> Vec<Contact> {
    let body = serde_json::json!({ "query": query, "limit": 20 });
    page.ctx
        .request("contacts.search", body)
        .await
        .ok()
        .and_then(|v| serde_json::from_value::<ContactsReply>(v).ok())
        .map(|r| r.contacts)
        .unwrap_or_default()
}

fn new_conversation(page: &Rc<Messages>) {
    let dialog = adw::AlertDialog::new(
        Some("New Message"),
        Some("Type a name from your phone's contacts, or a phone number."),
    );
    let entry = gtk::Entry::builder()
        .placeholder_text("Name or phone number")
        .activates_default(true)
        .build();
    crate::autotext::attach(&entry);
    let results = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .visible(false)
        .build();
    let extra = gtk::Box::new(gtk::Orientation::Vertical, 12);
    extra.append(&entry);
    extra.append(&results);
    dialog.set_extra_child(Some(&extra));
    dialog.add_responses(&[("cancel", "Cancel"), ("start", "Start")]);
    dialog.set_response_appearance("start", adw::ResponseAppearance::Suggested);
    dialog.set_response_enabled("start", false);
    dialog.set_default_response(Some("start"));
    dialog.set_close_response("cancel");
    let found: Rc<RefCell<Vec<usize>>> = Rc::default();
    let people: Rc<RefCell<Vec<Contact>>> = Rc::default();
    // Bumped on every keystroke, so a late answer for older text is dropped.
    let typed = Rc::new(Cell::new(0u32));
    {
        let (page, dialog, results, found) =
            (page.clone(), dialog.clone(), results.clone(), found.clone());
        let people = people.clone();
        entry.connect_changed(move |e| {
            let text = e.text();
            let threads = page.threads.borrow();
            let hits = matching(&threads, &text, 5);
            results.remove_all();
            for &i in &hits {
                let t = &threads[i];
                let row = adw::ActionRow::builder()
                    .title(glib::markup_escape_text(t.title()))
                    .subtitle(if t.name.is_empty() { "" } else { &t.address })
                    .activatable(true)
                    .build();
                let avatar = adw::Avatar::new(32, Some(t.title()), !t.name.is_empty());
                if let Some(photo) = contact_photo(t) {
                    avatar.set_custom_image(Some(&photo));
                }
                row.add_prefix(&avatar);
                let (page, dialog) = (page.clone(), dialog.clone());
                row.connect_activated(move |_| {
                    dialog.close();
                    select_thread(&page, i);
                });
                results.append(&row);
            }
            results.set_visible(!hits.is_empty());
            dialog.set_response_enabled("start", as_number(&text).is_some() || !hits.is_empty());
            drop(threads);
            *found.borrow_mut() = hits;
            people.borrow_mut().clear();

            let turn = typed.get() + 1;
            typed.set(turn);
            let query = text.trim().to_owned();
            if query.is_empty() || query.chars().count() > 64 {
                return;
            }
            let (page, dialog, results) = (page.clone(), dialog.clone(), results.clone());
            let (found, people, typed) = (found.clone(), people.clone(), typed.clone());
            glib::spawn_future_local(async move {
                glib::timeout_future(Duration::from_millis(200)).await;
                if typed.get() != turn {
                    return;
                }
                let contacts = find_contacts(&page, &query).await;
                if typed.get() != turn {
                    return;
                }
                let max = 6usize.saturating_sub(found.borrow().len());
                let fresh = new_people(contacts, &page.threads.borrow(), max);
                for c in &fresh {
                    let title = if c.name.is_empty() {
                        &c.number
                    } else {
                        &c.name
                    };
                    let row = adw::ActionRow::builder()
                        .title(glib::markup_escape_text(title))
                        .subtitle(glib::markup_escape_text(&c.number))
                        .activatable(true)
                        .build();
                    row.add_prefix(&adw::Avatar::new(32, Some(title), !c.name.is_empty()));
                    let (page, dialog, c) = (page.clone(), dialog.clone(), c.clone());
                    row.connect_activated(move |_| {
                        dialog.close();
                        write_to(&page, &c.number, &c.name);
                    });
                    results.append(&row);
                }
                if !fresh.is_empty() {
                    results.set_visible(true);
                    dialog.set_response_enabled("start", true);
                }
                *people.borrow_mut() = fresh;
            });
        });
    }
    let window = page.ctx.window.clone();
    let page = page.clone();
    dialog.connect_response(None, move |_, r| {
        if r != "start" {
            return;
        }
        let text = entry.text();
        let Some(number) = as_number(&text) else {
            // A name: the best match.
            let (thread, person) = (
                found.borrow().first().copied(),
                people.borrow().first().cloned(),
            );
            match (thread, person) {
                (Some(i), _) => select_thread(&page, i),
                (None, Some(c)) => write_to(&page, &c.number, &c.name),
                _ => {}
            }
            return;
        };
        write_to(&page, &number, "");
    });
    dialog.present(Some(&window));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_match_with_or_without_country_code() {
        assert!(same_number("+92 300 1234567", "03001234567"));
        assert!(same_number("5551234", "555-1234"));
        assert!(!same_number("5551234", "5551235"));
        assert!(!same_number("", ""));
        assert!(!same_number("123", "123"));
    }

    fn thread(id: i64, name: &str, address: &str) -> Thread {
        Thread {
            thread: id,
            address: address.into(),
            name: name.into(),
            snippet: String::new(),
            date: 0,
            unread: 0,
            out: false,
            photo: String::new(),
        }
    }

    fn open(thread: Option<i64>, address: &str) -> Open {
        Open {
            thread,
            address: address.into(),
            title: address.into(),
        }
    }

    #[test]
    fn reload_keeps_moves_or_closes_the_open_conversation() {
        let list = [thread(1, "Alex", "5551234"), thread(2, "", "5550100")];
        assert_eq!(after_reload(None, &list), AfterReload::Same);
        assert_eq!(
            after_reload(Some(&open(Some(2), "5550100")), &list),
            AfterReload::Keep(1)
        );
        // Deleted on the phone and started again: a new thread id, same number.
        assert_eq!(
            after_reload(Some(&open(Some(9), "+1 555 1234")), &list),
            AfterReload::Keep(0)
        );
        // Deleted (or trashed) on the phone.
        assert_eq!(
            after_reload(Some(&open(Some(7), "5557777")), &list),
            AfterReload::Gone
        );
        // A new conversation whose first text isn't saved yet stays open.
        assert_eq!(
            after_reload(Some(&open(None, "5557777")), &list),
            AfterReload::Same
        );
        assert_eq!(
            after_reload(Some(&open(None, "555-0100")), &list),
            AfterReload::Keep(1)
        );
    }

    #[test]
    fn new_message_finds_names_and_numbers() {
        assert_eq!(
            as_number(" +92 (300) 123-4567 "),
            Some("+923001234567".into())
        );
        assert_eq!(as_number("Alex"), None);
        assert_eq!(as_number("12"), None);
        assert_eq!(as_number("555+1234"), None);
        let list = [
            thread(1, "Alex Kim", "5551234"),
            thread(2, "", "5550100"),
            thread(3, "Sara Lee", "5554321"),
        ];
        assert_eq!(matching(&list, "alex", 5), vec![0]);
        assert_eq!(matching(&list, "LEE", 5), vec![2]);
        assert_eq!(matching(&list, "555", 5), vec![0, 1, 2]);
        assert_eq!(matching(&list, "555", 2), vec![0, 1]);
        assert_eq!(matching(&list, "0100", 5), vec![1]);
        assert!(matching(&list, "  ", 5).is_empty());
        assert!(matching(&list, "zed", 5).is_empty());
    }

    #[test]
    fn contacts_with_a_conversation_are_not_offered_twice() {
        let c = |name: &str, number: &str| Contact {
            name: name.into(),
            number: number.into(),
        };
        let list = [thread(1, "Alex", "+15550101234")];
        let all = vec![
            c("Alex", "555-010-1234"),
            c("Bo", "5550199"),
            c("Cy", "5550188"),
        ];
        assert_eq!(new_people(all.clone(), &list, 1), vec![c("Bo", "5550199")]);
        assert_eq!(new_people(all, &[], 5).len(), 3);
    }
}
