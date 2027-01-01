//! The progress card of the photo viewer: percent, time left, a bar, and how much has arrived
//! at what speed.

use adw::prelude::*;

use crate::transfers::{Row, percent, time_left};

/// Nothing moved for this long: say so instead of showing an old number.
const STALLED_MS: u64 = 4000;
const WAITING: &str = "Waiting for your phone…";

/// What the card says.
#[derive(Debug, PartialEq)]
struct Text {
    left: String,
    right: String,
    detail: String,
    /// None: not known yet, the bar just moves.
    fraction: Option<f64>,
}

fn text(row: Option<&Row>, waiting: &str) -> Text {
    let Some(r) = row.filter(|r| r.total > 0) else {
        return Text {
            left: waiting.into(),
            right: String::new(),
            detail: String::new(),
            fraction: None,
        };
    };
    let size = |n| glib::format_size(n).to_string();
    let mut t = Text {
        left: format!("{}%", percent(r.done, r.total)),
        right: String::new(),
        detail: format!("{} of {}", size(r.done), size(r.total)),
        fraction: Some((r.done as f64 / r.total as f64).min(1.0)),
    };
    if r.done >= r.total {
        t.left = "Finishing…".into();
    } else if r.rate > 0 {
        t.detail.push_str(&format!(" · {}/s", size(r.rate)));
        let left = (r.total - r.done).div_ceil(r.rate);
        if left < 100 * 3600 {
            t.right = format!("{} left", time_left(left));
        }
    } else if r.elapsed_ms >= STALLED_MS {
        t.right = WAITING.into();
    }
    t
}

#[derive(Clone)]
pub struct Card {
    pub widget: gtk::Box,
    left: gtk::Label,
    right: gtk::Label,
    bar: gtk::ProgressBar,
    detail: gtk::Label,
}

impl Card {
    pub fn new() -> Self {
        let left = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading", "numeric"])
            .build();
        let right = gtk::Label::builder()
            .xalign(1.0)
            .css_classes(["numeric"])
            .build();
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        top.append(&left);
        top.append(&right);
        let bar = gtk::ProgressBar::builder().pulse_step(0.15).build();
        bar.update_property(&[gtk::accessible::Property::Label("Download")]);
        let detail = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["dim-label", "caption", "numeric"])
            .build();
        let widget = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .width_request(340)
            .halign(gtk::Align::Center)
            .css_classes(["viewer-progress"])
            .build();
        widget.append(&top);
        widget.append(&bar);
        widget.append(&detail);
        let card = Self {
            widget,
            left,
            right,
            bar,
            detail,
        };
        card.update(None, None);
        card
    }

    /// Shows the transfer `row`; without one, `waiting` (or that the phone is being asked).
    pub fn update(&self, row: Option<&Row>, waiting: Option<&str>) {
        let t = text(row, waiting.unwrap_or(WAITING));
        self.left.set_label(&t.left);
        self.right.set_label(&t.right);
        // Keeps its line when empty, so nothing below or above jumps.
        self.detail
            .set_label(if t.detail.is_empty() { " " } else { &t.detail });
        match t.fraction {
            Some(f) => self.bar.set_fraction(f),
            None => self.bar.pulse(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(done: u64, rate: u64, elapsed_ms: u64) -> Row {
        Row {
            total: 87_000_000,
            done,
            rate,
            elapsed_ms,
            ..Row::default()
        }
    }

    fn lines(r: Option<&Row>) -> [String; 3] {
        let t = text(r, WAITING);
        [t.left, t.right, t.detail].map(|s| s.replace('\u{a0}', " "))
    }

    #[test]
    fn says_how_far_and_how_long() {
        assert_eq!(
            lines(Some(&row(43_500_000, 4_000_000, 9000))),
            ["50%", "11 s left", "43.5 MB of 87.0 MB · 4.0 MB/s"]
        );
    }

    #[test]
    fn no_made_up_numbers() {
        // Not started.
        assert_eq!(lines(None), [WAITING, "", ""]);
        assert_eq!(text(None, WAITING).fraction, None);
        // Just started: no speed yet, so no time left.
        assert_eq!(
            lines(Some(&row(1_000_000, 0, 500))),
            ["1%", "", "1.0 MB of 87.0 MB"]
        );
        // Stalled.
        assert_eq!(lines(Some(&row(1_000_000, 0, 9000)))[1], WAITING);
        // All here, still being checked.
        assert_eq!(
            lines(Some(&row(87_000_000, 4_000_000, 9000)))[..2],
            ["Finishing…", ""]
        );
    }
}
