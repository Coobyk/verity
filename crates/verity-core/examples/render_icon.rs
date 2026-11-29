//! Regenerate the verity-gui app icon from the shared BallsMaker avatar
//! for "Verity": `cargo run -p verity-core --example render_icon`.
//!
//! Writes `crates/verity-gui/assets/icon.png` (256×256, dark) and wraps
//! the same PNG in `icon.ico` (PNG-compressed icons are valid since Vista).

use std::path::Path;

fn rasterize(svg: &[u8], size: u32) -> Result<Vec<u8>, String> {
    let options = resvg::usvg::Options::default();
    let tree =
        resvg::usvg::Tree::from_data(svg, &options).map_err(|e| format!("parse svg: {e}"))?;
    let mut pixmap =
        tiny_skia::Pixmap::new(size, size).ok_or_else(|| format!("invalid pixmap size {size}"))?;
    let svg_size = tree.size();
    let scale_x = size as f32 / svg_size.width();
    let scale_y = size as f32 / svg_size.height();
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale_x, scale_y),
        &mut pixmap.as_mut(),
    );
    pixmap.encode_png().map_err(|e| format!("encode png: {e}"))
}

fn png_in_ico(png: &[u8]) -> Vec<u8> {
    let mut ico = Vec::with_capacity(png.len() + 22);
    ico.extend_from_slice(&[0, 0]); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    ico.extend_from_slice(&1u16.to_le_bytes()); // image count
    ico.push(0); // width 0 = 256
    ico.push(0); // height 0 = 256
    ico.push(0); // palette colors
    ico.push(0); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // color planes
    ico.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes()); // offset of the image data
    ico.extend_from_slice(png);
    ico
}

fn main() -> Result<(), String> {
    let out = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../verity-gui/assets")
        .canonicalize()
        .map_err(|e| format!("assets dir: {e}"))?;
    let seed = verity_core::pfp::name_seed("Verity");
    let svg = verity_core::pfp::render_svg(seed, 256, None, true);
    let png = rasterize(&svg, 256)?;
    std::fs::write(out.join("icon.png"), &png).map_err(|e| format!("write png: {e}"))?;
    std::fs::write(out.join("icon.ico"), png_in_ico(&png))
        .map_err(|e| format!("write ico: {e}"))?;
    println!("wrote {}", out.display());
    Ok(())
}
