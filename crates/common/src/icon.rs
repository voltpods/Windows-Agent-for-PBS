//! Procedurally drawn app icon, shared by the tray (runtime), the build
//! scripts (embedded .ico resources) and the MSI build (`write-icon`).
//!
//! Dependency-free on purpose: `build.rs` files include it via `#[path]`.

/// Brand colour: Proxmox orange (#E57000).
pub const BRAND_RGB: [u8; 3] = [229, 112, 0];

/// Coverage of (background disc, white glyph) at unit coordinates.
fn shape(x: f32, y: f32) -> (f32, f32) {
    let (cx, cy) = (x - 0.5, y - 0.5);
    let bg = if cx * cx + cy * cy <= 0.47 * 0.47 { 1.0 } else { 0.0 };
    // Upward arrow over a base line: "backup / upload".
    let head = (0.20..=0.50).contains(&y) && (x - 0.5).abs() <= (y - 0.20) * 0.95;
    let stem = y > 0.48 && y <= 0.68 && (x - 0.5).abs() <= 0.075;
    let base = (0.73..=0.81).contains(&y) && (x - 0.5).abs() <= 0.24;
    let fg = if head || stem || base { 1.0 } else { 0.0 };
    (bg, fg)
}

/// Square RGBA image (top-down rows), anti-aliased by 4x4 supersampling.
pub fn render(rgb: [u8; 3], size: u32) -> Vec<u8> {
    const SS: u32 = 4;
    let [r, g, b] = rgb;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut bg, mut fg) = (0.0f32, 0.0f32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) / size as f32;
                    let (b0, f0) = shape(x, y);
                    bg += b0;
                    fg += f0 * b0;
                }
            }
            let n = (SS * SS) as f32;
            let (bg, fg) = (bg / n, fg / n);
            let mix = if bg > 0.0 { fg / bg } else { 0.0 };
            let c = |base: u8| (base as f32 * (1.0 - mix) + 255.0 * mix).round() as u8;
            out.extend_from_slice(&[c(r), c(g), c(b), (bg * 255.0).round() as u8]);
        }
    }
    out
}

/// Encode a multi-resolution `.ico` (32-bit BMP entries).
pub fn ico(rgb: [u8; 3], sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes.iter().map(|&s| bmp_entry(&render(rgb, s), s)).collect();
    let mut out = Vec::new();
    // ICONDIR
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (i, &s) in sizes.iter().enumerate() {
        let dim = if s >= 256 { 0u8 } else { s as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bpp
        out.extend_from_slice(&(images[i].len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += images[i].len() as u32;
    }
    for img in images {
        out.extend_from_slice(&img);
    }
    out
}

fn bmp_entry(rgba: &[u8], size: u32) -> Vec<u8> {
    let mut out = Vec::new();
    // BITMAPINFOHEADER (height doubled: XOR + AND mask)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 24]); // compression .. clr_important
    // Pixels: bottom-up BGRA.
    for y in (0..size).rev() {
        for x in 0..size {
            let i = ((y * size + x) * 4) as usize;
            out.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
        }
    }
    // AND mask: all zero (alpha channel is used), rows padded to 32 bits.
    let row = size.div_ceil(32) * 4;
    out.extend(std::iter::repeat_n(0u8, (row * size) as usize));
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn ico_header() {
        let data = super::ico(super::BRAND_RGB, &[16, 32, 256]);
        assert_eq!(&data[0..6], &[0, 0, 1, 0, 3, 0]);
        assert_eq!(data[6 + 32], 0); // 256 encoded as 0
        let first_off = u32::from_le_bytes(data[18..22].try_into().unwrap());
        assert_eq!(first_off, 6 + 16 * 3);
    }
}
