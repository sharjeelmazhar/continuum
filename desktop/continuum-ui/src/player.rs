//! Plays a downloaded video inside the app, through GStreamer's GTK 4 sink (the one GNOME's
//! own video player uses). Returns `None` when that sink isn't installed, so the caller can
//! fall back to the user's video player.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gstreamer as gst;
use gstreamer::prelude::*;

/// A double click in the gallery opens the video with its first click: the second one isn't
/// meant to pause it.
const IGNORE_CLICKS: Duration = Duration::from_millis(400);
/// Further than this between press and release is a drag, not a click.
const CLICK_MOVE: f64 = 8.0;
/// While the slider is dragged, show a new picture at most this often.
const SCRUB_EVERY: Duration = Duration::from_millis(90);

pub enum Event {
    /// It can't be played here (damaged, or no decoder for it on this computer).
    Failed,
    /// Double-clicked.
    Fullscreen,
    /// How loud (0 to 1, as the slider shows it), and whether it is muted.
    Volume(Sound),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Sound {
    pub level: f64,
    pub muted: bool,
}

impl Default for Sound {
    fn default() -> Self {
        Self {
            level: 1.0,
            muted: false,
        }
    }
}

type Handler = Box<dyn Fn(Event)>;

pub struct Player {
    pub widget: gtk::Box,
    /// The video, with the controls on top in full screen.
    area: gtk::Overlay,
    controls: gtk::Box,
    play: gtk::Button,
    mute: gtk::Button,
    volume: gtk::Scale,
    sound: Cell<Sound>,
    /// The volume before the current run of changes (a drag, a held key), and the last change.
    /// Turned down to nothing, "unmute" goes back to it.
    before: Cell<(f64, std::time::Instant)>,
    seek: gtk::Scale,
    time: gtk::Label,
    /// Play or pause sign that shows for a moment after a click on the video.
    flash: gtk::Revealer,
    flash_icon: gtk::Image,
    playbin: gst::Element,
    playing: Cell<bool>,
    floating: Cell<bool>,
    /// The mouse button is down on the slider.
    dragging: Cell<bool>,
    last_scrub: Cell<Option<Instant>>,
    handler: RefCell<Option<Handler>>,
    /// Keeps the screen on while playing.
    awake: Cell<Option<u32>>,
    watch: RefCell<Option<gst::bus::BusWatchGuard>>,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stay_awake(false);
        let _ = self.playbin.set_state(gst::State::Null);
    }
}

fn app() -> Option<gtk::Application> {
    gtk::gio::Application::default().and_downcast()
}

fn button(icon: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        // Space stays play/pause after a click on it.
        .focus_on_click(false)
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular"])
        .build()
}

impl Player {
    pub fn new(path: &Path, sound: Sound) -> Option<Rc<Self>> {
        gst::init().ok()?;
        let sink = gst::ElementFactory::make("gtk4paintablesink")
            .build()
            .ok()?;
        let paintable = sink.property::<gtk::gdk::Paintable>("paintable");
        let playbin = gst::ElementFactory::make("playbin")
            .property("uri", gtk::gio::File::for_path(path).uri().as_str())
            .property("video-sink", &sink)
            .build()
            .ok()?;

        let picture = gtk::Picture::builder()
            .paintable(&paintable)
            .content_fit(gtk::ContentFit::Contain)
            .hexpand(true)
            .vexpand(true)
            .build();
        let flash_icon = gtk::Image::builder()
            .pixel_size(40)
            .css_classes(["osd", "viewer-flash"])
            .build();
        let flash = gtk::Revealer::builder()
            .child(&flash_icon)
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .transition_duration(180)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .can_target(false)
            .build();
        let area = gtk::Overlay::builder().child(&picture).build();
        area.add_overlay(&flash);

        let play = button("media-playback-pause-symbolic");
        let mute = button("audio-volume-high-symbolic");
        let volume = gtk::Scale::builder()
            .orientation(gtk::Orientation::Horizontal)
            .width_request(90)
            .focus_on_click(false)
            .tooltip_text("Volume (Up and Down)")
            .adjustment(&gtk::Adjustment::new(1.0, 0.0, 1.0, 0.05, 0.1, 0.0))
            .build();
        volume.update_property(&[gtk::accessible::Property::Label("Volume")]);
        let seek = gtk::Scale::builder()
            .orientation(gtk::Orientation::Horizontal)
            .hexpand(true)
            // After a click on it, Left/Right still go to the next photo or video.
            .focus_on_click(false)
            .adjustment(&gtk::Adjustment::new(0.0, 0.0, 1.0, 1.0, 5.0, 0.0))
            .build();
        seek.update_property(&[gtk::accessible::Property::Label("Position")]);
        let time = gtk::Label::builder()
            .label("0:00 / 0:00")
            .css_classes(["numeric", "dim-label"])
            .build();
        let controls = gtk::Box::builder()
            .spacing(8)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(10)
            .build();
        controls.append(&play);
        controls.append(&seek);
        controls.append(&time);
        controls.append(&mute);
        controls.append(&volume);
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&area);
        widget.append(&controls);

        let player = Rc::new(Self {
            widget,
            area,
            controls,
            play,
            mute,
            volume,
            sound: Cell::new(sound),
            before: Cell::new((
                if sound.level > 0.0 { sound.level } else { 0.5 },
                std::time::Instant::now(),
            )),
            seek,
            time,
            flash,
            flash_icon,
            playbin,
            playing: Cell::new(false),
            floating: Cell::new(false),
            dragging: Cell::new(false),
            last_scrub: Cell::new(None),
            handler: RefCell::default(),
            awake: Cell::new(None),
            watch: RefCell::default(),
        });
        player.wire(&picture);
        player.set_sound(sound);
        player.set_playing(true);
        Some(player)
    }

    /// `f` hears what the viewer has to react to.
    pub fn connect(&self, f: impl Fn(Event) + 'static) {
        self.handler.replace(Some(Box::new(f)));
    }

    fn tell(&self, e: Event) {
        if let Some(f) = self.handler.borrow().as_ref() {
            f(e);
        }
    }

    fn wire(self: &Rc<Self>, picture: &gtk::Picture) {
        let weak = Rc::downgrade(self);
        self.play.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.toggle();
            }
        });
        let weak = Rc::downgrade(self);
        self.mute.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.toggle_mute();
            }
        });

        let weak = Rc::downgrade(self);
        self.volume.connect_change_value(move |_, _, value| {
            if let Some(p) = weak.upgrade() {
                p.change_volume(value);
            }
            glib::Propagation::Stop
        });

        // A click on the video plays or pauses, a double click is for full screen (its two
        // clicks cancel each other out).
        let click = gtk::GestureClick::builder().button(1).build();
        let at = Rc::new(Cell::new((0.0, 0.0)));
        let press = at.clone();
        click.connect_pressed(move |_, _, x, y| press.set((x, y)));
        let (weak, opened) = (Rc::downgrade(self), Instant::now());
        click.connect_released(move |_, n, x, y| {
            let (px, py) = at.get();
            let moved = (px - x).abs() + (py - y).abs() > CLICK_MOVE;
            let Some(p) = weak.upgrade().filter(|_| !moved) else {
                return;
            };
            if opened.elapsed() < IGNORE_CLICKS {
                return;
            }
            p.toggle();
            p.show_flash();
            if n == 2 {
                p.tell(Event::Fullscreen);
            }
        });
        picture.add_controller(click);

        // The slider. Watched from the outside: its own gesture keeps the events for itself.
        let buttons = gtk::EventControllerLegacy::new();
        buttons.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        buttons.connect_event(move |_, e| {
            let Some(p) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            match e.event_type() {
                gtk::gdk::EventType::ButtonPress | gtk::gdk::EventType::TouchBegin => {
                    p.dragging.set(true);
                }
                gtk::gdk::EventType::ButtonRelease
                | gtk::gdk::EventType::TouchEnd
                | gtk::gdk::EventType::TouchCancel
                    if p.dragging.replace(false) =>
                {
                    p.seek_to(p.seek.value(), true);
                }
                _ => {}
            }
            glib::Propagation::Proceed
        });
        self.seek.add_controller(buttons);
        let weak = Rc::downgrade(self);
        // Only for changes by the user, not for ours as the video plays.
        self.seek.connect_change_value(move |s, _, value| {
            if let Some(p) = weak.upgrade() {
                let adj = s.adjustment();
                let value = value.clamp(adj.lower(), adj.upper());
                if !p.dragging.get() {
                    p.seek_to(value, true);
                } else if p
                    .last_scrub
                    .get()
                    .is_none_or(|t| t.elapsed() >= SCRUB_EVERY)
                {
                    p.last_scrub.set(Some(Instant::now()));
                    p.seek_to(value, false);
                }
                p.show_time(value, adj.upper());
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(250), move || {
            let Some(p) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if let (Some(pos), Some(dur), false) = (p.position(), p.duration(), p.dragging.get()) {
                p.seek.adjustment().set_upper(dur.max(0.1));
                p.seek.set_value(pos);
                p.show_time(pos, dur);
            }
            glib::ControlFlow::Continue
        });

        if let Some(bus) = self.playbin.bus() {
            let weak = Rc::downgrade(self);
            let watch = bus.add_watch_local(move |_, msg| {
                let Some(p) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                match msg.view() {
                    // At the end, go back to the start, paused, like Photos apps do.
                    gst::MessageView::Eos(_) if !p.dragging.get() => {
                        p.set_playing(false);
                        p.seek_to(0.0, true);
                    }
                    gst::MessageView::Error(_) => p.give_up(),
                    gst::MessageView::Element(e) if e.structure().is_some_and(no_decoder) => {
                        p.give_up();
                    }
                    _ => {}
                }
                glib::ControlFlow::Continue
            });
            self.watch.replace(watch.ok());
        }
    }

    fn give_up(&self) {
        self.set_playing(false);
        self.tell(Event::Failed);
    }

    pub fn toggle(&self) {
        self.set_playing(!self.playing.get());
    }

    pub fn set_playing(&self, on: bool) {
        self.playing.set(on);
        let _ = self.playbin.set_state(if on {
            gst::State::Playing
        } else {
            gst::State::Paused
        });
        let (icon, name) = if on {
            ("media-playback-pause-symbolic", "Pause")
        } else {
            ("media-playback-start-symbolic", "Play")
        };
        self.play.set_icon_name(icon);
        self.play.set_tooltip_text(Some(&format!("{name} (Space)")));
        self.stay_awake(on);
    }

    pub fn toggle_mute(&self) {
        let Sound { level, muted } = self.sound.get();
        // Turned all the way down, "unmute" has to make it audible.
        let silent = muted || level == 0.0;
        self.set_sound(Sound {
            level: if level == 0.0 {
                self.before.get().0
            } else {
                level
            },
            muted: !silent,
        });
    }

    /// Louder or quieter by `by`.
    pub fn nudge_volume(&self, by: f64) {
        let Sound { level, muted } = self.sound.get();
        match muted {
            false => self.change_volume(level + by),
            // Louder than nothing is what it was before; quieter is still nothing.
            true if by > 0.0 => self.toggle_mute(),
            true => {}
        }
    }

    fn change_volume(&self, level: f64) {
        // In steps of 1%, so that several steps down end at exactly nothing.
        let level = (level.clamp(0.0, 1.0) * 100.0).round() / 100.0;
        let (mut before, last) = self.before.get();
        let was = self.sound.get().level;
        if last.elapsed() > std::time::Duration::from_secs(1) && was > 0.0 {
            before = was.max(0.1);
        }
        self.before.set((before, std::time::Instant::now()));
        self.set_sound(Sound {
            level,
            muted: false,
        });
    }

    fn set_sound(&self, s: Sound) {
        self.sound.set(s);
        // Ears hear loudness about cubically: the middle of the slider sounds half as loud.
        self.playbin.set_property("volume", s.level.powi(3));
        self.playbin.set_property("mute", s.muted);
        self.volume.set_value(if s.muted { 0.0 } else { s.level });
        let (icon, name) = match s {
            Sound { muted: true, .. } => ("audio-volume-muted-symbolic", "Unmute"),
            Sound { level: 0.0, .. } => ("audio-volume-muted-symbolic", "Unmute"),
            s if s.level < 0.34 => ("audio-volume-low-symbolic", "Mute"),
            s if s.level < 0.67 => ("audio-volume-medium-symbolic", "Mute"),
            _ => ("audio-volume-high-symbolic", "Mute"),
        };
        self.mute.set_icon_name(icon);
        self.mute.set_tooltip_text(Some(&format!("{name} (M)")));
        self.tell(Event::Volume(s));
    }

    /// Jumps `by` seconds forward or back.
    pub fn skip(&self, by: f64) {
        if let (Some(pos), Some(dur)) = (self.position(), self.duration()) {
            let to = (pos + by).clamp(0.0, dur);
            self.seek_to(to, true);
            self.seek.set_value(to);
            self.show_time(to, dur);
        }
    }

    /// `exact`: that very moment; otherwise the nearest one that shows quickly.
    fn seek_to(&self, secs: f64, exact: bool) {
        let how = if exact {
            gst::SeekFlags::ACCURATE
        } else {
            gst::SeekFlags::KEY_UNIT
        };
        let to = gst::ClockTime::from_mseconds((secs.max(0.0) * 1000.0) as u64);
        let _ = self.playbin.seek_simple(gst::SeekFlags::FLUSH | how, to);
    }

    fn position(&self) -> Option<f64> {
        let t = self.playbin.query_position::<gst::ClockTime>()?;
        Some(t.seconds_f64())
    }

    fn duration(&self) -> Option<f64> {
        let t = self.playbin.query_duration::<gst::ClockTime>()?;
        Some(t.seconds_f64())
    }

    fn show_time(&self, pos: f64, dur: f64) {
        let text = format!("{} / {}", clock(pos), clock(dur));
        if self.time.label() != text {
            self.time.set_label(&text);
            self.seek
                .update_property(&[gtk::accessible::Property::ValueText(&text)]);
        }
    }

    fn show_flash(self: &Rc<Self>) {
        self.flash_icon.set_icon_name(Some(if self.playing.get() {
            "media-playback-start-symbolic"
        } else {
            "media-playback-pause-symbolic"
        }));
        self.flash.set_reveal_child(true);
        let weak = self.flash.downgrade();
        glib::timeout_add_local_once(Duration::from_millis(450), move || {
            if let Some(f) = weak.upgrade() {
                f.set_reveal_child(false);
            }
        });
    }

    /// Full screen: the controls lie on top of the video, so they can hide.
    pub fn set_floating(&self, on: bool) {
        if self.floating.replace(on) == on {
            return;
        }
        if on {
            self.widget.remove(&self.controls);
            self.controls.add_css_class("osd");
            self.controls.add_css_class("viewer-controls");
            self.controls.set_valign(gtk::Align::End);
            self.area.add_overlay(&self.controls);
        } else {
            self.area.remove_overlay(&self.controls);
            self.controls.remove_css_class("osd");
            self.controls.remove_css_class("viewer-controls");
            self.controls.set_valign(gtk::Align::Fill);
            self.widget.append(&self.controls);
            self.controls.set_visible(true);
        }
    }

    /// Shows or hides the controls where they lie on the video.
    pub fn show_controls(&self, on: bool) {
        if self.floating.get() {
            self.controls
                .set_visible(on || !self.playing.get() || self.dragging.get());
        }
    }

    fn stay_awake(&self, on: bool) {
        let Some(app) = app() else { return };
        match (on, self.awake.take()) {
            (true, None) => {
                let window = app.active_window();
                let id = app.inhibit(
                    window.as_ref(),
                    gtk::ApplicationInhibitFlags::IDLE,
                    Some("Playing a video"),
                );
                self.awake.set((id != 0).then_some(id));
            }
            (true, had) => self.awake.set(had),
            (false, Some(id)) => app.uninhibit(id),
            (false, None) => {}
        }
    }
}

/// GStreamer says it has nothing to decode the picture with. It would go on with the sound only.
fn no_decoder(s: &gst::StructureRef) -> bool {
    s.name() == "missing-plugin"
        && s.get::<gst::Caps>("detail").is_ok_and(|c| {
            c.structure(0)
                .is_some_and(|s| s.name().starts_with("video/"))
        })
}

fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_format() {
        assert_eq!(clock(4.9), "0:04");
        assert_eq!(clock(125.0), "2:05");
        assert_eq!(clock(3725.0), "1:02:05");
    }

    #[test]
    fn only_a_missing_picture_decoder_stops_the_video() {
        gst::init().unwrap();
        let missing = |caps: &str| {
            gst::Structure::builder("missing-plugin")
                .field("type", "decoder")
                .field("detail", gst::Caps::new_empty_simple(caps))
                .build()
        };
        assert!(no_decoder(&missing("video/x-h265")));
        assert!(!no_decoder(&missing("audio/mpeg")));
        assert!(!no_decoder(&gst::Structure::new_empty("other")));
    }
}
