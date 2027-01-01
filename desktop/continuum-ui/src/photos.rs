//! Photos page: the phone's gallery as a grid of thumbnails (loaded as they scroll into
//! view, cached on disk), and a viewer to look at, copy, save or open a photo.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use adw::prelude::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use gtk::gdk;
use serde::Deserialize;

use crate::ctx::{self, Ctx, ReqError};
use crate::dragfiles;

const PAGE: usize = 120;
/// Big enough to stay sharp on HiDPI screens once cropped to a square tile.
const THUMB_PX: u32 = 480;
const THUMBS_PER_REQUEST: usize = 24;

#[derive(Debug, Clone, Deserialize)]
pub struct Photo {
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mime: String,
    #[serde(default)]
    pub date: i64,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub dur: i64,
}

#[derive(Deserialize)]
struct ListReply {
    items: Vec<Photo>,
    #[serde(default)]
    total: u64,
}

#[derive(Deserialize)]
struct Thumb {
    id: i64,
    data: String,
}

#[derive(Deserialize)]
struct ThumbsReply {
    items: Vec<Thumb>,
}

pub struct Photos {
    ctx: Rc<Ctx>,
    pub widget: gtk::Stack,
    pub subtitle: gtk::Label,
    /// Square tiles (cropped, like Apple Photos) or each photo's own shape.
    pub fit: gtk::ToggleButton,
    store: gtk::gio::ListStore,
    grid: glib::WeakRef<gtk::GridView>,
    /// How many items the phone has; the list loads page by page.
    total: Cell<u64>,
    /// Ctrl/Shift-click or right-click to select several; Copy puts them on the clipboard.
    selection: gtk::MultiSelection,
    /// Where a Shift-click range starts.
    anchor: Cell<u32>,
    /// The press under way turned into a drag, so its release isn't a click.
    dragged: Cell<bool>,
    /// Shown under the pointer by the drag about to begin.
    drag_icon: RefCell<Option<gtk::Widget>>,
    /// Bumped on every reload so answers for an old list are dropped.
    generation: Cell<u64>,
    loading_more: Cell<bool>,
    /// Showing the list saved last time; the next answer for the first page replaces it.
    refreshing: Cell<bool>,
    done: Cell<bool>,
    textures: RefCell<HashMap<i64, gdk::Texture>>,
    /// Pictures currently showing a photo, to fill in when its thumbnail arrives.
    bound: RefCell<HashMap<i64, glib::WeakRef<gtk::Picture>>>,
    queue: RefCell<Vec<i64>>,
    /// Thumbnails the viewer needs next; they go before the grid's.
    wanted: RefCell<Vec<i64>>,
    viewer: RefCell<std::rc::Weak<Viewer>>,
    /// Volume of videos, kept from one to the next.
    sound: Cell<crate::player::Sound>,
    requested: RefCell<HashSet<i64>>,
    fetching: Cell<bool>,
    device: RefCell<String>,
}

pub fn build(ctx: &Rc<Ctx>) -> Rc<Photos> {
    let store = gtk::gio::ListStore::new::<glib::BoxedAnyObject>();
    let widget = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    let page = Rc::new(Photos {
        ctx: ctx.clone(),
        widget: widget.clone(),
        subtitle: gtk::Label::new(None),
        fit: gtk::ToggleButton::builder()
            .icon_name("zoom-fit-best-symbolic")
            .tooltip_text("Show Whole Photos")
            .build(),
        store: store.clone(),
        grid: glib::WeakRef::new(),
        total: Cell::new(0),
        selection: gtk::MultiSelection::new(Some(store.clone())),
        anchor: Cell::new(0),
        dragged: Cell::new(false),
        drag_icon: RefCell::default(),
        generation: Cell::new(0),
        loading_more: Cell::new(false),
        refreshing: Cell::new(false),
        done: Cell::new(false),
        textures: RefCell::default(),
        bound: RefCell::default(),
        queue: RefCell::default(),
        wanted: RefCell::default(),
        viewer: RefCell::default(),
        sound: Cell::default(),
        requested: RefCell::default(),
        fetching: Cell::new(false),
        device: RefCell::default(),
    });

    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Cover)
            .width_request(150)
            .height_request(150)
            .build();
        picture.add_css_class("thumb");
        let badge = gtk::Label::builder()
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .margin_end(6)
            .margin_bottom(6)
            .visible(false)
            .css_classes(["video-badge"])
            .build();
        let check = gtk::Image::builder()
            .icon_name("object-select-symbolic")
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_end(6)
            .margin_top(6)
            .visible(false)
            .css_classes(["select-check"])
            .build();
        item.bind_property("selected", &check, "visible")
            .sync_create()
            .build();
        let overlay = gtk::Overlay::builder().child(&picture).build();
        overlay.add_overlay(&check);
        overlay.add_overlay(&badge);
        item.set_child(Some(&overlay));
    });
    {
        let page = Rc::downgrade(&page);
        factory.connect_bind(move |_, item| {
            let Some(page) = page.upgrade() else { return };
            let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
            let (Some(obj), Some(overlay)) = (
                item.item().and_downcast::<glib::BoxedAnyObject>(),
                item.child().and_downcast::<gtk::Overlay>(),
            ) else {
                return;
            };
            let photo = obj.borrow::<Photo>().clone();
            let picture = overlay
                .child()
                .and_downcast::<gtk::Picture>()
                .expect("picture");
            let badge = overlay
                .last_child()
                .and_downcast::<gtk::Label>()
                .expect("badge");
            badge.set_visible(is_video(&photo));
            badge.set_label(&format!("▶ {}", duration(photo.dur)));
            picture.set_tooltip_text(Some(&photo.name));
            // Lets a click on the grid find which item it hit.
            overlay.set_widget_name(&format!("tile:{}", item.position()));
            page.bind(photo.id, &picture);
        });
    }
    {
        let page = Rc::downgrade(&page);
        factory.connect_unbind(move |_, item| {
            let Some(page) = page.upgrade() else { return };
            let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
            if let Some(obj) = item.item().and_downcast::<glib::BoxedAnyObject>() {
                page.bound.borrow_mut().remove(&obj.borrow::<Photo>().id);
            }
        });
    }

    let grid = gtk::GridView::builder()
        .model(&page.selection)
        .factory(&factory)
        .max_columns(12)
        .min_columns(2)
        .css_classes(["photo-grid"])
        .build();
    page.grid.set(Some(&grid));
    {
        // Clicks are ours, not the grid's: plain click opens, Ctrl/Shift-click select,
        // right-click offers Copy for everything selected. Left clicks act on release, so a
        // press that becomes a drag (same gesture group) doesn't also open the photo.
        let click = gtk::GestureClick::builder()
            .button(0)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let weak = Rc::downgrade(&page);
        click.connect_pressed(move |g, _, x, y| {
            let (Some(page), Some(grid)) = (weak.upgrade(), g.widget()) else {
                return;
            };
            let Some(pos) = tile_at(&grid, x, y) else {
                return;
            };
            g.set_state(gtk::EventSequenceState::Claimed);
            grid.grab_focus();
            page.dragged.set(false);
            if g.current_button() == 3 {
                on_click(&page, &grid, pos, 3, g.current_event_state(), x, y);
            }
        });
        let weak = Rc::downgrade(&page);
        click.connect_released(move |g, n, x, y| {
            let (Some(page), Some(grid)) = (weak.upgrade(), g.widget()) else {
                return;
            };
            if n != 1 || g.current_button() != 1 || page.dragged.get() {
                return;
            }
            if let Some(pos) = tile_at(&grid, x, y) {
                on_click(&page, &grid, pos, 1, g.current_event_state(), x, y);
            }
        });
        // Drag tiles out to Files, chat apps or the desktop.
        let drag = gtk::DragSource::builder()
            .actions(gdk::DragAction::COPY)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let weak = Rc::downgrade(&page);
        drag.connect_prepare(move |d, x, y| {
            let page = weak.upgrade()?;
            let grid = d.widget()?;
            let pos = tile_at(&grid, x, y)?;
            page.dragged.set(true);
            Some(drag_provider(&page, pos).upcast())
        });
        let weak = Rc::downgrade(&page);
        drag.connect_drag_begin(move |_, d| {
            if let Some(icon) = weak.upgrade().and_then(|p| p.drag_icon.take()) {
                gtk::DragIcon::for_drag(d).set_child(Some(&icon));
            }
        });
        grid.add_controller(drag.clone());
        grid.add_controller(click.clone());
        drag.group_with(&click);
    }
    {
        // Esc clears the selection; Ctrl+C copies it.
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(&page);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(page) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if key == gdk::Key::Escape && !page.selection.selection().is_empty() {
                page.selection.unselect_all();
                return glib::Propagation::Stop;
            }
            if mods.contains(gdk::ModifierType::CONTROL_MASK) && key == gdk::Key::c {
                copy_selected(&page);
                return glib::Propagation::Stop;
            }
            if mods.contains(gdk::ModifierType::CONTROL_MASK) && key == gdk::Key::a {
                page.selection.select_all();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        grid.add_controller(keys);
    }
    {
        let page = Rc::downgrade(&page);
        grid.connect_activate(move |_, pos| {
            if let Some(page) = page.upgrade() {
                open_viewer(&page, pos);
            }
        });
    }
    let scroller = gtk::ScrolledWindow::builder()
        .child(&grid)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .build();
    {
        let page = Rc::downgrade(&page);
        scroller.vadjustment().connect_value_changed(move |adj| {
            if adj.value() + adj.page_size() * 2.0 >= adj.upper()
                && let Some(page) = page.upgrade()
            {
                load_more(&page);
            }
        });
    }
    {
        let page = Rc::downgrade(&page);
        page.upgrade().expect("page").fit.connect_toggled(move |b| {
            let Some(page) = page.upgrade() else { return };
            b.set_tooltip_text(Some(if b.is_active() {
                "Show Square Tiles"
            } else {
                "Show Whole Photos"
            }));
            for p in page.bound.borrow().values().filter_map(|w| w.upgrade()) {
                p.set_content_fit(page.content_fit());
            }
        });
    }
    widget.add_named(&scroller, Some("grid"));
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
    page
}

impl Photos {
    fn bind(self: &Rc<Self>, id: i64, picture: &gtk::Picture) {
        picture.set_content_fit(self.content_fit());
        self.bound.borrow_mut().insert(id, picture.downgrade());
        let thumb = self.thumb(id);
        picture.set_paintable(thumb.as_ref());
        if thumb.is_none() && self.requested.borrow_mut().insert(id) {
            self.queue.borrow_mut().push(id);
            fetch_thumbs(self);
        }
    }

    /// The thumbnail if it is here already: in memory, or on disk from an earlier visit.
    fn thumb(&self, id: i64) -> Option<gdk::Texture> {
        if let Some(t) = self.textures.borrow().get(&id) {
            return Some(t.clone());
        }
        let path = ctx::cache_dir("thumbs-480", &self.device.borrow()).join(format!("{id}.jpg"));
        let t = gdk::Texture::from_filename(&path).ok()?;
        self.textures.borrow_mut().insert(id, t.clone());
        Some(t)
    }

    fn photo_at(&self, pos: u32) -> Option<Photo> {
        let obj = self
            .store
            .item(pos)
            .and_downcast::<glib::BoxedAnyObject>()?;
        let photo = obj.borrow::<Photo>().clone();
        Some(photo)
    }

    fn show_thumb(&self, id: i64, jpeg: &[u8]) {
        let Ok(t) = gdk::Texture::from_bytes(&glib::Bytes::from(jpeg)) else {
            return;
        };
        let dir = ctx::cache_dir("thumbs-480", &self.device.borrow());
        let path = dir.join(format!("{id}.jpg"));
        let tmp = dir.join(format!("{id}.jpg.part"));
        let _ = std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(&tmp, jpeg))
            .and_then(|_| std::fs::rename(&tmp, &path));
        if let Some(p) = self.bound.borrow().get(&id).and_then(|w| w.upgrade()) {
            p.set_paintable(Some(&t));
        }
        self.textures.borrow_mut().insert(id, t.clone());
        if let Some(v) = self.viewer.borrow().upgrade() {
            v.thumb_arrived(id, &t);
        }
    }

    /// Asks for missing thumbnails around `pos` (nearest first), for going through the gallery
    /// faster than full photos arrive.
    fn want_around(self: &Rc<Self>, pos: u32) {
        let dir = ctx::cache_dir("thumbs-480", &self.device.borrow());
        let reach = THUMBS_PER_REQUEST as i32 / 2;
        let ids: Vec<i64> = std::iter::once(0)
            .chain((1..reach).flat_map(|d| [d, -d]))
            .filter_map(|by| self.photo_at(step(pos, by, self.store.n_items())?))
            .map(|p| p.id)
            .filter(|id| {
                !self.textures.borrow().contains_key(id) && !dir.join(format!("{id}.jpg")).exists()
            })
            .collect();
        let any = !ids.is_empty();
        self.wanted.replace(ids);
        if any {
            fetch_thumbs(self);
        }
    }
}

/// Reloads the gallery from the top (device changed, reconnected, or Refresh).
pub fn reload(page: &Rc<Photos>) {
    let device = page.ctx.device().map(|d| d.id).unwrap_or_default();
    if *page.device.borrow() != device {
        page.textures.borrow_mut().clear();
        *page.device.borrow_mut() = device.clone();
    }
    page.generation.set(page.generation.get() + 1);
    page.subtitle.set_label("");
    page.store.remove_all();
    page.bound.borrow_mut().clear();
    page.queue.borrow_mut().clear();
    page.requested.borrow_mut().clear();
    page.done.set(false);
    page.loading_more.set(false);
    page.refreshing.set(false);
    // The newest photos as last seen (saved by the app, or fetched by the service when the
    // phone connected): shown at once, refreshed from the phone right after.
    match cached_list(&device) {
        Some(r) if !r.items.is_empty() => {
            show_list(page, r, true);
            page.refreshing.set(true);
        }
        _ => page.widget.set_visible_child_name("loading"),
    }
    load_more(page);
}

/// The first page of the gallery as saved last time (`gallery/<device>/list.json`, the
/// phone's own `photos.list` answer).
fn cached_list(device: &str) -> Option<ListReply> {
    let bytes = std::fs::read(ctx::cache_dir("gallery", device).join("list.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_list(device: &str, reply: &serde_json::Value) {
    let dir = ctx::cache_dir("gallery", device);
    let tmp = dir.join("list.json.part");
    if let Ok(bytes) = serde_json::to_vec(reply) {
        let _ = std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(&tmp, bytes))
            .and_then(|_| std::fs::rename(&tmp, dir.join("list.json")));
    }
}

/// Puts a page of results on screen: appended, or (`replace`) instead of what is there.
fn show_list(page: &Rc<Photos>, r: ListReply, replace: bool) {
    page.done.set(r.items.len() < PAGE);
    let same = replace
        && page.store.n_items() as usize == r.items.len()
        && r.items.iter().enumerate().all(|(i, p)| {
            page.store
                .item(i as u32)
                .and_downcast::<glib::BoxedAnyObject>()
                .is_some_and(|o| o.borrow::<Photo>().id == p.id)
        });
    if !same {
        let objs: Vec<glib::BoxedAnyObject> =
            r.items.into_iter().map(glib::BoxedAnyObject::new).collect();
        if replace {
            page.store.splice(0, page.store.n_items(), &objs);
        } else {
            page.store.extend_from_slice(&objs);
        }
    }
    page.total.set(r.total);
    page.subtitle.set_label(&match r.total {
        0 => String::new(),
        1 => "1 item".into(),
        n => format!("{n} items"),
    });
    if page.store.n_items() == 0 {
        show_status(
            page,
            ctx::status_page(
                "image-x-generic-symbolic",
                "No Photos Yet",
                "Photos and videos on your phone show up here.",
            ),
        );
    } else {
        page.widget.set_visible_child_name("grid");
    }
}

fn load_more(page: &Rc<Photos>) {
    if page.loading_more.get() || page.done.get() {
        return;
    }
    page.loading_more.set(true);
    let generation = page.generation.get();
    let refreshing = page.refreshing.get();
    let offset = if refreshing { 0 } else { page.store.n_items() };
    let device = page.device.borrow().clone();
    let page = page.clone();
    glib::spawn_future_local(async move {
        let body = serde_json::json!({ "offset": offset, "limit": PAGE });
        let result = page.ctx.request_patient("photos.list", body).await;
        if page.generation.get() != generation {
            return;
        }
        page.loading_more.set(false);
        page.refreshing.set(false);
        if offset == 0
            && let Ok(v) = &result
        {
            save_list(&device, v);
        }
        let reply = result.and_then(|v| {
            serde_json::from_value::<ListReply>(v).map_err(|e| ReqError::Other(e.to_string()))
        });
        match reply {
            Ok(r) => show_list(&page, r, refreshing),
            // The saved list stays up while the phone is away.
            Err(ReqError::Offline) if refreshing => {}
            Err(e) if refreshing => page.ctx.toast(&e.text()),
            Err(e) if offset == 0 => show_status(&page, ctx::error_page(&e, "Gallery")),
            Err(e) => page.ctx.toast(&e.text()),
        }
    });
}

fn show_status(page: &Photos, status: adw::StatusPage) {
    let retry = ctx::retry_button();
    let weak = page.widget.downgrade();
    retry.connect_clicked(move |_| {
        if let Some(w) = weak.upgrade() {
            w.activate_action("win.reload", None).ok();
        }
    });
    status.set_child(Some(&retry));
    if let Some(old) = page.widget.child_by_name("status") {
        page.widget.remove(&old);
    }
    page.widget.add_named(&status, Some("status"));
    page.widget.set_visible_child_name("status");
}

/// Asks the phone for queued thumbnails, a batch at a time, newest-bound first.
fn fetch_thumbs(page: &Rc<Photos>) {
    if page.fetching.get() {
        return;
    }
    page.fetching.set(true);
    let page = page.clone();
    glib::spawn_future_local(async move {
        loop {
            let generation = page.generation.get();
            let ids: Vec<i64> = {
                let mut q = page.queue.borrow_mut();
                // Only what is still on screen; scrolled-past ones are asked for again later.
                let bound = page.bound.borrow();
                q.retain(|id| bound.contains_key(id));
                let mut ids = page.wanted.take();
                // They may have come with the batch before.
                ids.retain(|id| !page.textures.borrow().contains_key(id));
                let take = q.len().min(THUMBS_PER_REQUEST.saturating_sub(ids.len()));
                ids.extend(q.drain(..take));
                let mut seen = HashSet::new();
                ids.retain(|id| seen.insert(*id));
                ids
            };
            {
                let mut req = page.requested.borrow_mut();
                let bound = page.bound.borrow();
                req.retain(|id| bound.contains_key(id) || page.textures.borrow().contains_key(id));
            }
            if ids.is_empty() {
                break;
            }
            let body = serde_json::json!({ "ids": ids, "size": THUMB_PX });
            let reply = page.ctx.request_patient("photos.thumbs", body).await;
            if page.generation.get() != generation {
                continue;
            }
            let Ok(reply) = reply.and_then(|v| {
                serde_json::from_value::<ThumbsReply>(v).map_err(|e| ReqError::Other(e.to_string()))
            }) else {
                for id in &ids {
                    page.requested.borrow_mut().remove(id);
                }
                break;
            };
            let got: HashSet<i64> = reply.items.iter().map(|t| t.id).collect();
            for t in reply.items {
                if let Ok(jpeg) = B64.decode(t.data) {
                    page.show_thumb(t.id, &jpeg);
                }
            }
            // Left out (over the size budget): ask again in the next batch.
            let mut q = page.queue.borrow_mut();
            for id in ids.into_iter().filter(|id| !got.contains(id)) {
                q.push(id);
            }
        }
        page.fetching.set(false);
    });
}

impl Photos {
    fn content_fit(&self) -> gtk::ContentFit {
        if self.fit.is_active() {
            gtk::ContentFit::Contain
        } else {
            gtk::ContentFit::Cover
        }
    }
}

/// Loads a photo the way it was taken: camera JPEGs are often stored sideways with an EXIF
/// rotation tag, which plain texture loading ignores.
fn load_upright(path: &std::path::Path) -> Option<gdk::Texture> {
    match gtk::gdk_pixbuf::Pixbuf::from_file(path) {
        Ok(p) => {
            let p = p.apply_embedded_orientation().unwrap_or(p);
            #[allow(deprecated)]
            Some(gdk::Texture::for_pixbuf(&p))
        }
        Err(_) => gdk::Texture::from_filename(path).ok(),
    }
}

fn duration(ms: i64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn human_size(bytes: u64) -> String {
    glib::format_size(bytes).to_string()
}

/// How long the previous/next buttons stay after the mouse stops moving.
const ARROWS_MS: u64 = 2000;
/// Flicking through photos with a held arrow key only downloads the one it stops on.
const SETTLE_MS: u64 = 200;
/// How often the progress of a download is refreshed.
const PROGRESS_MS: u64 = 400;
/// J and L jump this many seconds in a video.
const SKIP_SECS: f64 = 10.0;
/// Ask for more of the gallery when the viewer gets this close to the end of the list.
const NEAR_END: u32 = 20;
const MAX_ZOOM: f64 = 8.0;
const ZOOM_STEP: f64 = 1.25;
/// Where a double click zooms to.
const CLICK_ZOOM: f64 = 2.5;

/// The full-size viewer. Left/Right (or the buttons that appear when the mouse moves) go
/// through the gallery.
struct Viewer {
    page: Rc<Photos>,
    dialog: adw::Dialog,
    view: adw::ToolbarView,
    /// Full screen: everything below the header moves into this window.
    full: RefCell<Option<gtk::Window>>,
    leave_full: gtk::Button,
    title: adw::WindowTitle,
    /// "loading", "photo", and, made when needed, "status" and "player".
    stack: gtk::Stack,
    picture: gtk::Picture,
    /// Around the picture, to move about when it is zoomed in. 1 = the whole photo.
    scroller: gtk::ScrolledWindow,
    zoom: Cell<f64>,
    toasts: adw::ToastOverlay,
    copy: gtk::Button,
    open: gtk::Button,
    prev: gtk::Button,
    next: gtk::Button,
    /// Previous, next and, in full screen, the button to leave it.
    arrows: [gtk::Revealer; 3],
    hide_arrows: RefCell<Option<glib::SourceId>>,
    /// Where the mouse was last: GTK also reports "motion" when only the content changed.
    mouse: Cell<Option<(f64, f64)>>,
    photo: RefCell<Photo>,
    pos: Cell<u32>,
    /// Bumped for every photo shown, so a late download doesn't replace a newer photo.
    turn: Cell<u64>,
    /// The downloaded file (and, for photos, the picture) for Copy and Open.
    file: RefCell<Option<(std::path::PathBuf, Option<gdk::Texture>)>>,
    player: RefCell<Option<Rc<crate::player::Player>>>,
    /// Waiting for the phone. What to say until something arrives, if not the usual.
    loading: Cell<bool>,
    waiting: Cell<Option<&'static str>>,
    /// Progress of a photo, on top of its small picture.
    progress: gtk::Revealer,
    card: crate::loading::Card,
    /// Says that the photo on screen couldn't be loaded, with Try Again.
    problem: RefCell<Option<adw::Toast>>,
}

fn is_video(p: &Photo) -> bool {
    p.dur > 0 || p.mime.starts_with("video/")
}

/// The position `by` steps from `pos` in a list of `len`, if there is one.
fn step(pos: u32, by: i32, len: u32) -> Option<u32> {
    pos.checked_add_signed(by).filter(|p| *p < len)
}

/// Opens the photo or video at a grid position full size, with Copy, Save and Open; videos
/// play right here (Open uses the video player).
fn open_viewer(page: &Rc<Photos>, pos: u32) {
    let Some(photo) = page.photo_at(pos) else {
        return;
    };
    let title = adw::WindowTitle::new("", "");
    let header = adw::HeaderBar::builder().title_widget(&title).build();
    let stack = gtk::Stack::new();
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .width_request(48)
        .height_request(48)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    stack.add_named(&spinner, Some("loading"));
    let picture = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::Contain)
        .hexpand(true)
        .vexpand(true)
        .build();
    let scroller = gtk::ScrolledWindow::builder().child(&picture).build();
    stack.add_named(&scroller, Some("photo"));

    // Not focused by a click: Space stays play/pause.
    let copy = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text("Copy (Ctrl+C)")
        .focus_on_click(false)
        .build();
    let save = gtk::Button::builder()
        .icon_name("folder-download-symbolic")
        .tooltip_text("Save to Downloads (Ctrl+S)")
        .focus_on_click(false)
        .build();
    let open = gtk::Button::builder()
        .label("Open")
        .tooltip_text("Open in another app (Ctrl+O)")
        .focus_on_click(false)
        .css_classes(["suggested-action"])
        .build();
    let enter_full = gtk::Button::builder()
        .icon_name("view-fullscreen-symbolic")
        .tooltip_text("Full Screen (F)")
        .focus_on_click(false)
        .build();
    header.pack_start(&enter_full);
    header.pack_end(&open);
    header.pack_end(&save);
    header.pack_end(&copy);

    // Focusable, so the arrow keys keep working when a focused video control goes away.
    let overlay = gtk::Overlay::builder()
        .child(&stack)
        .focusable(true)
        .build();
    let arrow = |icon: &str, tip: &str, side: gtk::Align| {
        // Not focusable: the keyboard has the arrow keys.
        let b = gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tip)
            .focusable(false)
            .css_classes(["osd", "circular", "viewer-arrow"])
            .build();
        let r = gtk::Revealer::builder()
            .child(&b)
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .halign(side)
            .valign(gtk::Align::Center)
            .margin_start(12)
            .margin_end(12)
            .build();
        overlay.add_overlay(&r);
        (b, r)
    };
    let (prev, prev_r) = arrow("go-previous-symbolic", "Previous", gtk::Align::Start);
    let (next, next_r) = arrow("go-next-symbolic", "Next", gtk::Align::End);

    let (leave_full, leave_r) = arrow(
        "view-restore-symbolic",
        "Leave Full Screen (Esc)",
        gtk::Align::End,
    );
    leave_r.set_valign(gtk::Align::Start);
    leave_r.set_margin_top(12);
    leave_full.set_visible(false);

    let card = crate::loading::Card::new();
    card.widget.add_css_class("osd");
    let progress = gtk::Revealer::builder()
        .child(&card.widget)
        .transition_type(gtk::RevealerTransitionType::Crossfade)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::End)
        .margin_bottom(24)
        .can_target(false)
        .build();
    overlay.add_overlay(&progress);

    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    // Messages show on top of the photo; the window's own would be behind this dialog.
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&overlay));
    view.set_content(Some(&toasts));
    let dialog = adw::Dialog::builder()
        .content_width(900)
        .content_height(680)
        .child(&view)
        .build();
    dialog.add_css_class("viewer");

    let v = Rc::new(Viewer {
        page: page.clone(),
        dialog: dialog.clone(),
        view: view.clone(),
        full: RefCell::default(),
        leave_full: leave_full.clone(),
        title,
        stack,
        picture,
        scroller: scroller.clone(),
        zoom: Cell::new(1.0),
        toasts,
        copy: copy.clone(),
        open: open.clone(),
        prev: prev.clone(),
        next: next.clone(),
        arrows: [prev_r, next_r, leave_r],
        hide_arrows: RefCell::default(),
        mouse: Cell::new(None),
        photo: RefCell::new(photo),
        pos: Cell::new(pos),
        turn: Cell::new(0),
        file: RefCell::default(),
        player: RefCell::default(),
        loading: Cell::new(false),
        waiting: Cell::new(None),
        progress,
        card,
        problem: RefCell::default(),
    });
    for button in [&enter_full, &leave_full] {
        let weak = Rc::downgrade(&v);
        button.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade() {
                v.toggle_full();
            }
        });
    }
    page.viewer.replace(Rc::downgrade(&v));
    for (button, by) in [(&prev, -1), (&next, 1)] {
        let weak = Rc::downgrade(&v);
        button.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade() {
                v.go(by);
            }
        });
    }
    {
        let weak = Rc::downgrade(&v);
        copy.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade() {
                v.copy();
            }
        });
        let weak = Rc::downgrade(&v);
        open.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade() {
                v.launch();
            }
        });
        let weak = Rc::downgrade(&v);
        save.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade() {
                v.save();
            }
        });
    }
    dialog.add_controller(v.keys());
    {
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(&v);
        motion.connect_motion(move |_, x, y| {
            let Some(v) = weak.upgrade() else { return };
            let moved = v
                .mouse
                .replace(Some((x, y)))
                .is_some_and(|(px, py)| (px - x).abs() + (py - y).abs() >= 1.0);
            if moved {
                v.show_arrows(true);
            }
        });
        let weak = Rc::downgrade(&v);
        motion.connect_leave(move |_| {
            if let Some(v) = weak.upgrade() {
                v.show_arrows(false);
            }
        });
        overlay.add_controller(motion);
    }
    {
        // Zoom: Ctrl+wheel and double click, towards the mouse. Zoomed in, drag moves about.
        let wheel = gtk::EventControllerScroll::builder()
            .flags(gtk::EventControllerScrollFlags::VERTICAL)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let weak = Rc::downgrade(&v);
        wheel.connect_scroll(move |c, _, dy| {
            let ctrl = c
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK);
            let Some(v) = weak.upgrade().filter(|_| ctrl) else {
                return glib::Propagation::Proceed;
            };
            v.zoom_to(v.zoom.get() * ZOOM_STEP.powf(-dy), v.mouse.get());
            glib::Propagation::Stop
        });
        scroller.add_controller(wheel);

        let double = gtk::GestureClick::new();
        let weak = Rc::downgrade(&v);
        double.connect_pressed(move |_, n, x, y| {
            if let Some(v) = weak.upgrade().filter(|_| n == 2) {
                let to = if v.zoom.get() > 1.0 { 1.0 } else { CLICK_ZOOM };
                v.zoom_to(to, Some((x, y)));
            }
        });
        scroller.add_controller(double);

        let pan = gtk::GestureDrag::new();
        let from = Rc::new(Cell::new((0.0, 0.0)));
        let (weak, start) = (Rc::downgrade(&v), from.clone());
        pan.connect_drag_begin(move |_, _, _| {
            if let Some(v) = weak.upgrade() {
                let (h, w) = (v.scroller.hadjustment(), v.scroller.vadjustment());
                start.set((h.value(), w.value()));
            }
        });
        let weak = Rc::downgrade(&v);
        pan.connect_drag_update(move |g, dx, dy| {
            let Some(v) = weak.upgrade().filter(|v| v.zoom.get() > 1.0) else {
                return;
            };
            if dx.abs() + dy.abs() > 4.0 {
                g.set_state(gtk::EventSequenceState::Claimed);
            }
            let (x, y) = from.get();
            v.scroller.hadjustment().set_value(x - dx);
            v.scroller.vadjustment().set_value(y - dy);
        });
        scroller.add_controller(pan);
    }
    {
        // The dialog keeps the viewer alive; closing it also stops a playing video.
        let keep = RefCell::new(Some(v.clone()));
        dialog.connect_closed(move |_| {
            if let Some(v) = keep.take() {
                v.turn.set(v.turn.get() + 1);
                v.set_full(false);
                v.player.take();
                v.page.ctx.stop_view();
                if v.pos.get() != pos {
                    v.show_in_grid();
                }
                if let Some(t) = v.hide_arrows.take() {
                    t.remove();
                }
            }
        });
    }
    dialog.present(Some(&page.ctx.window));
    overlay.grab_focus();
    v.show(true);
}

/// `zoom` within limits; close to the whole photo counts as the whole photo.
fn clamp_zoom(zoom: f64) -> f64 {
    if zoom < 1.05 { 1.0 } else { zoom.min(MAX_ZOOM) }
}

/// The scroll position that keeps the point `at` (from the edge of the view) in place when a
/// picture scrolled to `value` grows by `factor`.
fn keep_point(value: f64, at: f64, factor: f64) -> f64 {
    ((value + at) * factor - at).max(0.0)
}

impl Viewer {
    /// Left/Right and the other shortcuts, for the dialog and the full-screen window.
    fn keys(self: &Rc<Self>) -> gtk::EventControllerKey {
        let keys = gtk::EventControllerKey::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            if let Some(v) = weak.upgrade()
                && v.shortcut(key, mods)
            {
                return glib::Propagation::Stop;
            }
            let by = match key {
                gdk::Key::Left | gdk::Key::KP_Left => -1,
                gdk::Key::Right | gdk::Key::KP_Right => 1,
                _ => return glib::Propagation::Proceed,
            };
            let held = gdk::ModifierType::SHIFT_MASK
                | gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SUPER_MASK;
            let Some(v) = weak.upgrade().filter(|_| !mods.intersects(held)) else {
                return glib::Propagation::Proceed;
            };
            // Tabbed to the video's time slider: there the arrows seek.
            let on_slider = v.focused().is_some_and(|f| f.is::<gtk::Scale>());
            if on_slider {
                return glib::Propagation::Proceed;
            }
            v.show_arrows(false);
            v.go(by);
            glib::Propagation::Stop
        });
        keys
    }

    fn focused(&self) -> Option<gtk::Widget> {
        self.stack.root().and_then(|r| r.focus())
    }

    fn toggle_full(self: &Rc<Self>) {
        let on = self.full.borrow().is_none();
        self.set_full(on);
    }

    /// Full screen shows only the photo or video; buttons and controls come with the mouse.
    fn set_full(self: &Rc<Self>, on: bool) {
        if on == self.full.borrow().is_some() {
            return;
        }
        // The zoom is measured in the old size.
        self.zoom_to(1.0, None);
        if on {
            let main = &self.page.ctx.window;
            let w = gtk::Window::builder()
                .transient_for(main)
                .title(self.photo.borrow().name.as_str())
                .css_classes(["viewer", "viewer-full"])
                .build();
            w.set_application(main.application().as_ref());
            w.add_controller(self.keys());
            let weak = Rc::downgrade(self);
            w.connect_close_request(move |_| {
                if let Some(v) = weak.upgrade() {
                    v.set_full(false);
                }
                glib::Propagation::Stop
            });
            self.view.set_content(None::<&gtk::Widget>);
            w.set_child(Some(&self.toasts));
            w.fullscreen();
            w.present();
            self.full.replace(Some(w));
        } else if let Some(w) = self.full.take() {
            w.set_child(None::<&gtk::Widget>);
            self.view.set_content(Some(&self.toasts));
            w.destroy();
            self.page.ctx.window.present();
        }
        self.leave_full.set_visible(on);
        if let Some(p) = self.player.borrow().as_ref() {
            p.set_floating(on);
        }
        if let Some(o) = self.stack.parent() {
            o.grab_focus();
            if !on {
                o.set_cursor_from_name(None);
            }
        }
        self.show_arrows(true);
    }

    /// Handles the viewer's shortcuts other than Left/Right; false if it isn't one.
    fn shortcut(self: &Rc<Self>, key: gdk::Key, mods: gdk::ModifierType) -> bool {
        use gdk::Key;
        if mods.intersects(gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK) {
            return false;
        }
        let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
        let player = self.player.borrow().clone();
        match key.to_lower() {
            Key::c if ctrl => self.copy(),
            Key::s if ctrl => self.save(),
            Key::o if ctrl => self.launch(),
            Key::plus | Key::equal | Key::KP_Add => {
                self.zoom_to(self.zoom.get() * ZOOM_STEP, None);
            }
            Key::minus | Key::KP_Subtract => self.zoom_to(self.zoom.get() / ZOOM_STEP, None),
            Key::_0 | Key::KP_0 => self.zoom_to(1.0, None),
            Key::space if !ctrl => {
                // On a focused button, Space presses that button.
                let on_button = self.focused().is_some_and(|f| f.is::<gtk::Button>());
                match player {
                    Some(p) if !on_button => p.toggle(),
                    _ => return false,
                }
            }
            Key::f if !ctrl => self.toggle_full(),
            Key::F11 => self.toggle_full(),
            Key::Escape if self.full.borrow().is_some() => self.set_full(false),
            // On a focused slider, Up and Down move that one.
            Key::Up | Key::Down if !ctrl => {
                let on_slider = self.focused().is_some_and(|f| f.is::<gtk::Scale>());
                let Some(p) = player.filter(|_| !on_slider) else {
                    return false;
                };
                p.nudge_volume(if key == Key::Up { 0.05 } else { -0.05 });
                self.show_arrows(true);
            }
            // The letters of YouTube's player.
            Key::k | Key::j | Key::l | Key::m if !ctrl => {
                let Some(p) = player else { return false };
                match key.to_lower() {
                    Key::k => p.toggle(),
                    Key::j => p.skip(-SKIP_SECS),
                    Key::l => p.skip(SKIP_SECS),
                    _ => p.toggle_mute(),
                }
                self.show_arrows(true);
            }
            _ => return false,
        }
        true
    }

    /// Zooms the photo, keeping the point `at` (by default the middle) where it is.
    fn zoom_to(&self, zoom: f64, at: Option<(f64, f64)>) {
        if self.stack.visible_child_name().as_deref() != Some("photo") {
            return;
        }
        let (old, new) = (self.zoom.get(), clamp_zoom(zoom));
        if old == new {
            return;
        }
        self.zoom.set(new);
        let (w, h) = (self.scroller.width() as f64, self.scroller.height() as f64);
        let (x, y) = at.unwrap_or((w / 2.0, h / 2.0));
        if new == 1.0 {
            self.picture.set_size_request(-1, -1);
            self.scroller.set_cursor_from_name(None);
            return;
        }
        self.scroller.set_cursor_from_name(Some("move"));
        self.picture
            .set_size_request((w * new) as i32, (h * new) as i32);
        // The new size applies at the next layout; tell the scrollbars now, so they can take
        // the new position.
        for (adj, view, at) in [
            (self.scroller.hadjustment(), w, x),
            (self.scroller.vadjustment(), h, y),
        ] {
            let value = keep_point(adj.value(), at, new / old);
            adj.set_upper((view * new).floor());
            adj.set_value(value);
        }
    }

    /// A message on top of the photo, or in the window once the viewer is closed.
    fn toast(&self, text: &str) {
        if self.toasts.is_mapped() {
            let t = ctx::plain_toast(text);
            // The latest one counts: don't queue it behind the one before.
            t.set_priority(adw::ToastPriority::High);
            self.toasts.add_toast(t);
        } else {
            self.page.ctx.toast(text);
        }
    }

    /// Scrolls the gallery to the photo that was open last.
    fn show_in_grid(&self) {
        let (Some(grid), Some((pos, _))) = (self.page.grid.upgrade(), self.neighbour(0)) else {
            return;
        };
        // After the closing dialog has given the focus back to where it was.
        glib::idle_add_local_once(move || {
            if grid.model().is_some_and(|m| pos < m.n_items()) {
                grid.scroll_to(pos, gtk::ListScrollFlags::FOCUS, None);
            }
        });
    }

    /// Goes `by` photos forward or back from the one on screen.
    fn go(self: &Rc<Self>, by: i32) {
        let Some((pos, photo)) = self.neighbour(by) else {
            return;
        };
        self.pos.set(pos);
        self.photo.replace(photo);
        if let Some(o) = self.stack.parent() {
            o.grab_focus();
        }
        self.show(false);
    }

    fn neighbour(&self, by: i32) -> Option<(u32, Photo)> {
        let (page, id) = (&self.page, self.photo.borrow().id);
        // New photos may have moved this one since it was opened.
        if page.photo_at(self.pos.get()).is_none_or(|p| p.id != id)
            && let Some(pos) =
                (0..page.store.n_items()).find(|i| page.photo_at(*i).is_some_and(|p| p.id == id))
        {
            self.pos.set(pos);
        }
        let pos = step(self.pos.get(), by, page.store.n_items())?;
        Some((pos, page.photo_at(pos)?))
    }

    /// Shows or hides the previous/next buttons; shown, they go away once the mouse rests.
    fn show_arrows(self: &Rc<Self>, on: bool) {
        if let Some(t) = self.hide_arrows.take() {
            t.remove();
        }
        if on {
            self.update_arrows();
            let weak = Rc::downgrade(self);
            let wait = std::time::Duration::from_millis(ARROWS_MS);
            let timer = glib::timeout_add_local(wait, move || {
                let Some(v) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let hovered = [&v.prev, &v.next, &v.leave_full]
                    .iter()
                    .any(|b| b.state_flags().contains(gtk::StateFlags::PRELIGHT));
                if hovered {
                    return glib::ControlFlow::Continue;
                }
                v.hide_arrows.take();
                v.reveal(false);
                glib::ControlFlow::Break
            });
            self.hide_arrows.replace(Some(timer));
        }
        self.reveal(on);
    }

    fn reveal(&self, on: bool) {
        self.arrows.iter().for_each(|r| r.set_reveal_child(on));
        if let Some(p) = self.player.borrow().as_ref() {
            p.show_controls(on);
        }
        if self.full.borrow().is_some()
            && let Some(o) = self.stack.parent()
        {
            o.set_cursor_from_name((!on).then_some("none"));
        }
    }

    /// No Previous on the first photo, no Next on the last.
    fn update_arrows(&self) {
        self.prev.set_visible(self.neighbour(-1).is_some());
        self.next.set_visible(self.neighbour(1).is_some());
    }

    /// Puts the current photo on screen: its thumbnail at once, the real thing when it is here.
    /// `clicked`: opened from the grid, not reached with the arrows.
    fn show(self: &Rc<Self>, clicked: bool) {
        let photo = self.photo.borrow().clone();
        let turn = self.turn.get() + 1;
        self.turn.set(turn);
        self.file.take();
        self.player.take();
        self.loading.set(true);
        self.toasts.remove_css_class("above-controls");
        self.waiting.set(None);
        self.progress.set_reveal_child(false);
        if let Some(t) = self.problem.take() {
            t.dismiss();
        }
        self.zoom.set(1.0);
        self.picture.set_size_request(-1, -1);
        self.scroller.set_cursor_from_name(None);
        self.copy.set_sensitive(false);
        self.open.set_sensitive(false);
        self.title.set_title(&photo.name);
        let total = self.page.total.get().max(self.page.store.n_items().into());
        self.title.set_subtitle(&format!(
            "{} · {} · {} of {total}",
            ctx::long_time(photo.date),
            human_size(photo.size),
            self.pos.get() + 1,
        ));
        if self.pos.get() + NEAR_END >= self.page.store.n_items() {
            load_more(&self.page);
        }
        self.update_arrows();

        let video = is_video(&photo);
        let thumb = self.page.thumb(photo.id);
        self.picture.set_paintable(thumb.as_ref());
        let card = if video {
            let card = crate::loading::Card::new();
            let page = self.status(
                "media-playback-start-symbolic",
                "Getting the Video…",
                "",
                Some(card.widget.clone().upcast()),
            );
            // Which video it is, instead of the play sign.
            if let Some(t) = &thumb {
                page.set_paintable(Some(t));
            }
            card
        } else {
            self.card.clone()
        };
        card.update(None, None);
        if !video {
            self.stack
                .set_visible_child_name(if thumb.is_some() { "photo" } else { "loading" });
        }
        if let Some(old) = self.stack.child_by_name("player") {
            self.stack.remove(&old);
        }

        // What the previous photo was still downloading would only slow this one down.
        self.page.ctx.stop_view();
        self.page.want_around(self.pos.get());
        self.follow(photo.id, turn, card);
        let weak = Rc::downgrade(self);
        let ctx = self.page.ctx.clone();
        glib::spawn_future_local(async move {
            let current = || weak.upgrade().filter(|v| v.turn.get() == turn);
            if !clicked {
                glib::timeout_future(std::time::Duration::from_millis(SETTLE_MS)).await;
                if current().is_none() {
                    return;
                }
            }
            let mut result = ctx.view_photo(photo.id).await;
            // The Wi-Fi may have dropped for a moment: wait for the phone and ask once more.
            if matches!(
                result,
                Err(ctx::ReqError::Offline | ctx::ReqError::Other(_))
            ) {
                let Some(v) = current() else { return };
                v.waiting.set(Some("Reconnecting to your phone…"));
                drop(v);
                let back = ctx.wait_connected().await;
                if current().is_none() {
                    return;
                }
                if back {
                    result = ctx.view_photo(photo.id).await;
                }
            }
            let Some(v) = current() else { return };
            match result {
                Ok(path) if video => v.play(path, clicked),
                Ok(path) => {
                    // Decoding a big photo takes a moment: not on the thread that draws.
                    drop(v);
                    let file = path.clone();
                    let texture = gtk::gio::spawn_blocking(move || load_upright(&file)).await;
                    if let Some(v) = current() {
                        v.show_photo(path, texture.ok().flatten());
                    }
                }
                Err(e) if video => v.failed("Couldn't Get the Video", &e.text()),
                Err(e) => v.failed("Couldn't Load the Photo", &e.text()),
            }
        });
    }

    /// Keeps the progress `card` up to date while the item of this `turn` is downloading.
    fn follow(self: &Rc<Self>, id: i64, turn: u64, card: crate::loading::Card) {
        let weak = Rc::downgrade(self);
        let ctx = self.page.ctx.clone();
        let key = format!("{id}-");
        glib::spawn_future_local(async move {
            let current = || {
                weak.upgrade()
                    .filter(|v| v.turn.get() == turn && v.loading.get())
            };
            loop {
                glib::timeout_future(std::time::Duration::from_millis(PROGRESS_MS)).await;
                if current().is_none() {
                    return;
                }
                let (Some(proxy), Some(device)) = (ctx.proxy(), ctx.device()) else {
                    continue;
                };
                let rows = crate::transfers::list_of(&proxy).await;
                let Some(v) = current() else { return };
                let row = rows
                    .iter()
                    .rev()
                    .find(|r| r.key == key && r.device == device.id);
                card.update(row, v.waiting.get());
                // Only used for photos; most are here before it would show.
                v.progress.set_reveal_child(
                    !is_video(&v.photo.borrow()) && (row.is_some() || v.waiting.get().is_some()),
                );
            }
        });
    }

    fn loaded(&self) {
        self.loading.set(false);
        self.progress.set_reveal_child(false);
    }

    /// The small picture of a photo that had none yet, until the real one is here.
    fn thumb_arrived(&self, id: i64, thumb: &gdk::Texture) {
        if self.photo.borrow().id == id
            && self.stack.visible_child_name().as_deref() == Some("loading")
        {
            self.picture.set_paintable(Some(thumb));
            self.stack.set_visible_child_name("photo");
        }
    }

    fn show_photo(self: &Rc<Self>, path: std::path::PathBuf, texture: Option<gdk::Texture>) {
        let Some(texture) = texture else {
            self.failed(
                "Couldn't Show the Photo",
                "This photo's format can't be shown here",
            );
            return;
        };
        self.picture.set_paintable(Some(&texture));
        self.stack.set_visible_child_name("photo");
        self.ready(path, Some(texture));
    }

    fn play(self: &Rc<Self>, path: std::path::PathBuf, clicked: bool) {
        let player = crate::player::Player::new(&path, self.page.sound.get());
        self.ready(path, None);
        let Some(player) = player else {
            // No GStreamer GTK sink on this computer: use the video player.
            if clicked {
                self.launch();
                self.dialog.close();
            } else {
                self.status(
                    "media-playback-start-symbolic",
                    "Video Ready",
                    "Click Open to play it in your video player.",
                    None,
                );
            }
            return;
        };
        let weak = Rc::downgrade(self);
        let turn = self.turn.get();
        player.connect(move |e| {
            let Some(v) = weak.upgrade().filter(|v| v.turn.get() == turn) else {
                return;
            };
            match e {
                crate::player::Event::Volume(s) => v.page.sound.set(s),
                crate::player::Event::Fullscreen => v.toggle_full(),
                // Not from inside the player's own callback: this drops it.
                crate::player::Event::Failed => {
                    let weak = Rc::downgrade(&v);
                    glib::idle_add_local_once(move || {
                        if let Some(v) = weak.upgrade().filter(|v| v.turn.get() == turn) {
                            v.cannot_play();
                        }
                    });
                }
            }
        });
        player.set_floating(self.full.borrow().is_some());
        self.stack.add_named(&player.widget, Some("player"));
        self.stack.set_visible_child_name("player");
        self.toasts.add_css_class("above-controls");
        self.player.replace(Some(player));
    }

    fn cannot_play(self: &Rc<Self>) {
        if self.player.take().is_none() {
            return;
        }
        let open = gtk::Button::builder()
            .label("Open in Another App")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let weak = Rc::downgrade(self);
        open.connect_clicked(move |_| {
            if let Some(v) = weak.upgrade() {
                v.launch();
            }
        });
        self.status(
            "dialog-warning-symbolic",
            "Can't Play This Video Here",
            "It may be damaged, or in a format this computer has no support for.",
            Some(open.upcast()),
        );
        if let Some(old) = self.stack.child_by_name("player") {
            self.stack.remove(&old);
        }
    }

    fn ready(&self, path: std::path::PathBuf, texture: Option<gdk::Texture>) {
        self.loaded();
        self.file.replace(Some((path, texture)));
        self.copy.set_sensitive(true);
        self.open.set_sensitive(true);
    }

    /// A photo that has its thumbnail on screen keeps it, and the reason shows as a toast.
    fn failed(self: &Rc<Self>, title: &str, text: &str) {
        self.loaded();
        if self.stack.visible_child_name().as_deref() == Some("photo") {
            let t = ctx::plain_toast(&format!("{title}: {text}"));
            t.set_button_label(Some("Try Again"));
            t.set_timeout(0);
            t.set_priority(adw::ToastPriority::High);
            // Gone as soon as another photo is shown, so it is always about this one.
            let weak = Rc::downgrade(self);
            t.connect_button_clicked(move |_| {
                if let Some(v) = weak.upgrade() {
                    v.show(true);
                }
            });
            self.toasts.add_toast(t.clone());
            self.problem.replace(Some(t));
        } else {
            let text = glib::markup_escape_text(text);
            let retry = ctx::retry_button();
            let weak = Rc::downgrade(self);
            retry.connect_clicked(move |_| {
                if let Some(v) = weak.upgrade() {
                    v.show(true);
                }
            });
            self.status(
                "dialog-warning-symbolic",
                title,
                &text,
                Some(retry.upcast()),
            );
        }
    }

    fn status(
        &self,
        icon: &str,
        title: &str,
        text: &str,
        below: Option<gtk::Widget>,
    ) -> adw::StatusPage {
        let status = ctx::status_page(icon, title, text);
        status.set_child(below.as_ref());
        if let Some(old) = self.stack.child_by_name("status") {
            self.stack.remove(&old);
        }
        self.stack.add_named(&status, Some("status"));
        self.stack.set_visible_child_name("status");
        status
    }

    fn copy(self: &Rc<Self>) {
        let Some((path, texture)) = self.file.borrow().clone() else {
            return;
        };
        let ctx = self.page.ctx.clone();
        if let Some(t) = texture {
            ctx.window.clipboard().set_texture(&t);
            self.toast("Photo copied");
            return;
        }
        let paths: Vec<String> = clean_names(&[self.photo.borrow().clone()], &[path], "clip")
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let v = self.clone();
        glib::spawn_future_local(async move {
            let Some(p) = ctx.proxy() else { return };
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            match p.copy_files(&refs).await {
                Ok(()) => v.toast("Video copied. Paste it anywhere"),
                Err(e) => v.toast(&ctx::dbus_error(e).text()),
            }
        });
    }

    /// Opens the file in the computer's own app for it.
    fn launch(self: &Rc<Self>) {
        let Some((path, _)) = self.file.borrow().clone() else {
            return;
        };
        // Not two sounds at once.
        if let Some(p) = self.player.borrow().as_ref() {
            p.set_playing(false);
        }
        self.set_full(false);
        let file = gtk::gio::File::for_path(&path);
        let v = self.clone();
        gtk::FileLauncher::new(Some(&file)).launch(
            Some(&self.page.ctx.window),
            gtk::gio::Cancellable::NONE,
            move |r| {
                if let Err(e) = r
                    && !e.matches(gtk::DialogError::Dismissed)
                    && !e.matches(gtk::DialogError::Cancelled)
                {
                    v.toast("No app on this computer could open it");
                }
            },
        );
    }

    fn save(self: &Rc<Self>) {
        let (v, id) = (self.clone(), self.photo.borrow().id);
        // A video that is already here isn't downloaded again. (Photos are: the viewer's copy
        // may have been converted.)
        let here = is_video(&self.photo.borrow()) && self.file.borrow().is_some();
        glib::spawn_future_local(async move {
            if here && v.page.ctx.save_viewed(id).await.is_ok() {
                v.toast("Saved to Downloads/Continuum");
                return;
            }
            let body = serde_json::json!({ "ids": [id] });
            match v.page.ctx.request("photos.send", body).await {
                Ok(_) => v.toast("Saving to Downloads/Continuum…"),
                Err(e) => v.toast(&e.text()),
            }
        });
    }
}

/// The photos and videos currently selected, in grid order.
fn selected(page: &Photos) -> Vec<Photo> {
    let set = page.selection.selection();
    let mut out = Vec::new();
    if let Some((mut iter, first)) = gtk::BitsetIter::init_first(&set) {
        let mut pos = Some(first);
        while let Some(p) = pos {
            if let Some(obj) = page.store.item(p).and_downcast::<glib::BoxedAnyObject>() {
                out.push(obj.borrow::<Photo>().clone());
            }
            pos = iter.next();
        }
    }
    out
}

/// The grid position of the tile under (x, y), from the name set when it was bound.
fn tile_at(grid: &gtk::Widget, x: f64, y: f64) -> Option<u32> {
    let mut w = grid.pick(x, y, gtk::PickFlags::DEFAULT);
    while let Some(widget) = w {
        if let Some(pos) = widget.widget_name().strip_prefix("tile:") {
            return pos.parse().ok();
        }
        if &widget == grid {
            return None;
        }
        w = widget.parent();
    }
    None
}

fn on_click(
    page: &Rc<Photos>,
    grid: &gtk::Widget,
    pos: u32,
    button: u32,
    mods: gdk::ModifierType,
    x: f64,
    y: f64,
) {
    let sel = &page.selection;
    match button {
        3 => {
            if !sel.is_selected(pos) {
                sel.select_item(pos, true);
                page.anchor.set(pos);
            }
            context_menu(page, grid, x, y);
        }
        1 if mods.contains(gdk::ModifierType::SHIFT_MASK) => {
            let a = page.anchor.get();
            let (from, to) = (a.min(pos), a.max(pos));
            sel.select_range(from, to - from + 1, false);
        }
        1 if mods.contains(gdk::ModifierType::CONTROL_MASK) || !sel.selection().is_empty() => {
            if sel.is_selected(pos) {
                sel.unselect_item(pos);
            } else {
                sel.select_item(pos, false);
            }
            page.anchor.set(pos);
        }
        1 => {
            open_viewer(page, pos);
        }
        _ => {}
    }
}

type MenuAction = Box<dyn Fn(&Rc<Photos>)>;

/// Right-click menu on the grid: Copy, Save to Downloads, Select All.
fn context_menu(page: &Rc<Photos>, at: &gtk::Widget, x: f64, y: f64) {
    let n = page.selection.selection().size();
    let what = if n == 1 {
        "1 Item".to_owned()
    } else {
        format!("{n} Items")
    };
    let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let popover = gtk::Popover::builder()
        .child(&menu)
        .has_arrow(false)
        .pointing_to(&gdk::Rectangle::new(x as i32, y as i32, 1, 1))
        .build();
    popover.add_css_class("menu");
    let item = |label: &str, run: MenuAction| {
        let b = gtk::Button::builder()
            .label(label)
            .css_classes(["flat"])
            .build();
        if let Some(l) = b.child().and_downcast::<gtk::Label>() {
            l.set_xalign(0.0);
        }
        let (page, popover) = (page.clone(), popover.downgrade());
        b.connect_clicked(move |_| {
            if let Some(p) = popover.upgrade() {
                p.popdown();
            }
            run(&page);
        });
        menu.append(&b);
    };
    item(&format!("Copy {what}"), Box::new(copy_selected));
    item(
        &format!("Save {what} to Downloads"),
        Box::new(save_selected),
    );
    item(
        "Select All",
        Box::new(|p: &Rc<Photos>| {
            p.selection.select_all();
        }),
    );
    item(
        "Clear Selection",
        Box::new(|p: &Rc<Photos>| {
            p.selection.unselect_all();
        }),
    );
    popover.set_parent(at);
    popover.connect_closed(|p| {
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    popover.popup();
}

/// What a drag from tile `pos` carries: the selection if the tile is part of it, else just
/// that tile. Downloads start now, so the files are usually ready by the time of the drop.
fn drag_provider(page: &Rc<Photos>, pos: u32) -> dragfiles::LazyFiles {
    let items = if page.selection.is_selected(pos) {
        selected(page)
    } else {
        page.store
            .item(pos)
            .and_downcast::<glib::BoxedAnyObject>()
            .map(|o| vec![o.borrow::<Photo>().clone()])
            .unwrap_or_default()
    };
    let icon = drag_icon(page, &items);
    let ctx = page.ctx.clone();
    let n = items.len();
    let files = dragfiles::start({
        let ctx = ctx.clone();
        async move {
            let mut paths = Vec::new();
            for p in &items {
                match ctx.fetch_photo(p.id).await {
                    Ok(path) => paths.push(path),
                    Err(e) => return Err(format!("Couldn't get {}: {}", p.name, e.text())),
                }
            }
            Ok(clean_names(&items, &paths, "drag"))
        }
    });
    page.drag_icon.replace(Some(icon));
    dragfiles::LazyFiles::new(files, move |files| {
        // Dropped before the phone finished sending: say so until it has.
        let busy = ctx.busy_toast(&if n == 1 {
            "Getting it from the phone…".to_owned()
        } else {
            format!("Getting {n} items from the phone…")
        });
        let ctx = ctx.clone();
        glib::spawn_future_local(async move {
            let r = files.await;
            busy.dismiss();
            if let Err(e) = r {
                ctx.toast(&e);
            }
        });
    })
}

/// The picture under the pointer while dragging: the first item's thumbnail, with a count
/// when there are more.
fn drag_icon(page: &Photos, items: &[Photo]) -> gtk::Widget {
    let picture = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::Cover)
        .width_request(96)
        .height_request(96)
        .css_classes(["thumb", "drag-thumb"])
        .build();
    if let Some(t) = items
        .first()
        .and_then(|p| page.textures.borrow().get(&p.id).cloned())
    {
        picture.set_paintable(Some(&t));
    }
    let overlay = gtk::Overlay::builder().child(&picture).build();
    overlay.add_css_class("drag-icon");
    if items.len() > 1 {
        overlay.add_overlay(
            &gtk::Label::builder()
                .label(items.len().to_string())
                .halign(gtk::Align::End)
                .valign(gtk::Align::Start)
                .css_classes(["badge", "drag-count"])
                .build(),
        );
    }
    overlay.upcast()
}

/// Downloads the selected items (cached ones are instant) and puts them on the clipboard,
/// ready to paste in Files, chat apps or editors.
fn copy_selected(page: &Rc<Photos>) {
    let items = selected(page);
    if items.is_empty() {
        return;
    }
    // Done with the selection once the action starts, like Files.
    page.selection.unselect_all();
    let ctx = page.ctx.clone();
    let n = items.len();
    let busy = ctx.busy_toast(&if n == 1 {
        "Copying…".to_owned()
    } else {
        format!("Copying {n} items…")
    });
    glib::spawn_future_local(async move {
        // However this ends, the "Copying…" toast goes first.
        let _done = scopeguard(move || busy.dismiss());
        let mut paths = Vec::new();
        for p in &items {
            match ctx.fetch_photo(p.id).await {
                Ok(path) => paths.push(path),
                Err(e) => {
                    ctx.toast(&format!("Couldn't copy {}: {}", p.name, e.text()));
                    return;
                }
            }
        }
        let Some(proxy) = ctx.proxy() else { return };
        let paths: Vec<String> = clean_names(&items, &paths, "clip")
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        match proxy.copy_files(&refs).await {
            Ok(()) => ctx.toast(&if n == 1 {
                "Copied. Paste it anywhere".to_owned()
            } else {
                format!("{n} items copied. Paste them anywhere")
            }),
            Err(e) => ctx.toast(&ctx::dbus_error(e).text()),
        }
    });
}

/// Cached downloads carry an id prefix; paste or drop them under the phone's own names
/// instead, via hard links (or copies) in a fresh folder under `kind`. Earlier clipboard
/// folders are cleared out; drag folders stay a day, as a chat app may read a dropped file
/// only when the message is sent.
fn clean_names(
    items: &[Photo],
    cached: &[std::path::PathBuf],
    kind: &str,
) -> Vec<std::path::PathBuf> {
    let root = ctx::cache_dir(kind, "");
    let keep = std::time::Duration::from_secs(if kind == "drag" { 86_400 } else { 0 });
    if let Ok(old) = std::fs::read_dir(&root) {
        for e in old.flatten() {
            let age = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            if age.is_none_or(|a| a >= keep) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let dir = root.join(glib::monotonic_time().to_string());
    let mut out = Vec::new();
    for (p, from) in items.iter().zip(cached) {
        let name = std::path::Path::new(&p.name)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty() && !n.starts_with('.'))
            .unwrap_or_else(|| format!("photo-{}", p.id));
        let mut to = dir.join(&name);
        if to.exists() {
            to = dir.join(format!("{}-{name}", p.id));
        }
        let ok = std::fs::create_dir_all(&dir).is_ok()
            && (std::fs::hard_link(from, &to).is_ok() || std::fs::copy(from, &to).is_ok());
        out.push(if ok { to } else { from.clone() });
    }
    out
}

/// Has the phone send the selected items to Downloads/Continuum.
fn save_selected(page: &Rc<Photos>) {
    let ids: Vec<i64> = selected(page).iter().map(|p| p.id).collect();
    if ids.is_empty() {
        return;
    }
    page.selection.unselect_all();
    let ctx = page.ctx.clone();
    glib::spawn_future_local(async move {
        match ctx
            .request("photos.send", serde_json::json!({ "ids": ids }))
            .await
        {
            Ok(_) => ctx.toast("Saving to Downloads/Continuum…"),
            Err(e) => ctx.toast(&e.text()),
        }
    });
}

/// Runs `f` when dropped.
fn scopeguard(f: impl FnOnce()) -> impl Drop {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Guard<F> {
        fn drop(&mut self) {
            if let Some(f) = self.0.take() {
                f();
            }
        }
    }
    Guard(Some(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_steps_stay_inside_the_gallery() {
        assert_eq!(step(0, 1, 3), Some(1));
        assert_eq!(step(2, -1, 3), Some(1));
        assert_eq!(step(0, -1, 3), None);
        assert_eq!(step(2, 1, 3), None);
        assert_eq!(step(5, -1, 0), None);
    }
    #[test]
    fn zoom_stays_in_range_and_keeps_the_point() {
        assert_eq!(clamp_zoom(0.3), 1.0);
        assert_eq!(clamp_zoom(1.01), 1.0);
        assert_eq!(clamp_zoom(2.0), 2.0);
        assert_eq!(clamp_zoom(100.0), MAX_ZOOM);
        // The middle of a 100-wide view at 2x: 50 px in was 50, is now at 100.
        assert_eq!(keep_point(0.0, 50.0, 2.0), 50.0);
        assert_eq!(keep_point(50.0, 50.0, 0.5), 0.0);
        assert_eq!(keep_point(0.0, 50.0, 0.5), 0.0);
    }
}
