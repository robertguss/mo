use std::collections::HashMap;
use std::sync::Arc;

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent, Weight,
    fontdb,
};
use tiny_skia::{
    BlendMode, Color, ColorU8, FillRule, FilterQuality, GradientStop as SkiaStop, LineCap,
    LineJoin, LinearGradient, Mask, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Point,
    SpreadMode, Stroke, Transform,
};

use crate::protocol::{DrawCmd, GuiError, MAX_WINDOW_DIM};

const BEZIER_KAPPA: f32 = 0.552_284_8;
const TEXT_LINE_HEIGHT_FACTOR: f32 = 1.25;

/// Shared software renderer backed by `tiny-skia` and `cosmic-text`.
pub struct Renderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    size_cache: HashMap<TextMeasureKey, (f32, f32)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TextMeasureKey {
    text: String,
    font_size_milli: i32,
    bold: bool,
    italic: bool,
    monospace: bool,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

impl Renderer {
    /// Creates a renderer with the OS/system font database and an empty glyph cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
            size_cache: HashMap::new(),
        }
    }

    /// Creates a renderer using explicit font bytes (useful for deterministic headless tests).
    #[must_use]
    pub fn new_with_font_bytes(fonts: impl IntoIterator<Item = Vec<u8>>) -> Self {
        let mut db = cosmic_text::fontdb::Database::new();
        for bytes in fonts {
            db.load_font_data(bytes);
        }
        Self {
            font_system: FontSystem::new_with_locale_and_db("en-US".to_string(), db),
            swash_cache: SwashCache::new(),
            size_cache: HashMap::new(),
        }
    }

    /// Shapes `text` with `cosmic-text` and returns logical `(width, height)`.
    pub fn measure_text(
        &mut self,
        text: &str,
        font_size: f32,
        bold: bool,
        italic: bool,
        monospace: bool,
    ) -> (f32, f32) {
        let fs = if font_size > 0.0 && font_size.is_finite() {
            font_size
        } else {
            16.0
        };
        if text.is_empty() {
            return (0.0, fs * TEXT_LINE_HEIGHT_FACTOR);
        }
        let key = TextMeasureKey {
            text: text.to_owned(),
            font_size_milli: (fs * 1000.0).round() as i32,
            bold,
            italic,
            monospace,
        };
        if let Some(&cached) = self.size_cache.get(&key) {
            return cached;
        }
        let line_height = (fs * TEXT_LINE_HEIGHT_FACTOR).max(1.0);
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(fs, line_height));
        let mut attrs = Attrs::new()
            .family(if monospace {
                Family::Monospace
            } else {
                Family::SansSerif
            })
            .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
            .style(if italic { Style::Italic } else { Style::Normal });
        if monospace {
            attrs = attrs.family(Family::Monospace);
        }
        buffer.set_size(None, None);
        let mut borrowed = buffer.borrow_with(&mut self.font_system);
        borrowed.set_text(text, &attrs, Shaping::Advanced, None);
        borrowed.shape_until_scroll(false);

        let mut max_w = 0.0_f32;
        let mut total_h = 0.0_f32;
        for run in borrowed.layout_runs() {
            max_w = max_w.max(run.line_w);
            total_h = total_h.max(run.line_top + run.line_height);
        }
        if total_h <= 0.0 {
            total_h = line_height;
        }
        let result = (max_w, total_h);
        if self.size_cache.len() >= 4096 {
            self.size_cache.clear();
        }
        self.size_cache.insert(key, result);
        result
    }

    /// Renders `cmds` into a new `tiny_skia::Pixmap` at `width * scale` by `height * scale`.
    pub fn render_frame(
        &mut self,
        width: u32,
        height: u32,
        scale: f32,
        cmds: &[DrawCmd],
    ) -> Result<Pixmap, GuiError> {
        let safe_scale = if scale.is_finite() && scale > 0.0 {
            scale.min(4.0)
        } else {
            1.0
        };
        let phys_w = ((width as f32) * safe_scale)
            .round()
            .clamp(1.0, MAX_WINDOW_DIM as f32) as u32;
        let phys_h = ((height as f32) * safe_scale)
            .round()
            .clamp(1.0, MAX_WINDOW_DIM as f32) as u32;
        let mut pixmap = Pixmap::new(phys_w, phys_h).ok_or_else(|| {
            GuiError::RenderFailed(format!("failed to allocate {phys_w}x{phys_h} pixmap"))
        })?;

        let ts = Transform::from_scale(safe_scale, safe_scale);
        let mut clip_stack: Vec<Mask> = Vec::new();
        let mut opacity_stack: Vec<f32> = Vec::new();

        for cmd in cmds {
            let opacity = current_opacity(&opacity_stack);
            let mask = clip_stack.last();
            match cmd {
                DrawCmd::Clear { color } => {
                    pixmap.fill(rgba_with_opacity(*color, opacity));
                }
                DrawCmd::FillRect {
                    x,
                    y,
                    w,
                    h,
                    color,
                    radius,
                } => {
                    if *w > 0.0
                        && *h > 0.0
                        && let Some(path) = rounded_rect_path(*x, *y, *w, *h, *radius)
                    {
                        let mut paint = Paint::default();
                        paint.set_color(rgba_with_opacity(*color, opacity));
                        paint.anti_alias = true;
                        pixmap.fill_path(&path, &paint, FillRule::Winding, ts, mask);
                    }
                }
                DrawCmd::StrokeRect {
                    x,
                    y,
                    w,
                    h,
                    color,
                    line_width,
                    radius,
                } => {
                    if *w > 0.0
                        && *h > 0.0
                        && *line_width > 0.0
                        && let Some(path) = rounded_rect_path(*x, *y, *w, *h, *radius)
                    {
                        let mut paint = Paint::default();
                        paint.set_color(rgba_with_opacity(*color, opacity));
                        paint.anti_alias = true;
                        let stroke = Stroke {
                            width: *line_width,
                            line_cap: LineCap::Square,
                            line_join: LineJoin::Miter,
                            ..Stroke::default()
                        };
                        pixmap.stroke_path(&path, &paint, &stroke, ts, mask);
                    }
                }
                DrawCmd::FillLinearGradient {
                    x,
                    y,
                    w,
                    h,
                    radius,
                    angle_deg,
                    stops,
                } => {
                    if *w > 0.0
                        && *h > 0.0
                        && !stops.is_empty()
                        && let Some(path) = rounded_rect_path(*x, *y, *w, *h, *radius)
                    {
                        let (start, end) = gradient_points(*x, *y, *w, *h, *angle_deg);
                        let skia_stops: Vec<SkiaStop> = stops
                            .iter()
                            .map(|s| SkiaStop::new(s.pos, rgba_with_opacity(s.color, opacity)))
                            .collect();
                        if let Some(shader) = LinearGradient::new(
                            start,
                            end,
                            skia_stops,
                            SpreadMode::Pad,
                            Transform::identity(),
                        ) {
                            let paint = Paint {
                                shader,
                                anti_alias: true,
                                ..Paint::default()
                            };
                            pixmap.fill_path(&path, &paint, FillRule::Winding, ts, mask);
                        }
                    }
                }
                DrawCmd::DrawText {
                    x,
                    y,
                    text,
                    color,
                    font_size,
                    bold,
                    italic,
                    monospace,
                    underline,
                } => {
                    self.draw_text(
                        &mut pixmap,
                        safe_scale,
                        mask,
                        opacity,
                        *x,
                        *y,
                        text,
                        *color,
                        *font_size,
                        *bold,
                        *italic,
                        *monospace,
                        *underline,
                    );
                }
                DrawCmd::DrawTextFont {
                    x,
                    y,
                    text,
                    font_family,
                    color,
                    font_size,
                    bold,
                    italic,
                    monospace,
                    underline,
                } => {
                    self.draw_text_with_family(
                        &mut pixmap,
                        safe_scale,
                        mask,
                        opacity,
                        *x,
                        *y,
                        text,
                        Some(font_family.as_str()),
                        *color,
                        *font_size,
                        *bold,
                        *italic,
                        *monospace,
                        *underline,
                    );
                }
                DrawCmd::DrawLine {
                    x1,
                    y1,
                    x2,
                    y2,
                    color,
                    line_width,
                } => {
                    if *line_width > 0.0 {
                        let mut pb = PathBuilder::new();
                        pb.move_to(*x1, *y1);
                        pb.line_to(*x2, *y2);
                        if let Some(path) = pb.finish() {
                            let mut paint = Paint::default();
                            paint.set_color(rgba_with_opacity(*color, opacity));
                            paint.anti_alias = true;
                            let stroke = Stroke {
                                width: *line_width,
                                line_cap: LineCap::Round,
                                ..Stroke::default()
                            };
                            pixmap.stroke_path(&path, &paint, &stroke, ts, mask);
                        }
                    }
                }
                DrawCmd::PushClip { x, y, w, h, radius } => {
                    let Some(mut next_mask) = Mask::new(phys_w, phys_h) else {
                        continue;
                    };
                    if *w > 0.0
                        && *h > 0.0
                        && let Some(path) = rounded_rect_path(*x, *y, *w, *h, *radius)
                    {
                        next_mask.fill_path(&path, FillRule::Winding, true, ts);
                    }
                    if let Some(prev) = clip_stack.last() {
                        intersect_mask(&mut next_mask, prev);
                    }
                    clip_stack.push(next_mask);
                }
                DrawCmd::PopClip => {
                    let _ = clip_stack.pop();
                }
                DrawCmd::PushOpacity { alpha } => {
                    opacity_stack.push(alpha.clamp(0.0, 1.0));
                }
                DrawCmd::PopOpacity => {
                    let _ = opacity_stack.pop();
                }
                DrawCmd::BoxShadow {
                    x,
                    y,
                    w,
                    h,
                    radius,
                    dx,
                    dy,
                    blur,
                    color,
                } => {
                    draw_box_shadow(
                        &mut pixmap,
                        ts,
                        mask,
                        opacity,
                        *x,
                        *y,
                        *w,
                        *h,
                        *radius,
                        *dx,
                        *dy,
                        *blur,
                        *color,
                    );
                }
                DrawCmd::FillCircle { cx, cy, r, color } => {
                    if *r > 0.0
                        && let Some(path) = PathBuilder::from_circle(*cx, *cy, *r)
                    {
                        let mut paint = Paint::default();
                        paint.set_color(rgba_with_opacity(*color, opacity));
                        paint.anti_alias = true;
                        pixmap.fill_path(&path, &paint, FillRule::Winding, ts, mask);
                    }
                }
                DrawCmd::StrokeCircle {
                    cx,
                    cy,
                    r,
                    color,
                    line_width,
                } => {
                    if *r > 0.0
                        && *line_width > 0.0
                        && let Some(path) = PathBuilder::from_circle(*cx, *cy, *r)
                    {
                        let mut paint = Paint::default();
                        paint.set_color(rgba_with_opacity(*color, opacity));
                        paint.anti_alias = true;
                        let stroke = Stroke {
                            width: *line_width,
                            ..Stroke::default()
                        };
                        pixmap.stroke_path(&path, &paint, &stroke, ts, mask);
                    }
                }
                DrawCmd::DrawPolyline {
                    points,
                    fill_color,
                    stroke_color,
                    line_width,
                    closed,
                } => {
                    if let Some((&first, rest)) = points.split_first() {
                        let mut pb = PathBuilder::new();
                        pb.move_to(first.0, first.1);
                        for &(px, py) in rest {
                            pb.line_to(px, py);
                        }
                        if *closed {
                            pb.close();
                        }
                        if let Some(path) = pb.finish() {
                            if let Some(fc) = fill_color {
                                let mut paint = Paint::default();
                                paint.set_color(rgba_with_opacity(*fc, opacity));
                                paint.anti_alias = true;
                                pixmap.fill_path(&path, &paint, FillRule::Winding, ts, mask);
                            }
                            if let Some(sc) = stroke_color
                                && *line_width > 0.0
                            {
                                let mut paint = Paint::default();
                                paint.set_color(rgba_with_opacity(*sc, opacity));
                                paint.anti_alias = true;
                                let stroke = Stroke {
                                    width: *line_width,
                                    line_cap: LineCap::Round,
                                    line_join: LineJoin::Round,
                                    ..Stroke::default()
                                };
                                pixmap.stroke_path(&path, &paint, &stroke, ts, mask);
                            }
                        }
                    }
                }
                DrawCmd::DrawImage {
                    x,
                    y,
                    w,
                    h,
                    img_w,
                    img_h,
                    rgba,
                } => {
                    draw_rgba_image(
                        &mut pixmap,
                        ts,
                        mask,
                        opacity,
                        *x,
                        *y,
                        *w,
                        *h,
                        *img_w,
                        *img_h,
                        rgba,
                    );
                }
            }
        }
        Ok(pixmap)
    }

    /// Encodes a rendered `Pixmap` as a PNG byte buffer.
    pub fn encode_png(pixmap: &Pixmap) -> Result<Vec<u8>, GuiError> {
        pixmap
            .encode_png()
            .map_err(|e| GuiError::RenderFailed(format!("PNG encode failed: {e}")))
    }

    /// Validates and loads raw TTF/OTF/TTC font bytes into the window's font database.
    pub fn load_font_bytes(&mut self, data: Vec<u8>) -> Result<usize, GuiError> {
        if data.is_empty() {
            return Err(GuiError::RenderFailed("empty font data".to_string()));
        }
        let shared: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(data);
        let mut probe = fontdb::Database::new();
        let probe_ids = probe.load_font_source(fontdb::Source::Binary(Arc::clone(&shared)));
        if probe_ids.is_empty() {
            return Err(GuiError::RenderFailed(
                "invalid or unsupported font data".to_string(),
            ));
        }
        let loaded_ids = self
            .font_system
            .db_mut()
            .load_font_source(fontdb::Source::Binary(shared));
        self.size_cache.clear();
        Ok(loaded_ids.len())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "text rendering draws directly from decoded DrawText command fields"
    )]
    fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        scale: f32,
        mask: Option<&Mask>,
        opacity: f32,
        x: f32,
        y: f32,
        text: &str,
        color: u32,
        font_size: f32,
        bold: bool,
        italic: bool,
        monospace: bool,
        underline: bool,
    ) {
        self.draw_text_with_family(
            pixmap, scale, mask, opacity, x, y, text, None, color, font_size, bold, italic,
            monospace, underline,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "text rendering draws directly from decoded DrawText/DrawTextFont command fields"
    )]
    fn draw_text_with_family(
        &mut self,
        pixmap: &mut Pixmap,
        scale: f32,
        mask: Option<&Mask>,
        opacity: f32,
        x: f32,
        y: f32,
        text: &str,
        font_family: Option<&str>,
        color: u32,
        font_size: f32,
        bold: bool,
        italic: bool,
        monospace: bool,
        underline: bool,
    ) {
        if text.is_empty() || opacity <= 0.0 {
            return;
        }
        let fs = if font_size > 0.0 && font_size.is_finite() {
            font_size
        } else {
            16.0
        };
        let phys_fs = (fs * scale).max(1.0);
        let line_height = (phys_fs * TEXT_LINE_HEIGHT_FACTOR).max(1.0);
        let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(phys_fs, line_height));
        let family = match font_family.map(str::trim).filter(|f| !f.is_empty()) {
            Some(name) => Family::Name(name),
            None => {
                if monospace {
                    Family::Monospace
                } else {
                    Family::SansSerif
                }
            }
        };
        let attrs = Attrs::new()
            .family(family)
            .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
            .style(if italic { Style::Italic } else { Style::Normal });
        buffer.set_size(None, None);
        {
            let mut borrowed = buffer.borrow_with(&mut self.font_system);
            borrowed.set_text(text, &attrs, Shaping::Advanced, None);
            borrowed.shape_until_scroll(false);
        }

        let [cr, cg, cb, ca] = split_rgba_with_opacity(color, opacity);
        if ca == 0 {
            return;
        }
        let origin_x = x * scale;
        let origin_y = y * scale;
        let mut underline_spans: Vec<(f32, f32, f32)> = Vec::new();

        for run in buffer.layout_runs() {
            if underline && run.line_w > 0.0 {
                let uy = (origin_y + run.line_y + (phys_fs * 0.14).max(1.5)) / scale;
                underline_spans.push((x, uy, run.line_w / scale));
            }
            for glyph in run.glyphs {
                let physical = glyph.physical((origin_x, origin_y + run.line_y), 1.0);
                let Some(image) = self
                    .swash_cache
                    .get_image_uncached(&mut self.font_system, physical.cache_key)
                else {
                    continue;
                };
                let gx = physical.x + image.placement.left;
                let gy = physical.y - image.placement.top;
                let gw = image.placement.width as i32;
                let gh = image.placement.height as i32;
                if gw <= 0 || gh <= 0 {
                    continue;
                }
                match image.content {
                    SwashContent::Mask => {
                        blend_glyph_mask(
                            pixmap,
                            mask,
                            gx,
                            gy,
                            image.placement.width as usize,
                            image.placement.height as usize,
                            &image.data,
                            cr,
                            cg,
                            cb,
                            ca,
                        );
                    }
                    SwashContent::Color => {
                        blend_glyph_rgba(
                            pixmap,
                            mask,
                            gx,
                            gy,
                            image.placement.width as usize,
                            image.placement.height as usize,
                            &image.data,
                            ca,
                        );
                    }
                    SwashContent::SubpixelMask => {
                        // Fall back cleanly if a backend emits 3-channel coverage.
                        let mut avg = Vec::with_capacity(image.data.len() / 3);
                        for chunk in image.data.as_chunks::<3>().0 {
                            let m =
                                (u16::from(chunk[0]) + u16::from(chunk[1]) + u16::from(chunk[2]))
                                    / 3;
                            avg.push(m as u8);
                        }
                        blend_glyph_mask(
                            pixmap,
                            mask,
                            gx,
                            gy,
                            image.placement.width as usize,
                            image.placement.height as usize,
                            &avg,
                            cr,
                            cg,
                            cb,
                            ca,
                        );
                    }
                }
            }
        }

        if !underline_spans.is_empty() {
            let ts = Transform::from_scale(scale, scale);
            let mut paint = Paint::default();
            paint.set_color(rgba_with_opacity(color, opacity));
            paint.anti_alias = true;
            let stroke = Stroke {
                width: (fs / 14.0).max(1.0),
                ..Stroke::default()
            };
            for (ux, uy, uw) in underline_spans {
                let mut pb = PathBuilder::new();
                pb.move_to(ux, uy);
                pb.line_to(ux + uw, uy);
                if let Some(path) = pb.finish() {
                    pixmap.stroke_path(&path, &paint, &stroke, ts, mask);
                }
            }
        }
    }
}

fn current_opacity(stack: &[f32]) -> f32 {
    stack.iter().copied().fold(1.0_f32, |acc, v| acc * v)
}

fn split_rgba_with_opacity(rgba: u32, opacity: f32) -> [u8; 4] {
    let r = ((rgba >> 24) & 0xff) as u8;
    let g = ((rgba >> 16) & 0xff) as u8;
    let b = ((rgba >> 8) & 0xff) as u8;
    let a = ((rgba & 0xff) as f32 * opacity).round().clamp(0.0, 255.0) as u8;
    [r, g, b, a]
}

fn rgba_with_opacity(rgba: u32, opacity: f32) -> Color {
    let [r, g, b, a] = split_rgba_with_opacity(rgba, opacity);
    Color::from_rgba8(r, g, b, a)
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    let r = radius.max(0.0).min(w * 0.5).min(h * 0.5);
    if r <= 0.01 {
        let rect = tiny_skia::Rect::from_xywh(x, y, w, h)?;
        return Some(PathBuilder::from_rect(rect));
    }
    let k = r * BEZIER_KAPPA;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn gradient_points(x: f32, y: f32, w: f32, h: f32, angle_deg: f32) -> (Point, Point) {
    // Match CSS linear-gradient angle convention: 0deg = to top, 90deg = to right, 180deg = to bottom.
    let rad = angle_deg.to_radians();
    let dx = rad.sin();
    let dy = -rad.cos();
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let half_len = ((dx.abs() * w) + (dy.abs() * h)) * 0.5;
    let len = half_len.max(0.5);
    (
        Point::from_xy(cx - dx * len, cy - dy * len),
        Point::from_xy(cx + dx * len, cy + dy * len),
    )
}

fn intersect_mask(dst: &mut Mask, other: &Mask) {
    for (d, &s) in dst.data_mut().iter_mut().zip(other.data().iter()) {
        *d = ((u16::from(*d) * u16::from(s) + 127) / 255) as u8;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shadow rendering reads the decoded BoxShadow geometry directly"
)]
fn draw_box_shadow(
    pixmap: &mut Pixmap,
    ts: Transform,
    mask: Option<&Mask>,
    opacity: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    dx: f32,
    dy: f32,
    blur: f32,
    color: u32,
) {
    if w <= 0.0 || h <= 0.0 || opacity <= 0.0 {
        return;
    }
    let spread_steps = if blur <= 1.0 { 1 } else { 4 };
    let blur_safe = blur.max(0.0);
    for step in (0..spread_steps).rev() {
        let t = (step as f32 + 1.0) / (spread_steps as f32);
        let expand = blur_safe * 0.5 * t;
        let step_alpha = opacity * (1.0 - t * 0.72) / (spread_steps as f32 * 0.65);
        if let Some(path) = rounded_rect_path(
            x + dx - expand,
            y + dy - expand,
            w + expand * 2.0,
            h + expand * 2.0,
            radius + expand * 0.5,
        ) {
            let mut paint = Paint::default();
            paint.set_color(rgba_with_opacity(color, step_alpha.clamp(0.0, 1.0)));
            paint.anti_alias = true;
            pixmap.fill_path(&path, &paint, FillRule::Winding, ts, mask);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "image blit receives decoded geometry and pixel buffer"
)]
fn draw_rgba_image(
    pixmap: &mut Pixmap,
    ts: Transform,
    mask: Option<&Mask>,
    opacity: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    img_w: u32,
    img_h: u32,
    rgba: &[u8],
) {
    if w <= 0.0 || h <= 0.0 || opacity <= 0.0 || img_w == 0 || img_h == 0 {
        return;
    }
    let Some(size) = tiny_skia::IntSize::from_wh(img_w, img_h) else {
        return;
    };
    let mut premul = Vec::with_capacity(rgba.len());
    for px in rgba.as_chunks::<4>().0 {
        let cu8 = ColorU8::from_rgba(px[0], px[1], px[2], px[3]).premultiply();
        premul.push(cu8.red());
        premul.push(cu8.green());
        premul.push(cu8.blue());
        premul.push(cu8.alpha());
    }
    let Some(src) = Pixmap::from_vec(premul, size) else {
        return;
    };
    let sx = w / (img_w as f32);
    let sy = h / (img_h as f32);
    let img_ts = Transform::from_scale(sx, sy)
        .post_translate(x, y)
        .post_concat(ts);
    let paint = PixmapPaint {
        opacity: opacity.clamp(0.0, 1.0),
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Bilinear,
    };
    pixmap.draw_pixmap(0, 0, src.as_ref(), &paint, img_ts, mask);
}

#[expect(
    clippy::too_many_arguments,
    reason = "glyph blitter operates directly over destination pixmap and optional clip mask"
)]
fn blend_glyph_mask(
    pixmap: &mut Pixmap,
    mask: Option<&Mask>,
    gx: i32,
    gy: i32,
    gw: usize,
    gh: usize,
    glyph_alpha: &[u8],
    cr: u8,
    cg: u8,
    cb: u8,
    ca: u8,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let mask_bytes = mask.map(Mask::data);
    let dst_pixels = pixmap.pixels_mut();
    for row in 0..gh {
        let dy = gy + row as i32;
        if dy < 0 || dy >= ph {
            continue;
        }
        for col in 0..gw {
            let dx = gx + col as i32;
            if dx < 0 || dx >= pw {
                continue;
            }
            let cov = glyph_alpha[row * gw + col];
            if cov == 0 {
                continue;
            }
            let idx = (dy as usize) * (pw as usize) + (dx as usize);
            let clip_cov = mask_bytes.map_or(255, |m| m[idx]);
            if clip_cov == 0 {
                continue;
            }
            let eff_a =
                ((u32::from(ca) * u32::from(cov) * u32::from(clip_cov) + 32_512) / 65_025) as u8;
            if eff_a == 0 {
                continue;
            }
            dst_pixels[idx] = src_over_premul(dst_pixels[idx], cr, cg, cb, eff_a);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "color glyph blitter operates directly over destination pixmap and optional clip mask"
)]
fn blend_glyph_rgba(
    pixmap: &mut Pixmap,
    mask: Option<&Mask>,
    gx: i32,
    gy: i32,
    gw: usize,
    gh: usize,
    glyph_rgba: &[u8],
    opacity_u8: u8,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let mask_bytes = mask.map(Mask::data);
    let dst_pixels = pixmap.pixels_mut();
    for row in 0..gh {
        let dy = gy + row as i32;
        if dy < 0 || dy >= ph {
            continue;
        }
        for col in 0..gw {
            let dx = gx + col as i32;
            if dx < 0 || dx >= pw {
                continue;
            }
            let off = (row * gw + col) * 4;
            let a = glyph_rgba[off + 3];
            if a == 0 {
                continue;
            }
            let idx = (dy as usize) * (pw as usize) + (dx as usize);
            let clip_cov = mask_bytes.map_or(255, |m| m[idx]);
            let eff_a = ((u32::from(a) * u32::from(opacity_u8) * u32::from(clip_cov) + 32_512)
                / 65_025) as u8;
            if eff_a == 0 {
                continue;
            }
            dst_pixels[idx] = src_over_premul(
                dst_pixels[idx],
                glyph_rgba[off],
                glyph_rgba[off + 1],
                glyph_rgba[off + 2],
                eff_a,
            );
        }
    }
}

fn src_over_premul(
    dst: tiny_skia::PremultipliedColorU8,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) -> tiny_skia::PremultipliedColorU8 {
    let sr = ((u16::from(r) * u16::from(a) + 127) / 255) as u8;
    let sg = ((u16::from(g) * u16::from(a) + 127) / 255) as u8;
    let sb = ((u16::from(b) * u16::from(a) + 127) / 255) as u8;
    let inv = u16::from(255 - a);
    let out_r = sr.saturating_add(((u16::from(dst.red()) * inv + 127) / 255) as u8);
    let out_g = sg.saturating_add(((u16::from(dst.green()) * inv + 127) / 255) as u8);
    let out_b = sb.saturating_add(((u16::from(dst.blue()) * inv + 127) / 255) as u8);
    let out_a = a.saturating_add(((u16::from(dst.alpha()) * inv + 127) / 255) as u8);
    ColorU8::from_rgba(out_r, out_g, out_b, out_a).premultiply()
}
