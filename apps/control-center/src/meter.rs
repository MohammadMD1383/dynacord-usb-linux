//! One channel: name, level bar with peak hold, level in numbers and a clip light that stays on.

use std::cell::Cell;
use std::f64::consts::PI;
use std::rc::Rc;

use gtk::prelude::*;
use serde_json::Value;

const FLOOR_DB: f64 = -60.0;

#[derive(Clone, Copy, PartialEq)]
struct Level {
    db: f64,
    hold_db: f64,
}

#[derive(Clone)]
pub struct Meter {
    pub root: gtk::Box,
    name: gtk::Label,
    bar: gtk::DrawingArea,
    number: gtk::Label,
    clip: gtk::Label,
    level: Rc<Cell<Level>>,
}

impl Meter {
    pub fn new() -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let name = gtk::Label::builder()
            .width_chars(14)
            .max_width_chars(14)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let bar = gtk::DrawingArea::builder()
            .hexpand(true)
            .content_height(14)
            .content_width(120)
            .valign(gtk::Align::Center)
            .build();
        let number = gtk::Label::builder()
            .label("−∞")
            .width_chars(6)
            .xalign(1.0)
            .css_classes(["numeric", "dim-label"])
            .build();
        let clip = gtk::Label::builder()
            .label("CLIP")
            .css_classes(["clip"])
            .tooltip_text("This channel was too loud since the last reset")
            .build();
        root.append(&name);
        root.append(&bar);
        root.append(&number);
        root.append(&clip);

        let level = Rc::new(Cell::new(Level {
            db: FLOOR_DB,
            hold_db: FLOOR_DB,
        }));
        let l = Rc::clone(&level);
        bar.set_draw_func(move |area, cr, w, h| {
            let _ = draw(area, cr, w as f64, h as f64, l.get());
        });
        Self {
            root,
            name,
            bar,
            number,
            clip,
            level,
        }
    }

    pub fn update(&self, name: &str, m: &Value) {
        if self.name.text() != name {
            self.name.set_text(name);
            self.name.set_tooltip_text(Some(name));
            self.bar
                .update_property(&[gtk::accessible::Property::Label(name)]);
        }
        let db = |k: &str| m[k].as_f64().unwrap_or(FLOOR_DB).max(FLOOR_DB);
        let level = Level {
            db: db("db"),
            hold_db: db("hold_db"),
        };
        if self.level.replace(level) != level {
            self.bar.queue_draw();
            self.number.set_text(&if level.hold_db <= FLOOR_DB {
                "−∞".to_string()
            } else {
                format!("{:.0} dB", level.hold_db).replace('-', "−")
            });
        }
        let clipped = m["clips"].as_u64().unwrap_or(0) > 0;
        self.clip.set_opacity(if clipped { 1.0 } else { 0.0 });
    }
}

fn draw(
    area: &gtk::DrawingArea,
    cr: &gtk::cairo::Context,
    w: f64,
    h: f64,
    level: Level,
) -> Result<(), gtk::cairo::Error> {
    let x = |db: f64| ((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0) * w;
    let fg = area.color();
    let r = h / 2.0;
    cr.new_sub_path();
    cr.arc(w - r, r, r, -PI / 2.0, PI / 2.0);
    cr.arc(r, r, r, PI / 2.0, 1.5 * PI);
    cr.close_path();
    cr.clip();
    cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.12);
    cr.paint()?;
    // Green up to -18 dB, yellow up to -6 dB, then red. The number says the same without colour.
    for (from, to, (r, g, b)) in [
        (FLOOR_DB, -18.0, (0.18, 0.65, 0.40)),
        (-18.0, -6.0, (0.85, 0.60, 0.08)),
        (-6.0, 0.0, (0.82, 0.20, 0.18)),
    ] {
        if level.db > from {
            cr.set_source_rgb(r, g, b);
            cr.rectangle(x(from), 0.0, x(level.db.min(to)) - x(from), h);
            cr.fill()?;
        }
    }
    if level.hold_db > FLOOR_DB {
        cr.set_source_rgb(fg.red() as f64, fg.green() as f64, fg.blue() as f64);
        cr.rectangle(x(level.hold_db) - 2.0, 0.0, 2.0, h);
        cr.fill()?;
    }
    Ok(())
}
