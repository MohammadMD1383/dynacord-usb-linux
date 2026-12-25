//! Control center for the dynacord-usb driver. It only shows and changes what the driver offers on its
//! control socket: closing the window never affects the audio or a recording.

mod client;
mod meter;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;

use adw::prelude::*;
use gtk::{gio, glib};
use serde_json::{json, Value};

use client::{Request, Update};
use meter::Meter;

const APP_ID: &str = "io.github.mohammadmd1383.DynacordControlCenter";

const CSS: &str = "
.clip { background: #c01c28; color: white; border-radius: 4px; padding: 0 5px; font-size: 0.75em; font-weight: bold; }
.big-time { font-size: 2em; font-weight: 300; }
.event-problem { color: @error_color; }
";

/// A setting with a fixed list of values: key, title, explanation, (value, text).
type Choice = (
    &'static str,
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

const CHOICES: &[Choice] = &[
    (
        "rate",
        "Sample rate",
        "",
        &[
            ("44100", "44.1 kHz"),
            ("48000", "48 kHz"),
            ("88200", "88.2 kHz"),
            ("96000", "96 kHz"),
        ],
    ),
    (
        "quantum",
        "Block size",
        "Smaller blocks shorten the delay but need a faster computer",
        &[
            ("64", "64 samples"),
            ("128", "128 samples"),
            ("256", "256 samples (standard)"),
            ("512", "512 samples"),
            ("1024", "1024 samples"),
        ],
    ),
    (
        "preset",
        "USB safety",
        "Sound that waits in the USB queue. If it is too little, the mixer stops for a moment",
        &[
            ("highspeed", "Shortest delay"),
            ("rapid", "Very short"),
            ("fast", "Short"),
            ("normal", "Normal (standard)"),
            ("relaxed-normal", "Safer"),
            ("relaxed", "Safest"),
        ],
    ),
    (
        "clock",
        "Clock",
        "Console: unchanged sound and less delay, but never tried on a real console",
        &[("follow", "Computer"), ("console", "Console (test)")],
    ),
];

struct Switch {
    key: &'static str,
    on: &'static str,
    off: &'static str,
    row: adw::SwitchRow,
}

struct Ui {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    pages: gtk::Stack,
    status_icon: gtk::Image,
    status_title: gtk::Label,
    status_detail: gtk::Label,
    reset: gtk::Button,
    meters: [Vec<Meter>; 2],
    record: gtk::Button,
    marker: gtk::Button,
    record_time: gtk::Label,
    record_detail: gtk::Label,
    settings: adw::PreferencesGroup,
    choices: Vec<(&'static Choice, adw::ComboRow)>,
    switches: Vec<Switch>,
    events: gtk::ListBox,
    requests: Sender<Request>,
    /// Set while the window follows the driver, so that this is not taken for a user's change.
    updating: Cell<bool>,
    recording: Cell<bool>,
    folder: RefCell<Option<PathBuf>>,
}

fn duration(s: u64) -> String {
    match (s / 3600, s / 60 % 60) {
        (0, 0) => format!("{s} s"),
        (0, m) => format!("{m} min"),
        (h, m) => format!("{h} h {m} min"),
    }
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Section title and content.
fn section(title: &str, child: &impl IsA<gtk::Widget>) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let l = gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .css_classes(["heading"])
        .build();
    b.append(&l);
    b.append(child);
    b
}

fn card(margin: i32) -> gtk::Box {
    gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(margin)
        .margin_bottom(margin)
        .margin_start(margin)
        .margin_end(margin)
        .build()
}

fn in_card(inner: &gtk::Box) -> gtk::Box {
    let outer = gtk::Box::builder().css_classes(["card"]).build();
    inner.set_hexpand(true);
    outer.append(inner);
    outer
}

impl Ui {
    fn build(app: &adw::Application, requests: Sender<Request>) -> Rc<Self> {
        let status_icon = gtk::Image::builder().pixel_size(40).build();
        let status_title = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["title-2"])
            .build();
        let status_detail = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label"])
            .build();
        let texts = gtk::Box::new(gtk::Orientation::Vertical, 2);
        texts.set_hexpand(true);
        texts.append(&status_title);
        texts.append(&status_detail);
        let reset = gtk::Button::builder()
            .label("Reset")
            .tooltip_text("Clear the counters and the clip lights")
            .valign(gtk::Align::Center)
            .build();
        let status = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        status.append(&status_icon);
        status.append(&texts);
        status.append(&reset);

        let meters: [Vec<Meter>; 2] = [0, 1].map(|_| (0..4).map(|_| Meter::new()).collect());
        let groups = gtk::Box::new(gtk::Orientation::Vertical, 14);
        for (title, list) in ["Inputs (from the console)", "Outputs (to the console)"]
            .iter()
            .zip(&meters)
        {
            let c = card(12);
            for m in list {
                c.append(&m.root);
            }
            groups.append(&section(title, &in_card(&c)));
        }

        let record = gtk::Button::builder()
            .css_classes(["pill"])
            .valign(gtk::Align::Center)
            .build();
        let marker = gtk::Button::builder()
            .label("Set marker")
            .tooltip_text("Mark this moment in the recording")
            .css_classes(["pill"])
            .valign(gtk::Align::Center)
            .build();
        let folder = gtk::Button::builder()
            .icon_name("folder-open-symbolic")
            .tooltip_text("Open the folder with the recordings")
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .build();
        let record_time = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["big-time", "numeric"])
            .build();
        let record_detail = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label", "caption"])
            .build();
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        record_time.set_hexpand(true);
        line.append(&record_time);
        line.append(&folder);
        line.append(&marker);
        line.append(&record);
        let c = card(14);
        c.append(&line);
        c.append(&record_detail);
        let recorder = section("Recorder", &in_card(&c));

        let settings = adw::PreferencesGroup::builder().title("Settings").build();
        let mut choices = Vec::new();
        for choice in CHOICES {
            let (_, title, subtitle, values) = choice;
            let names: Vec<&str> = values.iter().map(|v| v.1).collect();
            let row = adw::ComboRow::builder()
                .title(*title)
                .subtitle(*subtitle)
                .model(&gtk::StringList::new(&names))
                .build();
            settings.add(&row);
            choices.push((choice, row));
        }
        let mut switches = Vec::new();
        for (key, on, off, title, subtitle) in [
            (
                "record",
                "auto",
                "manual",
                "Always record",
                "Start recording by itself whenever the console is connected",
            ),
            (
                "repair",
                "on",
                "off",
                "Repair clicks",
                "Remove clicks that some consoles send on inputs 1 and 3",
            ),
        ] {
            let row = adw::SwitchRow::builder()
                .title(title)
                .subtitle(subtitle)
                .build();
            settings.add(&row);
            switches.push(Switch { key, on, off, row });
        }

        let events = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let log = section("What happened", &events);

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(22)
            .margin_top(18)
            .margin_bottom(24)
            .margin_start(14)
            .margin_end(14)
            .build();
        content.append(&status);
        content.append(&groups);
        content.append(&recorder);
        content.append(&log);
        content.append(&settings);
        let clamp = adw::Clamp::builder()
            .maximum_size(880)
            .child(&content)
            .build();
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&clamp)
            .build();

        let start = gtk::Button::builder()
            .label("Start the driver")
            .css_classes(["pill", "suggested-action"])
            .halign(gtk::Align::Center)
            .build();
        let missing = adw::StatusPage::builder()
            .icon_name("audio-card-symbolic")
            .title("The driver is not running")
            .description("It will also start by itself when you log in.")
            .child(&start)
            .build();
        let pages = gtk::Stack::new();
        pages.add_named(
            &gtk::Spinner::builder().spinning(true).build(),
            Some("wait"),
        );
        pages.add_named(&missing, Some("missing"));
        pages.add_named(&scroll, Some("main"));

        let menu = gio::Menu::new();
        menu.append(Some("Save problem report…"), Some("win.report"));
        menu.append(Some("About"), Some("win.about"));
        let header = adw::HeaderBar::new();
        header.pack_end(
            &gtk::MenuButton::builder()
                .icon_name("open-menu-symbolic")
                .tooltip_text("Menu")
                .menu_model(&menu)
                .build(),
        );
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&pages));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&toasts));
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Dynacord Control Center")
            .default_width(840)
            .default_height(820)
            .content(&view)
            .build();

        let ui = Rc::new(Self {
            window,
            toasts,
            pages,
            status_icon,
            status_title,
            status_detail,
            reset,
            meters,
            record,
            marker,
            record_time,
            record_detail,
            settings,
            choices,
            switches,
            events,
            requests,
            updating: Cell::new(false),
            recording: Cell::new(false),
            folder: RefCell::new(None),
        });
        ui.connect(&start, &folder);
        ui
    }

    fn send(&self, value: Value) {
        let _ = self.requests.send(Request::Send(value));
    }

    fn toast(&self, text: &str) {
        self.toasts
            .add_toast(adw::Toast::new(&glib::markup_escape_text(text)));
    }

    fn connect(self: &Rc<Self>, start: &gtk::Button, folder: &gtk::Button) {
        let ui = Rc::clone(self);
        start.connect_clicked(move |_| {
            let args = [
                "systemctl",
                "--user",
                "enable",
                "--now",
                "dynacord-usb.service",
            ];
            let run = gio::Subprocess::newv(
                &args.map(std::ffi::OsStr::new),
                gio::SubprocessFlags::STDERR_PIPE,
            );
            let ui = Rc::clone(&ui);
            glib::spawn_future_local(async move {
                let failure = match run {
                    Ok(p) => match p.communicate_utf8_future(None).await {
                        Ok(_) if p.is_successful() => return,
                        Ok((_, err)) => err.unwrap_or_default().trim().to_string(),
                        Err(e) => e.to_string(),
                    },
                    Err(e) => e.to_string(),
                };
                ui.toast(&format!("The driver did not start: {failure}"));
            });
        });
        let ui = Rc::clone(self);
        self.reset
            .connect_clicked(move |_| ui.send(json!({ "cmd": "clear" })));
        let ui = Rc::clone(self);
        self.record.connect_clicked(move |_| {
            ui.send(json!({ "cmd": "record", "on": !ui.recording.get() }));
        });
        let ui = Rc::clone(self);
        self.marker.connect_clicked(move |_| {
            ui.send(json!({ "cmd": "mark" }));
            ui.toast("Marker set");
        });
        let ui = Rc::clone(self);
        folder.connect_clicked(move |_| {
            // Before the first recording the folder does not exist yet.
            let folder = ui.folder.borrow().clone();
            let Some(dir) = folder
                .as_deref()
                .and_then(|f| f.ancestors().find(|d| d.exists()))
            else {
                return;
            };
            let uri = gio::File::for_path(dir).uri();
            gtk::UriLauncher::new(&uri).launch(Some(&ui.window), gio::Cancellable::NONE, |_| {});
        });
        for (choice, row) in &self.choices {
            let choice: &'static Choice = choice;
            let ui = Rc::clone(self);
            row.connect_selected_notify(move |row| {
                if !ui.updating.get() {
                    if let Some(v) = choice.3.get(row.selected() as usize) {
                        ui.send(json!({ "cmd": "set", "key": choice.0, "value": v.0 }));
                    }
                }
            });
        }
        for s in &self.switches {
            let ui = Rc::clone(self);
            let (key, on, off) = (s.key, s.on, s.off);
            s.row.connect_active_notify(move |row| {
                if !ui.updating.get() {
                    let value = if row.is_active() { on } else { off };
                    ui.send(json!({ "cmd": "set", "key": key, "value": value }));
                }
            });
        }

        let report = gio::ActionEntry::builder("report")
            .activate({
                let ui = Rc::clone(self);
                move |_: &adw::ApplicationWindow, _, _| ui.save_report()
            })
            .build();
        let about = gio::ActionEntry::builder("about")
            .activate(|window: &adw::ApplicationWindow, _, _| {
                adw::AboutDialog::builder()
                    .application_name("Dynacord Control Center")
                    .application_icon(APP_ID)
                    .version(env!("CARGO_PKG_VERSION"))
                    .license_type(gtk::License::MitX11)
                    .website("https://github.com/MohammadMD1383/dynacord-usb-linux")
                    .comments("Unofficial. Not made or supported by Dynacord.")
                    .build()
                    .present(Some(window));
            })
            .build();
        self.window.add_action_entries([report, about]);
    }

    fn save_report(self: &Rc<Self>) {
        let ui = Rc::clone(self);
        gtk::FileDialog::builder()
            .title("Save problem report")
            .initial_name("dynacord-report.txt")
            .build()
            .save(Some(&self.window), gio::Cancellable::NONE, move |res| {
                if let Some(path) = res.ok().and_then(|f| f.path()) {
                    let _ = ui.requests.send(Request::SaveReport(path));
                }
            });
    }

    fn apply(&self, update: Update) {
        match update {
            Update::NoDriver => {
                self.pages.set_visible_child_name("missing");
                while let Some(row) = self.events.first_child() {
                    self.events.remove(&row);
                }
            }
            Update::Failed(text) => self.toast(&text),
            Update::Report(path) => self.toast(&format!("Saved {}", path.display())),
            Update::Status(v) => {
                self.updating.set(true);
                self.show_status(&v);
                self.show_recorder(&v);
                self.show_settings(&v);
                self.show_events(&v);
                for (list, dir) in self.meters.iter().zip(["in", "out"]) {
                    for (c, m) in list.iter().enumerate() {
                        let name = v["channels"][dir][c].as_str().unwrap_or_default();
                        m.update(name, &v["levels"][dir][c]);
                    }
                }
                self.updating.set(false);
                self.pages.set_visible_child_name("main");
            }
        }
    }

    fn show_status(&self, v: &Value) {
        let (s, h) = (&v["session"], &v["health"]);
        let count = |k: &str| h[k].as_u64().unwrap_or(0);
        let mut problems = Vec::new();
        if count("dropouts") > 0 {
            problems.push(plural(
                count("dropouts"),
                "output dropout",
                "output dropouts",
            ));
        }
        if count("halts") > 0 {
            problems.push(plural(count("halts"), "console stop", "console stops"));
        }
        let lost = count("lost_input_samples");
        if lost > 0 {
            // Without a session the rate is unknown; the order of magnitude is what matters.
            let rate = s["rate"].as_f64().unwrap_or(48_000.0);
            problems.push(format!(
                "{:.0} ms of input lost",
                (lost as f64 * 1000.0 / rate).ceil()
            ));
        }
        if count("usb_errors") > 0 {
            problems.push(plural(count("usb_errors"), "USB error", "USB errors"));
        }
        let clean = duration(count("clean_seconds"));
        let (icon, class, title) = if s.is_null() {
            let text = v["message"].as_str().unwrap_or_default().to_string();
            ("network-offline-symbolic", "warning", text)
        } else if v["message"] != "Working" {
            // "Connecting", or what keeps the sound from working right now.
            let text = v["message"].as_str().unwrap_or_default().to_string();
            ("dialog-warning-symbolic", "warning", text)
        } else if problems.is_empty() {
            let text = format!("Working, no problems for {clean}");
            ("emblem-ok-symbolic", "success", text)
        } else {
            let text = format!("{}, fine again for {clean}", problems.join(", "));
            ("dialog-warning-symbolic", "error", text)
        };
        self.status_icon.set_icon_name(Some(icon));
        self.status_icon.set_css_classes(&[class]);
        self.status_title.set_text(&title);

        let mut detail = Vec::new();
        if !s.is_null() {
            detail.push(s["device"].as_str().unwrap_or_default().to_string());
            let khz = s["rate"].as_f64().unwrap_or(0.0) / 1000.0;
            detail.push(format!("{khz} kHz"));
            if let Some(ms) = s["latency_ms"].as_f64() {
                detail.push(format!("{ms:.1} ms from input to output (calculated)"));
            }
            detail.push(if s["console_clock"] == true {
                "console clock, sound unchanged".into()
            } else {
                "computer clock".into()
            });
            if s["realtime"] == "no" {
                detail.push("no realtime priority".into());
            }
        }
        if count("clicks") > 0 {
            detail.push(plural(count("clicks"), "click found", "clicks found"));
        }
        self.status_detail.set_text(&detail.join("  ·  "));
        self.status_detail.set_visible(!detail.is_empty());
    }

    fn show_recorder(&self, v: &Value) {
        let r = &v["recorder"];
        let on = r["recording"] == true;
        self.recording.set(on);
        if on {
            self.record.set_label("Stop recording");
            self.record.set_css_classes(&["pill", "destructive-action"]);
        } else {
            self.record.set_label("Record");
            self.record.set_css_classes(&["pill", "suggested-action"]);
        }
        self.record.set_sensitive(on || !v["session"].is_null());
        self.marker.set_sensitive(on);
        let t = r["seconds"].as_f64().unwrap_or(0.0) as u64;
        self.record_time
            .set_text(&format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60));
        let dir = v["settings"]["record-dir"].as_str().unwrap_or_default();
        self.folder.replace(Some(PathBuf::from(dir)));
        let left = duration(r["free_seconds"].as_u64().unwrap_or(0));
        let preroll = v["settings"]["record-preroll"].as_str().unwrap_or("0");
        self.record_detail.set_text(&match (&r["error"], on) {
            (Value::String(e), false) => e.clone(),
            (_, true) => format!(
                "{}\nAll inputs, 24 bit. {}. Room for {left} more.",
                r["file"].as_str().unwrap_or("Waiting for audio from the console"),
                plural(r["markers"].as_u64().unwrap_or(0), "marker", "markers"),
            ),
            _ => format!(
                "Records all inputs inside the driver, also if other apps crash. The last {preroll} seconds before you press Record are kept too. Room for {left} in {dir}"
            ),
        });
    }

    fn show_settings(&self, v: &Value) {
        let recording = self.recording.get();
        let text = recording
            .then_some("These settings interrupt the sound, so they wait until the recording ends");
        self.settings.set_description(text);
        let current = |key: &str| v["settings"][key].as_str().unwrap_or_default().to_string();
        for (choice, row) in &self.choices {
            row.set_sensitive(!recording);
            let value = current(choice.0);
            // A value set on the command line may be missing here: then show nothing.
            let index = choice.3.iter().position(|x| x.0 == value);
            let index = index.map_or(gtk::INVALID_LIST_POSITION, |i| i as u32);
            if row.selected() != index {
                row.set_selected(index);
            }
        }
        for s in &self.switches {
            s.row.set_sensitive(!recording || s.key == "record");
            let on = current(s.key) == s.on;
            if s.row.is_active() != on {
                s.row.set_active(on);
            }
        }
    }

    fn show_events(&self, v: &Value) {
        const KEEP: i32 = 50;
        for e in v["events"].as_array().into_iter().flatten() {
            let row = gtk::Box::builder()
                .spacing(12)
                .margin_top(8)
                .margin_bottom(8)
                .margin_start(12)
                .margin_end(12)
                .build();
            let time = gtk::Label::builder()
                .label(e["time"].as_str().unwrap_or_default())
                .css_classes(["numeric", "dim-label"])
                .valign(gtk::Align::Start)
                .build();
            let text = gtk::Label::builder()
                .label(e["text"].as_str().unwrap_or_default())
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .xalign(0.0)
                .hexpand(true)
                .selectable(true)
                .build();
            if e["problem"] == true {
                text.add_css_class("event-problem");
            }
            row.append(&time);
            row.append(&text);
            self.events.prepend(&row);
            if let Some(old) = self.events.row_at_index(KEEP) {
                self.events.remove(&old);
            }
        }
    }
}

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|_| {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().expect("a display"),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    });
    app.connect_activate(|app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        let (requests, updates) = client::start();
        let ui = Ui::build(app, requests);
        ui.window.present();
        glib::spawn_future_local(async move {
            while let Ok(update) = updates.recv().await {
                ui.apply(update);
            }
        });
    });
    app.run()
}
