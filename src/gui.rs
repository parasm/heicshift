//! The window: choose folders and options on the left, see the preview and results on the right.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use eframe::egui::{self, Color32, RichText, vec2};

use crate::core::{self, Format, GroupKey, Naming, Options, Outcome, Summary};

const ACCENT: Color32 = Color32::from_rgb(0x1f, 0x7a, 0xe0);
const LEVELS: usize = 4;

type Levels = [Option<GroupKey>; LEVELS];

/// Ready-made folder layouts; the level pickers below them allow anything else.
const PRESETS: [(&str, Levels); 7] = [
    ("Keep the original folders", [Some(GroupKey::Source), None, None, None]),
    ("Year / Month", [Some(GroupKey::Year), Some(GroupKey::Month), None, None]),
    ("Year / Month / Day", [Some(GroupKey::Year), Some(GroupKey::Month), Some(GroupKey::Day), None]),
    ("Country / City", [Some(GroupKey::Country), Some(GroupKey::City), None, None]),
    ("Country / City / Year", [Some(GroupKey::Country), Some(GroupKey::City), Some(GroupKey::Year), None]),
    ("Camera / Year", [Some(GroupKey::Camera), Some(GroupKey::Year), None, None]),
    ("Everything in one folder", [None, None, None, None]),
];

enum Msg {
    Status(String),
    Progress(usize, usize),
    Summary(Box<Summary>),
    Problem(String),
    Finished { status: String, wrote_files: bool },
}

#[derive(Default)]
pub struct Dev {
    pub snapshot: Option<PathBuf>,
    pub source: Option<PathBuf>,
    /// Convert into this folder instead of only previewing.
    pub convert_to: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Months,
    Places,
    Cameras,
    Folders,
    Problems,
}

struct App {
    src: String,
    dst: String,
    /// Output still follows the source folder (the user has not chosen their own).
    dst_auto: bool,
    format: Format,
    quality: u8,
    cutouts_png: bool,
    levels: Levels,
    naming: Naming,
    copy_videos: bool,
    strip_gps: bool,
    overwrite: bool,
    write_index: bool,
    jobs: usize,

    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    working: bool,
    status: String,
    progress: Option<(usize, usize)>,
    summary: Option<Summary>,
    problems: Vec<String>,
    wrote_files: bool,
    tab: Tab,

    icon: Option<egui::TextureHandle>,
    snapshot: Option<PathBuf>,
    auto_preview: bool,
    auto_convert: bool,
    frames: u32,
}

pub fn run(dev: Dev) -> Result<(), String> {
    detach_own_console();
    let icon = egui::IconData { rgba: crate::icon::rgba(128), width: 128, height: 128 };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("HEIC Converter")
            .with_inner_size([1060.0, 840.0])
            .with_min_inner_size([860.0, 600.0])
            .with_icon(Arc::new(icon))
            .with_drag_and_drop(true),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "HEIC Converter",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.all_styles_mut(|style| {
                style.spacing.item_spacing = vec2(8.0, 7.0);
                style.spacing.button_padding = vec2(10.0, 5.0);
                style.spacing.interact_size.y = 26.0;
                for font in style.text_styles.values_mut() {
                    font.size *= 1.08;
                }
                style.visuals.selection.bg_fill = ACCENT;
                style.visuals.selection.stroke.color = Color32::WHITE;
            });
            Ok(Box::new(App::new(dev)))
        }),
    )
    .map_err(|e| e.to_string())
}

impl App {
    fn new(dev: Dev) -> Self {
        let (tx, rx) = channel();
        let mut app = App {
            src: String::new(),
            dst: String::new(),
            dst_auto: true,
            format: Format::Jpeg,
            quality: core::DEFAULT_QUALITY,
            cutouts_png: true,
            levels: PRESETS[0].1,
            naming: Naming::Original,
            copy_videos: true,
            strip_gps: false,
            overwrite: false,
            write_index: true,
            jobs: core::default_jobs(),
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            working: false,
            status: "Choose the folder that holds your iPhone photos, or drop it onto this window.".into(),
            progress: None,
            summary: None,
            problems: Vec::new(),
            wrote_files: false,
            tab: Tab::Months,
            icon: None,
            snapshot: dev.snapshot,
            auto_preview: false,
            auto_convert: false,
            frames: 0,
        };
        if let Some(source) = dev.source {
            app.set_source(source.to_string_lossy().into_owned());
            app.levels = PRESETS[4].1;
            app.naming = Naming::Datetime;
            app.auto_preview = true;
            if let Some(out) = dev.convert_to {
                app.dst = out.to_string_lossy().into_owned();
                app.dst_auto = false;
                app.auto_convert = true;
            }
        }
        app
    }

    fn set_source(&mut self, src: String) {
        self.src = src;
        if self.dst_auto {
            self.dst = if self.src.trim().is_empty() { String::new() } else { core::default_output(Path::new(self.src.trim())).to_string_lossy().into_owned() };
        }
    }

    /// The options as chosen, without checking that the folders exist.
    fn raw_options(&self) -> Options {
        Options {
            src: PathBuf::from(self.src.trim()),
            dst: PathBuf::from(self.dst.trim()),
            format: self.format,
            quality: self.quality,
            group_by: self.levels.iter().flatten().fold(Vec::new(), |mut keys, k| {
                if !keys.contains(k) {
                    keys.push(*k);
                }
                keys
            }),
            naming: self.naming,
            cutouts_png: self.cutouts_png,
            copy_videos: self.copy_videos,
            strip_gps: self.strip_gps,
            overwrite: self.overwrite,
            jobs: self.jobs,
            write_index: self.write_index,
        }
    }

    fn options(&self) -> Result<Options, String> {
        let src = self.src.trim();
        if src.is_empty() {
            return Err("Choose a source folder first.".into());
        }
        if !Path::new(src).is_dir() {
            return Err(format!("'{src}' is not a folder."));
        }
        if self.dst.trim().is_empty() {
            return Err("Choose an output folder.".into());
        }
        Ok(self.raw_options())
    }

    fn start(&mut self, ctx: &egui::Context, convert: bool) {
        let opts = match self.options() {
            Ok(opts) => opts,
            Err(e) => {
                self.status = e;
                return;
            }
        };
        self.working = true;
        self.progress = None;
        self.summary = None;
        self.problems.clear();
        self.wrote_files = false;
        self.tab = Tab::Months;
        self.status = "Reading photo metadata...".into();
        self.cancel = Arc::new(AtomicBool::new(false));
        let (tx, cancel, ctx) = (self.tx.clone(), self.cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let send = |msg: Msg| {
                let _ = tx.send(msg);
                ctx.request_repaint();
            };
            let (status, wrote_files) = job(&opts, convert, &cancel, &send);
            send(Msg::Finished { status, wrote_files });
        });
    }

    fn drain(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Status(s) => self.status = s,
                Msg::Progress(done, total) => self.progress = Some((done, total)),
                Msg::Summary(summary) => self.summary = Some(*summary),
                Msg::Problem(line) => self.problems.push(line),
                Msg::Finished { status, wrote_files } => {
                    self.status = status;
                    self.wrote_files = wrote_files;
                    self.working = false;
                    if !self.problems.is_empty() {
                        self.tab = Tab::Problems;
                    }
                }
            }
        }
    }
}

/// Runs on a worker thread; returns the final status line and whether anything was written.
fn job(opts: &Options, convert: bool, cancel: &AtomicBool, send: &(dyn Fn(Msg) + Sync)) -> (String, bool) {
    let items = match core::plan(opts, cancel, &|done, total| send(Msg::Progress(done, total))) {
        Ok(items) => items,
        Err(e) => return (format!("Stopped: {e:#}"), false),
    };
    if items.is_empty() {
        return ("No .heic or .heif photos were found in that folder.".into(), false);
    }
    send(Msg::Summary(Box::new(core::summarize(opts, &items))));
    if !convert {
        return (format!("Preview of {} file(s). Nothing has been written yet - press Convert to go ahead.", items.len()), false);
    }

    send(Msg::Status(format!("Converting {} file(s)...", items.len())));
    send(Msg::Progress(0, items.len()));
    let started = Instant::now();
    let done = AtomicUsize::new(0);
    let outcomes = core::run(opts, &items, cancel, &|i, outcome| {
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        if let Outcome::Failed(e) = outcome {
            send(Msg::Problem(format!("{}: {e}", items[i].src.display())));
        }
        send(Msg::Progress(n, items.len()));
    });
    let count = |f: fn(&Outcome) -> bool| outcomes.iter().filter(|o| f(o)).count();
    let converted = count(|o| matches!(o, Outcome::Converted { .. }));
    let copied = count(|o| matches!(o, Outcome::Copied { .. }));
    let skipped = count(|o| matches!(o, Outcome::SkippedExisting));
    let failed = count(|o| matches!(o, Outcome::Failed(_)));
    let cancelled = count(|o| matches!(o, Outcome::Cancelled));
    let bytes: u64 = outcomes.iter().map(|o| if let Outcome::Converted { bytes } = o { *bytes } else { 0 }).sum();
    if opts.write_index
        && converted + copied + skipped > 0
        && let Err(e) = core::write_index(opts, &items, &outcomes)
    {
        send(Msg::Problem(format!("Could not write the catalogue: {e:#}")));
    }
    let mut status = format!("Done in {:.1}s: {converted} photo(s) converted ({})", started.elapsed().as_secs_f64(), core::human_bytes(bytes));
    for (n, what) in [(copied, "video(s) copied"), (skipped, "already existed"), (failed, "failed"), (cancelled, "cancelled")] {
        if n > 0 {
            status.push_str(&format!(", {n} {what}"));
        }
    }
    (status, converted + copied + skipped > 0)
}

fn quality_hint(q: u8) -> &'static str {
    match q {
        0..=69 => "Small files; compression artefacts are likely to show.",
        70..=84 => "Smaller than the HEIC. Fine for sharing; slightly soft on close inspection.",
        85..=93 => "Recommended. Looks identical to the original at about 1.2x the HEIC size.",
        94..=97 => "About 1.7x the HEIC size for no visible gain.",
        _ => "About 3x the HEIC size for no visible gain.",
    }
}

fn section(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style()).inner_margin(12.0).corner_radius(8.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).strong().size(15.0));
        ui.add_space(2.0);
        body(ui);
    });
    ui.add_space(4.0);
}

/// A text box with a Browse button; returns the new value when the user changed it.
fn folder_row(ui: &mut egui::Ui, label: &str, value: &str, hint: &str, dialog_title: &str) -> Option<String> {
    let mut changed = None;
    ui.label(label);
    ui.horizontal(|ui| {
        let mut text = value.to_string();
        let width = (ui.available_width() - 92.0).max(120.0);
        if ui.add(egui::TextEdit::singleline(&mut text).desired_width(width).hint_text(hint)).changed() {
            changed = Some(text);
        }
        if ui.button("Browse...").clicked()
            && let Some(dir) = rfd::FileDialog::new().set_title(dialog_title).pick_folder()
        {
            changed = Some(dir.to_string_lossy().into_owned());
        }
    });
    changed
}

impl App {
    fn settings(&mut self, ui: &mut egui::Ui) {
        section(ui, "1. Folders", |ui| {
            if let Some(src) = folder_row(ui, "Photos to convert (subfolders are included)", &self.src, "Folder containing HEIC photos", "Folder containing HEIC photos") {
                self.set_source(src);
            }
            if let Some(dst) = folder_row(ui, "Save converted photos to", &self.dst, "Where converted photos go", "Folder for converted photos") {
                self.dst = dst;
                self.dst_auto = false;
            }
        });

        section(ui, "2. Format", |ui| {
            ui.horizontal(|ui| {
                for format in Format::ALL {
                    ui.selectable_value(&mut self.format, format, format.name());
                }
            });
            if self.format != Format::Jpeg {
                ui.weak(self.format.blurb());
            }
            if self.format == Format::Jpeg {
                ui.horizontal(|ui| {
                    ui.label("Quality");
                    ui.spacing_mut().slider_width = 220.0;
                    ui.add(egui::Slider::new(&mut self.quality, 50..=100));
                    if self.quality != core::DEFAULT_QUALITY && ui.small_button("Reset").clicked() {
                        self.quality = core::DEFAULT_QUALITY;
                    }
                });
                ui.weak(quality_hint(self.quality));
                ui.checkbox(&mut self.cutouts_png, "Save transparent cut-outs as PNG")
                    .on_hover_text("JPEG cannot store transparency. Photos with a transparent background (iOS subject cut-outs) are saved as PNG to keep it; untick to flatten them onto white instead.");
            }
        });

        section(ui, "3. Organise", |ui| {
            let current = PRESETS.iter().find(|(_, levels)| *levels == self.levels).map_or("Custom", |(name, _)| name);
            ui.horizontal(|ui| {
                ui.label("Folder layout");
                egui::ComboBox::from_id_salt("preset").width(250.0).selected_text(current).show_ui(ui, |ui| {
                    for (name, levels) in PRESETS {
                        ui.selectable_value(&mut self.levels, levels, name);
                    }
                });
            });
            ui.horizontal(|ui| {
                for (i, level) in self.levels.iter_mut().enumerate() {
                    if i > 0 {
                        ui.weak("/");
                    }
                    egui::ComboBox::from_id_salt(("level", i)).width(74.0).selected_text(level.map_or("-", GroupKey::label)).show_ui(ui, |ui| {
                        ui.selectable_value(level, None, "- (none)");
                        for key in GroupKey::ALL {
                            ui.selectable_value(level, Some(key), key.label());
                        }
                    });
                }
            });
            ui.horizontal(|ui| {
                ui.label("File names");
                egui::ComboBox::from_id_salt("naming").width(250.0).selected_text(self.naming.label()).show_ui(ui, |ui| {
                    for naming in Naming::ALL {
                        ui.selectable_value(&mut self.naming, naming, naming.label());
                    }
                });
            });
            ui.weak("Example (a photo taken in Paris on 15 June 2024):");
            ui.label(RichText::new(core::example_destination(&self.raw_options())).monospace().color(ACCENT))
                .on_hover_text("Location folders come from each photo's GPS position, matched to the nearest town offline. Names that start with the capture time sort chronologically.");
        });

        section(ui, "4. Extras", |ui| {
            ui.checkbox(&mut self.copy_videos, "Copy videos (MP4 / MOV) into the same folders").on_hover_text("Videos are copied unchanged and filed by their recording date.");
            ui.checkbox(&mut self.strip_gps, "Remove GPS location from converted photos")
                .on_hover_text("Useful before sharing photos. Sorting into location folders still works, and your originals keep their location.");
            ui.checkbox(&mut self.write_index, "Write a catalogue spreadsheet")
                .on_hover_text(format!("{}: one row per file with date, coordinates, city, country and camera. Opens in Excel or Google Sheets.", core::INDEX_FILE));
            ui.checkbox(&mut self.overwrite, "Redo files that were already converted")
                .on_hover_text("Normally files that already exist in the output folder are skipped, so an interrupted run can simply be started again.");
            ui.horizontal(|ui| {
                ui.label("Photos at once");
                ui.add(egui::Slider::new(&mut self.jobs, 1..=core::max_jobs()));
            })
            .response
            .on_hover_text("More is faster but uses more memory. The default suits most computers.");
        });
    }

    fn actions(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if self.working {
                if ui.add(egui::Button::new("Cancel").min_size(vec2(110.0, 34.0))).clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                    self.status = "Cancelling after the files in progress...".into();
                }
            } else {
                if ui.add(egui::Button::new("Preview").min_size(vec2(110.0, 34.0))).on_hover_text("Shows what would be created, without writing anything").clicked() {
                    self.start(ctx, false);
                }
                if ui.add(egui::Button::new(RichText::new("Convert").strong().color(Color32::WHITE)).fill(ACCENT).min_size(vec2(140.0, 34.0))).clicked() {
                    self.start(ctx, true);
                }
            }
            ui.vertical(|ui| {
                ui.label(RichText::new(&self.status).strong());
                if let Some((done, total)) = self.progress.filter(|_| self.working) {
                    ui.add(egui::ProgressBar::new(done as f32 / total.max(1) as f32).fill(ACCENT).text(format!("{done} / {total}")));
                }
            });
        });
    }

    fn results(&mut self, ui: &mut egui::Ui) {
        let Some(summary) = &self.summary else {
            ui.add_space(ui.available_height() * 0.3);
            ui.vertical_centered(|ui| {
                if let Some(icon) = &self.icon {
                    ui.add(egui::Image::from_texture((icon.id(), vec2(72.0, 72.0))));
                }
                ui.add_space(6.0);
                ui.label(RichText::new("Drop a folder of iPhone photos here").size(19.0).strong());
                ui.weak("or choose one on the left, then press Preview to see how it will be organised.");
                for problem in &self.problems {
                    ui.colored_label(ui.visuals().error_fg_color, problem);
                }
            });
            return;
        };

        ui.label(RichText::new(summary.headline()).size(16.0).strong());
        ui.horizontal_wrapped(|ui| {
            let mut chip = |text: String| {
                egui::Frame::group(ui.style()).inner_margin(vec2(8.0, 3.0)).corner_radius(10.0).show(ui, |ui| ui.label(text));
            };
            chip(format!("{} of {} with a date", summary.with_date, summary.total()));
            chip(format!("{} with a location", summary.with_gps));
            if summary.cutouts > 0 {
                chip(format!("{} transparent cut-out(s)", summary.cutouts));
            }
            if summary.already_done > 0 {
                chip(format!("{} already done", summary.already_done));
            }
        });
        if self.wrote_files {
            ui.horizontal(|ui| {
                let dst = PathBuf::from(self.dst.trim());
                if ui.button("Open output folder").clicked() {
                    open_path(&dst);
                }
                let catalogue = dst.join(core::INDEX_FILE);
                if catalogue.is_file() && ui.button("Open catalogue").clicked() {
                    open_path(&catalogue);
                }
            });
        }
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            for (tab, label) in [
                (Tab::Months, format!("Months ({})", summary.by_month.len())),
                (Tab::Places, format!("Places ({})", summary.by_place.len())),
                (Tab::Cameras, format!("Cameras ({})", summary.by_camera.len())),
                (Tab::Folders, format!("Output folders ({})", summary.by_folder.len())),
            ] {
                ui.selectable_value(&mut self.tab, tab, label);
            }
            if !self.problems.is_empty() {
                let label = RichText::new(format!("Problems ({})", self.problems.len()));
                let label = if self.tab == Tab::Problems { label } else { label.color(ui.visuals().error_fg_color) };
                ui.selectable_value(&mut self.tab, Tab::Problems, label);
            }
        });
        ui.separator();

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let rows = match self.tab {
                Tab::Months => &summary.by_month,
                Tab::Places => &summary.by_place,
                Tab::Cameras => &summary.by_camera,
                Tab::Folders => &summary.by_folder,
                Tab::Problems => {
                    for problem in &self.problems {
                        ui.add(egui::Label::new(problem).wrap().selectable(true));
                        ui.add_space(2.0);
                    }
                    return;
                }
            };
            let largest = rows.iter().map(|r| r.1).max().unwrap_or(1).max(1);
            egui::Grid::new("counts").num_columns(3).spacing([12.0, 6.0]).striped(true).show(ui, |ui| {
                for (name, count) in rows {
                    ui.label(name);
                    ui.add(egui::ProgressBar::new(*count as f32 / largest as f32).desired_width(150.0).desired_height(10.0).fill(ACCENT));
                    ui.label(count.to_string());
                    ui.end_row();
                }
            });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain();
        let ctx = ui.ctx().clone();
        self.frames += 1;
        if self.icon.is_none() {
            let image = egui::ColorImage::from_rgba_unmultiplied([144, 144], &crate::icon::rgba(144));
            self.icon = Some(ctx.load_texture("icon", image, egui::TextureOptions::LINEAR));
        }
        if self.auto_preview && self.frames > 2 {
            self.auto_preview = false;
            self.start(&ctx, self.auto_convert);
        }
        if !self.working
            && let Some(dropped) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()))
        {
            // Dropping a photo means "this photo's folder".
            let dir = if dropped.is_dir() { Some(dropped) } else { dropped.parent().map(Path::to_path_buf) };
            if let Some(dir) = dir {
                self.set_source(dir.to_string_lossy().into_owned());
                self.start(&ctx, false);
            }
        }

        egui::Panel::top("header").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if let Some(icon) = &self.icon {
                    ui.add(egui::Image::from_texture((icon.id(), vec2(36.0, 36.0))));
                }
                ui.vertical(|ui| {
                    ui.label(RichText::new("HEIC Converter").size(20.0).strong());
                    ui.weak("Turn iPhone photos into JPEG, PNG or WebP - date, location and camera details kept, sorted the way you like. Originals are never changed.");
                });
            });
            ui.add_space(6.0);
        });
        egui::Panel::bottom("actions").show(ui, |ui| {
            ui.add_space(8.0);
            self.actions(ui, &ctx);
            ui.add_space(8.0);
        });
        egui::Panel::left("settings").exact_size(470.0).resizable(false).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.add_space(6.0);
                ui.add_enabled_ui(!self.working, |ui| self.settings(ui));
            });
        });
        egui::CentralPanel::default().show(ui, |ui| self.results(ui));

        if !self.auto_preview
            && !self.working
            && self.frames > 8
            && let Some(path) = self.snapshot.take()
        {
            let ctx2 = ctx.clone();
            ctx.request_screenshot(move |img| {
                let [w, h] = img.resolution();
                let rgba: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_array()).collect();
                if let Err(e) = image::save_buffer(&path, &rgba, w as u32, h as u32, image::ColorType::Rgba8) {
                    eprintln!("snapshot failed: {e}");
                }
                ctx2.send_viewport_cmd(egui::ViewportCommand::Close);
            });
        }
        if self.snapshot.is_some() {
            ctx.request_repaint();
        }
    }
}

/// Open a folder in the file manager, or a file in its default app.
fn open_path(path: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program).arg(path).spawn();
}

/// The command-line program also opens this window when started without arguments. When it is
/// double-clicked, Windows gives it a console of its own; drop that so only the window shows.
/// A console we share with a shell (started from a terminal) is left alone.
#[cfg(windows)]
fn detach_own_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
        fn FreeConsole() -> i32;
    }
    let mut pids = [0u32; 2];
    // SAFETY: the buffer is valid for the two entries we say it holds; FreeConsole takes no arguments.
    unsafe {
        if GetConsoleProcessList(pids.as_mut_ptr(), 2) == 1 {
            FreeConsole();
        }
    }
}

#[cfg(not(windows))]
fn detach_own_console() {}
