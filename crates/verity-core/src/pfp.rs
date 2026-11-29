pub use verity_pfp::Fill;

pub fn name_seed(name: &str) -> u64 {
    verity_pfp::name_seed(name.as_bytes())
}

pub fn render_svg(seed: u64, size: u32, hue: Option<f64>, dark: bool) -> Vec<u8> {
    let fill = hue.map(Fill::Hue).unwrap_or(Fill::Auto);
    verity_pfp::render_opts(seed, size, fill, true, dark)
}

pub fn render_opts(seed: u64, size: u32, hue: Option<f64>) -> Result<Vec<u8>, String> {
    if size == 0 {
        return Err("pfp: size 0".into());
    }

    let svg = render_svg(seed, size, hue, false);
    let options = resvg::usvg::Options::default();
    let tree =
        resvg::usvg::Tree::from_data(&svg, &options).map_err(|e| format!("pfp: parse svg: {e}"))?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size)
        .ok_or_else(|| format!("pfp: invalid pixmap size {size}"))?;

    let svg_size = tree.size();
    let scale_x = size as f32 / svg_size.width();
    let scale_y = size as f32 / svg_size.height();
    if !scale_x.is_finite() || !scale_y.is_finite() || scale_x <= 0.0 || scale_y <= 0.0 {
        return Err("pfp: invalid svg dimensions".into());
    }

    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale_x, scale_y),
        &mut pixmap.as_mut(),
    );
    pixmap
        .encode_png()
        .map_err(|e| format!("pfp: encode png: {e}"))
}

pub fn render(seed: u64, size: u32) -> Result<Vec<u8>, String> {
    render_opts(seed, size, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_svg_emits_svg() {
        let svg = render_svg(7, 128, None, false);
        assert!(svg.starts_with(b"<svg"));
    }

    #[test]
    fn render_emits_png() {
        let png = render(7, 128).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn name_seed_is_deterministic() {
        assert_eq!(name_seed("verity"), name_seed("verity"));
        assert_ne!(name_seed("verity"), name_seed("ballsmaker"));
    }
}
