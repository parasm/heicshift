//! The app icon, drawn in code so there is no binary asset to keep in sync.

use std::path::Path;

/// Straight-alpha RGBA pixels of the icon at `size` x `size`.
pub fn rgba(size: u32) -> Vec<u8> {
    const SAMPLES: u32 = 4;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let mut sum = [0.0f32; 4];
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let u = (x as f32 + (sx as f32 + 0.5) / SAMPLES as f32) / size as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) / SAMPLES as f32) / size as f32;
                    let [r, g, b, a] = sample(u, v);
                    // Average premultiplied so edge pixels do not pick up a dark fringe.
                    sum = [sum[0] + r * a, sum[1] + g * a, sum[2] + b * a, sum[3] + a];
                }
            }
            let n = (SAMPLES * SAMPLES) as f32;
            let a = sum[3] / n;
            for c in &sum[..3] {
                out.push(if a > 0.0 { (c / n / a * 255.0).round() as u8 } else { 0 });
            }
            out.push((a * 255.0).round() as u8);
        }
    }
    out
}

fn in_triangle(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let side = |p: (f32, f32), q: (f32, f32), r: (f32, f32)| (p.0 - r.0) * (q.1 - r.1) - (q.0 - r.0) * (p.1 - r.1);
    let (d1, d2, d3) = (side(p, a, b), side(p, b, c), side(p, c, a));
    !((d1 < 0.0 || d2 < 0.0 || d3 < 0.0) && (d1 > 0.0 || d2 > 0.0 || d3 > 0.0))
}

/// Colour at a point of the unit square: a rounded blue-to-teal tile with a sun and two peaks.
fn sample(u: f32, v: f32) -> [f32; 4] {
    let (margin, radius) = (0.04, 0.2);
    let half = 0.5 - margin;
    let (dx, dy) = ((u - 0.5).abs() - (half - radius), (v - 0.5).abs() - (half - radius));
    let outside = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
    if outside > 0.0 {
        return [0.0; 4];
    }
    let t = ((u + v) / 2.0).clamp(0.0, 1.0);
    let mix = |a: f32, b: f32| a + (b - a) * t;
    let mut colour = [mix(0.23, 0.08), mix(0.51, 0.72), mix(0.96, 0.65)];
    let mut paint = |alpha: f32| {
        for c in &mut colour {
            *c += (1.0 - *c) * alpha;
        }
    };
    if (u - 0.69).hypot(v - 0.31) < 0.095 {
        paint(0.95);
    }
    if in_triangle((u, v), (0.52, 0.78), (0.70, 0.52), (0.88, 0.78)) {
        paint(0.6);
    }
    if in_triangle((u, v), (0.12, 0.78), (0.40, 0.36), (0.68, 0.78)) {
        paint(0.95);
    }
    [colour[0], colour[1], colour[2], 1.0]
}

/// Write a Windows .ico holding the icon at the sizes Explorer and the taskbar ask for.
pub fn write_ico(path: &Path) -> anyhow::Result<()> {
    use image::ImageEncoder;
    let sizes = [256u32, 64, 48, 32, 16];
    let mut images = Vec::new();
    for size in sizes {
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png).write_image(&rgba(size), size, size, image::ExtendedColorType::Rgba8)?;
        images.push(png);
    }
    let mut ico = vec![0, 0, 1, 0, sizes.len() as u8, 0];
    let mut offset = 6 + 16 * sizes.len();
    for (size, png) in sizes.iter().zip(&images) {
        let side = if *size >= 256 { 0 } else { *size as u8 }; // 0 means 256
        ico.extend_from_slice(&[side, side, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += png.len();
    }
    for png in &images {
        ico.extend_from_slice(png);
    }
    std::fs::write(path, ico)?;
    Ok(())
}
