//! Command-line front end. Run with no arguments for the window; pass a source folder to
//! convert from the terminal.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use clap::Parser;

use heicshift::core::{self, Format, Naming, Options, Outcome};
use heicshift::gui;

#[derive(Parser)]
#[command(version, about = "Batch-convert iPhone HEIC photos to JPEG/PNG/WebP, keeping date, GPS, camera and colour-profile metadata.\nRun without arguments to open the window.")]
struct Cli {
    /// Folder to search (recursively) for .heic/.heif photos. Omit to open the window.
    source: Option<PathBuf>,

    /// Where converted photos go [default: "<source>-converted" next to the source]
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Output format
    #[arg(short, long, value_enum, default_value = "jpeg")]
    format: Format,

    /// JPEG quality, 1-100. 90 is visually indistinguishable from the original for photos
    #[arg(short, long, default_value_t = core::DEFAULT_QUALITY, value_parser = clap::value_parser!(u8).range(1..=100))]
    quality: u8,

    /// Output folder layout: comma-separated levels from
    /// source, year, month, day, country, region, city, camera - or "flat".
    /// Examples: "year,month"  "country,city"  "camera,year"
    #[arg(short, long, default_value = "source", verbatim_doc_comment)]
    group_by: String,

    /// File naming
    #[arg(short, long, value_enum, default_value = "original")]
    name: Naming,

    /// With JPEG output, flatten transparent cut-outs onto white instead of saving them as PNG
    #[arg(long)]
    flatten_cutouts: bool,

    /// Leave videos (.mp4/.mov/.m4v) behind instead of copying them into the output folders
    #[arg(long)]
    no_videos: bool,

    /// Remove GPS coordinates from the converted photos (grouping by location still works)
    #[arg(long)]
    strip_location: bool,

    /// Redo files whose output already exists (default: skip them)
    #[arg(long)]
    overwrite: bool,

    /// Files processed at once [default: half the CPU cores, at most 6]
    #[arg(short, long)]
    jobs: Option<usize>,

    /// Show what would be done (with per-month/place/camera counts) without writing anything
    #[arg(long)]
    dry_run: bool,

    /// Do not write the heicshift-index.csv catalogue into the output folder
    #[arg(long)]
    no_index: bool,

    /// Developer aid: render the window once to this PNG and exit
    #[arg(long, hide = true)]
    gui_snapshot: Option<PathBuf>,

    /// Developer aid: open the window with this source folder and run a preview
    #[arg(long, hide = true)]
    gui_source: Option<PathBuf>,

    /// Developer aid: with --gui-source, convert into this folder instead of previewing
    #[arg(long, hide = true)]
    gui_convert: Option<PathBuf>,

    /// Developer aid: regenerate the Windows icon file
    #[arg(long, hide = true)]
    write_icon: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(path) = &cli.write_icon {
        return match heicshift::icon::write_ico(path) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    let Some(source) = cli.source.clone() else {
        return match gui::run(gui::Dev { snapshot: cli.gui_snapshot, source: cli.gui_source, convert_to: cli.gui_convert }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("could not open the window: {e}");
                ExitCode::FAILURE
            }
        };
    };
    match run_cli(cli, source) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli(cli: Cli, source: PathBuf) -> anyhow::Result<ExitCode> {
    let opts = Options {
        dst: cli.output.unwrap_or_else(|| core::default_output(&source)),
        src: source,
        format: cli.format,
        quality: cli.quality,
        group_by: core::parse_group_by(&cli.group_by)?,
        naming: cli.name,
        cutouts_png: !cli.flatten_cutouts,
        copy_videos: !cli.no_videos,
        strip_gps: cli.strip_location,
        overwrite: cli.overwrite,
        jobs: cli.jobs.unwrap_or_else(core::default_jobs),
        write_index: !cli.no_index,
    };
    let cancel = AtomicBool::new(false);

    eprintln!("Reading metadata in {} ...", opts.src.display());
    let items = core::plan(&opts, &cancel, &|_, _| {})?;
    if items.is_empty() {
        println!("No .heic/.heif photos found under {}", opts.src.display());
        return Ok(ExitCode::SUCCESS);
    }
    println!("{}", core::summarize(&opts, &items).render(12));

    if cli.dry_run {
        println!("Planned (in capture-time order):");
        for item in &items {
            let note = if item.exists { "  [exists, skip]" } else { "" };
            println!("  {} -> {}{note}", item.src.display(), item.dest.display());
        }
        return Ok(ExitCode::SUCCESS);
    }

    println!("Converting to {} ({} at a time) -> {}", opts.format.name(), opts.jobs, opts.dst.display());
    let started = Instant::now();
    let total = items.len();
    let done = Mutex::new(0usize);
    let outcomes = core::run(&opts, &items, &cancel, &|i, outcome| {
        let mut done = done.lock().unwrap();
        *done += 1;
        let item = &items[i];
        let name = item.dest.strip_prefix(&opts.dst).unwrap_or(&item.dest).display();
        match outcome {
            Outcome::Converted { bytes } => println!("[{:>4}/{total}] ok    {name}  ({})", *done, core::human_bytes(*bytes)),
            Outcome::Copied { bytes } => println!("[{:>4}/{total}] copy  {name}  ({})", *done, core::human_bytes(*bytes)),
            Outcome::SkippedExisting => println!("[{:>4}/{total}] skip  {name}  (already exists)", *done),
            Outcome::Failed(e) => println!("[{:>4}/{total}] FAIL  {}  ({e})", *done, item.src.display()),
            Outcome::Cancelled => {}
        }
    });

    let count = |f: fn(&Outcome) -> bool| outcomes.iter().filter(|o| f(o)).count();
    let converted = count(|o| matches!(o, Outcome::Converted { .. }));
    let copied = count(|o| matches!(o, Outcome::Copied { .. }));
    let skipped = count(|o| matches!(o, Outcome::SkippedExisting));
    let failed = count(|o| matches!(o, Outcome::Failed(_)));
    let (mut heic_bytes, mut out_bytes) = (0, 0);
    for (item, outcome) in items.iter().zip(&outcomes) {
        if let Outcome::Converted { bytes } = outcome {
            heic_bytes += item.src_bytes;
            out_bytes += bytes;
        }
    }
    println!(
        "\nDone in {:.1}s: {converted} converted ({} of HEIC -> {}), {copied} video(s) copied, {skipped} skipped, {failed} failed",
        started.elapsed().as_secs_f64(),
        core::human_bytes(heic_bytes),
        core::human_bytes(out_bytes),
    );
    if opts.write_index {
        match core::write_index(&opts, &items, &outcomes) {
            Ok(path) => println!("Catalogue written to {}", path.display()),
            Err(e) => eprintln!("warning: could not write the catalogue: {e:#}"),
        }
    }
    Ok(if failed > 0 { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}
