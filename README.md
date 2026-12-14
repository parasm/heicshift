# heicshift

Batch-converts iPhone `.heic` / `.heif` photos (in a folder and all its subfolders) to JPEG, PNG or
lossless WebP. Pure Rust, no ffmpeg/libheif needed; one executable for Windows, macOS and Linux.

- Keeps EXIF (capture date, GPS, camera, lens), the Display P3 colour profile, and stamps each
  output file with the capture time. Rotation is baked into the pixels.
- Organises the output by date, location (offline nearest-town lookup), camera, or the original
  folder structure, and can prefix names with the capture time so they sort chronologically.
- Writes `heicshift-index.csv`: one row per photo (date, coordinates, city, country, camera, size).
- Copies videos (MP4/MOV) unchanged into the same folders, filed by recording date.
- Can remove GPS coordinates from the converted photos (`--strip-location`).
- Originals are never modified; existing outputs are skipped, so an interrupted run can be resumed.

## Use

Double-click `HEIC Converter` (built as `target/release/heic-converter`) for the window, or use the
command line:

```
heicshift                      # also opens the window
heicshift <folder>             # converts into <folder>-converted, JPEG quality 90
heicshift <folder> -o out -g year,month -n datetime
heicshift <folder> -g country,city,year --dry-run      # preview with per-month/place/camera counts
heicshift <folder> -f png
heicshift <folder> --strip-location --no-videos --flatten-cutouts
heicshift --help
```

`--group-by` levels: `source, year, month, day, country, region, city, camera`, or `flat`.

## Build

```
cargo build --release          # target/release/heicshift (CLI) and heic-converter (window only)
HEICSHIFT_SAMPLE=/path/to/photo.heic cargo test   # also runs the end-to-end metadata check
```

Only built and tested on Windows so far; macOS and Linux use the same code but are untested.

## Limits

- JPEG has no transparency: iOS subject cut-outs are saved as PNG instead (or flattened onto white
  with `--flatten-cutouts`).
- HDR gain maps and depth maps are not carried over.
- 10-bit HEIC from non-iPhone cameras is not supported.
