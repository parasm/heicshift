//! The conversion pipeline: scan → read metadata → plan destinations → convert in parallel.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use rayon::prelude::*;
use zune_heic::HeifDecoder;
use zune_heic::zune_core::bytestream::ZCursor;
use zune_heic::zune_core::colorspace::ColorSpace;

use crate::encode::{self, Layout, Pixels};
use crate::meta::{self, PhotoMeta, Place};
use crate::video;

pub const INDEX_FILE: &str = "heicshift-index.csv";
pub const DEFAULT_QUALITY: u8 = 90;

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Format {
    /// Small files, opens everywhere (lossy; see --quality)
    Jpeg,
    /// Lossless but roughly 5x larger than the HEIC
    Png,
    /// Lossless WebP: about 20% smaller than PNG, less widely supported
    Webp,
}

impl Format {
    pub const ALL: [Format; 3] = [Format::Jpeg, Format::Png, Format::Webp];

    pub fn extension(self) -> &'static str {
        match self {
            Format::Jpeg => "jpg",
            Format::Png => "png",
            Format::Webp => "webp",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Format::Jpeg => "JPEG",
            Format::Png => "PNG",
            Format::Webp => "WebP",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Format::Jpeg => "Small files that open everywhere. Best choice for almost everyone.",
            Format::Png => "Lossless, but about 5x the size of the HEIC. Only useful for heavy editing.",
            Format::Webp => "Lossless WebP: about 20% smaller than PNG, but some older apps cannot open it.",
        }
    }
}

/// One level of the output folder hierarchy.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GroupKey {
    Source,
    Year,
    Month,
    Day,
    Country,
    Region,
    City,
    Camera,
}

impl GroupKey {
    pub const ALL: [GroupKey; 8] =
        [GroupKey::Source, GroupKey::Year, GroupKey::Month, GroupKey::Day, GroupKey::Country, GroupKey::Region, GroupKey::City, GroupKey::Camera];

    pub fn label(self) -> &'static str {
        match self {
            GroupKey::Source => "Original",
            GroupKey::Year => "Year",
            GroupKey::Month => "Month",
            GroupKey::Day => "Day",
            GroupKey::Country => "Country",
            GroupKey::Region => "Region",
            GroupKey::City => "City",
            GroupKey::Camera => "Camera",
        }
    }
}

pub const GROUP_KEYS_HELP: &str = "source, year, month, day, country, region, city, camera";

pub fn parse_group_by(spec: &str) -> Result<Vec<GroupKey>> {
    let mut keys = Vec::new();
    for word in spec.split([',', '/', ' ']).map(str::trim).filter(|w| !w.is_empty()) {
        let key = match word.to_lowercase().as_str() {
            "source" | "mirror" | "folder" => GroupKey::Source,
            "year" => GroupKey::Year,
            "month" => GroupKey::Month,
            "day" | "date" => GroupKey::Day,
            "country" => GroupKey::Country,
            "region" | "state" => GroupKey::Region,
            "city" | "place" | "location" => GroupKey::City,
            "camera" | "device" => GroupKey::Camera,
            "none" | "flat" => continue,
            other => bail!("unknown grouping '{other}' (choose from: {GROUP_KEYS_HELP}, or 'flat')"),
        };
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    Ok(keys)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Naming {
    /// Keep the original file name (IMG_1234.jpg)
    Original,
    /// Prefix the capture time so sorting by name is sorting by time (20240615_143022_IMG_1234.jpg)
    Datetime,
    /// Name by capture time alone (20240615_143022.jpg)
    DatetimeOnly,
}

impl Naming {
    pub const ALL: [Naming; 3] = [Naming::Original, Naming::Datetime, Naming::DatetimeOnly];

    pub fn label(self) -> &'static str {
        match self {
            Naming::Original => "Original name",
            Naming::Datetime => "Capture time + original name",
            Naming::DatetimeOnly => "Capture time only",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub format: Format,
    /// JPEG quality 1-100 (ignored for lossless formats).
    pub quality: u8,
    pub group_by: Vec<GroupKey>,
    pub naming: Naming,
    /// When converting to JPEG, save photos with transparency as PNG instead of flattening them.
    pub cutouts_png: bool,
    /// Copy videos (unchanged) into the same organised folders.
    pub copy_videos: bool,
    /// Remove GPS coordinates from converted photos. Grouping by location still works.
    pub strip_gps: bool,
    pub overwrite: bool,
    pub jobs: usize,
    pub write_index: bool,
}

/// Each photo already decodes on several threads, so a few photos at a time saturates the CPU
/// without holding dozens of uncompressed 12-48 MP images in memory.
pub fn default_jobs() -> usize {
    (max_jobs() / 2).clamp(1, 6)
}

pub fn max_jobs() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

pub fn default_output(src: &Path) -> PathBuf {
    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "photos".into());
    src.with_file_name(format!("{name}-converted"))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A HEIC photo, converted to this format.
    Photo(Format),
    /// A video, copied as it is.
    Video,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub src: PathBuf,
    pub src_bytes: u64,
    pub kind: Kind,
    pub meta: PhotoMeta,
    pub dest: PathBuf,
    /// The destination already exists and will be left alone.
    pub exists: bool,
}

#[derive(Clone, Debug)]
pub enum Outcome {
    Converted { bytes: u64 },
    Copied { bytes: u64 },
    SkippedExisting,
    Failed(String),
    Cancelled,
}

fn is_heic(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("heic") || e.eq_ignore_ascii_case("heif"))
}

/// Every HEIC photo (and, if wanted, video) under `src`, at any depth.
pub fn scan(src: &Path, videos: bool) -> Result<Vec<PathBuf>> {
    if !src.is_dir() {
        bail!("'{}' is not a folder", src.display());
    }
    let mut found = Vec::new();
    let mut pending = vec![src.to_path_buf()];
    while let Some(dir) = pending.pop() {
        // An unreadable subfolder should not abort the whole run.
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() && (is_heic(&path) || (videos && video::is_video(&path))) {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

fn read_photo_meta(path: &Path) -> PhotoMeta {
    let mut meta = PhotoMeta::default();
    // Unreadable files are still planned, so the conversion step reports them as failures.
    if let Ok(data) = fs::read(path) {
        let mut decoder = HeifDecoder::new(ZCursor::new(&data[..]));
        if decoder.decode_headers().is_ok() {
            meta.width = decoder.width().unwrap_or(0);
            meta.height = decoder.height().unwrap_or(0);
            meta.has_alpha = matches!(decoder.colorspace(), Some(ColorSpace::RGBA | ColorSpace::LumaA));
            if let Some(exif) = decoder.exif_data() {
                meta.read_exif(exif);
            }
        }
    }
    meta.resolve_place();
    meta
}

/// Read every file's metadata and decide where each output goes. Items come back in
/// capture-time order. `progress(done, total)` is called as metadata is read.
pub fn plan(opts: &Options, cancel: &AtomicBool, progress: &(dyn Fn(usize, usize) + Sync)) -> Result<Vec<Item>> {
    let files = scan(&opts.src, opts.copy_videos)?;
    let total = files.len();
    let done = AtomicUsize::new(0);
    let mut items: Vec<Item> = files
        .into_par_iter()
        .filter_map(|src| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let (kind, meta) = if video::is_video(&src) {
                (Kind::Video, video::read_meta(&src))
            } else {
                let meta = read_photo_meta(&src);
                // JPEG cannot hold transparency, so cut-outs go to PNG unless told otherwise.
                let format = if opts.format == Format::Jpeg && opts.cutouts_png && meta.has_alpha { Format::Png } else { opts.format };
                (Kind::Photo(format), meta)
            };
            let src_bytes = fs::metadata(&src).map_or(0, |m| m.len());
            progress(done.fetch_add(1, Ordering::Relaxed) + 1, total);
            Some(Item { src, src_bytes, kind, meta, dest: PathBuf::new(), exists: false })
        })
        .collect();
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }

    items.sort_by(|a, b| (a.meta.taken.is_none(), a.meta.taken, &a.src).cmp(&(b.meta.taken.is_none(), b.meta.taken, &b.src)));

    let mut taken_names = HashSet::new();
    for item in &mut items {
        let dir = opts.dst.join(group_dir(opts, item));
        let stem = file_stem(opts, item);
        let extension = extension(item);
        let mut candidate = dir.join(format!("{stem}.{extension}"));
        let mut n = 2;
        // Compare case-insensitively: Windows and macOS would treat IMG_1.jpg and img_1.jpg as one file.
        while !taken_names.insert(candidate.to_string_lossy().to_lowercase()) {
            candidate = dir.join(format!("{stem}_{n}.{extension}"));
            n += 1;
        }
        item.exists = !opts.overwrite && candidate.exists();
        item.dest = candidate;
    }
    Ok(items)
}

fn extension(item: &Item) -> String {
    match item.kind {
        Kind::Photo(format) => format.extension().to_string(),
        Kind::Video => item.src.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_else(|| "mp4".into()),
    }
}

fn sanitize(name: &str) -> String {
    let cleaned: String = name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    let cleaned = cleaned.trim().trim_end_matches('.').trim();
    if cleaned.is_empty() { "_".to_string() } else { cleaned.to_string() }
}

/// The value a photo has for one grouping key, e.g. "2024-06" or "Paris".
pub fn group_value(key: GroupKey, item: &Item) -> Option<String> {
    let m = &item.meta;
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_string());
    match key {
        GroupKey::Source => None,
        GroupKey::Year => m.taken.map(|t| t.format("%Y").to_string()),
        GroupKey::Month => m.taken.map(|t| t.format("%Y-%m").to_string()),
        GroupKey::Day => m.taken.map(|t| t.format("%Y-%m-%d").to_string()),
        GroupKey::Country => m.place.as_ref().and_then(|p| non_empty(p.country())),
        GroupKey::Region => m.place.as_ref().and_then(|p| non_empty(&p.region)),
        GroupKey::City => m.place.as_ref().and_then(|p| non_empty(&p.city)),
        GroupKey::Camera => m.camera.clone(),
    }
}

fn group_dir(opts: &Options, item: &Item) -> PathBuf {
    let mut dir = PathBuf::new();
    for &key in &opts.group_by {
        match key {
            GroupKey::Source => {
                if let Some(rel) = item.src.parent().and_then(|p| p.strip_prefix(&opts.src).ok()) {
                    dir.push(rel);
                }
            }
            GroupKey::Year | GroupKey::Month | GroupKey::Day => dir.push(group_value(key, item).unwrap_or_else(|| "Unknown date".into())),
            GroupKey::Country | GroupKey::Region | GroupKey::City => {
                // One "Unknown location" folder, not one per level.
                match group_value(key, item) {
                    Some(v) => dir.push(sanitize(&v)),
                    None if item.meta.place.is_none() => {
                        if !dir.ends_with("Unknown location") {
                            dir.push("Unknown location");
                        }
                    }
                    None => {}
                }
            }
            GroupKey::Camera => dir.push(sanitize(&group_value(key, item).unwrap_or_else(|| "Unknown camera".into()))),
        }
    }
    dir
}

fn file_stem(opts: &Options, item: &Item) -> String {
    let stem = item.src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "photo".into());
    match (opts.naming, item.meta.taken) {
        (Naming::Datetime, Some(t)) => format!("{}_{stem}", t.format("%Y%m%d_%H%M%S")),
        (Naming::DatetimeOnly, Some(t)) => t.format("%Y%m%d_%H%M%S").to_string(),
        _ => stem,
    }
}

/// Where a typical photo would end up with these options, for showing the user as they choose.
pub fn example_destination(opts: &Options) -> String {
    let meta = PhotoMeta {
        taken: chrono::NaiveDate::from_ymd_opt(2024, 6, 15).and_then(|d| d.and_hms_opt(14, 30, 22)),
        camera: Some("Apple iPhone 15 Pro".into()),
        place: Some(Place { city: "Paris".into(), region: "Ile-de-France".into(), country_code: "FR".into() }),
        ..PhotoMeta::default()
    };
    let item = Item { src: opts.src.join("Holiday").join("IMG_1234.HEIC"), src_bytes: 0, kind: Kind::Photo(opts.format), meta, dest: PathBuf::new(), exists: false };
    let path = group_dir(opts, &item).join(format!("{}.{}", file_stem(opts, &item), extension(&item)));
    path.to_string_lossy().replace('\\', "/")
}

/// Convert or copy every planned item. `on_done(index, outcome)` is called from worker threads
/// as each item finishes; the returned outcomes line up with `items`.
pub fn run(opts: &Options, items: &[Item], cancel: &AtomicBool, on_done: &(dyn Fn(usize, &Outcome) + Sync)) -> Vec<Outcome> {
    let work = || {
        items
            .par_iter()
            .enumerate()
            .map(|(i, item)| {
                let outcome = if cancel.load(Ordering::Relaxed) {
                    Outcome::Cancelled
                } else if item.exists {
                    Outcome::SkippedExisting
                } else {
                    // A decoder bug on one odd file must not take the whole batch down.
                    match std::panic::catch_unwind(|| write_item(opts, item)) {
                        Ok(Ok(bytes)) if item.kind == Kind::Video => Outcome::Copied { bytes },
                        Ok(Ok(bytes)) => Outcome::Converted { bytes },
                        Ok(Err(e)) => Outcome::Failed(format!("{e:#}")),
                        Err(_) => Outcome::Failed("the decoder crashed on this file".into()),
                    }
                };
                on_done(i, &outcome);
                outcome
            })
            .collect()
    };
    match rayon::ThreadPoolBuilder::new().num_threads(opts.jobs.max(1)).build() {
        Ok(pool) => pool.install(work),
        Err(_) => work(),
    }
}

/// Produce `item.dest`, returning its size. The file is written under a temporary name first
/// so an interrupted run never leaves a half-written file that a later run would take as done.
fn write_item(opts: &Options, item: &Item) -> Result<u64> {
    let dir = item.dest.parent().ok_or_else(|| anyhow!("destination has no folder"))?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let file_name = item.dest.file_name().ok_or_else(|| anyhow!("destination has no file name"))?.to_string_lossy().into_owned();
    let partial = dir.join(format!(".{file_name}.part"));

    let source_time = fs::metadata(&item.src).and_then(|m| m.modified()).ok();
    let (written, stamp) = match item.kind {
        Kind::Photo(format) => (
            convert_photo(opts, item, format, &partial),
            // Stamp the capture time so "sort by date" in a file manager is chronological too.
            item.meta.taken_instant().or(source_time),
        ),
        Kind::Video => (fs::copy(&item.src, &partial).map(|_| ()).with_context(|| format!("cannot copy {}", item.src.display())), source_time),
    };
    let finished = written.and_then(|()| {
        if let Some(stamp) = stamp {
            let _ = fs::File::options().write(true).open(&partial).and_then(|f| f.set_modified(stamp));
        }
        fs::rename(&partial, &item.dest).with_context(|| format!("cannot write {}", item.dest.display()))
    });
    if let Err(e) = finished {
        let _ = fs::remove_file(&partial);
        return Err(e);
    }
    Ok(fs::metadata(&item.dest).map_or(0, |m| m.len()))
}

fn convert_photo(opts: &Options, item: &Item, format: Format, partial: &Path) -> Result<()> {
    let data = fs::read(&item.src).with_context(|| format!("cannot read {}", item.src.display()))?;
    let mut decoder = HeifDecoder::new(ZCursor::new(&data[..]));
    let pixels = decoder.decode().map_err(|e| {
        let detail = format!("{e:?}");
        if detail.contains("bit_depth") {
            anyhow!("10-bit HEIC is not supported (iPhone photos are 8-bit; this file is probably from another camera)")
        } else {
            anyhow!("cannot decode: {detail}")
        }
    })?;
    let (Some(width), Some(height), Some(colorspace)) = (decoder.width(), decoder.height(), decoder.colorspace()) else {
        bail!("decoder returned no image dimensions");
    };
    let layout = match colorspace {
        ColorSpace::RGB => Layout::Rgb,
        ColorSpace::RGBA => Layout::Rgba,
        ColorSpace::Luma => Layout::Luma,
        ColorSpace::LumaA => Layout::LumaA,
        other => bail!("unsupported pixel layout {other:?}"),
    };
    let premultiplied = decoder.is_alpha_premultiplied();
    let icc = decoder.icc_data().cloned();
    let exif = decoder.exif_data().cloned().map(|mut tiff| {
        meta::reset_orientation(&mut tiff);
        if opts.strip_gps {
            meta::strip_gps(&mut tiff);
        }
        tiff
    });
    drop(decoder);
    drop(data);

    // Only reached for transparent photos when the user asked for JPEG without the PNG
    // exception: without this the hidden background would show through as black.
    let (pixels, layout) = if format == Format::Jpeg { flatten_on_white(pixels, layout, premultiplied) } else { (pixels, layout) };
    let px = Pixels { data: &pixels, width, height, layout };
    encode::write(partial, format, opts.quality, &px, icc.as_deref(), exif.as_deref())
}

/// Composite transparent pixels over white and drop the alpha channel.
fn flatten_on_white(pixels: Vec<u8>, layout: Layout, premultiplied: bool) -> (Vec<u8>, Layout) {
    let (channels, opaque) = match layout {
        Layout::Rgba => (4, Layout::Rgb),
        Layout::LumaA => (2, Layout::Luma),
        Layout::Rgb | Layout::Luma => return (pixels, layout),
    };
    let mut out = Vec::with_capacity(pixels.len() / channels * (channels - 1));
    for px in pixels.chunks_exact(channels) {
        let alpha = px[channels - 1] as u32;
        for &c in &px[..channels - 1] {
            let colour = if premultiplied { c as u32 * 255 } else { c as u32 * alpha };
            out.push(((colour + 255 * (255 - alpha) + 127) / 255).min(255) as u8);
        }
    }
    (out, opaque)
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
}

/// A spreadsheet-friendly catalogue of the run, one row per file in capture-time order.
pub fn write_index(opts: &Options, items: &[Item], outcomes: &[Outcome]) -> Result<PathBuf> {
    let mut out = String::from("output,source,type,taken,latitude,longitude,city,region,country,camera,width,height,status\n");
    for (item, outcome) in items.iter().zip(outcomes) {
        let m = &item.meta;
        let status = match outcome {
            Outcome::Converted { .. } => "converted".to_string(),
            Outcome::Copied { .. } => "copied".to_string(),
            Outcome::SkippedExisting => "already existed".to_string(),
            Outcome::Failed(e) => format!("failed: {e}"),
            Outcome::Cancelled => "cancelled".to_string(),
        };
        let has_output = matches!(outcome, Outcome::Converted { .. } | Outcome::Copied { .. } | Outcome::SkippedExisting);
        let size = |n: usize| if n == 0 { String::new() } else { n.to_string() };
        let fields = [
            if has_output { item.dest.strip_prefix(&opts.dst).unwrap_or(&item.dest).to_string_lossy().replace('\\', "/") } else { String::new() },
            item.src.strip_prefix(&opts.src).unwrap_or(&item.src).to_string_lossy().replace('\\', "/"),
            if item.kind == Kind::Video { "video" } else { "photo" }.to_string(),
            m.taken.map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default(),
            m.gps.map(|g| format!("{:.6}", g.0)).unwrap_or_default(),
            m.gps.map(|g| format!("{:.6}", g.1)).unwrap_or_default(),
            m.place.as_ref().map(|p| p.city.clone()).unwrap_or_default(),
            m.place.as_ref().map(|p| p.region.clone()).unwrap_or_default(),
            m.place.as_ref().map(|p| p.country().to_string()).unwrap_or_default(),
            m.camera.clone().unwrap_or_default(),
            size(m.width),
            size(m.height),
            status,
        ];
        out.push_str(&fields.iter().map(|f| csv_field(f)).collect::<Vec<_>>().join(","));
        out.push('\n');
    }
    fs::create_dir_all(&opts.dst)?;
    let path = opts.dst.join(INDEX_FILE);
    fs::write(&path, out).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

/// Counts per month / place / camera / output folder, for the preview and the final report.
#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub photos: usize,
    pub videos: usize,
    pub cutouts: usize,
    pub bytes: u64,
    pub with_date: usize,
    pub with_gps: usize,
    pub already_done: usize,
    pub range: Option<(String, String)>,
    pub by_month: Vec<(String, usize)>,
    pub by_place: Vec<(String, usize)>,
    pub by_camera: Vec<(String, usize)>,
    pub by_folder: Vec<(String, usize)>,
}

pub fn summarize(opts: &Options, items: &[Item]) -> Summary {
    let mut month = BTreeMap::new();
    let mut place = BTreeMap::new();
    let mut camera = BTreeMap::new();
    let mut folder = BTreeMap::new();
    for item in items {
        let m = &item.meta;
        *month.entry(group_value(GroupKey::Month, item).unwrap_or_else(|| "Unknown date".into())).or_insert(0) += 1;
        let p = m.place.as_ref().map(|p| format!("{}, {}", p.city, p.country())).unwrap_or_else(|| "No location".into());
        *place.entry(p).or_insert(0) += 1;
        let c = m.camera.clone().unwrap_or_else(|| if item.kind == Kind::Video { "Video (camera not recorded)".into() } else { "Unknown camera".into() });
        *camera.entry(c).or_insert(0) += 1;
        let dir = item.dest.parent().and_then(|d| d.strip_prefix(&opts.dst).ok()).map(|d| d.to_string_lossy().replace('\\', "/")).unwrap_or_default();
        *folder.entry(if dir.is_empty() { "(output folder)".to_string() } else { dir }).or_insert(0) += 1;
    }
    let by_count = |map: BTreeMap<String, usize>| {
        let mut v: Vec<_> = map.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v
    };
    let dated: Vec<_> = items.iter().filter_map(|i| i.meta.taken).collect();
    let day = |t: &chrono::NaiveDateTime| t.format("%Y-%m-%d").to_string();
    let videos = items.iter().filter(|i| i.kind == Kind::Video).count();
    Summary {
        photos: items.len() - videos,
        videos,
        cutouts: items.iter().filter(|i| i.meta.has_alpha).count(),
        bytes: items.iter().map(|i| i.src_bytes).sum(),
        with_date: dated.len(),
        with_gps: items.iter().filter(|i| i.meta.gps.is_some()).count(),
        already_done: items.iter().filter(|i| i.exists).count(),
        range: dated.iter().min().zip(dated.iter().max()).map(|(a, b)| (day(a), day(b))),
        by_month: month.into_iter().collect(),
        by_place: by_count(place),
        by_camera: by_count(camera),
        by_folder: folder.into_iter().collect(),
    }
}

impl Summary {
    pub fn total(&self) -> usize {
        self.photos + self.videos
    }

    pub fn headline(&self) -> String {
        let mut s = format!("{} HEIC photo(s)", self.photos);
        if self.videos > 0 {
            s.push_str(&format!(" and {} video(s)", self.videos));
        }
        s.push_str(&format!(", {}", human_bytes(self.bytes)));
        if let Some((first, last)) = &self.range {
            s.push_str(&format!(", taken {first} to {last}"));
        }
        s
    }

    pub fn render(&self, max_rows: usize) -> String {
        let mut s = self.headline();
        s.push_str(&format!("\n{} with a capture date, {} with GPS location", self.with_date, self.with_gps));
        if self.cutouts > 0 {
            s.push_str(&format!("\n{} transparent cut-out(s)", self.cutouts));
        }
        if self.already_done > 0 {
            s.push_str(&format!("\n{} already done (will be skipped)", self.already_done));
        }
        s.push('\n');
        for (title, rows) in [("By month", &self.by_month), ("By place", &self.by_place), ("By camera", &self.by_camera), ("Output folders", &self.by_folder)] {
            s.push_str(&format!("\n{title}:\n"));
            for (name, count) in rows.iter().take(max_rows) {
                s.push_str(&format!("  {count:>6}  {name}\n"));
            }
            if rows.len() > max_rows {
                s.push_str(&format!("          ... and {} more\n", rows.len() - max_rows));
            }
        }
        s
    }
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn options(group: &str, naming: Naming) -> Options {
        Options {
            src: PathBuf::from("in"),
            dst: PathBuf::from("out"),
            format: Format::Jpeg,
            quality: DEFAULT_QUALITY,
            group_by: parse_group_by(group).unwrap(),
            naming,
            cutouts_png: true,
            copy_videos: true,
            strip_gps: false,
            overwrite: false,
            jobs: 1,
            write_index: false,
        }
    }

    fn item(path: &str) -> Item {
        let meta = PhotoMeta {
            taken: NaiveDate::from_ymd_opt(2024, 6, 15).unwrap().and_hms_opt(14, 30, 22),
            camera: Some("Apple iPhone 14 Pro".into()),
            place: Some(Place { city: "Paris".into(), region: "Ile-de-France".into(), country_code: "FR".into() }),
            ..PhotoMeta::default()
        };
        Item { src: PathBuf::from(path), src_bytes: 0, kind: Kind::Photo(Format::Jpeg), meta, dest: PathBuf::new(), exists: false }
    }

    #[test]
    fn grouping_spec() {
        assert_eq!(parse_group_by("year, month").unwrap(), vec![GroupKey::Year, GroupKey::Month]);
        assert_eq!(parse_group_by("country/city/year").unwrap(), vec![GroupKey::Country, GroupKey::City, GroupKey::Year]);
        assert_eq!(parse_group_by("flat").unwrap(), vec![]);
        assert!(parse_group_by("year,bogus").is_err());
    }

    #[test]
    fn folders() {
        let it = item("in/trip/day1/IMG_1.HEIC");
        assert_eq!(group_dir(&options("source", Naming::Original), &it), PathBuf::from("trip/day1"));
        assert_eq!(group_dir(&options("year,month", Naming::Original), &it), PathBuf::from("2024/2024-06"));
        assert_eq!(group_dir(&options("country,city,camera", Naming::Original), &it), PathBuf::from("France/Paris/Apple iPhone 14 Pro"));

        let mut bare = item("in/IMG_2.HEIC");
        bare.meta = PhotoMeta::default();
        assert_eq!(group_dir(&options("country,city,year", Naming::Original), &bare), PathBuf::from("Unknown location/Unknown date"));
        assert_eq!(group_dir(&options("camera", Naming::Original), &bare), PathBuf::from("Unknown camera"));
    }

    #[test]
    fn names() {
        let it = item("in/IMG_1.HEIC");
        assert_eq!(file_stem(&options("flat", Naming::Original), &it), "IMG_1");
        assert_eq!(file_stem(&options("flat", Naming::Datetime), &it), "20240615_143022_IMG_1");
        assert_eq!(file_stem(&options("flat", Naming::DatetimeOnly), &it), "20240615_143022");
        // No capture time: fall back to the original name rather than inventing one.
        let mut undated = item("in/IMG_1.HEIC");
        undated.meta.taken = None;
        assert_eq!(file_stem(&options("flat", Naming::DatetimeOnly), &undated), "IMG_1");
    }

    #[test]
    fn example_path() {
        assert_eq!(example_destination(&options("country,city,year", Naming::Datetime)), "France/Paris/2024/20240615_143022_IMG_1234.jpg");
        assert_eq!(example_destination(&options("source", Naming::Original)), "Holiday/IMG_1234.jpg");
    }

    #[test]
    fn videos_keep_their_extension() {
        let mut it = item("in/clip.MOV");
        it.kind = Kind::Video;
        assert_eq!(extension(&it), "mov");
    }

    #[test]
    fn unsafe_folder_names_are_cleaned() {
        assert_eq!(sanitize("a/b:c"), "a_b_c");
        assert_eq!(sanitize("St. John's."), "St. John's");
        assert_eq!(sanitize("  "), "_");
    }

    #[test]
    fn transparency_flattens_to_white() {
        // Opaque red, fully transparent black, half-transparent black.
        let rgba = vec![255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 128];
        let (out, layout) = flatten_on_white(rgba, Layout::Rgba, false);
        assert_eq!(layout, Layout::Rgb);
        assert_eq!(out, vec![255, 0, 0, 255, 255, 255, 127, 127, 127]);
        let (out, _) = flatten_on_white(vec![10, 20, 30], Layout::Rgb, false);
        assert_eq!(out, vec![10, 20, 30]);
    }

    #[test]
    fn csv_quoting() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
    }
}

/// End-to-end check against a real photo that has GPS: `HEICSHIFT_SAMPLE=<file.heic> cargo test`.
#[cfg(test)]
mod sample_tests {
    use super::*;
    use exif::{In, Tag};

    #[test]
    fn metadata_survives_conversion() {
        let Ok(sample) = std::env::var("HEICSHIFT_SAMPLE") else { return };
        let sample = PathBuf::from(sample);
        let out = std::env::temp_dir().join(format!("heicshift-test-{}", std::process::id()));
        let original = {
            let mut reader = std::io::BufReader::new(fs::File::open(&sample).unwrap());
            exif::Reader::new().read_from_container(&mut reader).unwrap()
        };
        let text = |e: &exif::Exif, tag| e.get_field(tag, In::PRIMARY).map(|f| f.display_value().to_string());
        assert!(text(&original, Tag::DateTimeOriginal).is_some(), "sample has no capture date");
        assert!(text(&original, Tag::GPSLatitude).is_some(), "sample has no GPS");

        for (format, strip_gps) in [(Format::Jpeg, false), (Format::Png, false), (Format::Webp, false), (Format::Jpeg, true)] {
            let opts = Options {
                src: sample.parent().unwrap().to_path_buf(),
                dst: out.clone(),
                format,
                quality: DEFAULT_QUALITY,
                group_by: vec![],
                naming: Naming::Original,
                cutouts_png: true,
                copy_videos: false,
                strip_gps,
                overwrite: true,
                jobs: 1,
                write_index: false,
            };
            let mut items = plan(&opts, &AtomicBool::new(false), &|_, _| {}).unwrap();
            items.retain(|i| i.src == sample);
            let outcomes = run(&opts, &items, &AtomicBool::new(false), &|_, _| {});
            assert!(matches!(outcomes[0], Outcome::Converted { .. }), "{format:?}: {:?}", outcomes[0]);

            let bytes = fs::read(&items[0].dest).unwrap();
            let converted = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(&bytes)).unwrap();
            for tag in [Tag::DateTimeOriginal, Tag::Make, Tag::Model, Tag::FNumber, Tag::LensModel, Tag::ExposureTime] {
                assert_eq!(text(&original, tag), text(&converted, tag), "{format:?}: {tag} changed");
            }
            for tag in [Tag::GPSLatitude, Tag::GPSLongitude, Tag::GPSAltitude] {
                if strip_gps {
                    assert_eq!(text(&converted, tag), None, "{tag} should have been removed");
                } else {
                    assert_eq!(text(&original, tag), text(&converted, tag), "{format:?}: {tag} changed");
                }
            }
            if strip_gps {
                // The coordinates must be wiped from the file, not just unlinked.
                let original_tiff = original.buf();
                let lat = original.get_field(Tag::GPSLatitude, In::PRIMARY).unwrap();
                let exif::Value::Rational(r) = &lat.value else { panic!("latitude is not rational") };
                let needle: Vec<u8> = r.iter().flat_map(|x| if original_tiff[0] == b'I' { [x.num.to_le_bytes(), x.denom.to_le_bytes()].concat() } else { [x.num.to_be_bytes(), x.denom.to_be_bytes()].concat() }).collect();
                assert!(original_tiff.windows(needle.len()).any(|w| w == needle), "test bug: latitude bytes not found in the original");
                assert!(!bytes.windows(needle.len()).any(|w| w == needle), "latitude bytes are still in the converted file");
            }
            // Pixels are stored upright, so the tag must no longer ask viewers to rotate.
            assert_eq!(converted.get_field(Tag::Orientation, In::PRIMARY).and_then(|f| f.value.get_uint(0)), Some(1), "{format:?}");
            // The Display P3 profile must come along or colours shift.
            let marker: &[u8] = match format {
                Format::Jpeg => b"ICC_PROFILE",
                Format::Png => b"iCCP",
                Format::Webp => b"ICCP",
            };
            assert!(bytes.windows(marker.len()).any(|w| w == marker), "{format:?}: no ICC profile");
            // File time is the capture time.
            let stamp = fs::metadata(&items[0].dest).unwrap().modified().unwrap();
            assert_eq!(Some(stamp), items[0].meta.taken_instant(), "{format:?}");
        }
        let _ = fs::remove_dir_all(&out);
    }
}
