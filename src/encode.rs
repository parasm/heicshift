//! Writing decoded pixels to the target format, carrying the ICC profile and EXIF along.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::{ExtendedColorType, ImageEncoder};

use crate::core::Format;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layout {
    Luma,
    LumaA,
    Rgb,
    Rgba,
}

pub struct Pixels<'a> {
    pub data: &'a [u8],
    pub width: usize,
    pub height: usize,
    pub layout: Layout,
}

pub fn write(path: &Path, format: Format, quality: u8, px: &Pixels, icc: Option<&[u8]>, exif: Option<&[u8]>) -> Result<()> {
    match format {
        Format::Jpeg => write_jpeg(path, quality, px, icc, exif),
        Format::Png | Format::Webp => write_lossless(path, format, px, icc, exif),
    }
}

fn write_jpeg(path: &Path, quality: u8, px: &Pixels, icc: Option<&[u8]>, exif: Option<&[u8]>) -> Result<()> {
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

    let (Ok(w), Ok(h)) = (u16::try_from(px.width), u16::try_from(px.height)) else {
        bail!("{}x{} is too large for JPEG (max 65535 per side)", px.width, px.height);
    };
    let mut encoder = Encoder::new_file(path, quality.clamp(1, 100)).with_context(|| format!("cannot create {}", path.display()))?;
    // iPhone HEIC stores colour at half resolution (4:2:0) already, so matching that loses
    // nothing visible and keeps files ~25% smaller than full-resolution chroma.
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    encoder.set_progressive(true);
    encoder.set_optimized_huffman_tables(true);
    if let Some(icc) = icc {
        encoder.add_icc_profile(icc).map_err(|e| anyhow!("ICC profile: {e}"))?;
    }
    if let Some(exif) = exif {
        // Only fails when the block exceeds a JPEG segment (64 KB); the photo is still worth having.
        let _ = encoder.add_exif_metadata(exif);
    }
    // JPEG has no alpha channel.
    let stripped;
    let (data, color) = match px.layout {
        Layout::Luma => (px.data, ColorType::Luma),
        Layout::Rgb => (px.data, ColorType::Rgb),
        Layout::Rgba => (px.data, ColorType::Rgba),
        Layout::LumaA => {
            stripped = px.data.chunks_exact(2).map(|p| p[0]).collect::<Vec<u8>>();
            (&stripped[..], ColorType::Luma)
        }
    };
    encoder.encode(data, w, h, color).map_err(|e| anyhow!("JPEG encoding failed: {e}"))
}

fn write_lossless(path: &Path, format: Format, px: &Pixels, icc: Option<&[u8]>, exif: Option<&[u8]>) -> Result<()> {
    let out = BufWriter::new(File::create(path).with_context(|| format!("cannot create {}", path.display()))?);
    let color = match px.layout {
        Layout::Luma => ExtendedColorType::L8,
        Layout::LumaA => ExtendedColorType::La8,
        Layout::Rgb => ExtendedColorType::Rgb8,
        Layout::Rgba => ExtendedColorType::Rgba8,
    };
    let (w, h) = (u32::try_from(px.width)?, u32::try_from(px.height)?);
    fn finish<E: ImageEncoder>(mut encoder: E, px: &Pixels, w: u32, h: u32, color: ExtendedColorType, icc: Option<&[u8]>, exif: Option<&[u8]>) -> Result<()> {
        if let Some(icc) = icc {
            let _ = encoder.set_icc_profile(icc.to_vec());
        }
        if let Some(exif) = exif {
            let _ = encoder.set_exif_metadata(exif.to_vec());
        }
        encoder.write_image(px.data, w, h, color).map_err(|e| anyhow!("encoding failed: {e}"))
    }
    match format {
        Format::Png => finish(PngEncoder::new_with_quality(out, CompressionType::Default, FilterType::Adaptive), px, w, h, color, icc, exif),
        Format::Webp => finish(WebPEncoder::new_lossless(out), px, w, h, color, icc, exif),
        Format::Jpeg => unreachable!("handled by write_jpeg"),
    }
}
