use crate::{
    blur,
    clip_path::{self, ClipBox},
    filter::apply_filter,
    fonts::FontAxes,
    gradient,
    layout::APPROX_LINE_HEIGHT_RATIO,
    text, AssetCache, Border, BorderWidths, DecorationLine, DecorationStyle, Effect, Fill,
    FontFace, FontStore, ImageMask, PaintContent, Scene, SceneNode, TextDecoration, TextMeasurer,
    TextSegment, Transform2D,
};
use fontdue::{Font, FontSettings};
use serde::{Deserialize, Serialize};
use std::{cell::Cell, fs, path::Path};
use thiserror::Error;
use tiny_skia::{
    BlendMode, Color, FillRule, LineCap, Paint, PathBuilder, Pixmap, PixmapPaint, PixmapRef, Rect,
    Stroke, StrokeDash, Transform,
};
use ttf_parser::OutlineBuilder;

#[derive(Debug, Error)]
pub enum PaintError {
    #[error("scene root has invalid bitmap size {width}x{height}")]
    InvalidSize { width: f32, height: f32 },

    #[error("failed to allocate bitmap {width}x{height}")]
    Allocation { width: u32, height: u32 },

    #[error("failed to write PNG: {0}")]
    Png(String),

    #[error("asset error: {0}")]
    Asset(String),

    #[error("failed to render SVG: {0}")]
    Svg(String),

    #[error("no element has {attribute}=\"{value}\"")]
    NoSuchElement { attribute: String, value: String },

    #[error("a {width}×{height} image is too large to paint")]
    TooLarge { width: u32, height: u32 },
}

pub fn paint_scene_to_png(scene: &Scene, path: impl AsRef<Path>) -> Result<(), PaintError> {
    paint_scene(scene, path, None, None)
}

pub fn paint_scene_to_png_with_assets(
    scene: &Scene,
    path: impl AsRef<Path>,
    cache: &AssetCache,
) -> Result<(), PaintError> {
    paint_scene(scene, path, Some(cache), None)
}

pub fn paint_scene_to_png_with_assets_and_fonts(
    scene: &Scene,
    path: impl AsRef<Path>,
    cache: &AssetCache,
    fonts: &FontStore,
) -> Result<(), PaintError> {
    paint_scene(scene, path, Some(cache), Some(fonts))
}

pub fn paint_scene_to_png_bytes(
    scene: &Scene,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) -> Result<Vec<u8>, PaintError> {
    paint_scene_to_pixmap(scene, asset_cache, fonts)?
        .encode_png()
        .map_err(|err| PaintError::Png(err.to_string()))
}

/// The painted scene as straight (not premultiplied) RGBA, row by row — the
/// layout of a browser's `ImageData`, so a host can put it on a canvas without
/// encoding a PNG only to decode it again.
pub fn paint_scene_to_rgba(
    scene: &Scene,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) -> Result<(u32, u32, Vec<u8>), PaintError> {
    Ok(straight_rgba(paint_scene_to_pixmap(
        scene,
        asset_cache,
        fonts,
    )?))
}

/// A whole-pixel rectangle of a painted page, in the pixels the scene paints
/// at: a scene scaled by 2 is twice as many of them each way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl PixelRect {
    /// The whole pixels at `scale` that cover `area`, given in document
    /// pixels: its edges snapped outward, so nothing of the area is cut.
    pub fn covering(area: crate::LayoutRect, scale: f32) -> Self {
        let left = (area.x * scale).floor();
        let top = (area.y * scale).floor();
        let right = ((area.x + area.width.max(0.0)) * scale).ceil();
        let bottom = ((area.y + area.height.max(0.0)) * scale).ceil();
        Self {
            x: left as i32,
            y: top as i32,
            width: (right - left).max(0.0) as u32,
            height: (bottom - top).max(0.0) as u32,
        }
    }
}

/// The size, in pixels, a full paint of `scene` has: the page's box rounded
/// up. A region anywhere inside it paints the same pixels a full paint would.
pub fn scene_pixel_size(scene: &Scene) -> (u32, u32) {
    (
        scene.root.bounds.width.ceil().max(0.0) as u32,
        scene.root.bounds.height.ceil().max(0.0) as u32,
    )
}

/// One rectangle of the page, painted on its own: the same pixels as that
/// rectangle of [`paint_scene_to_rgba`], at a fraction of the cost when the
/// rectangle is small — which is what a zoomed-in view, a screenshot of one
/// area, or a repaint after an edit needs.
///
/// Parts of the rectangle outside the page are transparent.
pub fn paint_scene_region_to_rgba(
    scene: &Scene,
    region: PixelRect,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) -> Result<(u32, u32, Vec<u8>), PaintError> {
    Ok(straight_rgba(paint_scene_region_to_pixmap(
        scene,
        region,
        asset_cache,
        fonts,
    )?))
}

/// [`paint_scene_region_to_rgba`], encoded as a PNG.
pub fn paint_scene_region_to_png_bytes(
    scene: &Scene,
    region: PixelRect,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) -> Result<Vec<u8>, PaintError> {
    paint_scene_region_to_pixmap(scene, region, asset_cache, fonts)?
        .encode_png()
        .map_err(|err| PaintError::Png(err.to_string()))
}

fn paint_scene_region_to_pixmap(
    scene: &Scene,
    region: PixelRect,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) -> Result<Pixmap, PaintError> {
    let (page_width, page_height) = scene_pixel_size(scene);
    if page_width == 0 || page_height == 0 {
        return Err(PaintError::InvalidSize {
            width: scene.root.bounds.width,
            height: scene.root.bounds.height,
        });
    }
    let mut out = Pixmap::new(region.width, region.height).ok_or(PaintError::Allocation {
        width: region.width,
        height: region.height,
    })?;

    // A backdrop blur reads what is already painted around it, so the pixels
    // it reads have to be painted too: the region grows by as far as backdrop
    // blurs can reach, and is cut back afterwards. Everything else that looks
    // past the region's edge — a shadow, a layer's blur, a rotated layer —
    // measures itself against the page instead, and needs no margin.
    let margin = i64::from(REGION_EDGE_MARGIN + backdrop_margin(&scene.root));
    let left = (i64::from(region.x) - margin).max(0);
    let top = (i64::from(region.y) - margin).max(0);
    let right = (i64::from(region.x) + i64::from(region.width) + margin).min(i64::from(page_width));
    let bottom =
        (i64::from(region.y) + i64::from(region.height) + margin).min(i64::from(page_height));
    if right <= left || bottom <= top {
        return Ok(out);
    }
    let (width, height) = ((right - left) as u32, (bottom - top) as u32);
    let mut painted = Pixmap::new(width, height).ok_or(PaintError::Allocation { width, height })?;

    let mut root = scene.root.clone();
    translate_subtree(&mut root, -(left as f32), -(top as f32));
    let page = Extent {
        left: -(left as f32),
        top: -(top as f32),
        right: page_width as f32 - left as f32,
        bottom: page_height as f32 - top as f32,
    };
    with_page(page, || {
        paint_node(&mut painted, &root, default_font(), asset_cache, fonts)
    });

    out.draw_pixmap(
        (left - i64::from(region.x)) as i32,
        (top - i64::from(region.y)) as i32,
        painted.as_ref(),
        &PixmapPaint {
            blend_mode: BlendMode::Source,
            ..PixmapPaint::default()
        },
        Transform::identity(),
        None,
    );
    Ok(out)
}

/// Pixels painted past a region's edge and then cut away.
///
/// The rasteriser clips a shape that crosses the canvas's edge, and a clipped
/// shape's anti-aliased edge pixels come out a little different from the same
/// shape drawn whole. On a full page those pixels are the page's edge; in a
/// region they would be seams, so the region is painted a little wider.
const REGION_EDGE_MARGIN: u32 = 4;

/// How far outside a region the pixels a backdrop blur reads can lie: each
/// blur reads twice its reach, and one backdrop can sit on another.
pub(crate) fn backdrop_margin(node: &SceneNode) -> u32 {
    let own = node
        .effects
        .iter()
        .filter(|effect| matches!(effect.kind.as_str(), "background-blur" | "glass"))
        .map(|effect| 2 * blur::reach(effect.radius) + 1)
        .sum::<u32>();
    own + node.children.iter().map(backdrop_margin).sum::<u32>()
}

/// Straight (not premultiplied) RGBA from a pixmap.
fn straight_rgba(pixmap: Pixmap) -> (u32, u32, Vec<u8>) {
    let (width, height) = (pixmap.width(), pixmap.height());
    let mut data = pixmap.take();
    for pixel in data.as_chunks_mut::<4>().0 {
        let alpha = pixel[3];
        if alpha != 0 && alpha != 255 {
            for channel in &mut pixel[..3] {
                *channel = ((u16::from(*channel) * 255 + u16::from(alpha) / 2) / u16::from(alpha))
                    .min(255) as u8;
            }
        }
    }
    (width, height, data)
}

thread_local! {
    /// Where the page lies in the canvas being painted, when the canvas is not
    /// the page: a region of it, or a node's layer.
    static PAGE: Cell<Option<Extent>> = const { Cell::new(None) };
}

/// Runs `paint` with `page` as the page's box in the canvas it paints into.
fn with_page<R>(page: Extent, paint: impl FnOnce() -> R) -> R {
    let outer = PAGE.replace(Some(page));
    let result = paint();
    PAGE.set(outer);
    result
}

/// The page's box, in `canvas`'s pixels. Work that has to stop where the page
/// stops — a blur that clamps at an edge, a layer a transform will move —
/// measures against this, not against the canvas, so a region of the page
/// paints exactly as that part of the whole page would.
fn page_extent(canvas: &Pixmap) -> Extent {
    PAGE.get().unwrap_or_else(|| canvas_extent(canvas))
}

fn canvas_extent(canvas: &Pixmap) -> Extent {
    Extent {
        left: 0.0,
        top: 0.0,
        right: canvas.width() as f32,
        bottom: canvas.height() as f32,
    }
}

fn paint_scene_to_pixmap(
    scene: &Scene,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) -> Result<Pixmap, PaintError> {
    let width = scene.root.bounds.width.ceil();
    let height = scene.root.bounds.height.ceil();
    if width <= 0.0 || height <= 0.0 || !width.is_finite() || !height.is_finite() {
        return Err(PaintError::InvalidSize { width, height });
    }

    let width = width as u32;
    let height = height as u32;
    let mut pixmap = Pixmap::new(width, height).ok_or(PaintError::Allocation { width, height })?;
    paint_node(&mut pixmap, &scene.root, default_font(), asset_cache, fonts);
    Ok(pixmap)
}

fn paint_scene(
    scene: &Scene,
    path: impl AsRef<Path>,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) -> Result<(), PaintError> {
    let bytes = paint_scene_to_png_bytes(scene, asset_cache, fonts)?;
    fs::write(path, bytes).map_err(|err| PaintError::Png(err.to_string()))
}

/// Paints a node, through its own layer when it needs one.
///
/// A blend mode, a filter or `isolation` all mean the subtree has to be
/// finished before it can be composited, so it is painted onto a transparent
/// layer of its own and drawn back in one go. Everything else paints straight
/// onto the canvas, which is the common case and keeps the cost off it.
fn paint_node(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    font: Option<&Font>,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) {
    // A subtree that paints nothing onto this canvas is not walked at all,
    // which is what makes a small region of a long page cheap: text off to one
    // side is never shaped.
    let extent = paint_extent(node);
    let reach = match node.transform.filter(|transform| !transform.is_identity()) {
        Some(transform) => extent
            .grown(LAYER_FILTER_MARGIN, LAYER_FILTER_MARGIN)
            .transformed(node_matrix(node, transform)),
        None => extent,
    };
    if !reach.overlaps(canvas_extent(pixmap)) {
        return;
    }

    if !needs_layer(node) {
        paint_node_direct(pixmap, node, font, asset_cache, fonts);
        return;
    }

    // The layer covers only the part of the canvas the subtree can paint, not
    // the whole canvas: on a long page a full-canvas layer is tens of millions
    // of pixels to clear, filter and resample back, for a node that may be a
    // seven-pixel icon.
    let Some(region) = layer_region(node, extent, pixmap) else {
        return;
    };
    let Some(mut layer) = Pixmap::new(region.width, region.height) else {
        paint_node_direct(pixmap, node, font, asset_cache, fonts);
        return;
    };
    // Painting reads positions only from `bounds`; everything else a node
    // carries is relative to them. So the subtree, moved by the region's
    // corner, paints into the small layer exactly as it would into the canvas.
    let original = node;
    let mut local = node.clone();
    let (dx, dy) = (-(region.x as f32), -(region.y as f32));
    translate_subtree(&mut local, dx, dy);
    let node = &local;

    // Backdrop effects read what is behind the node, and inside a layer that
    // is nothing. Copying the canvas in first would then be blended twice, so
    // a node that both isolates and blurs its backdrop is a known gap.
    let page = page_extent(pixmap).moved(dx, dy);
    with_page(page, || {
        paint_node_direct(&mut layer, node, font, asset_cache, fonts)
    });

    // `layer-blur` blurs the finished subtree, which is what makes it the
    // opposite of `background-blur`: one softens the node, the other softens
    // what the node sits on. Several stack, in document order.
    for effect in &node.effects {
        if effect.kind == "layer-blur" {
            // `radius` is the Gaussian sigma, not twice it.
            //
            // CSS uses the word "radius" for two different quantities. A
            // `box-shadow`'s blur radius really is twice sigma, and shadows
            // below halve it for that reason. `filter: blur(r)` does not —
            // there `r` *is* the standard deviation. kit renders a layer blur
            // as `filter: blur(<radius>px)`, so halving it here made every
            // layer blur half as strong as the reference.
            blur::blur(&mut layer, effect.radius);
        }
    }

    if let Some(filter) = node.filter.as_deref() {
        apply_filter(&mut layer, filter);
    }

    // A mask cuts the finished layer down before it is composited, so it
    // shapes the node's own paint as well as its children — which is what
    // `mask-image` does in CSS, unlike `clip`, which only holds children in.
    //
    // It is applied to the layer rather than handed to `draw_pixmap`, because
    // a clip mask there would be in canvas space: a node that both masks and
    // transforms would have its mask left behind by the transform.
    if let Some(mask) = node_mask(layer.width(), layer.height(), node, asset_cache) {
        mask_layer(&mut layer, &mask);
    }

    // The transform is in canvas space, so it applies after the layer is put
    // back at the region's corner — which is what drawing it there does.
    pixmap.draw_pixmap(
        region.x,
        region.y,
        layer.as_ref(),
        &PixmapPaint {
            blend_mode: node
                .blend
                .as_deref()
                .and_then(blend_mode)
                .unwrap_or(BlendMode::SourceOver),
            // The subtree was drawn solid, so the whole group fades here.
            opacity: node.opacity.clamp(0.0, 1.0),
            // Resampling a finished layer is softer than drawing the geometry
            // transformed would be. It is the price of applying one matrix to
            // a whole subtree instead of threading it through every draw.
            quality: tiny_skia::FilterQuality::Bicubic,
        },
        node.transform
            .map(|transform| node_matrix(original, transform))
            .unwrap_or_default(),
        None,
    );
}

/// The part of the canvas a node's layer has to cover: everything its subtree
/// can paint, before the node's own transform, snapped out to whole pixels.
/// `None` when none of it can show.
///
/// A transformed layer is cut to the page, because the transform can carry
/// any of it onto the canvas. Any other layer is cut to the canvas, grown by
/// the reach of the layer's own blur: nothing further out can change a pixel
/// that lands on it.
fn layer_region(node: &SceneNode, extent: Extent, canvas: &Pixmap) -> Option<Region> {
    let page = page_extent(canvas);
    let transformed = node
        .transform
        .is_some_and(|transform| !transform.is_identity());
    let (extent, limit) = if transformed {
        // A transformed layer is resampled, and the filter reads a few pixels
        // past what it draws. Past a layer's edge it repeats the edge, so the
        // edge has to be transparent for the result to match a layer with no
        // edge nearby.
        (extent.grown(LAYER_FILTER_MARGIN, LAYER_FILTER_MARGIN), page)
    } else {
        let reach = blur::reach(layer_blur_sigma(node)) as f32;
        (
            extent,
            page.intersection(canvas_extent(canvas).grown(reach, reach)),
        )
    };
    snap_region(extent, limit)
}

/// `extent` snapped out to whole pixels and cut to `limit`.
fn snap_region(extent: Extent, limit: Extent) -> Option<Region> {
    let left = extent.left.floor().max(limit.left);
    let top = extent.top.floor().max(limit.top);
    let right = extent.right.ceil().min(limit.right);
    let bottom = extent.bottom.ceil().min(limit.bottom);
    if !(right > left && bottom > top) {
        return None;
    }
    Some(Region {
        x: left as i32,
        y: top as i32,
        width: (right - left) as u32,
        height: (bottom - top) as u32,
    })
}

/// Transparent pixels kept around a resampled layer's content.
pub(crate) const LAYER_FILTER_MARGIN: f32 = 8.0;

/// A box in canvas pixels, by its edges.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Extent {
    pub(crate) left: f32,
    pub(crate) top: f32,
    pub(crate) right: f32,
    pub(crate) bottom: f32,
}

impl Extent {
    pub(crate) fn of(bounds: crate::LayoutRect) -> Self {
        Self {
            left: bounds.x,
            top: bounds.y,
            right: bounds.x + bounds.width,
            bottom: bounds.y + bounds.height,
        }
    }

    pub(crate) fn grown(self, horizontal: f32, vertical: f32) -> Self {
        Self {
            left: self.left - horizontal,
            top: self.top - vertical,
            right: self.right + horizontal,
            bottom: self.bottom + vertical,
        }
    }

    fn moved(self, dx: f32, dy: f32) -> Self {
        Self {
            left: self.left + dx,
            top: self.top + dy,
            right: self.right + dx,
            bottom: self.bottom + dy,
        }
    }

    pub(crate) fn intersection(self, other: Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    /// Whether the two share any area. An extent that lost its numbers to a
    /// transform counts as overlapping, so doubt paints rather than culls.
    pub(crate) fn overlaps(self, other: Self) -> bool {
        let inside = self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top;
        let known = [self.left, self.top, self.right, self.bottom]
            .iter()
            .all(|edge| !edge.is_nan());
        inside || !known
    }

    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// The box `transform` carries these edges to.
    pub(crate) fn transformed(self, transform: Transform) -> Self {
        let mut corners = [
            tiny_skia::Point::from_xy(self.left, self.top),
            tiny_skia::Point::from_xy(self.right, self.top),
            tiny_skia::Point::from_xy(self.left, self.bottom),
            tiny_skia::Point::from_xy(self.right, self.bottom),
        ];
        transform.map_points(&mut corners);
        corners.iter().fold(
            Self {
                left: f32::INFINITY,
                top: f32::INFINITY,
                right: f32::NEG_INFINITY,
                bottom: f32::NEG_INFINITY,
            },
            |extent, point| Self {
                left: extent.left.min(point.x),
                top: extent.top.min(point.y),
                right: extent.right.max(point.x),
                bottom: extent.bottom.max(point.y),
            },
        )
    }
}

/// Everything a subtree can put on the canvas, before the node's own
/// transform.
///
/// This decides how much of a layer survives, so it errs wide wherever paint
/// can leave the box: strokes and outlines outside it, shadows and blurs by
/// their full reach, and text, which can run past its box to the right and by
/// a line or two below it.
pub(crate) fn paint_extent(node: &SceneNode) -> Extent {
    let mut own = Extent::of(node.bounds);

    // Anti-aliasing, and strokes centred on or outside the edge.
    let stroke = node
        .borders
        .iter()
        .map(|border| {
            let sides = &border.widths;
            border
                .width
                .max(sides.top)
                .max(sides.right)
                .max(sides.bottom)
                .max(sides.left)
        })
        .fold(0.0_f32, f32::max);
    let outline = node
        .outline
        .as_ref()
        .map_or(0.0, |outline| outline.offset.max(0.0) + outline.width);
    let edge = 2.0 + stroke.max(outline);
    own = own.grown(edge, edge);

    for effect in &node.effects {
        let reach = match effect.kind.as_str() {
            // `radius` is twice the shadow's sigma.
            "drop-shadow" | "glass" => {
                blur::reach(effect.radius / 2.0) as f32
                    + effect.spread.max(0.0)
                    + effect.x.abs().max(effect.y.abs())
            }
            _ => 0.0,
        };
        own = own.grown(reach, reach);
    }

    if let PaintContent::Text {
        segments,
        truncate,
        white_space,
        text_wrap,
        word_break,
        paragraph_indent,
        list_indent,
        ..
    } = &node.content
    {
        let line = segments
            .iter()
            .map(|segment| {
                segment
                    .line_height
                    .unwrap_or(0.0)
                    .max(segment.font_size * 1.5)
                    + segment.baseline_shift.abs()
                    + segment.decoration.as_ref().map_or(0.0, |decoration| {
                        decoration.offset.unwrap_or(0.0).abs() + decoration.thickness.unwrap_or(0.0)
                    })
            })
            .fold(0.0_f32, f32::max);
        let em = segments
            .iter()
            .map(|segment| segment.font_size)
            .fold(0.0_f32, f32::max);
        let indent = paragraph_indent.abs() + list_indent.abs();

        // Text wraps inside its box, and the painter stops a line or so below
        // the box's bottom. What can run out to the right is what cannot
        // wrap: the longest word, or the longest line when lines do not wrap.
        let overflow = if *truncate {
            0.0
        } else {
            let wraps = !matches!(white_space.as_deref(), Some("nowrap" | "pre"))
                && text_wrap.as_deref() != Some("nowrap");
            let breaks_anywhere = matches!(
                word_break.as_deref(),
                Some("break-all" | "break-word" | "anywhere")
            );
            (longest_unbroken_run(segments, wraps, breaks_anywhere) - node.bounds.width).max(0.0)
        };
        own.left -= line.max(em) + indent;
        own.top -= line;
        own.right += line.max(em) + indent + overflow;
        own.bottom += line * 2.0;
    }

    let mut children: Option<Extent> = None;
    for child in &node.children {
        let mut extent = paint_extent(child);
        if let Some(transform) = child.transform.filter(|it| !it.is_identity()) {
            extent = extent.transformed(node_matrix(child, transform));
        }
        children = Some(children.map_or(extent, |it| it.union(extent)));
    }
    if let Some(mut children) = children {
        // A clipping node holds its children inside its own box.
        let clip = Extent::of(node.bounds);
        if node.clip_x {
            children.left = children.left.max(clip.left);
            children.right = children.right.min(clip.right);
        }
        if node.clip_y {
            children.top = children.top.max(clip.top);
            children.bottom = children.bottom.min(clip.bottom);
        }
        if children.right > children.left && children.bottom > children.top {
            own = own.union(children);
        }
    }

    // Blurs of the finished subtree spread all of it.
    let sigma = layer_blur_sigma(node);
    if sigma > 0.0 {
        let reach = blur::reach(sigma) as f32;
        own = own.grown(reach, reach);
    }

    own
}

/// The widest a glyph is assumed to be, in ems. Latin and CJK faces keep
/// their advances within about one em; this leaves room for the wide ones.
const WIDEST_GLYPH_EMS: f32 = 1.5;

/// An upper bound on the width of the longest stretch of a text node that
/// cannot wrap: a word, or a whole line when lines do not wrap, or a single
/// glyph when words break anywhere.
fn longest_unbroken_run(segments: &[TextSegment], wraps: bool, breaks_anywhere: bool) -> f32 {
    let (mut longest, mut run) = (0.0_f32, 0.0_f32);
    for segment in segments {
        let glyph = segment.font_size * WIDEST_GLYPH_EMS + segment.letter_spacing.max(0.0);
        for ch in segment.value.chars() {
            let breaks = ch == '\n' || (wraps && ch.is_whitespace());
            if breaks {
                longest = longest.max(run);
                run = 0.0;
                continue;
            }
            if breaks_anywhere {
                longest = longest.max(glyph);
                continue;
            }
            run += glyph
                + if ch.is_whitespace() {
                    segment.word_spacing.max(0.0)
                } else {
                    0.0
                };
        }
    }
    longest.max(run)
}

/// The sigma a node's layer is blurred by once painted: its `layer-blur`
/// effects and a filter's `blur()` functions, one after another.
pub(crate) fn layer_blur_sigma(node: &SceneNode) -> f32 {
    let effects = node
        .effects
        .iter()
        .filter(|effect| effect.kind == "layer-blur")
        .map(|effect| effect.radius)
        .sum::<f32>();
    effects + node.filter.as_deref().map_or(0.0, filter_blur_sigma)
}

/// The total sigma of the `blur()` functions in a CSS filter, which apply one
/// after another and so reach as far as their sum.
fn filter_blur_sigma(filter: &str) -> f32 {
    filter
        .match_indices("blur(")
        .filter_map(|(start, _)| {
            let argument = &filter[start + 5..];
            let end = argument.find(')')?;
            argument[..end]
                .trim()
                .trim_end_matches("px")
                .parse::<f32>()
                .ok()
        })
        .map(f32::abs)
        .sum()
}

/// Moves a subtree by `dx`, `dy`. `bounds` is the only position a scene node
/// carries; every other geometry — shadows, masks, clip shapes, a transform's
/// origin — is relative to it.
fn translate_subtree(node: &mut SceneNode, dx: f32, dy: f32) {
    node.bounds.x += dx;
    node.bounds.y += dy;
    for child in &mut node.children {
        translate_subtree(child, dx, dy);
    }
}

/// Multiplies a mask into a layer's alpha.
fn mask_layer(layer: &mut Pixmap, mask: &tiny_skia::Mask) {
    for (pixel, coverage) in layer
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(mask.data())
    {
        // Premultiplied, so every channel scales with the alpha.
        for channel in pixel {
            *channel = ((*channel as u16 * *coverage as u16 + 127) / 255) as u8;
        }
    }
}

/// The node's transform as a matrix, pivoted on its `transform-origin`.
///
/// CSS applies the functions left to right — rotate, then flip and the scales,
/// then the skews — and each is a further multiplication, so the skews compose
/// as two matrices rather than one combined `from_skew`, which would drop the
/// cross term `skewX(a) skewY(b)` produces.
///
/// The origin is stored relative to the node's own box, and the layer this
/// matrix is applied to is the whole canvas, so the node's position has to be
/// added back or every node would pivot near the canvas corner.
pub(crate) fn node_matrix(node: &SceneNode, transform: Transform2D) -> Transform {
    let pivot_x = node.bounds.x + transform.origin_x;
    let pivot_y = node.bounds.y + transform.origin_y;
    let skew_x = transform.skew_x.to_radians().tan();
    let skew_y = transform.skew_y.to_radians().tan();

    Transform::from_translate(pivot_x, pivot_y)
        .pre_concat(Transform::from_rotate(transform.rotation))
        .pre_concat(Transform::from_scale(transform.scale_x, transform.scale_y))
        .pre_concat(Transform::from_skew(skew_x, 0.0))
        .pre_concat(Transform::from_skew(0.0, skew_y))
        .pre_concat(Transform::from_translate(-pivot_x, -pivot_y))
}

/// Whether the node asked for speed over fidelity.
///
/// Of the four `text-rendering` values, this is the only one that can change
/// anything here. `optimizeLegibility` asks for ligatures and kerning, which
/// need a shaper this renderer does not have; `geometricPrecision` asks for
/// unrounded advances, which is what the layout already computes in, so it is
/// already what `auto` does. Those three are therefore the same drawing, and
/// saying so is more useful than three arms that do nothing.
fn optimizes_for_speed(node: &SceneNode) -> bool {
    matches!(
        &node.content,
        PaintContent::Text { text_rendering, .. }
            if text_rendering.as_deref().map(str::trim) == Some("optimizeSpeed")
    )
}

/// The alpha a node's own draws use.
///
/// A node painted onto its own layer has its `opacity` applied when that layer
/// is composited, so applying it per-colour as well would square it.
fn draw_opacity(node: &SceneNode) -> f32 {
    if needs_layer(node) {
        1.0
    } else {
        node.opacity
    }
}

/// Whether the node has to be finished on its own layer before compositing.
fn needs_layer(node: &SceneNode) -> bool {
    // `opacity` is a group property: the subtree is drawn solid and the whole
    // thing is faded once. Fading each draw instead makes overlapping children
    // compound, and leaves a container's children untouched entirely.
    node.opacity < 1.0
        || node.isolation
        || node
            .effects
            .iter()
            .any(|effect| effect.kind == "layer-blur")
        || node.transform.is_some()
        || node.filter.is_some()
        || node.clip_path.is_some()
        || node.image_mask.is_some()
        || node.children.iter().any(|child| child.mask)
        || node
            .blend
            .as_deref()
            .is_some_and(|mode| blend_mode(mode).is_some_and(|mode| mode != BlendMode::SourceOver))
}

/// The spec's blend names are CSS's, and tiny-skia's are the Skia ones.
fn blend_mode(value: &str) -> Option<BlendMode> {
    Some(match value.trim() {
        "normal" => BlendMode::SourceOver,
        "multiply" => BlendMode::Multiply,
        "screen" => BlendMode::Screen,
        "overlay" => BlendMode::Overlay,
        "darken" => BlendMode::Darken,
        "lighten" => BlendMode::Lighten,
        "color-dodge" => BlendMode::ColorDodge,
        "color-burn" => BlendMode::ColorBurn,
        "hard-light" => BlendMode::HardLight,
        "soft-light" => BlendMode::SoftLight,
        "difference" => BlendMode::Difference,
        "exclusion" => BlendMode::Exclusion,
        "hue" => BlendMode::Hue,
        "saturation" => BlendMode::Saturation,
        "color" => BlendMode::Color,
        "luminosity" => BlendMode::Luminosity,
        // `plus-lighter` and the rest of CSS's list have no Skia equivalent
        // here; leaving them unmapped paints normally rather than wrongly.
        _ => return None,
    })
}

fn paint_node_direct(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    font: Option<&Font>,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) {
    // `visible="false"` is `visibility: hidden`, so the node keeps the space it
    // was laid out into and only its own paint is skipped. Children are still
    // walked: the property inherits, but a descendant can set `visible="true"`
    // and paint anyway, and the scene has already resolved which those are.
    if node.visible {
        paint_backdrop_effects(pixmap, node);
        paint_drop_shadows(pixmap, node);
        paint_fill(pixmap, node, asset_cache, fonts);
        paint_inner_shadows(pixmap, node);
        paint_content(pixmap, node, font, asset_cache, fonts);
    }

    if (node.clip_x || node.clip_y) && !node.children.is_empty() {
        if let Some(mut child_pixmap) = Pixmap::new(pixmap.width(), pixmap.height()) {
            for child in &node.children {
                if child.mask {
                    continue;
                }
                paint_node(&mut child_pixmap, child, font, asset_cache, fonts);
            }
            if let Some(mask) = create_clip_mask(pixmap.width(), pixmap.height(), node) {
                pixmap.draw_pixmap(
                    0,
                    0,
                    child_pixmap.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    Some(&mask),
                );
            } else {
                pixmap.draw_pixmap(
                    0,
                    0,
                    child_pixmap.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            }
        }
    } else {
        for child in &node.children {
            // A masking child shapes its parent rather than being drawn.
            if child.mask {
                continue;
            }
            paint_node(pixmap, child, font, asset_cache, fonts);
        }
    }

    if node.visible {
        paint_border(pixmap, node);
        paint_outline(pixmap, node);
    }
}

/// The mask a node composites through, from whichever source it declares.
///
/// A `clip-path`, an image mask and a masking child are all one thing by the
/// time they reach here: coverage per pixel. They are intersected when a node
/// carries more than one, because each is a further restriction.
fn node_mask(
    width: u32,
    height: u32,
    node: &SceneNode,
    asset_cache: Option<&AssetCache>,
) -> Option<tiny_skia::Mask> {
    let mut mask: Option<tiny_skia::Mask> = None;

    if let Some(clip_path) = node.clip_path.as_deref() {
        mask = intersect(mask, clip_path_mask(width, height, node, clip_path));
    }
    if let Some(image_mask) = node.image_mask.as_ref() {
        mask = intersect(
            mask,
            image_mask_of(width, height, node, image_mask, asset_cache),
        );
    }
    if let Some(child) = node.children.iter().find(|child| child.mask) {
        mask = intersect(mask, child_shape_mask(width, height, child));
    }

    mask
}

/// Keeps only what both masks cover.
///
/// A missing mask means "nothing to add", not "hide everything", so a source
/// that failed to resolve leaves the others in charge rather than blanking the
/// node.
fn intersect(
    current: Option<tiny_skia::Mask>,
    next: Option<tiny_skia::Mask>,
) -> Option<tiny_skia::Mask> {
    match (current, next) {
        (Some(mut current), Some(next)) => {
            for (a, b) in current.data_mut().iter_mut().zip(next.data()) {
                *a = ((*a as u16 * *b as u16 + 127) / 255) as u8;
            }
            Some(current)
        }
        (current, next) => current.or(next),
    }
}

fn clip_path_mask(
    width: u32,
    height: u32,
    node: &SceneNode,
    value: &str,
) -> Option<tiny_skia::Mask> {
    let area = ClipBox {
        x: node.bounds.x,
        y: node.bounds.y,
        width: node.bounds.width,
        height: paint_height(node),
    };

    if let Some(path) = clip_path::clip_path(value, area) {
        let mut mask = tiny_skia::Mask::new(width, height)?;
        mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
        return Some(mask);
    }

    // `path()` carries an SVG `d`, so it goes through the SVG parser rather
    // than a second implementation of that grammar.
    let data = clip_path::svg_path_data(value)?;
    let rule = if value.contains("evenodd") {
        "evenodd"
    } else {
        "nonzero"
    };
    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\">\
         <path d=\"{data}\" fill=\"#ffffff\" fill-rule=\"{rule}\" \
         transform=\"translate({x} {y})\"/></svg>",
        x = area.x,
        y = area.y,
    );

    let rendered = render_svg_to_pixmap(svg.as_bytes(), width, height)?;
    Some(alpha_mask(&rendered))
}

/// The mask a `mask-src` image gives, drawn once at its declared box.
fn image_mask_of(
    width: u32,
    height: u32,
    node: &SceneNode,
    image_mask: &ImageMask,
    asset_cache: Option<&AssetCache>,
) -> Option<tiny_skia::Mask> {
    let asset = asset_cache?.resolve(&image_mask.src).ok()?;
    let target_width = image_mask.width.unwrap_or(node.bounds.width);
    let target_height = image_mask.height.unwrap_or(paint_height(node));
    if target_width <= 0.0 || target_height <= 0.0 {
        return None;
    }

    // The mask box is relative to the node, and `mask-repeat` is always
    // `no-repeat`, so this is one draw at one place.
    let x = node.bounds.x + image_mask.x;
    let y = node.bounds.y + image_mask.y;
    let source = decode_mask_source(
        &asset.bytes,
        target_width.ceil() as u32,
        target_height.ceil() as u32,
    )?;

    let mut canvas = Pixmap::new(width, height)?;
    canvas.draw_pixmap(
        x.round() as i32,
        y.round() as i32,
        source.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );

    let mut mask = if image_mask.mode == "luminance" {
        luminance_mask(&canvas)
    } else {
        alpha_mask(&canvas)
    };

    // With a single mask layer CSS's compositing operators have nothing to
    // combine against. Figma's do: `mask-src` is hoisted off a Figma group
    // mask, and there `subtract` and `exclude` mean "cut this shape out".
    if image_mask.composite == "subtract" || image_mask.composite == "exclude" {
        for coverage in mask.data_mut() {
            *coverage = 255 - *coverage;
        }
    }

    Some(mask)
}

/// The mask a `mask="true"` child gives: its own outline.
fn child_shape_mask(width: u32, height: u32, child: &SceneNode) -> Option<tiny_skia::Mask> {
    let mut mask = tiny_skia::Mask::new(width, height)?;
    let path = if child.tag == "ellipse" {
        ellipse_path(
            child.bounds.x,
            child.bounds.y,
            child.bounds.width,
            paint_height(child),
        )?
    } else {
        smoothed_rect_path(
            child.bounds.x,
            child.bounds.y,
            child.bounds.width,
            paint_height(child),
            child.radius.unwrap_or(0.0),
            child.corner_smoothing,
        )?
    };

    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
    Some(mask)
}

fn alpha_mask(pixmap: &Pixmap) -> tiny_skia::Mask {
    tiny_skia::Mask::from_pixmap(pixmap.as_ref(), tiny_skia::MaskType::Alpha)
}

fn luminance_mask(pixmap: &Pixmap) -> tiny_skia::Mask {
    tiny_skia::Mask::from_pixmap(pixmap.as_ref(), tiny_skia::MaskType::Luminance)
}

/// Decodes a mask source — SVG or raster — at the size it is drawn.
fn decode_mask_source(bytes: &[u8], width: u32, height: u32) -> Option<Pixmap> {
    if looks_like_svg(bytes) {
        return render_svg_to_pixmap(bytes, width, height);
    }

    let decoded = image::load_from_memory(bytes).ok()?.to_rgba8();
    let source = Pixmap::from_vec(
        premultiply_rgba(decoded.as_raw()),
        tiny_skia::IntSize::from_wh(decoded.width(), decoded.height())?,
    )?;

    let mut scaled = Pixmap::new(width, height)?;
    scaled.draw_pixmap(
        0,
        0,
        source.as_ref(),
        &PixmapPaint::default(),
        Transform::from_scale(
            width as f32 / decoded.width() as f32,
            height as f32 / decoded.height() as f32,
        ),
        None,
    );
    Some(scaled)
}

fn render_svg_to_pixmap(bytes: &[u8], width: u32, height: u32) -> Option<Pixmap> {
    let tree = resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default()).ok()?;
    let size = tree.size();
    let mut pixmap = Pixmap::new(width.max(1), height.max(1))?;
    resvg::render(
        &tree,
        Transform::from_scale(width as f32 / size.width(), height as f32 / size.height()),
        &mut pixmap.as_mut(),
    );
    Some(pixmap)
}

fn create_clip_mask(width: u32, height: u32, node: &SceneNode) -> Option<tiny_skia::Mask> {
    let mut mask = tiny_skia::Mask::new(width, height)?;

    // One axis on its own clips to a band across the canvas: the node's shape
    // says nothing about where the unclipped direction should stop, and a
    // rounded corner needs both edges to curve between.
    if node.clip_x != node.clip_y {
        let band = if node.clip_x {
            Rect::from_xywh(node.bounds.x, 0.0, node.bounds.width, height as f32)
        } else {
            Rect::from_xywh(0.0, node.bounds.y, width as f32, paint_height(node))
        }?;

        let mut pb = PathBuilder::new();
        pb.push_rect(band);
        let path = pb.finish()?;
        mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
        return Some(mask);
    }

    let path = if node.tag == "ellipse" {
        ellipse_path(
            node.bounds.x,
            node.bounds.y,
            node.bounds.width,
            node.bounds.height,
        )?
    } else if let Some(radius) = node.radius.filter(|r| *r > 0.0) {
        smoothed_rect_path(
            node.bounds.x,
            node.bounds.y,
            node.bounds.width,
            paint_height(node),
            radius,
            node.corner_smoothing,
        )?
    } else {
        let mut pb = PathBuilder::new();
        pb.move_to(node.bounds.x, node.bounds.y);
        pb.line_to(node.bounds.x + node.bounds.width, node.bounds.y);
        pb.line_to(
            node.bounds.x + node.bounds.width,
            node.bounds.y + paint_height(node),
        );
        pb.line_to(node.bounds.x, node.bounds.y + paint_height(node));
        pb.close();
        pb.finish()?
    };
    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
    Some(mask)
}

/// The node's own outline, optionally grown and moved.
///
/// Shadows are the same shape as the thing casting them, so they reuse this
/// rather than re-deriving rounded corners and ellipses.
fn node_shape_path(
    node: &SceneNode,
    inflate: f32,
    offset_x: f32,
    offset_y: f32,
) -> Option<tiny_skia::Path> {
    let x = node.bounds.x - inflate + offset_x;
    let y = node.bounds.y - inflate + offset_y;
    let width = node.bounds.width + inflate * 2.0;
    let height = paint_height(node) + inflate * 2.0;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }

    if node.tag == "ellipse" {
        return ellipse_path(x, y, width, height);
    }

    // Growing a rounded rectangle grows its corners with it, which is what
    // keeps a spread shadow concentric with its box.
    let radius = node.radius.unwrap_or(0.0);
    smoothed_rect_path(
        x,
        y,
        width,
        height,
        (radius + inflate).max(0.0),
        node.corner_smoothing,
    )
}

/// Effects that read what is already on the canvas, before this node covers it.
fn paint_backdrop_effects(pixmap: &mut Pixmap, node: &SceneNode) {
    for effect in &node.effects {
        match effect.kind.as_str() {
            "background-blur" | "glass" => {
                let Some(mask) = create_clip_mask(pixmap.width(), pixmap.height(), node) else {
                    continue;
                };

                // Blur a copy of the backdrop, then let it back through the
                // node's own outline — the same thing `backdrop-filter` does.
                // `radius` is sigma here for the same reason as a layer blur:
                // kit emits `backdrop-filter: blur(<radius>px)`, and a
                // filter's radius is the standard deviation.
                //
                // The saturation goes with it. kit emits
                // `blur(<radius>px) saturate(<saturation>%)` for a plain
                // `background-blur` as much as for `glass`, defaulting to
                // 180% — the lift that makes frosted glass read as glass
                // rather than as fog. Applying it only to `glass` left every
                // backdrop-blurred panel flat.
                //
                // Only the part of the backdrop the mask can let through is
                // copied: the node's box, grown by twice the blur's reach.
                // Unlike a shadow, the backdrop is not transparent at the
                // copy's edges, so the edge clamp reads the wrong pixels there
                // — but each pass carries that error at most one reach inward,
                // and the second reach keeps it clear of the node.
                let Some(bounds) = tiny_skia::Rect::from_xywh(
                    node.bounds.x,
                    node.bounds.y,
                    node.bounds.width,
                    node.bounds.height,
                ) else {
                    continue;
                };
                let Some(region) = blur_region(bounds, effect.radius, 2, pixmap) else {
                    continue;
                };
                let Some(mut backdrop) = copy_region(pixmap, &region) else {
                    continue;
                };
                blur::blur(&mut backdrop, effect.radius);
                saturate(&mut backdrop, effect.saturation / 100.0);

                pixmap.draw_pixmap(
                    region.x,
                    region.y,
                    backdrop.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    Some(&mask),
                );
            }
            // `layer-blur` blurs the node itself rather than what is behind
            // it, so it belongs on the node's own layer, not here.
            _ => {}
        }
    }
}

fn paint_drop_shadows(pixmap: &mut Pixmap, node: &SceneNode) {
    for effect in &node.effects {
        if effect.kind != "drop-shadow" {
            continue;
        }
        let Some(color) = effect_color(effect, node) else {
            continue;
        };
        let Some(path) = node_shape_path(node, effect.spread, effect.x, effect.y) else {
            continue;
        };
        // CSS states shadow blur as a radius; the Gaussian sigma is half it.
        let sigma = effect.radius / 2.0;
        // Only the shape and the distance its blur can travel are painted and
        // blurred, not the whole canvas: the same pixels, a fraction of the work.
        let Some(region) = blur_region(path.bounds(), sigma, 1, pixmap) else {
            continue;
        };
        let Some(mut shadow) = Pixmap::new(region.width, region.height) else {
            continue;
        };

        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        shadow.fill_path(&path, &paint, FillRule::Winding, region.to_local(), None);
        blur::blur(&mut shadow, sigma);

        pixmap.draw_pixmap(
            region.x,
            region.y,
            shadow.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }
}

/// An inset shadow: the blurred *outside* of a shrunken outline, showing only
/// within the node.
fn paint_inner_shadows(pixmap: &mut Pixmap, node: &SceneNode) {
    for effect in &node.effects {
        if effect.kind != "inner-shadow" {
            continue;
        }
        let Some(color) = effect_color(effect, node) else {
            continue;
        };
        let Some(mask) = create_clip_mask(pixmap.width(), pixmap.height(), node) else {
            continue;
        };
        let sigma = effect.radius / 2.0;
        // The mask keeps only what falls inside the node, so the node's box
        // plus the blur's reach is all that can show. The flood colour runs to
        // the region's edges, which the edge clamp repeats exactly as it would
        // repeat the flood beyond them on a full canvas.
        let Some(bounds) = tiny_skia::Rect::from_xywh(
            node.bounds.x,
            node.bounds.y,
            node.bounds.width,
            node.bounds.height,
        ) else {
            continue;
        };
        let Some(region) = blur_region(bounds, sigma, 1, pixmap) else {
            continue;
        };
        let Some(mut shadow) = Pixmap::new(region.width, region.height) else {
            continue;
        };

        // Flood the area, then punch out the offset shape. What survives is
        // the ring of colour that the blur turns into an inner edge.
        shadow.fill(color);

        if let Some(hole) = node_shape_path(node, -effect.spread, effect.x, effect.y) {
            let mut cut = Paint::default();
            cut.set_color(Color::TRANSPARENT);
            cut.blend_mode = tiny_skia::BlendMode::Clear;
            cut.anti_alias = true;
            shadow.fill_path(&hole, &cut, FillRule::Winding, region.to_local(), None);
        }

        blur::blur(&mut shadow, sigma);

        pixmap.draw_pixmap(
            region.x,
            region.y,
            shadow.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            Some(&mask),
        );
    }
}

/// A whole-pixel area of the canvas, for effects that paint off to one side.
struct Region {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Region {
    /// Moves canvas coordinates into the region's own pixmap.
    fn to_local(&self) -> Transform {
        Transform::from_translate(-self.x as f32, -self.y as f32)
    }
}

/// The part of the canvas a blurred shape can reach: its bounds grown by
/// `reaches` times the blur's [`reach`](blur::reach), snapped out to whole
/// pixels so the shape rasterises on the same grid it would on the canvas, and
/// cut to the page.
///
/// Cutting to the page is what keeps this exact at its edges: there the
/// region's edge is the page's edge, and the blur clamps at both the same.
fn blur_region(
    bounds: tiny_skia::Rect,
    sigma: f32,
    reaches: u32,
    canvas: &Pixmap,
) -> Option<Region> {
    let reach = (blur::reach(sigma) * reaches) as f32;
    let extent = Extent {
        left: bounds.left(),
        top: bounds.top(),
        right: bounds.right(),
        bottom: bounds.bottom(),
    }
    .grown(reach, reach);
    // The page's edge is where the blur clamps on a full paint. When this
    // canvas is only part of the page, the region stops a reach beyond the
    // canvas instead: past that, a clamp at the region's edge cannot reach a
    // pixel of the canvas.
    let limit = page_extent(canvas).intersection(canvas_extent(canvas).grown(reach, reach));
    snap_region(extent, limit)
}

/// A copy of one region of the canvas, as its own pixmap.
fn copy_region(canvas: &Pixmap, region: &Region) -> Option<Pixmap> {
    let mut copy = Pixmap::new(region.width, region.height)?;
    copy.draw_pixmap(
        -region.x,
        -region.y,
        canvas.as_ref(),
        &PixmapPaint {
            blend_mode: BlendMode::Source,
            ..PixmapPaint::default()
        },
        Transform::identity(),
        None,
    );
    Some(copy)
}

fn effect_color(effect: &Effect, node: &SceneNode) -> Option<Color> {
    let color = effect.color.as_deref().unwrap_or("#00000040");
    parse_color(color, node.opacity * effect.opacity)
}

/// Scales colour away from (or past) grey, as CSS `saturate()` does.
fn saturate(pixmap: &mut Pixmap, amount: f32) {
    if (amount - 1.0).abs() < f32::EPSILON {
        return;
    }

    for pixel in pixmap.pixels_mut() {
        let (r, g, b, a) = (
            f32::from(pixel.red()),
            f32::from(pixel.green()),
            f32::from(pixel.blue()),
            pixel.alpha(),
        );
        // Rec. 601 luma, the same weights CSS filters use.
        let luma = 0.299 * r + 0.587 * g + 0.114 * b;
        let mix = |channel: f32| (luma + (channel - luma) * amount).clamp(0.0, f32::from(a)) as u8;
        *pixel =
            tiny_skia::PremultipliedColorU8::from_rgba(mix(r), mix(g), mix(b), a).unwrap_or(*pixel);
    }
}

/// Paints the node's fill stack, bottom entry first.
fn paint_fill(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) {
    if matches!(node.content, PaintContent::Text { .. }) {
        return;
    }

    for fill in &node.fills {
        paint_one_fill(pixmap, node, fill, asset_cache, fonts);
    }
}

/// Paints one entry of the stack, through its own `opacity` and `blend`
/// (RFC-0024).
///
/// A paint with either is drawn alone onto a layer and composited once, the
/// way kit gives each `<fill>` its own element: fading or blending each draw
/// inside it instead would treat an image fill's pixels and its clip
/// separately.
fn paint_one_fill(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    fill: &Fill,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) {
    let opacity = fill.opacity.unwrap_or(1.0).clamp(0.0, 1.0);
    let blend = fill
        .blend
        .as_deref()
        .and_then(blend_mode)
        .unwrap_or(BlendMode::SourceOver);
    if opacity >= 1.0 && blend == BlendMode::SourceOver {
        draw_fill(pixmap, node, fill, asset_cache, fonts);
        return;
    }
    if opacity <= 0.0 {
        return;
    }

    let Some(mut layer) = Pixmap::new(pixmap.width(), pixmap.height()) else {
        return;
    };
    draw_fill(&mut layer, node, fill, asset_cache, fonts);
    pixmap.draw_pixmap(
        0,
        0,
        layer.as_ref(),
        &PixmapPaint {
            opacity,
            blend_mode: blend,
            quality: tiny_skia::FilterQuality::Nearest,
        },
        Transform::identity(),
        None,
    );
}

fn draw_fill(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    fill: &Fill,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) {
    if fill.kind == "image" {
        paint_image_fill(pixmap, node, fill, asset_cache, fonts);
        return;
    }

    let Some(value) = fill.value.as_deref() else {
        return;
    };

    // A gradient is a shader over the node's shape rather than a colour, and
    // it can arrive either as `type="linear-gradient"` or as a `fill`
    // attribute whose value happens to be one, so the value decides.
    if gradient::is_gradient(value) {
        paint_gradient_fill(pixmap, node, value);
        return;
    }

    let Some(color) = parse_color(value, draw_opacity(node)) else {
        return;
    };

    if node.tag == "ellipse" {
        if let Some(path) = ellipse_path(
            node.bounds.x,
            node.bounds.y,
            node.bounds.width,
            node.bounds.height,
        ) {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
        return;
    }

    fill_smoothed_rect(
        pixmap,
        node.bounds.x,
        node.bounds.y,
        node.bounds.width,
        paint_height(node),
        node.radius.unwrap_or(0.0),
        node.corner_smoothing,
        color,
    );
}

/// The node's own outline, as the path a fill covers.
fn node_fill_path(node: &SceneNode) -> Option<tiny_skia::Path> {
    if node.tag == "ellipse" {
        return ellipse_path(
            node.bounds.x,
            node.bounds.y,
            node.bounds.width,
            node.bounds.height,
        );
    }

    smoothed_rect_path(
        node.bounds.x,
        node.bounds.y,
        node.bounds.width,
        paint_height(node),
        node.radius.unwrap_or(0.0),
        node.corner_smoothing,
    )
}

fn paint_gradient_fill(pixmap: &mut Pixmap, node: &SceneNode, value: &str) {
    let area = gradient::GradientBox {
        x: node.bounds.x,
        y: node.bounds.y,
        width: node.bounds.width,
        height: paint_height(node),
    };
    // Stops resolve through the same colour parser every other paint uses, so
    // a hex with alpha means the same thing in a gradient as out of one.
    let Some(shader) = gradient::gradient_shader(value, area, draw_opacity(node), &parse_color)
    else {
        return;
    };
    let Some(path) = node_fill_path(node) else {
        return;
    };

    let paint = Paint {
        shader,
        anti_alias: true,
        ..Default::default()
    };
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

/// Paints `<fill type="image" src="..." fit="...">`.
///
/// The image is drawn onto a layer and composited through the node's own
/// outline, so it is held inside a rounded or elliptical node the way a colour
/// fill would be — whatever `fit` mode it uses.
fn paint_image_fill(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    fill: &Fill,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) {
    let (Some(cache), Some(src)) = (asset_cache, fill.src.as_deref()) else {
        return;
    };
    let Ok(asset) = cache.resolve(src) else {
        return;
    };
    let Some(mut layer) = Pixmap::new(pixmap.width(), pixmap.height()) else {
        return;
    };

    let style = ImageStyle {
        // kit fits an image fill as `cover` when it names no fit, and an
        // `<img>` as `fill`.
        fit: Some(fill.fit.as_deref().unwrap_or("cover")),
        crop: fill.crop,
        ..Default::default()
    };
    let drawn =
        if asset.media_type.as_deref() == Some("image/svg+xml") || looks_like_svg(&asset.bytes) {
            render_svg_asset(&mut layer, node, &asset.bytes, style, fonts)
        } else {
            render_raster_asset(&mut layer, node, &asset.bytes, style)
        };

    if drawn.is_err() {
        return;
    }

    // The adjustments apply to the image alone, before the node's outline
    // cuts it, as kit's `filter` sits on the image's own layer.
    if let Some(filter) = fill.filter.as_deref() {
        apply_filter(&mut layer, filter);
    }

    let mask = create_clip_mask(pixmap.width(), pixmap.height(), node);
    pixmap.draw_pixmap(
        0,
        0,
        layer.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        mask.as_ref(),
    );
}

/// A node's painted height.
///
/// This used to give a `<line>` its `thickness` when layout had left it at
/// zero, which meant a divider drew correctly while occupying no space —
/// every sibling after one sat a pixel high and nothing failed. Layout now
/// sizes the rule itself, so painting reads the box like every other node.
/// A rule turned vertical made keeping the cover-up actively wrong: it has no
/// height of its own to fall back to.
fn paint_height(node: &SceneNode) -> f32 {
    node.bounds.height
}

/// The vertical `writing-mode` a text node asks for, if it asks for one.
fn vertical_writing_mode(node: &SceneNode) -> Option<&str> {
    let PaintContent::Text { writing_mode, .. } = &node.content else {
        return None;
    };
    match writing_mode.as_deref().map(str::trim) {
        Some(mode @ ("vertical-rl" | "vertical-lr")) => Some(mode),
        _ => None,
    }
}

/// Draws a text block turned on its side.
///
/// The block is laid out and drawn horizontally into a layer of its own, in a
/// box with the node's two axes swapped, and that layer is then rotated a
/// quarter turn into place. Doing it this way means vertical text wraps,
/// truncates, aligns, decorates and lists exactly as horizontal text does,
/// because it *is* horizontal text until the last step — rather than every
/// one of those needing a second code path.
///
/// What the quarter turn does not do is set the glyphs upright. CSS calls
/// that `text-orientation`, which this format has no property for, and a
/// rotated run is what `text-orientation: sideways` gives — the correct
/// rendering for Latin text in a vertical block, and not the one an
/// upright-by-default script would want.
///
/// `vertical-rl` stacks its lines from the right edge, `vertical-lr` from the
/// left; the rotation lands on the first of those, so the second mirrors it
/// back across the box.
fn paint_vertical_text(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    mode: &str,
    font: Option<&Font>,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) {
    let bounds = node.bounds;
    let height = paint_height(node);
    if bounds.width <= 0.0 || height <= 0.0 {
        return;
    }

    // The same node in a box turned on its side, and without the writing mode
    // that brought it here, so the horizontal path draws it.
    let mut flat = node.clone();
    flat.bounds.width = height;
    flat.bounds.height = bounds.width;
    if let PaintContent::Text { writing_mode, .. } = &mut flat.content {
        *writing_mode = None;
    }

    // Drawn into a layer that holds just the flat block, cut to the page: the
    // quarter turn can bring any of it onto the canvas.
    let Some(region) = snap_region(
        paint_extent(&flat).grown(LAYER_FILTER_MARGIN, LAYER_FILTER_MARGIN),
        page_extent(pixmap),
    ) else {
        return;
    };
    let Some(mut layer) = Pixmap::new(region.width, region.height) else {
        return;
    };
    let (dx, dy) = (-(region.x as f32), -(region.y as f32));
    translate_subtree(&mut flat, dx, dy);
    let page = page_extent(pixmap).moved(dx, dy);
    with_page(page, || {
        paint_content(&mut layer, &flat, font, asset_cache, fonts)
    });

    // A quarter turn clockwise about the box's own corner, then back along x
    // by the box's width, which is where that turn leaves it.
    let mut transform = Transform::from_translate(bounds.x + bounds.width, bounds.y)
        .pre_concat(Transform::from_rotate(90.0))
        .pre_concat(Transform::from_translate(-bounds.x, -bounds.y));

    if mode == "vertical-lr" {
        // Mirror across the box's vertical centre line, so the first line
        // sits on the left edge instead of the right.
        transform = Transform::from_translate(2.0 * bounds.x + bounds.width, 0.0)
            .pre_concat(Transform::from_scale(-1.0, 1.0))
            .pre_concat(transform);
    }

    pixmap.draw_pixmap(
        region.x,
        region.y,
        layer.as_ref(),
        &PixmapPaint {
            quality: tiny_skia::FilterQuality::Bicubic,
            ..Default::default()
        },
        transform,
        None,
    );
}

fn paint_content(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    font: Option<&Font>,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) {
    if let Some(mode) = vertical_writing_mode(node) {
        paint_vertical_text(pixmap, node, mode, font, asset_cache, fonts);
        return;
    }

    match &node.content {
        PaintContent::None => {}
        PaintContent::Text { .. } => {
            let Some(block) = TextBlock::of(node, font, fonts) else {
                return;
            };
            if block.styles.iter().all(|style| !style.is_drawable()) {
                paint_text_placeholder(pixmap, node);
                return;
            }
            paint_text(pixmap, node, &block);
        }
        PaintContent::Image {
            src,
            fit,
            object_position,
            image_rendering,
        } => paint_image(
            pixmap,
            node,
            src,
            ImageStyle {
                fit: fit.as_deref(),
                object_position: object_position.as_deref(),
                rendering: image_rendering.as_deref(),
                crop: None,
            },
            asset_cache,
            fonts,
        ),
    }
}

/// The text properties every painter needs, kept together so the painting
/// entry points do not thread seven parallel arguments each.
/// One text style resolved to everything painting needs: a face to draw with,
/// a colour, and the metrics that position it.
struct RunStyle<'a> {
    /// The declared face, when the document's fonts resolved.
    face: Option<&'a FontFace>,
    /// The host's default font, used when the declared face is missing.
    fallback: Option<&'a Font>,
    color: Option<Color>,
    font_size: f32,
    line_height: f32,
    letter_spacing: f32,
    axes: FontAxes,
    /// Whether glyphs are antialiased, from `font-smoothing`.
    anti_alias: bool,
    /// Extra advance on each space, from `word-spacing`.
    word_spacing: f32,
    /// Pixels this run rides above the line's shared baseline.
    baseline_shift: f32,
    /// The rule drawn through this run, if any.
    decoration: Option<TextDecoration>,
}

impl<'a> RunStyle<'a> {
    fn resolve(
        segment: &TextSegment,
        node: &SceneNode,
        fallback: Option<&'a Font>,
        fonts: Option<&'a FontStore>,
    ) -> Self {
        // `face_or_default` rather than `get`: a run whose family never
        // resolved draws with the host's UI font, which is what kit gets from
        // the browser. It is also what layout measured the run with, so the
        // glyphs land in the box that was reserved for them.
        let face = fonts.and_then(|fonts| {
            fonts.face_or_default(
                segment.font_family.as_deref(),
                segment.font_weight.as_deref(),
                segment.font_style.as_deref(),
            )
        });

        Self {
            face,
            fallback,
            // A segment inherits the node's fill when it declares no colour of
            // its own; `node.opacity` applies either way.
            color: segment
                .color
                .as_deref()
                .or(node.fill_color())
                .and_then(|fill| parse_color(fill, draw_opacity(node))),
            font_size: segment.font_size,
            // `normal` becomes the face's own metric here, through the same
            // trait layout used, so the two agree on the line box.
            line_height: segment.line_height.unwrap_or_else(|| match fonts {
                Some(fonts) => fonts.normal_line_height(
                    segment.font_family.as_deref(),
                    segment.font_weight.as_deref(),
                    segment.font_style.as_deref(),
                    segment.font_size,
                ),
                None => segment.font_size * APPROX_LINE_HEIGHT_RATIO,
            }),
            letter_spacing: segment.letter_spacing,
            axes: FontAxes::from_style_with_variation(
                segment.font_stretch.as_deref(),
                segment.font_optical_sizing.as_deref(),
                segment.font_variation.as_deref(),
                segment.font_size,
            ),
            // `none` asks for hard edges. The other two values are both
            // grayscale antialiasing here; subpixel needs the target's own
            // stripe order, which a PNG has no business assuming.
            //
            // `text-rendering="optimizeSpeed"` asks for the same hard edges
            // from the other direction — it is the node saying it would
            // rather have the pixels cheaply — so either one turns smoothing
            // off and neither can turn the other back on.
            anti_alias: segment.font_smoothing.as_deref() != Some("none")
                && !optimizes_for_speed(node),
            word_spacing: segment.word_spacing,
            baseline_shift: segment.baseline_shift,
            decoration: segment.decoration.clone(),
        }
    }

    /// Where the rule sits, and how thick, before the document's overrides.
    ///
    /// Both come from the face when it declares them: an underline that
    /// ignores the font sits at the wrong depth for anything but the size it
    /// was tuned for, and clears descenders differently in every family.
    fn decoration_metrics(&self, line: DecorationLine) -> (f32, f32) {
        match (self.face, line) {
            (Some(face), DecorationLine::Underline) => face.underline_metrics(self.font_size),
            (Some(face), DecorationLine::Strikethrough) => face.strikeout_metrics(self.font_size),
            // No face means no metrics; these are the same proportions
            // `FontFace` falls back to.
            (None, DecorationLine::Underline) => (self.font_size * 0.1, self.font_size / 14.0),
            (None, DecorationLine::Strikethrough) => {
                (self.font_size * 0.72 * 0.5, self.font_size / 14.0)
            }
        }
    }

    fn draw_decoration(
        &self,
        pixmap: &mut Pixmap,
        text: &str,
        from_x: f32,
        to_x: f32,
        baseline: f32,
    ) {
        let Some(decoration) = &self.decoration else {
            return;
        };
        let Some(color) = decoration
            .color
            .as_deref()
            .and_then(|value| parse_color(value, 1.0))
            .or(self.color)
        else {
            return;
        };
        if to_x <= from_x {
            return;
        }

        let (offset, natural_thickness) = self.decoration_metrics(decoration.line);
        let thickness = decoration.thickness.unwrap_or(natural_thickness).max(0.5);
        // `text-underline-offset` moves an underline only; a strikethrough is
        // placed from the font's own strikeout position.
        let y = match decoration.line {
            DecorationLine::Underline => baseline + decoration.offset.unwrap_or(offset),
            DecorationLine::Strikethrough => baseline - offset,
        };

        let gaps = if decoration.skip_ink && decoration.line == DecorationLine::Underline {
            self.ink_crossings(text, from_x, baseline, y, thickness)
        } else {
            Vec::new()
        };

        for (start, end) in spans_outside(from_x, to_x, &gaps) {
            self.stroke_decoration(
                pixmap,
                decoration,
                Rule {
                    from_x: start,
                    to_x: end,
                    y,
                    thickness,
                    color,
                },
            );
        }
    }

    fn stroke_decoration(&self, pixmap: &mut Pixmap, decoration: &TextDecoration, rule: Rule) {
        let Rule {
            from_x,
            to_x,
            y,
            thickness,
            color,
        } = rule;
        let mut paint = Paint {
            anti_alias: self.anti_alias,
            ..Default::default()
        };
        paint.set_color(color);

        // A solid rule is a filled rectangle rather than a stroked line: at
        // one physical pixel a stroke straddles the row and comes out grey.
        if decoration.style == DecorationStyle::Solid {
            fill_rule_rect(pixmap, &paint, from_x, y, to_x - from_x, thickness);
            return;
        }
        if decoration.style == DecorationStyle::Double {
            // CSS draws two rules of the declared thickness, one gap apart.
            let gap = thickness.max(1.0);
            fill_rule_rect(pixmap, &paint, from_x, y, to_x - from_x, thickness);
            fill_rule_rect(
                pixmap,
                &paint,
                from_x,
                y + thickness + gap,
                to_x - from_x,
                thickness,
            );
            return;
        }

        let mut stroke = Stroke {
            width: thickness,
            line_cap: LineCap::Butt,
            ..Default::default()
        };
        let path = match decoration.style {
            DecorationStyle::Wavy => wavy_path(from_x, to_x, y, thickness),
            _ => {
                stroke.dash = match decoration.style {
                    // Dots are round, and spaced by their own diameter.
                    DecorationStyle::Dotted => {
                        stroke.line_cap = LineCap::Round;
                        StrokeDash::new(vec![0.01, thickness * 2.0], 0.0)
                    }
                    _ => StrokeDash::new(vec![thickness * 3.0, thickness * 2.0], 0.0),
                };
                let mut builder = PathBuilder::new();
                builder.move_to(from_x, y + thickness / 2.0);
                builder.line_to(to_x, y + thickness / 2.0);
                builder.finish()
            }
        };
        if let Some(path) = path {
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    fn is_drawable(&self) -> bool {
        self.color.is_some() && (self.face.is_some() || self.fallback.is_some())
    }

    fn width(&self, text: &str) -> f32 {
        let base = match (self.face, self.fallback) {
            (Some(face), _) => face.text_width(text, self.font_size, &self.axes),
            (None, Some(font)) => text_width(font, text, self.font_size),
            (None, None) => text.chars().count() as f32 * self.font_size * 0.55,
        };
        base + text.chars().count() as f32 * self.letter_spacing
            + self.spaces(text) * self.word_spacing
    }

    /// How many space characters a string carries, for `word-spacing`.
    fn spaces(&self, text: &str) -> f32 {
        text.chars().filter(|ch| *ch == ' ').count() as f32
    }

    /// The extra advance a single character earns from `word-spacing`.
    fn space_advance(&self, ch: char) -> f32 {
        if ch == ' ' {
            self.word_spacing
        } else {
            0.0
        }
    }

    /// How much `leading-trim` takes off the top of the block.
    ///
    /// This is `FontFace::leading_trim`, the same one `TextMeasurer` reaches,
    /// so a trimmed box is sized and drawn to the same edge.
    fn leading_trim(&self, line_height: f32) -> f32 {
        match (self.face, self.fallback) {
            (Some(face), _) => face.leading_trim(self.font_size, line_height),
            // The host's default font has no `capHeight` reachable through
            // fontdue, so the trim uses the same ratio the approximate
            // measurer does — and stays a trim rather than silently nothing.
            (None, Some(font)) => (fontdue_baseline_offset(font, self.font_size, line_height)
                - self.font_size * crate::layout::CAP_HEIGHT_RATIO)
                .max(0.0),
            (None, None) => 0.0,
        }
    }

    /// The face's reach above and below the baseline, as positive distances.
    fn ascent_descent(&self) -> (f32, f32) {
        match (self.face, self.fallback) {
            (Some(face), _) => face.ascent_descent(self.font_size, &self.axes),
            (None, Some(font)) => font
                .horizontal_line_metrics(self.font_size)
                .map(|metrics| (metrics.ascent, -metrics.descent))
                .unwrap_or((self.font_size * 0.8, self.font_size * 0.2)),
            (None, None) => (self.font_size * 0.8, self.font_size * 0.2),
        }
    }

    fn baseline_offset(&self, line_height: f32) -> f32 {
        match (self.face, self.fallback) {
            (Some(face), _) => face.baseline_offset(self.font_size, line_height, &self.axes),
            (None, Some(font)) => fontdue_baseline_offset(font, self.font_size, line_height),
            (None, None) => self.font_size,
        }
    }

    /// Draws `text` from `cursor_x`, advancing it past the run.
    fn draw(&self, pixmap: &mut Pixmap, text: &str, cursor_x: &mut f32, baseline: f32) {
        let Some(color) = self.color else {
            return;
        };

        if let Some(face) = self.face {
            if let Some(ttf_face) = face.variable_face(&self.axes) {
                self.draw_outlines(pixmap, &ttf_face, face, text, cursor_x, baseline, color);
                return;
            }
        }

        let font = self.face.map(FontFace::fallback).or(self.fallback);
        if let Some(font) = font {
            self.draw_bitmaps(pixmap, font, text, cursor_x, baseline, color);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_outlines(
        &self,
        pixmap: &mut Pixmap,
        ttf_face: &ttf_parser::Face<'_>,
        face: &FontFace,
        text: &str,
        cursor_x: &mut f32,
        baseline: f32,
        color: Color,
    ) {
        let scale = self.font_size / ttf_face.units_per_em() as f32;
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = self.anti_alias;

        // Shaped, so the glyphs drawn and the distance between them are the
        // face's own answer — the same one measurement asked for. Drawing
        // per character here while layout measured a shaped run would size a
        // box to one width and fill it to another.
        let shaped = face.shape(text, self.font_size, &self.axes);
        let Some(shaped) = shaped else {
            self.draw_outlines_unshaped(pixmap, ttf_face, face, text, cursor_x, baseline, &paint);
            return;
        };
        let spans = crate::fonts::cluster_char_counts(&shaped, text);

        for (glyph, (chars, spaces)) in shaped.iter().zip(spans) {
            let mut builder =
                GlyphPathBuilder::new(*cursor_x + glyph.x_offset, baseline - glyph.y_offset, scale);
            ttf_face.outline_glyph(ttf_parser::GlyphId(glyph.glyph_id), &mut builder);
            if let Some(path) = builder.finish() {
                pixmap.fill_path(
                    &path,
                    &paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }

            // Spacing is per character, counted off the source text, so a
            // ligature carries the spacing of everything it replaced.
            *cursor_x += glyph.x_advance
                + chars as f32 * self.letter_spacing
                + spaces as f32 * self.word_spacing;
        }
    }

    /// The pre-shaping path, kept for a face rustybuzz will not parse.
    #[allow(clippy::too_many_arguments)]
    fn draw_outlines_unshaped(
        &self,
        pixmap: &mut Pixmap,
        ttf_face: &ttf_parser::Face<'_>,
        face: &FontFace,
        text: &str,
        cursor_x: &mut f32,
        baseline: f32,
        paint: &Paint<'_>,
    ) {
        let scale = self.font_size / ttf_face.units_per_em() as f32;
        for ch in text.chars() {
            let Some(glyph) = ttf_face.glyph_index(ch) else {
                *cursor_x += face.fallback().metrics(ch, self.font_size).advance_width
                    + self.letter_spacing
                    + self.space_advance(ch);
                continue;
            };

            let mut builder = GlyphPathBuilder::new(*cursor_x, baseline, scale);
            ttf_face.outline_glyph(glyph, &mut builder);
            if let Some(path) = builder.finish() {
                pixmap.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
            }

            *cursor_x += ttf_face
                .glyph_hor_advance(glyph)
                .map(|advance| advance as f32 * scale)
                .unwrap_or_else(|| face.fallback().metrics(ch, self.font_size).advance_width)
                + self.letter_spacing
                + self.space_advance(ch);
        }
    }

    fn draw_bitmaps(
        &self,
        pixmap: &mut Pixmap,
        font: &Font,
        text: &str,
        cursor_x: &mut f32,
        baseline: f32,
        color: Color,
    ) {
        for ch in text.chars() {
            let (metrics, bitmap) = font.rasterize(ch, self.font_size);
            draw_glyph_bitmap(
                pixmap,
                *cursor_x + metrics.xmin as f32,
                baseline - metrics.ymin as f32 - metrics.height as f32,
                metrics.width,
                metrics.height,
                &bitmap,
                color,
                self.anti_alias,
            );
            *cursor_x += metrics.advance_width + self.letter_spacing + self.space_advance(ch);
        }
    }
}

/// The block-level text properties, kept together rather than threaded as
/// four more arguments through a function that already takes eight.
#[derive(Debug, Clone, Copy, Default)]
struct BlockStyle<'a> {
    list_marker: Option<&'a str>,
    list_indent: f32,
    vertical_align: Option<&'a str>,
    leading_trim: bool,
}

/// A text node's runs, the styles they resolve to, and how the block is set:
/// everything laying its lines out needs.
struct TextBlock<'a> {
    styles: Vec<RunStyle<'a>>,
    runs: Vec<text::Run>,
    max_lines: Option<usize>,
    truncate: bool,
    text_align: Option<&'a str>,
    wrap: text::WrapOptions,
    block: BlockStyle<'a>,
}

impl<'a> TextBlock<'a> {
    /// `None` when the node is not text.
    fn of(
        node: &'a SceneNode,
        font: Option<&'a Font>,
        fonts: Option<&'a FontStore>,
    ) -> Option<Self> {
        let PaintContent::Text {
            segments,
            max_lines,
            truncate,
            text_align,
            white_space,
            text_wrap,
            word_break,
            paragraph_indent,
            list_marker,
            list_indent,
            vertical_align,
            leading_trim,
            ..
        } = &node.content
        else {
            return None;
        };
        Some(Self {
            styles: segments
                .iter()
                .map(|segment| RunStyle::resolve(segment, node, font, fonts))
                .collect(),
            runs: segments
                .iter()
                .enumerate()
                .map(|(index, segment)| text::Run {
                    text: segment.value.clone(),
                    style: index,
                })
                .collect(),
            max_lines: *max_lines,
            truncate: *truncate,
            text_align: text_align.as_deref(),
            wrap: text::WrapOptions::new(
                white_space.as_deref(),
                text_wrap.as_deref(),
                word_break.as_deref(),
                *paragraph_indent,
            ),
            block: BlockStyle {
                list_marker: list_marker.as_deref(),
                list_indent: *list_indent,
                vertical_align: vertical_align.as_deref(),
                leading_trim: leading_trim.is_some(),
            },
        })
    }
}

/// One line of a text block, placed: where its box and baseline are, where its
/// runs start, and the list marker on the first line.
struct PlacedLine {
    top: f32,
    height: f32,
    baseline: f32,
    /// Where the first run starts, after alignment and the first line's indent.
    x: f32,
    marker: Option<f32>,
    runs: text::Line,
}

/// Wraps and places a text block's lines in the node's box. Painting draws
/// these, and editors put a caret on them, so the two never disagree.
fn place_text_lines(node: &SceneNode, text: &TextBlock<'_>) -> Vec<PlacedLine> {
    let styles = &text.styles;
    let block = text.block;
    let mut wrap = text.wrap;
    let measure = |run_text: &str, style: usize| styles[style].width(run_text);

    // The marker sits on the first line ahead of the text, so it takes room
    // there exactly as an indent does — and is drawn in that room below.
    let marker_width = block.list_marker.map_or(0.0, |marker| measure(marker, 0));
    wrap.indent += marker_width;

    // The whole block moves right by the list indent, and has that much less
    // room to wrap in.
    let left = node.bounds.x + block.list_indent;
    let width = (node.bounds.width - block.list_indent).max(0.0);

    let mut lines = text::wrap_runs(&text.runs, Some(width), &measure, wrap);
    text::apply_line_limit_and_ellipsis(&mut lines, text.max_lines, text.truncate, width, &measure);

    // `vertical-align` places a block shorter than its box, so the block's own
    // height has to be known before the first line is drawn.
    let line_heights: Vec<f32> = lines
        .iter()
        .map(|line| {
            line.iter()
                .map(|run| styles[run.style].line_height)
                .fold(0.0_f32, f32::max)
                .max(styles.first().map_or(0.0, |style| style.line_height))
        })
        .collect();
    let block_height: f32 = line_heights.iter().sum();
    let slack = (node.bounds.height - block_height).max(0.0);

    let max_y = node.bounds.y + node.bounds.height;
    let mut line_top = node.bounds.y
        + match block.vertical_align {
            Some("center") | Some("middle") => slack / 2.0,
            Some("bottom") => slack,
            _ => 0.0,
        };

    let mut placed = Vec::new();
    for (index, line) in lines.into_iter().enumerate() {
        // The tallest run on the line sets the line box and the shared
        // baseline, so a larger segment is not clipped by its neighbours.
        let tallest = line
            .iter()
            .map(|run| run.style)
            .max_by(|a, b| styles[*a].font_size.total_cmp(&styles[*b].font_size))
            .unwrap_or(0);
        let line_height = line
            .iter()
            .map(|run| styles[run.style].line_height)
            .fold(0.0_f32, f32::max)
            .max(styles[tallest].line_height);
        // `leading-trim` takes the half-leading off the top of the block, so
        // the first line's cap height sits on the box's top edge instead of
        // half a line below it.
        let trim = if block.leading_trim && index == 0 {
            styles[tallest].leading_trim(line_height)
        } else {
            0.0
        };
        let baseline = line_top + styles[tallest].baseline_offset(line_height) - trim;

        if baseline - styles[tallest].font_size > max_y {
            break;
        }

        // The indent is part of the first line, so alignment sees a line that
        // is that much wider and the text starts that much further in.
        let indent = if index == 0 { wrap.indent } else { 0.0 };
        let line_width = text::line_width(&line, &measure) + indent;
        let start = aligned_text_x(left, width, line_width, text.text_align);

        placed.push(PlacedLine {
            top: line_top,
            height: line_height - trim,
            baseline,
            x: start + indent,
            // The marker is drawn in the room the indent reserved for it,
            // ahead of the first line's own indent.
            marker: (index == 0 && block.list_marker.is_some())
                .then_some(start + indent - marker_width),
            runs: line,
        });
        line_top += line_height - trim;
    }
    placed
}

fn paint_text(pixmap: &mut Pixmap, node: &SceneNode, text: &TextBlock<'_>) {
    let styles = &text.styles;
    for line in place_text_lines(node, text) {
        if let (Some(mut marker_x), Some(marker)) = (line.marker, text.block.list_marker) {
            styles[0].draw(pixmap, marker, &mut marker_x, line.baseline);
        }
        let mut cursor_x = line.x;
        for run in &line.runs {
            let style = &styles[run.style];
            // A shifted run rides above the line's shared baseline without
            // moving anything else on it.
            let run_baseline = line.baseline - style.baseline_shift;
            let run_start = cursor_x;
            style.draw(pixmap, &run.text, &mut cursor_x, run_baseline);
            // Drawn after the glyphs, so a rule that overlaps them sits on
            // top the way an underline does in every other engine.
            style.draw_decoration(pixmap, &run.text, run_start, cursor_x, run_baseline);
        }
    }
}

/// One line of a text node as drawn, in document pixels: its box, its
/// baseline, the characters on it, and where a caret goes before each of them
/// and after the last.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TextLineGeometry {
    pub top: f32,
    pub height: f32,
    pub baseline: f32,
    /// How far the line's glyphs reach above and below the baseline: the
    /// span of a caret, which a tall line-height would otherwise stretch.
    pub ascent: f32,
    pub descent: f32,
    pub text: String,
    /// `text.chars().count() + 1` positions, left to right.
    pub carets: Vec<f32>,
}

/// Where a horizontal text node's lines and characters are, as painting places
/// them: what an editor needs to draw a caret and a selection over the
/// renderer's own text. `None` for anything else, and for vertical text.
pub fn text_line_geometry(
    node: &SceneNode,
    fonts: Option<&FontStore>,
) -> Option<Vec<TextLineGeometry>> {
    if vertical_writing_mode(node).is_some() {
        return None;
    }
    let block = TextBlock::of(node, default_font(), fonts)?;
    let lines = place_text_lines(node, &block)
        .into_iter()
        .map(|line| {
            let (ascent, descent) = line
                .runs
                .iter()
                .map(|run| block.styles[run.style].ascent_descent())
                .chain(block.styles.first().map(RunStyle::ascent_descent))
                .fold((0.0_f32, 0.0_f32), |(a, d), (ra, rd)| {
                    (a.max(ra), d.max(rd))
                });
            let mut text = String::new();
            let mut carets = vec![line.x];
            let mut cursor = line.x;
            for run in &line.runs {
                let style = &block.styles[run.style];
                for (end, ch) in run
                    .text
                    .char_indices()
                    .map(|(at, ch)| (at + ch.len_utf8(), ch))
                {
                    carets.push(cursor + style.width(&run.text[..end]));
                    text.push(ch);
                }
                cursor += style.width(&run.text);
            }
            TextLineGeometry {
                top: line.top,
                height: line.height,
                baseline: line.baseline,
                ascent,
                descent,
                text,
                carets,
            }
        })
        .collect();
    Some(lines)
}

/// The face undeclared text falls back to, read from disk once per process
/// rather than once per paint: it is a system UI font, several megabytes, and
/// parsing it cost more than painting a small screen.
fn default_font() -> Option<&'static Font> {
    static DEFAULT_FONT: std::sync::OnceLock<Option<Font>> = std::sync::OnceLock::new();
    DEFAULT_FONT.get_or_init(load_default_font).as_ref()
}

fn load_default_font() -> Option<Font> {
    let candidates = [
        "/System/Library/Fonts/SFNS.ttf",
        "/System/Library/Fonts/SFCompact.ttf",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
        "/System/Library/Fonts/Supplemental/Verdana.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ];

    candidates.iter().find_map(|path| {
        let bytes = fs::read(path).ok()?;
        Font::from_bytes(bytes, FontSettings::default()).ok()
    })
}

/// One span of a decoration: where it runs, how thick, and in what colour.
///
/// `skip-ink` turns a single decoration into several of these, so the geometry
/// travels together rather than as five parallel arguments.
#[derive(Clone, Copy)]
struct Rule {
    from_x: f32,
    to_x: f32,
    y: f32,
    thickness: f32,
    color: Color,
}

/// Fills the rule's rectangle, clipped to the pixmap.
fn fill_rule_rect(pixmap: &mut Pixmap, paint: &Paint<'_>, x: f32, y: f32, width: f32, height: f32) {
    if let Some(rect) = Rect::from_xywh(x, y, width, height.max(0.5)) {
        pixmap.fill_rect(rect, paint, Transform::identity(), None);
    }
}

/// A sine wave along the rule, for `decoration-style="wavy"`.
///
/// The amplitude and period follow the thickness so the wave keeps its shape
/// as the text grows, rather than flattening out at larger sizes.
fn wavy_path(from_x: f32, to_x: f32, y: f32, thickness: f32) -> Option<tiny_skia::Path> {
    let amplitude = thickness * 1.5;
    let period = thickness * 6.0;
    let middle = y + thickness / 2.0;

    let mut builder = PathBuilder::new();
    builder.move_to(from_x, middle);
    // Quarter-period steps, which is dense enough that the line reads as a
    // curve without building a path per pixel.
    let step = (period / 4.0).max(0.5);
    let mut x = from_x;
    while x < to_x {
        let next = (x + step).min(to_x);
        let phase = (next - from_x) / period * std::f32::consts::TAU;
        builder.line_to(next, middle + phase.sin() * amplitude);
        x = next;
    }
    builder.finish()
}

/// The spans of `from_x..to_x` left over once `gaps` are removed.
///
/// Gaps arrive in ascending order and may overlap; the rule is drawn in
/// whatever is left, which is what `skip-ink` amounts to.
fn spans_outside(from_x: f32, to_x: f32, gaps: &[(f32, f32)]) -> Vec<(f32, f32)> {
    let mut spans = Vec::new();
    let mut cursor = from_x;
    for &(start, end) in gaps {
        if start > cursor {
            spans.push((cursor, start.min(to_x)));
        }
        cursor = cursor.max(end);
        if cursor >= to_x {
            return spans;
        }
    }
    if cursor < to_x {
        spans.push((cursor, to_x));
    }
    spans
}

/// Collects the horizontal ranges where glyphs cross the underline.
///
/// This is the part `skip-ink` needs that kit could not do: it wants the
/// glyph's shape, not its box. A `y` that dips into a descender has to break
/// the rule; the same `y` under an `x` must not.
///
/// The outline is walked and every segment that spans the rule's band
/// contributes the x range it crosses, widened slightly so the rule clears the
/// stroke rather than touching it.
impl RunStyle<'_> {
    /// Takes the baseline and the rule's own row, both in pixmap coordinates,
    /// and converts to the baseline-relative frame itself.
    ///
    /// It does the subtraction rather than trusting the caller because getting
    /// that one step wrong is silent: the band never meets the outline, no
    /// crossing is ever found, and `skip-ink` simply does nothing.
    fn ink_crossings(
        &self,
        text: &str,
        from_x: f32,
        baseline: f32,
        rule_y: f32,
        thickness: f32,
    ) -> Vec<(f32, f32)> {
        let below_baseline = rule_y - baseline;
        let Some(face) = self.face else {
            return Vec::new();
        };
        let Some(ttf_face) = face.variable_face(&self.axes) else {
            return Vec::new();
        };

        let scale = self.font_size / ttf_face.units_per_em() as f32;
        let top = below_baseline - thickness * 0.5;
        let bottom = below_baseline + thickness * 1.5;
        let clearance = thickness.max(1.0);

        let mut gaps: Vec<(f32, f32)> = Vec::new();
        let mut cursor = from_x;
        for ch in text.chars() {
            if let Some(glyph) = ttf_face.glyph_index(ch) {
                let mut probe = InkProbe::new(cursor, scale, top, bottom);
                ttf_face.outline_glyph(glyph, &mut probe);
                if let Some((start, end)) = probe.crossing {
                    gaps.push((start - clearance, end + clearance));
                }
                cursor += ttf_face
                    .glyph_hor_advance(glyph)
                    .map(|advance| advance as f32 * scale)
                    .unwrap_or_else(|| face.fallback().metrics(ch, self.font_size).advance_width)
                    + self.letter_spacing
                    + self.space_advance(ch);
            } else {
                cursor += face.fallback().metrics(ch, self.font_size).advance_width
                    + self.letter_spacing
                    + self.space_advance(ch);
            }
        }

        gaps.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        gaps
    }
}

/// Finds where one glyph's outline enters the underline's band.
///
/// Outline coordinates are in font units with y running up, so the band is
/// converted per point rather than the other way round. Curve control points
/// are treated as on-curve: a control point outside the band cannot pull the
/// curve far enough in to matter at underline thickness, and this keeps the
/// probe to one pass with no flattening.
struct InkProbe {
    origin_x: f32,
    scale: f32,
    top: f32,
    bottom: f32,
    crossing: Option<(f32, f32)>,
}

impl InkProbe {
    fn new(origin_x: f32, scale: f32, top: f32, bottom: f32) -> Self {
        Self {
            origin_x,
            scale,
            top,
            bottom,
            crossing: None,
        }
    }

    /// `y` here is a baseline-relative distance downward, matching `top` and
    /// `bottom`, which are measured from the same baseline.
    fn visit(&mut self, x: f32, y: f32) {
        let px = self.origin_x + x * self.scale;
        let py = -y * self.scale;
        if py < self.top || py > self.bottom {
            return;
        }
        self.crossing = Some(match self.crossing {
            None => (px, px),
            Some((start, end)) => (start.min(px), end.max(px)),
        });
    }
}

impl OutlineBuilder for InkProbe {
    fn move_to(&mut self, x: f32, y: f32) {
        self.visit(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.visit(x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.visit(x1, y1);
        self.visit(x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.visit(x1, y1);
        self.visit(x2, y2);
        self.visit(x, y);
    }
    fn close(&mut self) {}
}

fn fontdue_baseline_offset(font: &Font, font_size: f32, line_height: f32) -> f32 {
    font.horizontal_line_metrics(font_size)
        .map(|metrics| {
            let content_height = metrics.ascent - metrics.descent;
            ((line_height - content_height) / 2.0) + metrics.ascent
        })
        .unwrap_or(font_size)
}

fn aligned_text_x(x: f32, width: f32, text_width: f32, align: Option<&str>) -> f32 {
    match align {
        Some("right") => x + (width - text_width).max(0.0),
        Some("center") | Some("middle") => x + ((width - text_width).max(0.0) / 2.0),
        _ => x,
    }
}

struct GlyphPathBuilder {
    builder: PathBuilder,
    offset_x: f32,
    baseline: f32,
    scale: f32,
}

impl GlyphPathBuilder {
    fn new(offset_x: f32, baseline: f32, scale: f32) -> Self {
        Self {
            builder: PathBuilder::new(),
            offset_x,
            baseline,
            scale,
        }
    }

    fn finish(self) -> Option<tiny_skia::Path> {
        self.builder.finish()
    }

    fn x(&self, x: f32) -> f32 {
        self.offset_x + x * self.scale
    }

    fn y(&self, y: f32) -> f32 {
        self.baseline - y * self.scale
    }
}

impl OutlineBuilder for GlyphPathBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.builder.move_to(self.x(x), self.y(y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.builder.line_to(self.x(x), self.y(y));
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.builder
            .quad_to(self.x(x1), self.y(y1), self.x(x), self.y(y));
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.builder.cubic_to(
            self.x(x1),
            self.y(y1),
            self.x(x2),
            self.y(y2),
            self.x(x),
            self.y(y),
        );
    }

    fn close(&mut self) {
        self.builder.close();
    }
}

fn text_width(font: &Font, value: &str, font_size: f32) -> f32 {
    value
        .chars()
        .map(|ch| font.metrics(ch, font_size).advance_width)
        .sum()
}

#[allow(clippy::too_many_arguments)]
fn draw_glyph_bitmap(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: usize,
    height: usize,
    bitmap: &[u8],
    color: Color,
    anti_alias: bool,
) {
    let Some((r, g, b, base_a)) = color_to_rgba8(color) else {
        return;
    };

    for row in 0..height {
        for col in 0..width {
            let raw = bitmap[row * width + col];
            // Without smoothing a pixel is either in the glyph or out of it,
            // so the rasteriser's partial coverage is rounded to one or other.
            let coverage = if anti_alias {
                raw
            } else if raw >= 128 {
                255
            } else {
                0
            };
            if coverage == 0 {
                continue;
            }
            let alpha = ((coverage as u16 * base_a as u16) / 255) as u8;
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(r, g, b, alpha));
            paint.anti_alias = false;
            if let Some(rect) = Rect::from_xywh(x + col as f32, y + row as f32, 1.0, 1.0) {
                pixmap.fill_rect(rect, &paint, Transform::identity(), None);
            }
        }
    }
}

fn color_to_rgba8(color: Color) -> Option<(u8, u8, u8, u8)> {
    Some((
        (color.red() * 255.0).round() as u8,
        (color.green() * 255.0).round() as u8,
        (color.blue() * 255.0).round() as u8,
        (color.alpha() * 255.0).round() as u8,
    ))
}

fn paint_text_placeholder(pixmap: &mut Pixmap, node: &SceneNode) {
    let color = node
        .fill_color()
        .and_then(|fill| parse_color(fill, draw_opacity(node)))
        .unwrap_or_else(|| Color::from_rgba8(20, 20, 20, 180));
    // 42% of the box, never thinner than 2px and never taller than the box
    // itself. Written as max-then-min rather than `clamp`, which panics when
    // its bounds cross — and they do cross, for any text box under 2px tall.
    let h = (node.bounds.height * 0.42)
        .max(2.0)
        .min(node.bounds.height.max(0.0));
    let y = node.bounds.y + (node.bounds.height - h) / 2.0;
    fill_rounded_rect(
        pixmap,
        node.bounds.x,
        y,
        node.bounds.width,
        h,
        h / 2.0,
        color,
    );
}

/// How an `<img>` is drawn into its box, beyond which bytes to draw.
#[derive(Debug, Clone, Copy, Default)]
struct ImageStyle<'a> {
    fit: Option<&'a str>,
    object_position: Option<&'a str>,
    rendering: Option<&'a str>,
    /// `x y w h` inside the node for an image fill's `fit="crop"`: the whole
    /// image is stretched to that box, and the node's outline cuts it.
    crop: Option<[f32; 4]>,
}

impl ImageStyle<'_> {
    /// Where the image sits in the leftover space, as a fraction per axis.
    ///
    /// CSS defaults `object-position` to `50% 50%`, which is the centring the
    /// fit modes did before this was read.
    fn alignment(&self) -> (f32, f32) {
        let Some(value) = self.object_position else {
            return (0.5, 0.5);
        };

        let mut parts = value.split_whitespace();
        let x = parts
            .next()
            .and_then(|part| position_fraction(part, Axis::Horizontal))
            .unwrap_or(0.5);
        let y = parts
            .next()
            .and_then(|part| position_fraction(part, Axis::Vertical))
            .unwrap_or(0.5);

        (x, y)
    }

    /// Resampling quality, from `image-rendering`.
    fn quality(&self) -> tiny_skia::FilterQuality {
        match self.rendering {
            // Both CSS values mean "do not smooth the pixels".
            Some("pixelated") | Some("crisp-edges") => tiny_skia::FilterQuality::Nearest,
            _ => tiny_skia::FilterQuality::Bilinear,
        }
    }
}

#[derive(Clone, Copy)]
enum Axis {
    Horizontal,
    Vertical,
}

/// One half of an `object-position`, as a fraction of the leftover space.
///
/// Only percentages and keywords are a fraction; a length has no denominator
/// here, so it is left to the caller's default rather than guessed at.
fn position_fraction(value: &str, axis: Axis) -> Option<f32> {
    match (value.trim(), axis) {
        ("left", Axis::Horizontal) | ("top", Axis::Vertical) => Some(0.0),
        ("right", Axis::Horizontal) | ("bottom", Axis::Vertical) => Some(1.0),
        ("center", _) => Some(0.5),
        (value, _) => value
            .strip_suffix('%')
            .and_then(|percentage| percentage.trim().parse::<f32>().ok())
            .map(|percentage| percentage / 100.0),
    }
}

fn paint_image(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    src: &str,
    style: ImageStyle<'_>,
    asset_cache: Option<&AssetCache>,
    fonts: Option<&FontStore>,
) {
    if let Some(cache) = asset_cache {
        match cache.resolve(src) {
            Ok(asset) => {
                if asset.media_type.as_deref() == Some("image/svg+xml")
                    || looks_like_svg(&asset.bytes)
                {
                    match render_svg_asset(pixmap, node, &asset.bytes, style, fonts) {
                        Ok(_) => return,
                        Err(err) => {
                            eprintln!("warning: failed to render SVG asset '{}': {}", src, err)
                        }
                    }
                } else {
                    match render_raster_asset(pixmap, node, &asset.bytes, style) {
                        Ok(_) => return,
                        Err(err) => eprintln!(
                            "warning: failed to decode/render raster asset '{}': {}",
                            src, err
                        ),
                    }
                }
            }
            Err(err) => {
                eprintln!("warning: failed to resolve asset '{}': {}", src, err);
            }
        }
    }

    if let Some(icon_name) = material_icon_name(src) {
        let color = icon_color(src).unwrap_or_else(|| Color::from_rgba8(180, 190, 200, 220));
        paint_material_icon(pixmap, node, icon_name, color);
        return;
    }

    paint_image_placeholder(pixmap, node);
}

fn render_raster_asset(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    bytes: &[u8],
    style: ImageStyle<'_>,
) -> Result<(), PaintError> {
    let img = image::load_from_memory(bytes).map_err(|err| PaintError::Asset(err.to_string()))?;
    let rgba = img.to_rgba8();
    // `image` decodes straight alpha; tiny-skia stores premultiplied. Skipping
    // this leaves transparent pixels too bright and haloes cut-out edges.
    let premultiplied = premultiply_rgba(rgba.as_raw());
    let img_pixmap = PixmapRef::from_bytes(&premultiplied, rgba.width(), rgba.height())
        .ok_or_else(|| PaintError::Asset("failed to create PixmapRef".to_owned()))?;

    let rx = node.bounds.x;
    let ry = node.bounds.y;
    let rw = node.bounds.width;
    let rh = node.bounds.height;

    let iw = rgba.width() as f32;
    let ih = rgba.height() as f32;

    // `object-position` decides where the image sits in whatever room the fit
    // mode leaves over. Centring is its default, which is what the fit modes
    // did on their own before it was read.
    let (align_x, align_y) = style.alignment();

    if style.fit == Some("tile") {
        // Repeated at its own size from the node's corner, as kit's
        // `background-repeat: repeat` with `background-size: auto` does.
        let shader = tiny_skia::Pattern::new(
            img_pixmap,
            tiny_skia::SpreadMode::Repeat,
            style.quality(),
            1.0,
            Transform::from_translate(rx, ry),
        );
        if let Some(path) = node_fill_path(node) {
            let paint = Paint {
                shader,
                anti_alias: true,
                ..Default::default()
            };
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
        return Ok(());
    }

    // A crop box places the whole image at `x y w h` inside the node, before
    // the node's outline cuts it; every other fit is the shared one.
    let (transform, needs_clip) = match style.crop {
        Some([x, y, w, h]) => (
            Transform::from_scale(w / iw, h / ih).post_translate(rx + x, ry + y),
            true,
        ),
        None => fit_transform(rx, ry, rw, rh, iw, ih, style.fit, align_x, align_y),
    };

    let mask = if needs_clip {
        create_clip_mask(pixmap.width(), pixmap.height(), node)
    } else {
        None
    };

    pixmap.draw_pixmap(
        0,
        0,
        img_pixmap,
        &PixmapPaint {
            quality: style.quality(),
            ..Default::default()
        },
        transform,
        mask.as_ref(),
    );

    Ok(())
}

fn premultiply_rgba(straight: &[u8]) -> Vec<u8> {
    let mut premultiplied = Vec::with_capacity(straight.len());
    for pixel in straight.as_chunks::<4>().0 {
        let alpha = pixel[3] as u32;
        for channel in &pixel[..3] {
            // Rounded `channel * alpha / 255`, which stays <= alpha and so is
            // always a valid premultiplied component.
            premultiplied.push(((*channel as u32 * alpha + 127) / 255) as u8);
        }
        premultiplied.push(pixel[3]);
    }
    premultiplied
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes)
        .map(|text| text.trim_start().starts_with("<svg"))
        .unwrap_or(false)
}

/// Where an image of `iw`x`ih` lands in the box at `rx,ry` sized `rw`x`rh`.
///
/// Shared by both decoders so `fit` means one thing: an SVG used to be scaled
/// to its box on each axis independently, which is `fill`, whatever the
/// document asked for. The flag says whether the result overflows the box and
/// so has to be clipped to it.
#[allow(clippy::too_many_arguments)]
fn fit_transform(
    rx: f32,
    ry: f32,
    rw: f32,
    rh: f32,
    iw: f32,
    ih: f32,
    fit: Option<&str>,
    align_x: f32,
    align_y: f32,
) -> (Transform, bool) {
    match fit.unwrap_or("fill") {
        "contain" => {
            let scale = (rw / iw).min(rh / ih);
            let dx = rx + (rw - iw * scale) * align_x;
            let dy = ry + (rh - ih * scale) * align_y;
            (
                Transform::from_scale(scale, scale).post_translate(dx, dy),
                false,
            )
        }
        "cover" => {
            let scale = (rw / iw).max(rh / ih);
            let dx = rx + (rw - iw * scale) * align_x;
            let dy = ry + (rh - ih * scale) * align_y;
            (
                Transform::from_scale(scale, scale).post_translate(dx, dy),
                true,
            )
        }
        "crop" | "none" => {
            let dx = rx + (rw - iw) * align_x;
            let dy = ry + (rh - ih) * align_y;
            (Transform::from_translate(dx, dy), true)
        }
        _ => {
            // `fill` stretches to both edges, so there is no room left for
            // `object-position` to place it in.
            (
                Transform::from_scale(rw / iw, rh / ih).post_translate(rx, ry),
                false,
            )
        }
    }
}

/// Whether an SVG holds text, and so needs fonts to draw it.
///
/// Building a font database is the expensive part of drawing one, and the
/// overwhelming majority of SVGs here are icons with no text at all, so the
/// cheap check comes first.
fn svg_has_text(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|text| text.contains("<text"))
}

/// Parse options for an SVG, carrying fonts only when the SVG needs them.
///
/// usvg starts with an empty database and silently drops any text whose family
/// it cannot find, which is why SVG text did not draw at all. It is handed the
/// faces the document itself loaded — the only ones a browser-hosted WASM
/// build can reach, since there is no font directory there to scan.
fn svg_options(bytes: &[u8], fonts: Option<&FontStore>) -> resvg::usvg::Options<'static> {
    let mut options = resvg::usvg::Options::default();
    let Some(fonts) = fonts.filter(|_| svg_has_text(bytes)) else {
        return options;
    };

    let database = std::sync::Arc::make_mut(&mut options.fontdb);
    for file in fonts.face_files() {
        database.load_font_data(file.as_ref().clone());
    }

    let Some(family) = database
        .faces()
        .next()
        .and_then(|face| face.families.first())
        .map(|(name, _)| name.clone())
    else {
        return options;
    };

    // An SVG naming a family nothing here holds — `font-family="Helvetica"`,
    // say — falls back to the generic `serif`, and a generic resolves through
    // these names. fontdb points them at Times New Roman and friends, none of
    // which is loaded, so the query failed and the run was dropped without a
    // mark on the canvas. Pointing all five at a face that is loaded is what
    // makes the fallback land somewhere.
    database.set_serif_family(&family);
    database.set_sans_serif_family(&family);
    database.set_cursive_family(&family);
    database.set_fantasy_family(&family);
    database.set_monospace_family(&family);

    // And this is the family an SVG that names none of its own gets.
    options.font_family = family;

    options
}

fn render_svg_asset(
    pixmap: &mut Pixmap,
    node: &SceneNode,
    bytes: &[u8],
    style: ImageStyle<'_>,
    fonts: Option<&FontStore>,
) -> Result<(), PaintError> {
    let target_width = node.bounds.width.ceil().max(1.0) as u32;
    let target_height = node.bounds.height.ceil().max(1.0) as u32;
    let options = svg_options(bytes, fonts);
    let tree = resvg::usvg::Tree::from_data(bytes, &options)
        .map_err(|err| PaintError::Svg(err.to_string()))?;
    let svg_size = tree.size();

    let (align_x, align_y) = style.alignment();
    // The transform is worked out against the box's own origin, because the
    // SVG is drawn onto a pixmap of exactly that box: anything `cover` or
    // `crop` pushes outside is clipped by the edge of it.
    let (transform, _) = fit_transform(
        0.0,
        0.0,
        node.bounds.width,
        node.bounds.height,
        svg_size.width(),
        svg_size.height(),
        style.fit,
        align_x,
        align_y,
    );

    let mut icon_pixmap =
        Pixmap::new(target_width, target_height).ok_or(PaintError::Allocation {
            width: target_width,
            height: target_height,
        })?;

    resvg::render(&tree, transform, &mut icon_pixmap.as_mut());

    pixmap.draw_pixmap(
        node.bounds.x.round() as i32,
        node.bounds.y.round() as i32,
        icon_pixmap.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );

    Ok(())
}

fn paint_image_placeholder(pixmap: &mut Pixmap, node: &SceneNode) {
    let fill = Color::from_rgba8(255, 255, 255, 40);
    fill_rounded_rect(
        pixmap,
        node.bounds.x,
        node.bounds.y,
        node.bounds.width,
        node.bounds.height,
        node.radius.unwrap_or(4.0).min(8.0),
        fill,
    );

    let stroke = Border {
        width: 1.0,
        widths: BorderWidths::uniform(1.0),
        color: "#9aa4ad".to_owned(),
        style: "solid".to_owned(),
        align: "inside".to_owned(),
    };
    stroke_rounded_rect(pixmap, node, &stroke);

    let Some(color) = parse_color("#9aa4ad", 1.0) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;

    let cx = node.bounds.x + node.bounds.width / 2.0;
    let top = node.bounds.y + node.bounds.height * 0.24;
    let radius = (node.bounds.width.min(node.bounds.height) * 0.22).max(3.0);
    let stroke = Stroke {
        width: (node.bounds.width.min(node.bounds.height) * 0.09).clamp(1.0, 2.5),
        ..Stroke::default()
    };

    let mut question = PathBuilder::new();
    question.move_to(cx - radius * 0.55, top + radius * 0.45);
    question.cubic_to(
        cx - radius * 0.55,
        top - radius * 0.15,
        cx + radius * 0.75,
        top - radius * 0.18,
        cx + radius * 0.65,
        top + radius * 0.55,
    );
    question.cubic_to(
        cx + radius * 0.58,
        top + radius,
        cx,
        top + radius,
        cx,
        top + radius * 1.45,
    );
    if let Some(path) = question.finish() {
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }

    if let Some(dot) = PathBuilder::from_circle(
        cx,
        node.bounds.y + node.bounds.height * 0.74,
        stroke.width * 0.7,
    ) {
        pixmap.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

/// Paints the node's border stack, bottom entry first.
fn paint_border(pixmap: &mut Pixmap, node: &SceneNode) {
    for border in &node.borders {
        if border.widths.is_uniform() {
            stroke_rounded_rect(pixmap, node, border);
        } else {
            stroke_sided_border(pixmap, node, border);
        }
    }
}

/// Paints the node's outline: a stroke that sits outside the box, centred on
/// the edge pushed out by `outline-offset`.
///
/// Drawn after the borders, so an outline and a border on the same node stack
/// outwards in the order a reader expects.
fn paint_outline(pixmap: &mut Pixmap, node: &SceneNode) {
    let Some(outline) = &node.outline else {
        return;
    };
    if outline.width <= 0.0 {
        return;
    }
    let Some(color) = parse_color(&outline.color, draw_opacity(node)) else {
        return;
    };

    // The outline hugs the outside of the box, so its own width pushes it out
    // by half again on top of the offset.
    let inflate = outline.offset + outline.width / 2.0;
    let x = node.bounds.x - inflate;
    let y = node.bounds.y - inflate;
    let width = node.bounds.width + inflate * 2.0;
    let height = paint_height(node) + inflate * 2.0;

    let path = if node.tag == "ellipse" {
        ellipse_path(x, y, width, height)
    } else {
        // The outline follows the node's corners, growing with the box. A
        // square box keeps a square outline, as in CSS.
        let radius = match node.radius.filter(|radius| *radius > 0.0) {
            Some(radius) => (radius + inflate).max(0.0),
            None => 0.0,
        };
        smoothed_rect_path(x, y, width, height, radius, node.corner_smoothing)
    };
    let Some(path) = path else {
        return;
    };

    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    pixmap.stroke_path(
        &path,
        &paint,
        &Stroke {
            width: outline.width,
            ..Default::default()
        },
        Transform::identity(),
        None,
    );
}

fn fill_rounded_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
    color: Color,
) {
    fill_smoothed_rect(pixmap, x, y, width, height, radius, 0.0, color);
}

#[allow(clippy::too_many_arguments)]
fn fill_smoothed_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
    smoothing: f32,
    color: Color,
) {
    if width <= 0.0 || height <= 0.0 {
        return;
    }

    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;

    if (width - height).abs() < 0.01 && radius >= width / 2.0 {
        if let Some(path) = ellipse_path(x, y, width, height) {
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
        return;
    }

    if radius <= 0.0 {
        if let Some(rect) = Rect::from_xywh(x, y, width, height) {
            pixmap.fill_rect(rect, &paint, Transform::identity(), None);
        }
        return;
    }

    if let Some(path) = smoothed_rect_path(x, y, width, height, radius, smoothing) {
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

/// The dash pattern a border style strokes with, and the cap it needs.
///
/// `solid` — and anything the spec does not define — strokes unbroken, so it
/// gets no pattern at all rather than a pattern with no gaps.
///
/// The proportions match the ones text decorations already dash by, so a
/// dashed rule and a dashed border on the same document read as the same
/// dash rather than as two different ones.
fn border_dash(style: &str, width: f32) -> (Option<StrokeDash>, LineCap) {
    match style {
        // Dots are round, and spaced by their own diameter. The "on" length
        // is nearly zero because a round cap draws the dot itself.
        "dotted" => (
            StrokeDash::new(vec![0.01, width * 2.0], 0.0),
            LineCap::Round,
        ),
        "dashed" => (
            StrokeDash::new(vec![width * 3.0, width * 2.0], 0.0),
            LineCap::Butt,
        ),
        _ => (None, LineCap::Butt),
    }
}

fn stroke_rounded_rect(pixmap: &mut Pixmap, node: &SceneNode, border: &Border) {
    if border.width <= 0.0 || node.bounds.width <= 0.0 || node.bounds.height <= 0.0 {
        return;
    }
    let Some(color) = parse_color(&border.color, draw_opacity(node)) else {
        return;
    };

    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let (dash, line_cap) = border_dash(&border.style, border.width);
    let stroke = Stroke {
        width: border.width,
        dash,
        line_cap,
        ..Default::default()
    };

    let offset = match border.align.as_str() {
        "center" => 0.0,
        "outside" => -border.width / 2.0,
        _ => border.width / 2.0,
    };
    let delta_size = match border.align.as_str() {
        "center" => 0.0,
        "outside" => border.width,
        _ => -border.width,
    };

    if node.tag == "ellipse" {
        if let Some(path) = ellipse_path(
            node.bounds.x + offset,
            node.bounds.y + offset,
            (node.bounds.width + delta_size).max(0.0),
            (node.bounds.height + delta_size).max(0.0),
        ) {
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
        return;
    }

    if let Some(path) = smoothed_rect_path(
        node.bounds.x + offset,
        node.bounds.y + offset,
        (node.bounds.width + delta_size).max(0.0),
        (node.bounds.height + delta_size).max(0.0),
        node.radius.unwrap_or(0.0),
        node.corner_smoothing,
    ) {
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn stroke_sided_border(pixmap: &mut Pixmap, node: &SceneNode, border: &Border) {
    let Some(color) = parse_color(&border.color, draw_opacity(node)) else {
        return;
    };
    let x = node.bounds.x;
    let y = node.bounds.y;
    let w = node.bounds.width;
    let h = node.bounds.height;

    let align = border.align.as_str();

    if border.widths.top > 0.0 {
        let sw = border.widths.top;
        let dy = match align {
            "center" => 0.0,
            "outside" => -sw / 2.0,
            _ => sw / 2.0,
        };
        stroke_border_line(pixmap, x, y + dy, x + w, y + dy, sw, color, &border.style);
    }
    if border.widths.right > 0.0 {
        let sw = border.widths.right;
        let dx = match align {
            "center" => 0.0,
            "outside" => sw / 2.0,
            _ => -sw / 2.0,
        };
        stroke_border_line(
            pixmap,
            x + w + dx,
            y,
            x + w + dx,
            y + h,
            sw,
            color,
            &border.style,
        );
    }
    if border.widths.bottom > 0.0 {
        let sw = border.widths.bottom;
        let dy = match align {
            "center" => 0.0,
            "outside" => sw / 2.0,
            _ => -sw / 2.0,
        };
        stroke_border_line(
            pixmap,
            x,
            y + h + dy,
            x + w,
            y + h + dy,
            sw,
            color,
            &border.style,
        );
    }
    if border.widths.left > 0.0 {
        let sw = border.widths.left;
        let dx = match align {
            "center" => 0.0,
            "outside" => -sw / 2.0,
            _ => sw / 2.0,
        };
        stroke_border_line(pixmap, x + dx, y, x + dx, y + h, sw, color, &border.style);
    }
}

fn material_icon_name(src: &str) -> Option<&str> {
    let marker = "material-symbols/";
    let start = src.find(marker)? + marker.len();
    let end = src[start..].find(".svg")? + start;
    Some(&src[start..end])
}

fn icon_color(src: &str) -> Option<Color> {
    let query = src.split_once('?')?.1;
    let value = query
        .split('&')
        .find_map(|part| part.strip_prefix("color="))?
        .replace("%23", "#");
    parse_color(&value, 1.0)
}

fn paint_material_icon(pixmap: &mut Pixmap, node: &SceneNode, name: &str, color: Color) {
    let x = node.bounds.x;
    let y = node.bounds.y;
    let w = node.bounds.width;
    let h = node.bounds.height;
    let stroke_width = (w.min(h) * 0.1).clamp(1.4, 2.8);

    match name {
        "arrow-back-rounded" => {
            stroke_line(
                pixmap,
                x + w * 0.18,
                y + h * 0.5,
                x + w * 0.82,
                y + h * 0.5,
                stroke_width,
                color,
            );
            stroke_line(
                pixmap,
                x + w * 0.18,
                y + h * 0.5,
                x + w * 0.45,
                y + h * 0.22,
                stroke_width,
                color,
            );
            stroke_line(
                pixmap,
                x + w * 0.18,
                y + h * 0.5,
                x + w * 0.45,
                y + h * 0.78,
                stroke_width,
                color,
            );
        }
        "arrow-forward-rounded" => {
            stroke_line(
                pixmap,
                x + w * 0.18,
                y + h * 0.5,
                x + w * 0.82,
                y + h * 0.5,
                stroke_width,
                color,
            );
            stroke_line(
                pixmap,
                x + w * 0.82,
                y + h * 0.5,
                x + w * 0.55,
                y + h * 0.22,
                stroke_width,
                color,
            );
            stroke_line(
                pixmap,
                x + w * 0.82,
                y + h * 0.5,
                x + w * 0.55,
                y + h * 0.78,
                stroke_width,
                color,
            );
        }
        "keyboard-arrow-down-rounded" => {
            stroke_line(
                pixmap,
                x + w * 0.25,
                y + h * 0.38,
                x + w * 0.5,
                y + h * 0.62,
                stroke_width,
                color,
            );
            stroke_line(
                pixmap,
                x + w * 0.75,
                y + h * 0.38,
                x + w * 0.5,
                y + h * 0.62,
                stroke_width,
                color,
            );
        }
        "check-rounded" => {
            stroke_line(
                pixmap,
                x + w * 0.22,
                y + h * 0.52,
                x + w * 0.42,
                y + h * 0.72,
                stroke_width,
                color,
            );
            stroke_line(
                pixmap,
                x + w * 0.42,
                y + h * 0.72,
                x + w * 0.8,
                y + h * 0.28,
                stroke_width,
                color,
            );
        }
        "info-outline-rounded" | "help-outline-rounded" => {
            stroke_ellipse(
                pixmap,
                x + w * 0.12,
                y + h * 0.12,
                w * 0.76,
                h * 0.76,
                stroke_width,
                color,
            );
            if name == "info-outline-rounded" {
                fill_circle(
                    pixmap,
                    x + w * 0.5,
                    y + h * 0.32,
                    stroke_width * 0.65,
                    color,
                );
                stroke_line(
                    pixmap,
                    x + w * 0.5,
                    y + h * 0.45,
                    x + w * 0.5,
                    y + h * 0.7,
                    stroke_width,
                    color,
                );
            } else {
                stroke_line(
                    pixmap,
                    x + w * 0.38,
                    y + h * 0.38,
                    x + w * 0.5,
                    y + h * 0.25,
                    stroke_width,
                    color,
                );
                stroke_line(
                    pixmap,
                    x + w * 0.5,
                    y + h * 0.25,
                    x + w * 0.62,
                    y + h * 0.38,
                    stroke_width,
                    color,
                );
                stroke_line(
                    pixmap,
                    x + w * 0.62,
                    y + h * 0.38,
                    x + w * 0.5,
                    y + h * 0.54,
                    stroke_width,
                    color,
                );
                fill_circle(pixmap, x + w * 0.5, y + h * 0.7, stroke_width * 0.65, color);
            }
        }
        "signal-cellular-alt-rounded" => {
            fill_rounded_rect(
                pixmap,
                x + w * 0.18,
                y + h * 0.56,
                w * 0.14,
                h * 0.26,
                1.0,
                color,
            );
            fill_rounded_rect(
                pixmap,
                x + w * 0.42,
                y + h * 0.38,
                w * 0.14,
                h * 0.44,
                1.0,
                color,
            );
            fill_rounded_rect(
                pixmap,
                x + w * 0.66,
                y + h * 0.2,
                w * 0.14,
                h * 0.62,
                1.0,
                color,
            );
        }
        "wifi-rounded" => {
            stroke_arc_like(pixmap, x, y, w, h, 0.18, color, stroke_width);
            stroke_arc_like(pixmap, x, y, w, h, 0.36, color, stroke_width);
            fill_circle(
                pixmap,
                x + w * 0.5,
                y + h * 0.72,
                stroke_width * 0.85,
                color,
            );
        }
        "battery-full-alt-rounded" => {
            stroke_rect(
                pixmap,
                x + w * 0.12,
                y + h * 0.28,
                w * 0.68,
                h * 0.44,
                stroke_width,
                color,
            );
            fill_rounded_rect(
                pixmap,
                x + w * 0.8,
                y + h * 0.4,
                w * 0.08,
                h * 0.2,
                1.0,
                color,
            );
            fill_rounded_rect(
                pixmap,
                x + w * 0.22,
                y + h * 0.38,
                w * 0.48,
                h * 0.24,
                1.0,
                color,
            );
        }
        _ => paint_generic_icon(pixmap, node, color, stroke_width),
    }
}

fn paint_generic_icon(pixmap: &mut Pixmap, node: &SceneNode, color: Color, stroke_width: f32) {
    let x = node.bounds.x;
    let y = node.bounds.y;
    let w = node.bounds.width;
    let h = node.bounds.height;
    stroke_rounded_icon_rect(
        pixmap,
        x + w * 0.22,
        y + h * 0.2,
        w * 0.56,
        h * 0.6,
        stroke_width,
        color,
    );
    stroke_line(
        pixmap,
        x + w * 0.34,
        y + h * 0.38,
        x + w * 0.66,
        y + h * 0.38,
        stroke_width,
        color,
    );
}

/// One side of a border, dashed as its style asks.
///
/// Separate from [`stroke_line`] because most of that function's callers are
/// drawing icon geometry, which no border style has any business dashing.
#[allow(clippy::too_many_arguments)]
fn stroke_border_line(
    pixmap: &mut Pixmap,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    width: f32,
    color: Color,
    style: &str,
) {
    let mut builder = PathBuilder::new();
    builder.move_to(x1, y1);
    builder.line_to(x2, y2);
    let Some(path) = builder.finish() else {
        return;
    };

    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let (dash, line_cap) = border_dash(style, width);
    pixmap.stroke_path(
        &path,
        &paint,
        &Stroke {
            width,
            dash,
            line_cap,
            ..Default::default()
        },
        Transform::identity(),
        None,
    );
}

fn stroke_line(pixmap: &mut Pixmap, x1: f32, y1: f32, x2: f32, y2: f32, width: f32, color: Color) {
    let mut pb = PathBuilder::new();
    pb.move_to(x1, y1);
    pb.line_to(x2, y2);
    if let Some(path) = pb.finish() {
        stroke_path(pixmap, &path, width, color);
    }
}

fn stroke_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    stroke_width: f32,
    color: Color,
) {
    if let Some(path) = rounded_rect_path(x, y, width, height, stroke_width) {
        stroke_path(pixmap, &path, stroke_width, color);
    }
}

fn stroke_rounded_icon_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    stroke_width: f32,
    color: Color,
) {
    if let Some(path) = rounded_rect_path(x, y, width, height, width.min(height) * 0.08) {
        stroke_path(pixmap, &path, stroke_width, color);
    }
}

fn stroke_ellipse(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    stroke_width: f32,
    color: Color,
) {
    if let Some(path) = ellipse_path(x, y, width, height) {
        stroke_path(pixmap, &path, stroke_width, color);
    }
}

// Geometry parameters; grouping them would not make a call site clearer.
#[allow(clippy::too_many_arguments)]
fn stroke_arc_like(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    inset: f32,
    color: Color,
    stroke_width: f32,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(x + width * inset, y + height * 0.48);
    pb.quad_to(
        x + width * 0.5,
        y + height * (0.2 + inset * 0.25),
        x + width * (1.0 - inset),
        y + height * 0.48,
    );
    if let Some(path) = pb.finish() {
        stroke_path(pixmap, &path, stroke_width, color);
    }
}

fn stroke_path(pixmap: &mut Pixmap, path: &tiny_skia::Path, width: f32, color: Color) {
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        ..Default::default()
    };
    pixmap.stroke_path(path, &paint, &stroke, Transform::identity(), None);
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, radius: f32, color: Color) {
    fill_rounded_rect(
        pixmap,
        cx - radius,
        cy - radius,
        radius * 2.0,
        radius * 2.0,
        radius,
        color,
    );
}

pub(crate) fn rounded_rect_path(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
) -> Option<tiny_skia::Path> {
    smoothed_rect_path(x, y, width, height, radius, 0.0)
}

/// A rounded rectangle whose corners can be squircles.
///
/// `smoothing` is the `corner-smoothing` factor, 0 to 1. At 0 the corner is
/// the usual circular arc. Above it the curve leaves the edge earlier — it
/// reaches `radius * (1 + smoothing)` along each side — while still passing
/// the same distance from the corner. Spreading the same turn over a longer
/// run is what takes the curvature jump out of the join and reads as a
/// squircle; a corner that merely grew its radius would just look rounder.
///
/// The handle length that holds the corner distance fixed is
/// `4p/3 - kr`, where `p` is the reach and `k = 8(1 - 1/sqrt(2))/3`. At
/// `smoothing = 0` that is exactly the 0.5523 circular constant, so this stays
/// a plain rounded rectangle until smoothing is asked for.
///
/// One cubic per corner is an approximation of Figma's construction, which
/// flanks a shortened arc with two of them.
fn smoothed_rect_path(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
    smoothing: f32,
) -> Option<tiny_skia::Path> {
    if width <= 0.0 || height <= 0.0 {
        return None;
    }

    let smoothing = smoothing.clamp(0.0, 1.0);
    let reach_factor = 1.0 + smoothing;
    // The reach, not the radius, is what has to fit: stopping at the midpoint
    // of each side keeps opposite corners from overlapping. A radius too big
    // for its smoothing therefore gives up radius rather than smoothness, and
    // at smoothing 0 this is the plain `radius <= min(w, h) / 2` clamp.
    let radius = radius
        .max(0.0)
        .min(width / 2.0 / reach_factor)
        .min(height / 2.0 / reach_factor);
    let r = radius * reach_factor;

    let mut pb = PathBuilder::new();
    if r == 0.0 {
        pb.move_to(x, y);
        pb.line_to(x + width, y);
        pb.line_to(x + width, y + height);
        pb.line_to(x, y + height);
        pb.close();
        return pb.finish();
    }

    const CORNER_DISTANCE: f32 = 0.781_048_6;
    let c = 4.0 * r / 3.0 - CORNER_DISTANCE * radius;
    pb.move_to(x + r, y);
    pb.line_to(x + width - r, y);
    pb.cubic_to(x + width - r + c, y, x + width, y + r - c, x + width, y + r);
    pb.line_to(x + width, y + height - r);
    pb.cubic_to(
        x + width,
        y + height - r + c,
        x + width - r + c,
        y + height,
        x + width - r,
        y + height,
    );
    pb.line_to(x + r, y + height);
    pb.cubic_to(
        x + r - c,
        y + height,
        x,
        y + height - r + c,
        x,
        y + height - r,
    );
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - c, x + r - c, y, x + r, y);
    pb.close();
    pb.finish()
}

pub(crate) fn ellipse_path(x: f32, y: f32, width: f32, height: f32) -> Option<tiny_skia::Path> {
    if width <= 0.0 || height <= 0.0 {
        return None;
    }

    let rx = width / 2.0;
    let ry = height / 2.0;
    let cx = x + rx;
    let cy = y + ry;
    let c = 0.552_284_8;

    let mut pb = PathBuilder::new();
    pb.move_to(cx + rx, cy);
    pb.cubic_to(cx + rx, cy + ry * c, cx + rx * c, cy + ry, cx, cy + ry);
    pb.cubic_to(cx - rx * c, cy + ry, cx - rx, cy + ry * c, cx - rx, cy);
    pb.cubic_to(cx - rx, cy - ry * c, cx - rx * c, cy - ry, cx, cy - ry);
    pb.cubic_to(cx + rx * c, cy - ry, cx + rx, cy - ry * c, cx + rx, cy);
    pb.close();
    pb.finish()
}

/// Reads a color in any of the format's notations (RFC-0033): hex,
/// `rgba(r, g, b, a)`, `oklch(L C H [/ a])`, and `rgb(r, g, b)`, which is not
/// part of the format but is what exported gradient stops carry. `opacity`
/// multiplies the color's own alpha.
fn parse_color(value: &str, opacity: f32) -> Option<Color> {
    let value = value.trim();
    if value == "none" || value == "transparent" || value.starts_with("linear-gradient") {
        return None;
    }
    let opacity = opacity.clamp(0.0, 1.0);
    if let Some(args) = function_args(value, "rgba") {
        let [r, g, b, a] = <[&str; 4]>::try_from(split_commas(args)).ok()?;
        return Some(Color::from_rgba8(
            channel(r)?,
            channel(g)?,
            channel(b)?,
            alpha_byte(unit(a)? * opacity),
        ));
    }
    if let Some(args) = function_args(value, "rgb") {
        let [r, g, b] = <[&str; 3]>::try_from(split_commas(args)).ok()?;
        return Some(Color::from_rgba8(
            channel(r)?,
            channel(g)?,
            channel(b)?,
            alpha_byte(opacity),
        ));
    }
    if let Some(args) = function_args(value, "oklch") {
        return oklch(args, opacity);
    }

    let hex = value.strip_prefix('#')?;
    let (r, g, b, a) = match hex.len() {
        6 => (
            u8::from_str_radix(&hex[0..2], 16).ok()?,
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
            255,
        ),
        8 => (
            u8::from_str_radix(&hex[0..2], 16).ok()?,
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
            u8::from_str_radix(&hex[6..8], 16).ok()?,
        ),
        _ => return None,
    };
    let alpha = ((a as f32) * opacity).round() as u8;
    Some(Color::from_rgba8(r, g, b, alpha))
}

/// The text between `name(` and the closing `)`.
fn function_args<'a>(value: &'a str, name: &str) -> Option<&'a str> {
    value
        .strip_prefix(name)?
        .trim_start()
        .strip_prefix('(')?
        .strip_suffix(')')
}

fn split_commas(args: &str) -> Vec<&str> {
    args.split(',').map(str::trim).collect()
}

fn channel(text: &str) -> Option<u8> {
    let value = text.parse::<u16>().ok()?;
    u8::try_from(value).ok()
}

/// A number 0–1, or a percentage.
fn unit(text: &str) -> Option<f32> {
    let value = match text.strip_suffix('%') {
        Some(percent) => percent.trim().parse::<f32>().ok()? / 100.0,
        None => text.parse::<f32>().ok()?,
    };
    (0.0..=1.0).contains(&value).then_some(value)
}

fn alpha_byte(alpha: f32) -> u8 {
    (alpha.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// `L C H` or `L C H / a`, converted to sRGB. A color outside sRGB is clipped
/// to it channel by channel: this renderer paints in sRGB, and the file keeps
/// the full color for one that does not.
fn oklch(args: &str, opacity: f32) -> Option<Color> {
    let (lch, alpha) = match args.split_once('/') {
        Some((lch, alpha)) => (lch, unit(alpha.trim())?),
        None => (args, 1.0),
    };
    let mut parts = lch.split_whitespace();
    let lightness = unit(parts.next()?)?;
    let chroma = parts.next()?.parse::<f32>().ok().filter(|c| *c >= 0.0)?;
    let hue = parts.next()?.trim_end_matches("deg").parse::<f32>().ok()?;
    if parts.next().is_some() {
        return None;
    }

    let (sin, cos) = hue.to_radians().sin_cos();
    let (a, b) = (chroma * cos, chroma * sin);
    // OKLab → linear sRGB (Björn Ottosson's matrices).
    let l = (lightness + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m = (lightness - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
    let s = (lightness - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    let red = 4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s;
    let green = -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s;
    let blue = -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s;

    let encode = |linear: f32| -> u8 {
        let linear = linear.clamp(0.0, 1.0);
        let srgb = if linear <= 0.003_130_8 {
            12.92 * linear
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        (srgb * 255.0).round() as u8
    };
    Some(Color::from_rgba8(
        encode(red),
        encode(green),
        encode(blue),
        alpha_byte(alpha * opacity),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_scene, compute_taffy_layout, parse_gui_xml};

    fn rgba8(value: &str) -> Option<[u8; 4]> {
        let color = parse_color(value, 1.0)?.to_color_u8();
        Some([color.red(), color.green(), color.blue(), color.alpha()])
    }

    #[test]
    fn every_color_notation_is_read() {
        assert_eq!(rgba8("#FF000080"), Some([255, 0, 0, 128]));
        assert_eq!(rgba8("rgba(255, 0, 0, 0.5)"), Some([255, 0, 0, 128]));
        assert_eq!(rgba8("rgba(0,128,255,1)"), Some([0, 128, 255, 255]));
        assert_eq!(rgba8("rgb(255, 0, 0)"), Some([255, 0, 0, 255]));
        // oklch white, black, and a known sRGB red.
        assert_eq!(rgba8("oklch(1 0 0)"), Some([255, 255, 255, 255]));
        assert_eq!(rgba8("oklch(0% 0 0)"), Some([0, 0, 0, 255]));
        let red = rgba8("oklch(0.628 0.2577 29.23)").expect("oklch red");
        assert!(red[0] >= 253 && red[1] <= 3 && red[2] <= 3, "{red:?}");
        assert_eq!(rgba8("oklch(1 0 0 / 0.5)").map(|c| c[3]), Some(128));
        assert_eq!(rgba8("oklch(1 0 0 / 50%)").map(|c| c[3]), Some(128));
    }

    #[test]
    fn an_out_of_gamut_oklch_is_clipped_into_srgb() {
        let vivid = rgba8("oklch(0.7 0.4 145)").expect("drawn, clipped");
        assert_eq!(vivid[3], 255);
    }

    #[test]
    fn malformed_colors_draw_nothing() {
        for value in [
            "rgba(255, 0, 0)",
            "rgba(300, 0, 0, 0.5)",
            "oklch(banana)",
            "oklch(1.5 0.2 250)",
            "red",
        ] {
            assert_eq!(rgba8(value), None, "{value}");
        }
    }

    #[test]
    fn opacity_multiplies_the_colors_own_alpha() {
        let color = parse_color("rgba(0, 0, 0, 0.5)", 0.5)
            .expect("color")
            .to_color_u8();
        assert_eq!(color.alpha(), 64);
    }

    #[test]
    fn paints_scene_to_png_file() {
        let document = parse_gui_xml(
            r##"
            <gui version="0.2">
              <col w="120" fill="#ffffff" p="10" gap="8">
                <rect w="40" h="20" fill="#0d99ff" radius="4" />
                <text value="Hello" fill="#111111" />
              </col>
            </gui>
            "##,
        )
        .expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);

        let path = std::env::temp_dir().join("dotgui-renderer-paint-smoke.png");
        paint_scene_to_png(&scene, &path).expect("png paints");
        let metadata = std::fs::metadata(&path).expect("png exists");
        assert!(metadata.len() > 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn paints_zero_height_line_as_divider() {
        let document = parse_gui_xml(
            r##"
            <gui version="0.2">
              <col w="80" h="10" fill="#ffffff">
                <line w="80" fill="#000000" />
              </col>
            </gui>
            "##,
        )
        .expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);

        let path = std::env::temp_dir().join("dotgui-renderer-line-smoke.png");
        paint_scene_to_png(&scene, &path).expect("png paints");
        let metadata = std::fs::metadata(&path).expect("png exists");
        assert!(metadata.len() > 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn an_outline_paints_outside_the_box_across_the_offset() {
        // A 20x20 black box at (10, 10) in a 60x60 white canvas, outlined 2px
        // red 4px out: the ring lands at 4..6px from the edge, so x = 5 is on
        // it and x = 8 is in the gap the offset leaves.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="60" h="60" fill="#ffffff">
                <rect abs x="10" y="10" w="20" h="20" fill="#000000"
                      outline="2 #ff0000" outline-offset="4" />
              </frame>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(5, 20).0[0..3],
            [255, 0, 0],
            "on the outline"
        );
        assert_eq!(
            painted.get_pixel(8, 20).0[0..3],
            [255, 255, 255],
            "in the gap"
        );
        assert_eq!(
            painted.get_pixel(20, 20).0[0..3],
            [0, 0, 0],
            "the box itself"
        );
    }

    #[test]
    fn an_outline_does_not_paint_without_a_width() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <rect abs x="10" y="10" w="20" h="20" fill="#000000" outline="#ff0000" />
              </frame>
            </gui>
            "##,
        );

        assert_eq!(painted.get_pixel(5, 20).0[0..3], [255, 255, 255]);
    }

    #[test]
    fn corner_smoothing_changes_the_corners_and_only_the_corners() {
        let box_of = |smoothing: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="120" h="120" fill="#ffffff">
                    <rect abs x="10" y="10" w="100" h="100" radius="20" fill="#000000"
                          corner-smoothing="{smoothing}" />
                  </frame>
                </gui>
                "##
            ))
        };

        let plain = box_of("0");
        let smoothed = box_of("1");

        // The corner curve now reaches radius * (1 + smoothing) = 40px along
        // each side, so every difference has to sit inside a 40px corner
        // square of the 100px box.
        let mut differences = 0;
        for y in 0..120 {
            for x in 0..120 {
                if plain.get_pixel(x, y) == smoothed.get_pixel(x, y) {
                    continue;
                }
                differences += 1;
                let (dx, dy) = (x as i32 - 10, y as i32 - 10);
                let in_corner = |d: i32| !(40..100 - 40).contains(&d);
                assert!(
                    in_corner(dx) && in_corner(dy),
                    "pixel ({x}, {y}) differs outside a corner"
                );
            }
        }

        assert!(differences > 0, "corner-smoothing changed nothing");
    }

    #[test]
    fn corner_smoothing_keeps_the_corner_the_same_distance_away() {
        // Smoothing spreads the turn over more of the edge; it must not round
        // the corner off harder. The diagonal is where that would show.
        let box_of = |smoothing: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="120" h="120" fill="#ffffff">
                    <rect abs x="10" y="10" w="100" h="100" radius="20" fill="#000000"
                          corner-smoothing="{smoothing}" />
                  </frame>
                </gui>
                "##
            ))
        };

        let corner_reach = |painted: &image::RgbaImage| {
            (0..40)
                .find(|step| painted.get_pixel(10 + step, 10 + step)[0] < 128)
                .expect("the diagonal enters the box")
        };

        assert_eq!(corner_reach(&box_of("0")), corner_reach(&box_of("1")));
    }

    #[test]
    fn overflow_hidden_on_one_axis_clips_only_that_axis() {
        // A 20x20 box at (10, 10) holding a child that runs off both its right
        // and its bottom edge. With `overflow-x="hidden"` the overhang to the
        // right is cut and the one below survives.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="60" h="60" fill="#ffffff">
                <frame abs x="10" y="10" w="20" h="20" fill="#eeeeee" overflow-x="hidden">
                  <rect abs x="0" y="0" w="40" h="40" fill="#ff0000" />
                </frame>
              </frame>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(20, 20).0[0..3],
            [255, 0, 0],
            "inside the box"
        );
        assert_eq!(
            painted.get_pixel(35, 20).0[0..3],
            [255, 255, 255],
            "past the right edge, clipped by overflow-x"
        );
        assert_eq!(
            painted.get_pixel(20, 35).0[0..3],
            [255, 0, 0],
            "past the bottom edge, left alone"
        );
    }

    #[test]
    fn clip_without_overflow_still_clips_both_axes() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="60" h="60" fill="#ffffff">
                <frame abs x="10" y="10" w="20" h="20" fill="#eeeeee" clip>
                  <rect abs x="0" y="0" w="40" h="40" fill="#ff0000" />
                </frame>
              </frame>
            </gui>
            "##,
        );

        assert_eq!(painted.get_pixel(20, 20).0[0..3], [255, 0, 0]);
        assert_eq!(painted.get_pixel(35, 20).0[0..3], [255, 255, 255]);
        assert_eq!(painted.get_pixel(20, 35).0[0..3], [255, 255, 255]);
    }

    #[test]
    fn blend_multiply_darkens_against_what_is_behind_it() {
        // Mid grey over mid grey: multiply gives 0.5 * 0.5 = 0.25, so ~64.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="20" h="20" fill="#808080">
                <rect abs x="0" y="0" w="20" h="20" fill="#808080" blend="multiply" />
              </frame>
            </gui>
            "##,
        );

        let red = painted.get_pixel(10, 10).0[0];
        assert!(
            (58..=70).contains(&red),
            "expected the product near 64, painted {red}"
        );
    }

    #[test]
    fn a_normal_blend_paints_the_same_as_none_at_all() {
        let with = render(
            r##"
            <gui version="0.2">
              <frame w="20" h="20" fill="#808080">
                <rect abs x="0" y="0" w="20" h="20" fill="#4080c0" blend="normal" />
              </frame>
            </gui>
            "##,
        );
        let without = render(
            r##"
            <gui version="0.2">
              <frame w="20" h="20" fill="#808080">
                <rect abs x="0" y="0" w="20" h="20" fill="#4080c0" />
              </frame>
            </gui>
            "##,
        );

        assert_eq!(with.get_pixel(10, 10), without.get_pixel(10, 10));
    }

    #[test]
    fn isolation_keeps_a_childs_blend_off_the_outer_backdrop() {
        // The blending child sits on a transparent group. Isolated, it has
        // nothing to multiply against and stays its own colour; without the
        // isolation it darkens against the red page behind.
        let page = |isolation: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="20" h="20" fill="#ff0000">
                    <frame abs x="0" y="0" w="20" h="20" {isolation}>
                      <rect abs x="0" y="0" w="20" h="20" fill="#808080" blend="multiply" />
                    </frame>
                  </frame>
                </gui>
                "##
            ))
        };

        let isolated = page("isolation").get_pixel(10, 10).0[0..3].to_vec();
        let open = page("").get_pixel(10, 10).0[0..3].to_vec();

        assert_eq!(isolated, vec![128, 128, 128], "nothing behind to multiply");
        assert_eq!(open, vec![128, 0, 0], "multiplied against the red page");
    }

    #[test]
    fn a_filter_runs_over_the_finished_subtree() {
        // The filter is on the parent, so it has to reach the child too.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="20" h="20" fill="#ffffff">
                <frame abs x="0" y="0" w="20" h="20" filter="grayscale(1)">
                  <rect abs x="0" y="0" w="20" h="20" fill="#ff0000" />
                </frame>
              </frame>
            </gui>
            "##,
        );

        let [r, g, b, _] = painted.get_pixel(10, 10).0;
        assert_eq!((r, g, b), (54, 54, 54));
    }

    #[test]
    fn z_index_lifts_a_child_over_a_later_sibling() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="20" h="20" fill="#ffffff">
                <rect abs x="0" y="0" w="20" h="20" fill="#ff0000" z-index="1" />
                <rect abs x="0" y="0" w="20" h="20" fill="#0000ff" />
              </frame>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(10, 10).0[0..3],
            [255, 0, 0],
            "the red rect is listed first but lifted above the blue one"
        );
    }

    #[test]
    fn a_masking_child_shapes_its_parent_and_is_not_drawn() {
        // The mask is a 10x10 square in the corner of a 20x20 red group, so
        // only that corner survives — and the mask's own fill never appears.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="20" h="20" fill="#ffffff">
                <group abs x="0" y="0" w="20" h="20">
                  <rect abs x="0" y="0" w="10" h="10" fill="#00ff00" mask="true" />
                  <rect abs x="0" y="0" w="20" h="20" fill="#ff0000" />
                </group>
              </frame>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(5, 5).0[0..3],
            [255, 0, 0],
            "inside the mask, the red rect shows"
        );
        assert_eq!(
            painted.get_pixel(15, 15).0[0..3],
            [255, 255, 255],
            "outside the mask, nothing does"
        );
    }

    #[test]
    fn a_clip_path_cuts_the_node_and_not_only_its_children() {
        // `clip` holds children in but leaves the node's own fill alone; a
        // clip-path shapes the fill too.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <frame abs x="0" y="0" w="40" h="40" fill="#ff0000"
                       clip-path="inset(10px)" />
              </frame>
            </gui>
            "##,
        );

        assert_eq!(painted.get_pixel(20, 20).0[0..3], [255, 0, 0], "inside");
        assert_eq!(
            painted.get_pixel(5, 20).0[0..3],
            [255, 255, 255],
            "cut away"
        );
    }

    #[test]
    fn a_polygon_clip_path_keeps_its_own_side_of_the_edge() {
        // A triangle over the top-left half of the box.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <frame abs x="0" y="0" w="40" h="40" fill="#ff0000"
                       clip-path="polygon(0% 0%, 100% 0%, 0% 100%)" />
              </frame>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(5, 5).0[0..3],
            [255, 0, 0],
            "above the edge"
        );
        assert_eq!(
            painted.get_pixel(35, 35).0[0..3],
            [255, 255, 255],
            "below the edge"
        );
    }

    #[test]
    fn an_svg_mask_source_shapes_the_group() {
        // A circle of radius 10 centred in a 40x40 mask, so the middle
        // survives and the corner does not.
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
              <circle cx="20" cy="20" r="10" fill="#ffffff"/></svg>"##;

        let document = parse_gui_xml(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <group abs x="0" y="0" w="40" h="40" mask-src="assets/mask.svg">
                  <rect abs x="0" y="0" w="40" h="40" fill="#ff0000" />
                </group>
              </frame>
            </gui>
            "##,
        )
        .expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);

        let mut package_assets = std::collections::BTreeMap::new();
        package_assets.insert("assets/mask.svg".to_owned(), svg.to_vec());
        let cache = AssetCache::new(std::env::temp_dir()).with_package_assets(package_assets);

        let png = paint_scene_to_png_bytes(&scene, Some(&cache), None).expect("scene paints");
        let painted = image::load_from_memory(&png)
            .expect("painted png decodes")
            .to_rgba8();

        assert_eq!(
            painted.get_pixel(20, 20).0[0..3],
            [255, 0, 0],
            "in the circle"
        );
        assert_eq!(
            painted.get_pixel(2, 2).0[0..3],
            [255, 255, 255],
            "outside it"
        );
    }

    #[test]
    fn mask_composite_subtract_cuts_the_shape_out_instead() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
              <circle cx="20" cy="20" r="10" fill="#ffffff"/></svg>"##;

        let painted = |composite: &str| {
            let document = parse_gui_xml(&format!(
                r##"
                <gui version="0.2">
                  <frame w="40" h="40" fill="#ffffff">
                    <group abs x="0" y="0" w="40" h="40" mask-src="assets/mask.svg"
                           mask-composite="{composite}">
                      <rect abs x="0" y="0" w="40" h="40" fill="#ff0000" />
                    </group>
                  </frame>
                </gui>
                "##
            ))
            .expect("valid gui");
            let layout = compute_taffy_layout(&document).expect("layout computes");
            let scene = build_scene(&document, &layout);

            let mut package_assets = std::collections::BTreeMap::new();
            package_assets.insert("assets/mask.svg".to_owned(), svg.to_vec());
            let cache = AssetCache::new(std::env::temp_dir()).with_package_assets(package_assets);
            let png = paint_scene_to_png_bytes(&scene, Some(&cache), None).expect("scene paints");
            image::load_from_memory(&png)
                .expect("painted png decodes")
                .to_rgba8()
        };

        let cut = painted("subtract");
        assert_eq!(
            cut.get_pixel(20, 20).0[0..3],
            [255, 255, 255],
            "the circle is what is removed"
        );
        assert_eq!(cut.get_pixel(2, 2).0[0..3], [255, 0, 0], "the rest stays");
    }

    #[test]
    fn a_mask_that_cannot_be_resolved_leaves_the_node_alone() {
        // No asset cache, so `mask-src` resolves to nothing. Blanking the node
        // would lose content over a missing file.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="20" h="20" fill="#ffffff">
                <group abs x="0" y="0" w="20" h="20" mask-src="assets/missing.svg">
                  <rect abs x="0" y="0" w="20" h="20" fill="#ff0000" />
                </group>
              </frame>
            </gui>
            "##,
        );

        assert_eq!(painted.get_pixel(10, 10).0[0..3], [255, 0, 0]);
    }

    #[test]
    fn rotation_turns_a_node_about_its_centre() {
        // A wide bar across the middle of a 40x40 box, turned a quarter turn:
        // it ends up vertical, so the pixels it covered and the ones it now
        // covers swap.
        let bar = |rotation: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="40" h="40" fill="#ffffff">
                    <rect abs x="0" y="15" w="40" h="10" fill="#ff0000"
                          rotation="{rotation}" />
                  </frame>
                </gui>
                "##
            ))
        };

        let flat = bar("0");
        assert_eq!(flat.get_pixel(4, 20).0[0..3], [255, 0, 0], "along the bar");
        assert_eq!(flat.get_pixel(20, 4).0[0..3], [255, 255, 255], "above it");

        let turned = bar("90");
        assert_eq!(
            turned.get_pixel(20, 4).0[0..3],
            [255, 0, 0],
            "the bar now runs the other way"
        );
        assert_eq!(turned.get_pixel(4, 20).0[0..3], [255, 255, 255]);
    }

    #[test]
    fn transform_origin_moves_the_pivot() {
        // Rotated about the top-left corner, a quarter turn sweeps the bar off
        // the canvas to the left rather than standing it up in place.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <rect abs x="0" y="0" w="40" h="10" fill="#ff0000"
                      rotation="90" transform-origin="top-left" />
              </frame>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(4, 20).0[0..3],
            [255, 255, 255],
            "nothing is left in the box"
        );
    }

    #[test]
    fn flip_mirrors_the_node() {
        // A marker in the left quarter of the box moves to the right quarter.
        let painted = |flip: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="40" h="40" fill="#ffffff">
                    <frame abs x="0" y="0" w="40" h="40" {flip}>
                      <rect abs x="0" y="15" w="10" h="10" fill="#ff0000" />
                    </frame>
                  </frame>
                </gui>
                "##
            ))
        };

        let plain = painted("");
        assert_eq!(plain.get_pixel(5, 20).0[0..3], [255, 0, 0]);

        let mirrored = painted(r#"flip="h""#);
        assert_eq!(
            mirrored.get_pixel(34, 20).0[0..3],
            [255, 0, 0],
            "moved over"
        );
        assert_eq!(mirrored.get_pixel(5, 20).0[0..3], [255, 255, 255]);
    }

    #[test]
    fn scale_grows_the_node_about_its_centre() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <rect abs x="10" y="10" w="20" h="20" fill="#ff0000" scale-x="2" />
              </frame>
            </gui>
            "##,
        );

        // 20 wide about a centre at x=20 becomes 40 wide, so it reaches the edge.
        assert_eq!(painted.get_pixel(2, 20).0[0..3], [255, 0, 0]);
        assert_eq!(
            painted.get_pixel(20, 5).0[0..3],
            [255, 255, 255],
            "y untouched"
        );
    }

    #[test]
    fn a_mask_travels_with_its_nodes_transform() {
        // The mask is applied in the node's own space, so turning the node
        // turns the masked shape with it rather than leaving it behind.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <frame abs x="0" y="0" w="40" h="40" fill="#ff0000"
                       clip-path="inset(0 30px 0 0)" rotation="90" />
              </frame>
            </gui>
            "##,
        );

        // The strip runs down the left edge; a quarter turn puts it along the top.
        assert_eq!(painted.get_pixel(20, 5).0[0..3], [255, 0, 0]);
        assert_eq!(painted.get_pixel(5, 20).0[0..3], [255, 255, 255]);
    }

    /// A 2x2 image of four flat colours, for testing how it is resampled.
    fn quad_image() -> Vec<u8> {
        let mut image = image::RgbaImage::new(2, 2);
        image.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        image.put_pixel(1, 0, image::Rgba([0, 0, 255, 255]));
        image.put_pixel(0, 1, image::Rgba([0, 0, 255, 255]));
        image.put_pixel(1, 1, image::Rgba([255, 0, 0, 255]));

        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("test image encodes");
        bytes
    }

    fn render_with_asset(xml: &str, src: &str, bytes: Vec<u8>) -> image::RgbaImage {
        let document = parse_gui_xml(xml).expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);

        let mut package_assets = std::collections::BTreeMap::new();
        package_assets.insert(src.to_owned(), bytes);
        let cache = AssetCache::new(std::env::temp_dir()).with_package_assets(package_assets);

        let png = paint_scene_to_png_bytes(&scene, Some(&cache), None).expect("scene paints");
        image::load_from_memory(&png)
            .expect("painted png decodes")
            .to_rgba8()
    }

    #[test]
    fn image_rendering_pixelated_keeps_hard_edges() {
        // A 2x2 checker blown up to 40x40. Smoothed, the midpoint between two
        // cells is a blend; pixelated, it is one cell or the other.
        let page = |rendering: &str| {
            render_with_asset(
                &format!(
                    r##"
                    <gui version="0.2">
                      <frame w="40" h="40" fill="#ffffff">
                        <img abs x="0" y="0" w="40" h="40" src="assets/quad.png"
                             fit="fill" {rendering} />
                      </frame>
                    </gui>
                    "##
                ),
                "assets/quad.png",
                quad_image(),
            )
        };

        let pixelated = page(r#"image-rendering="pixelated""#);
        let edge = pixelated.get_pixel(19, 10).0;
        assert!(
            edge[1] == 0,
            "a hard edge keeps the source colours, painted {edge:?}"
        );

        let smooth = page("");
        let blended = smooth.get_pixel(19, 10).0;
        assert_ne!(blended, edge, "the default smooths the same pixel instead");
    }

    #[test]
    fn object_position_moves_the_image_in_its_box() {
        // A 2x2 image drawn at its own size inside a 40x40 box: `crop` leaves
        // 38px of slack, which object-position decides how to spend.
        let page = |position: &str| {
            render_with_asset(
                &format!(
                    r##"
                    <gui version="0.2">
                      <frame w="40" h="40" fill="#ffffff">
                        <img abs x="0" y="0" w="40" h="40" src="assets/quad.png"
                             fit="crop" {position} />
                      </frame>
                    </gui>
                    "##
                ),
                "assets/quad.png",
                quad_image(),
            )
        };

        let painted = |img: &image::RgbaImage| {
            (0..40)
                .flat_map(|y| (0..40).map(move |x| (x, y)))
                .find(|(x, y)| img.get_pixel(*x, *y).0[0..3] != [255, 255, 255])
        };

        assert_eq!(painted(&page("")), Some((19, 19)), "centred by default");
        assert_eq!(
            painted(&page(r#"object-position="0% 0%""#)),
            Some((0, 0)),
            "pinned to the top left"
        );
        assert_eq!(
            painted(&page(r#"object-position="right bottom""#)),
            Some((38, 38)),
            "pinned to the bottom right"
        );
    }

    #[test]
    fn font_smoothing_none_removes_partial_coverage() {
        let page = |smoothing: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="80" h="40" fill="#ffffff">
                    <text abs x="4" y="4" w="72" h="32" value="Ago" fill="#000000"
                          font-size="28" {smoothing} />
                  </frame>
                </gui>
                "##
            ))
        };

        let partial = |img: &image::RgbaImage| {
            (0..40)
                .flat_map(|y| (0..80).map(move |x| (x, y)))
                .filter(|(x, y)| {
                    let grey = img.get_pixel(*x, *y).0[0];
                    grey > 8 && grey < 247
                })
                .count()
        };

        let smoothed = partial(&page(""));
        let hard = partial(&page(r#"font-smoothing="none""#));

        assert!(smoothed > 0, "antialiasing leaves partial pixels");
        assert!(
            hard < smoothed / 4,
            "smoothing off should all but remove them: {hard} vs {smoothed}"
        );
    }

    /// Rows holding a pixel of `color`, anywhere across the width.
    fn coloured_rows(img: &image::RgbaImage, color: [u8; 3], height: u32) -> Vec<u32> {
        (0..height)
            .filter(|y| {
                (0..img.width()).any(|x| {
                    let px = img.get_pixel(x, *y).0;
                    px[0].abs_diff(color[0]) < 40
                        && px[1].abs_diff(color[1]) < 40
                        && px[2].abs_diff(color[2]) < 40
                })
            })
            .collect()
    }

    fn decorated(attrs: &str) -> image::RgbaImage {
        render(&format!(
            r##"
            <gui version="0.2">
              <col w="200" h="60" fill="#ffffff" p="8">
                <text value="Handgloves" font-size="20" fill="#000000" {attrs} />
              </col>
            </gui>
            "##
        ))
    }

    #[test]
    fn a_text_box_thinner_than_its_placeholder_does_not_panic() {
        // The placeholder bar is 42% of the box but at least 2px, which used
        // to be written as a `clamp` — and `clamp` panics when its bounds
        // cross, which they do for any text box under 2px tall. Three lines of
        // valid markup brought the whole renderer down.
        //
        // Declaring no `fill` is what selects the placeholder path: without a
        // resolved colour there are no glyphs to draw.
        for height in ["0", "1", "1.5", "2", "8"] {
            let painted = render(&format!(
                r##"
                <gui version="0.2">
                  <col w="60" h="20" fill="#ffffff">
                    <text value="squashed" h="{height}" font-size="12" />
                  </col>
                </gui>
                "##
            ));
            assert_eq!(painted.width(), 60, "h={height} renders at all");
        }
    }

    #[test]
    fn a_decoration_is_only_drawn_when_one_is_asked_for() {
        // Guards against the rule appearing on every `<text>` in the corpus.
        assert!(
            coloured_rows(&decorated(""), [229, 72, 77], 60).is_empty(),
            "no decoration attribute, so nothing coloured is drawn"
        );
    }

    #[test]
    fn an_underline_sits_below_the_text_and_a_strikethrough_through_it() {
        let red = [229, 72, 77];
        let under = coloured_rows(
            &decorated(r##"decoration="underline" decoration-color="#E5484D""##),
            red,
            60,
        );
        let through = coloured_rows(
            &decorated(r##"decoration="strikethrough" decoration-color="#E5484D""##),
            red,
            60,
        );

        assert!(!under.is_empty(), "underline draws");
        assert!(!through.is_empty(), "strikethrough draws");
        assert!(
            through[0] < under[0],
            "a strikethrough crosses the glyphs, an underline sits under them: \
             strikethrough at {through:?}, underline at {under:?}"
        );
    }

    #[test]
    fn thickness_and_offset_are_read_in_pixels() {
        let red = [229, 72, 77];
        let rows = |attrs: &str| coloured_rows(&decorated(attrs), red, 60);

        let thin =
            rows(r##"decoration="underline" decoration-color="#E5484D" decoration-thickness="2""##);
        let thick =
            rows(r##"decoration="underline" decoration-color="#E5484D" decoration-thickness="6""##);
        let near = rows(
            r##"decoration="underline" decoration-color="#E5484D" text-underline-offset="1""##,
        );
        let far = rows(
            r##"decoration="underline" decoration-color="#E5484D" text-underline-offset="10""##,
        );

        // Compared against each other rather than against exact counts: the
        // rule lands on a fractional row, so its outermost pixel is partly
        // covered and whether it reads as coloured is an antialiasing detail.
        assert!(
            thick.len() >= thin.len() + 3,
            "a 6px rule covers more rows than a 2px one: {thin:?} vs {thick:?}"
        );
        assert!(
            far[0] >= near[0] + 8,
            "offset 10 sits about nine pixels below offset 1: {near:?} vs {far:?}"
        );
    }

    #[test]
    fn a_double_rule_is_two_rules() {
        let rows = coloured_rows(
            &decorated(
                r##"decoration="underline" decoration-color="#E5484D" decoration-style="double""##,
            ),
            [229, 72, 77],
            60,
        );
        // Two bands with a gap, rather than one thicker band.
        let gaps = rows.windows(2).filter(|pair| pair[1] - pair[0] > 1).count();
        assert_eq!(gaps, 1, "expected two separated rules, rows {rows:?}");
    }

    #[test]
    fn a_decoration_falls_back_to_the_texts_own_colour() {
        // No `decoration-color`, so the rule is drawn in the text's own fill.
        // Counted rather than located: the point is that a rule appeared, in
        // a colour the plain render does not have more of.
        let ink = |img: &image::RgbaImage| {
            (0..img.height())
                .flat_map(|y| (0..img.width()).map(move |x| (x, y)))
                .filter(|(x, y)| img.get_pixel(*x, *y).0[0] < 128)
                .count()
        };

        let plain = ink(&decorated(""));
        let underlined = ink(&decorated(r##"decoration="underline""##));

        assert!(
            underlined > plain,
            "the rule adds black pixels: {plain} plain, {underlined} underlined"
        );
    }

    #[test]
    fn spans_outside_removes_the_gaps() {
        assert_eq!(spans_outside(0.0, 10.0, &[]), vec![(0.0, 10.0)]);
        assert_eq!(
            spans_outside(0.0, 10.0, &[(3.0, 5.0)]),
            vec![(0.0, 3.0), (5.0, 10.0)]
        );
        // Overlapping gaps merge rather than producing a backwards span.
        assert_eq!(
            spans_outside(0.0, 10.0, &[(2.0, 6.0), (4.0, 8.0)]),
            vec![(0.0, 2.0), (8.0, 10.0)]
        );
        // A gap covering everything leaves nothing to draw.
        assert!(spans_outside(0.0, 10.0, &[(0.0, 12.0)]).is_empty());
    }

    #[test]
    fn the_ink_probe_only_notices_points_inside_the_rule() {
        // Outline y runs up from the baseline, the band runs down, so a
        // descender at y=-40 lands 40 units below. Getting this backwards is
        // what made skip-ink silently do nothing.
        let mut probe = InkProbe::new(0.0, 1.0, 30.0, 50.0);
        probe.visit(5.0, -40.0);
        assert_eq!(probe.crossing, Some((5.0, 5.0)), "descender crosses");

        let mut probe = InkProbe::new(0.0, 1.0, 30.0, 50.0);
        probe.visit(5.0, 40.0);
        assert_eq!(probe.crossing, None, "an ascender is nowhere near it");
    }

    #[test]
    fn line_thickness_sets_a_dividers_height() {
        let painted = |thickness: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <col w="20" h="12" fill="#ffffff">
                    <line w="20" fill="#000000" {thickness} />
                  </col>
                </gui>
                "##
            ))
        };

        let rows =
            |img: &image::RgbaImage| (0..12).filter(|y| img.get_pixel(10, *y).0[0] < 128).count();

        assert_eq!(rows(&painted("")), 1, "one pixel by default");
        assert_eq!(rows(&painted(r#"thickness="4""#)), 4);
    }

    #[test]
    fn paragraph_indent_moves_the_first_line_only() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="80" h="60" fill="#ffffff">
                <text abs x="0" y="0" w="80" h="60" value="wwww wwww" fill="#000000"
                      font-size="14" line-height="20" paragraph-indent="30" />
              </frame>
            </gui>
            "##,
        );

        let first_ink = |top: u32, bottom: u32| {
            (0..80).find(|x| (top..bottom).any(|y| painted.get_pixel(*x, y).0[0] < 200))
        };

        let first_line = first_ink(0, 20).expect("the first line is drawn");
        let second_line = first_ink(20, 40).expect("the second line is drawn");

        assert!(
            first_line >= 30,
            "the first line starts past the indent, at {first_line}"
        );
        assert!(
            second_line < 10,
            "the second line starts at the edge, at {second_line}"
        );
    }

    #[test]
    fn word_spacing_pushes_the_words_apart() {
        let end_of_ink = |spacing: &str| {
            let painted = render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="200" h="30" fill="#ffffff">
                    <text abs x="0" y="0" w="200" h="30" value="a b c" fill="#000000"
                          font-size="14" white-space="nowrap" {spacing} />
                  </frame>
                </gui>
                "##
            ));
            (0..200)
                .rev()
                .find(|x| (0..30).any(|y| painted.get_pixel(*x, y).0[0] < 200))
                .expect("something is drawn")
        };

        let plain = end_of_ink("");
        let spaced = end_of_ink(r#"word-spacing="10""#);

        // Two spaces, ten pixels each, so the last glyph lands ~20px later.
        assert!(
            (18..=22).contains(&(spaced - plain)),
            "expected about 20px later, got {}",
            spaced - plain
        );
    }

    /// The first row of the box that has any ink in it.
    fn first_inked_row(img: &image::RgbaImage, width: u32, height: u32) -> Option<u32> {
        (0..height).find(|y| (0..width).any(|x| img.get_pixel(x, *y).0[0] < 200))
    }

    #[test]
    fn vertical_align_moves_a_short_block_down_its_box() {
        let page = |align: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="60" h="90" fill="#ffffff">
                    <text abs x="0" y="0" w="60" h="90" value="Hi" fill="#000000"
                          font-size="14" line-height="20" {align} />
                  </frame>
                </gui>
                "##
            ))
        };

        let top = first_inked_row(&page(""), 60, 90).expect("drawn");
        let middle = first_inked_row(&page(r#"vertical-align="center""#), 60, 90).expect("drawn");
        let bottom = first_inked_row(&page(r#"vertical-align="bottom""#), 60, 90).expect("drawn");

        assert!(top < middle, "centre sits below top: {top} vs {middle}");
        assert!(
            middle < bottom,
            "bottom sits below centre: {middle} vs {bottom}"
        );
        // 90 tall, a 20px line: the slack is 70, so bottom starts ~70 lower.
        assert!(
            (65..=75).contains(&(bottom - top)),
            "expected about 70px of travel, got {}",
            bottom - top
        );
    }

    #[test]
    fn leading_trim_pulls_the_first_line_up_to_its_cap_height() {
        let page = |trim: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="60" h="60" fill="#ffffff">
                    <text abs x="0" y="0" w="60" h="60" value="H" fill="#000000"
                          font-size="14" line-height="30" {trim} />
                  </frame>
                </gui>
                "##
            ))
        };

        let untrimmed = first_inked_row(&page(""), 60, 60).expect("drawn");
        let trimmed =
            first_inked_row(&page(r#"leading-trim="cap-height""#), 60, 60).expect("drawn");

        assert!(
            trimmed < untrimmed,
            "the trimmed cap starts higher: {trimmed} vs {untrimmed}"
        );
        assert!(
            trimmed <= 1,
            "and lands on the box's top edge, at {trimmed}"
        );
    }

    #[test]
    fn a_list_marker_is_drawn_and_the_text_follows_it() {
        let page = |list: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="90" h="30" fill="#ffffff">
                    <text abs x="0" y="0" w="90" h="30" value="Item" fill="#000000"
                          font-size="14" {list} />
                  </frame>
                </gui>
                "##
            ))
        };

        let first_ink = |img: &image::RgbaImage| {
            (0..90).find(|x| (0..30).any(|y| img.get_pixel(*x, y).0[0] < 200))
        };

        let plain = page("");
        let bulleted = page(r#"list="disc""#);

        assert!(
            first_ink(&plain).is_some_and(|x| x <= 2),
            "plain text starts at the edge"
        );
        assert!(
            first_ink(&bulleted).is_some_and(|x| x <= 2),
            "so does the marker that replaces it"
        );

        // The marker adds ink the plain version does not have, and pushes the
        // word right, so the two renders differ well past the start.
        let differing = (0..90)
            .filter(|x| (0..30).any(|y| plain.get_pixel(*x, y) != bulleted.get_pixel(*x, y)));
        assert!(
            differing.count() > 5,
            "the marker should change the line's layout"
        );
    }

    #[test]
    fn baseline_shift_lifts_one_run_off_the_shared_baseline() {
        // The same document twice, so the comparison is one glyph against
        // itself rather than two different letters against each other.
        let page = |shift: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="80" h="40" fill="#ffffff">
                    <text abs x="0" y="0" w="80" h="40" fill="#000000" font-size="14"
                          line-height="30" white-space="nowrap">
                      <segment value="H" />
                      <segment value="H" {shift} />
                    </text>
                  </frame>
                </gui>
                "##
            ))
        };

        // The topmost inked row across the whole box: the shifted run is the
        // only thing that can rise above the unshifted line.
        let top = |img: &image::RgbaImage| {
            (0..40)
                .find(|y| (0..80).any(|x| img.get_pixel(x, *y).0[0] < 200))
                .expect("something is drawn")
        };

        let flat = top(&page(""));
        let lifted = top(&page(r#"baseline-shift="8""#));

        assert_eq!(
            flat - lifted,
            8,
            "the shifted run rides exactly the 8px asked for"
        );
    }

    #[test]
    fn a_linear_gradient_runs_between_its_stops() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <rect abs x="0" y="0" w="40" h="40"
                      fill="linear-gradient(180deg, #000000 0%, #ffffff 100%)" />
              </frame>
            </gui>
            "##,
        );

        let top = painted.get_pixel(20, 1).0[0];
        let middle = painted.get_pixel(20, 20).0[0];
        let bottom = painted.get_pixel(20, 38).0[0];

        assert!(top < 20, "starts black, got {top}");
        assert!(bottom > 235, "ends white, got {bottom}");
        assert!(
            (100..=155).contains(&middle),
            "and passes mid grey, got {middle}"
        );
    }

    #[test]
    fn a_gradient_angle_turns_the_way_css_turns() {
        // 90deg runs to the right, so the dark end is on the left.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <rect abs x="0" y="0" w="40" h="40"
                      fill="linear-gradient(90deg, #000000 0%, #ffffff 100%)" />
              </frame>
            </gui>
            "##,
        );

        assert!(painted.get_pixel(1, 20).0[0] < 20, "dark at the left");
        assert!(painted.get_pixel(38, 20).0[0] > 235, "light at the right");
        // And nothing changes down the box.
        assert_eq!(painted.get_pixel(20, 2).0, painted.get_pixel(20, 37).0);
    }

    #[test]
    fn a_gradient_stops_carry_their_own_alpha() {
        // Transparent black over white stays white at the top and darkens down.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <rect abs x="0" y="0" w="40" h="40"
                      fill="linear-gradient(180deg, #00000000 0%, #000000ff 100%)" />
              </frame>
            </gui>
            "##,
        );

        assert!(painted.get_pixel(20, 1).0[0] > 240, "clear at the top");
        assert!(painted.get_pixel(20, 38).0[0] < 20, "opaque at the bottom");
    }

    #[test]
    fn a_gradient_is_held_inside_the_nodes_corners() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <ellipse abs x="0" y="0" w="40" h="40"
                         fill="linear-gradient(180deg, #000000 0%, #000000 100%)" />
              </frame>
            </gui>
            "##,
        );

        assert!(painted.get_pixel(20, 20).0[0] < 20, "inside the ellipse");
        assert!(
            painted.get_pixel(1, 1).0[0] > 240,
            "the corner outside it is untouched"
        );
    }

    #[test]
    fn radial_and_conic_gradients_paint_something() {
        for value in [
            "radial-gradient(circle at 50% 50%, #000000 0%, #ffffff 100%)",
            "conic-gradient(from 0deg at 50% 50%, #000000 0%, #ffffff 100%)",
        ] {
            let painted = render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="40" h="40" fill="#7f7f7f">
                    <rect abs x="0" y="0" w="40" h="40" fill="{value}" />
                  </frame>
                </gui>
                "##
            ));

            let shades: std::collections::BTreeSet<u8> = (0..40)
                .flat_map(|y| (0..40).map(move |x| (x, y)))
                .map(|(x, y)| painted.get_pixel(x, y).0[0])
                .collect();

            assert!(
                shades.len() > 8,
                "{value} should paint a spread of shades, got {}",
                shades.len()
            );
        }
    }

    #[test]
    fn an_image_fill_is_clipped_to_the_nodes_shape() {
        let mut image = image::RgbaImage::new(1, 1);
        image.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("test image encodes");

        let painted = render_with_asset(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <ellipse abs x="0" y="0" w="40" h="40">
                  <appearance>
                    <fill type="image" src="assets/red.png" fit="fill" />
                  </appearance>
                </ellipse>
              </frame>
            </gui>
            "##,
            "assets/red.png",
            bytes,
        );

        assert_eq!(
            painted.get_pixel(20, 20).0[0..3],
            [255, 0, 0],
            "the image fills the ellipse"
        );
        assert_eq!(
            painted.get_pixel(1, 1).0[0..3],
            [255, 255, 255],
            "and is cut off at its edge"
        );
    }

    /// A PNG of `width` pixels in one row, one colour per pixel.
    fn png_row(pixels: &[[u8; 3]]) -> Vec<u8> {
        let mut image = image::RgbaImage::new(pixels.len() as u32, 1);
        for (x, [r, g, b]) in pixels.iter().enumerate() {
            image.put_pixel(x as u32, 0, image::Rgba([*r, *g, *b, 255]));
        }
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("test image encodes");
        bytes
    }

    /// One 40x40 frame on white, with `fills` as its `<appearance>`.
    fn fill_stack(fills: &str, asset: Vec<u8>) -> image::RgbaImage {
        render_with_asset(
            &format!(
                r##"
                <gui version="0.3">
                  <frame w="40" h="40" fill="#ffffff">
                    <frame abs x="0" y="0" w="40" h="40">
                      <appearance>{fills}</appearance>
                    </frame>
                  </frame>
                </gui>
                "##
            ),
            "assets/img.png",
            asset,
        )
    }

    #[test]
    fn a_fill_has_its_own_opacity() {
        let painted = fill_stack(
            r##"<fill type="color" value="#000000" opacity="0.5" />"##,
            png_row(&[[0, 0, 0]]),
        );
        let grey = painted.get_pixel(20, 20).0[0];
        assert!(
            (125..=131).contains(&grey),
            "half black over white, got {grey}"
        );
    }

    #[test]
    fn a_fill_blends_with_the_paints_below_it() {
        let stack = |blend: &str| {
            fill_stack(
                &format!(
                    r##"<fill type="color" value="#ff0000" />
                        <fill type="color" value="#00ff00" {blend} />"##
                ),
                png_row(&[[0, 0, 0]]),
            )
            .get_pixel(20, 20)
            .0[0..3]
                .to_vec()
        };
        assert_eq!(stack(""), [0, 255, 0], "normal paints over");
        assert_eq!(
            stack(r#"blend="multiply""#),
            [0, 0, 0],
            "red times green is black"
        );
        assert_eq!(
            stack(r#"blend="screen""#),
            [255, 255, 0],
            "screen lightens to yellow"
        );
    }

    #[test]
    fn a_cropped_image_fill_is_drawn_at_its_crop_box() {
        // Red left half, blue right half, drawn 80 wide from x = -40: only the
        // blue half lands inside the node. Covering the node instead would
        // centre the red-blue seam on it.
        let painted = fill_stack(
            r#"<fill type="image" src="assets/img.png" fit="crop" x="-40" y="0" w="80" h="40" />"#,
            png_row(&[[255, 0, 0], [255, 0, 0], [0, 0, 255], [0, 0, 255]]),
        );
        assert_eq!(painted.get_pixel(20, 20).0[0..3], [0, 0, 255]);
        assert_eq!(painted.get_pixel(35, 20).0[0..3], [0, 0, 255]);
    }

    #[test]
    fn a_tiled_image_fill_repeats_at_its_own_size() {
        let painted = fill_stack(
            r#"<fill type="image" src="assets/img.png" fit="tile" />"#,
            png_row(&[[255, 0, 0], [0, 0, 255]]),
        );
        assert_eq!(painted.get_pixel(0, 7).0[0..3], [255, 0, 0]);
        assert_eq!(painted.get_pixel(1, 7).0[0..3], [0, 0, 255]);
        assert_eq!(painted.get_pixel(30, 30).0[0..3], [255, 0, 0]);
        assert_eq!(painted.get_pixel(31, 30).0[0..3], [0, 0, 255]);
    }

    #[test]
    fn an_image_fill_without_a_fit_covers_like_kit() {
        // Three red pixels and a blue one. Covering a square scales it far
        // past the node and centres it, so the blue end is cut off; stretching
        // it to fill would put blue in the right quarter.
        let painted = fill_stack(
            r#"<fill type="image" src="assets/img.png" />"#,
            png_row(&[[255, 0, 0], [255, 0, 0], [255, 0, 0], [0, 0, 255]]),
        );
        assert_eq!(painted.get_pixel(35, 20).0[0..3], [255, 0, 0]);
    }

    #[test]
    fn an_image_fills_saturation_adjustment_is_painted() {
        let painted = fill_stack(
            r#"<fill type="image" src="assets/img.png" fit="fill" filter-saturation="-1" />"#,
            png_row(&[[255, 0, 0]]),
        );
        let [r, g, b, _] = painted.get_pixel(20, 20).0;
        assert!(
            r.abs_diff(g) <= 2 && g.abs_diff(b) <= 2,
            "fully desaturated red is grey, got {r} {g} {b}"
        );
    }

    #[test]
    fn opacity_reaches_a_containers_children() {
        // The plain bug: a container's `opacity` used to fade its own paint
        // and leave everything inside it fully opaque.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <frame abs x="0" y="0" w="40" h="40" opacity="0.5">
                  <rect abs x="0" y="0" w="40" h="40" fill="#000000" />
                </frame>
              </frame>
            </gui>
            "##,
        );

        let grey = painted.get_pixel(20, 20).0[0];
        assert!(
            (125..=131).contains(&grey),
            "expected half black over white, got {grey}"
        );
    }

    #[test]
    fn overlapping_children_do_not_compound_a_groups_opacity() {
        // The whole group fades once. Fading each child instead would darken
        // wherever two of them overlap.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="60" h="60" fill="#ffffff">
                <frame abs x="0" y="0" w="60" h="60" opacity="0.5">
                  <rect abs x="5" y="5" w="30" h="30" fill="#000000" />
                  <rect abs x="20" y="20" w="30" h="30" fill="#000000" />
                </frame>
              </frame>
            </gui>
            "##,
        );

        let single = painted.get_pixel(10, 10).0[0];
        let overlap = painted.get_pixel(25, 25).0[0];
        assert_eq!(
            single, overlap,
            "the overlap must be no darker than either child alone"
        );
    }

    #[test]
    fn a_leaf_nodes_opacity_still_fades_it() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <rect abs x="0" y="0" w="40" h="40" fill="#000000" opacity="0.25" />
              </frame>
            </gui>
            "##,
        );

        let grey = painted.get_pixel(20, 20).0[0];
        assert!(
            (188..=194).contains(&grey),
            "expected a quarter of black over white, got {grey}"
        );
    }

    #[test]
    fn nested_opacity_multiplies() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <frame abs x="0" y="0" w="40" h="40" opacity="0.5">
                  <frame abs x="0" y="0" w="40" h="40" opacity="0.5">
                    <rect abs x="0" y="0" w="40" h="40" fill="#000000" />
                  </frame>
                </frame>
              </frame>
            </gui>
            "##,
        );

        let grey = painted.get_pixel(20, 20).0[0];
        assert!(
            (188..=194).contains(&grey),
            "0.5 inside 0.5 is a quarter, got {grey}"
        );
    }

    #[test]
    fn zero_opacity_hides_a_whole_subtree() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="40" h="40" fill="#ffffff">
                <frame abs x="0" y="0" w="40" h="40" opacity="0" fill="#ff0000">
                  <rect abs x="0" y="0" w="40" h="40" fill="#000000" />
                </frame>
              </frame>
            </gui>
            "##,
        );

        assert_eq!(painted.get_pixel(20, 20).0[0..3], [255, 255, 255]);
    }

    #[test]
    fn a_groups_opacity_fades_its_shadow_with_it() {
        // The shadow is part of the subtree, so it fades by the same amount.
        // Per-draw opacity never reached it at all.
        let shadow_at = |opacity: &str| {
            let painted = render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="60" h="60" fill="#ffffff">
                    <rect abs x="15" y="10" w="30" h="20" fill="#ffffff" {opacity}>
                      <appearance>
                        <effect type="drop-shadow" x="0" y="8" radius="4"
                                color="#000000ff" />
                      </appearance>
                    </rect>
                  </frame>
                </gui>
                "##
            ));
            painted.get_pixel(30, 36).0[0]
        };

        let solid = shadow_at("");
        let faded = shadow_at(r#"opacity="0.5""#);
        assert!(
            faded > solid + 20,
            "a faded group casts a fainter shadow: {faded} vs {solid}"
        );
    }

    #[test]
    fn layer_blur_softens_the_nodes_own_edge() {
        // A hard black square on white: blurred, its edge stops being a step
        // and the pixels either side of it move toward each other.
        let page = |effect: &str| {
            render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="60" h="60" fill="#ffffff">
                    <rect abs x="15" y="15" w="30" h="30" fill="#000000">
                      <appearance>{effect}</appearance>
                    </rect>
                  </frame>
                </gui>
                "##
            ))
        };

        let sharp = page("");
        let blurred = page(r#"<effect type="layer-blur" radius="8" />"#);

        // Just inside the edge: solid before, lifted after.
        assert_eq!(sharp.get_pixel(30, 16).0[0], 0);
        assert!(
            blurred.get_pixel(30, 16).0[0] > 30,
            "the inside of the edge lightens"
        );

        // Just outside it: untouched before, darkened after.
        assert_eq!(sharp.get_pixel(30, 12).0[0], 255);
        assert!(
            blurred.get_pixel(30, 12).0[0] < 225,
            "and ink spreads past the edge"
        );
    }

    #[test]
    fn a_filters_radius_is_sigma_and_a_shadows_is_twice_it() {
        // CSS uses "radius" for two different quantities, and this renderer
        // has to keep them apart. A `box-shadow`'s blur radius is twice the
        // Gaussian sigma; `filter: blur(r)` and `backdrop-filter: blur(r)`
        // take `r` *as* the sigma. kit renders `layer-blur` as the latter.
        //
        // Halving the filter radius, which is what this used to do, made every
        // layer blur half as strong as the reference and nothing noticed —
        // the existing blur tests all pass either way, because they only ask
        // whether the edge softened at all.
        let reach = |effect: &str| {
            let page = render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="200" h="120" fill="#ffffff">
                    <rect abs x="80" y="40" w="40" h="40" fill="#000000">
                      <appearance>{effect}</appearance>
                    </rect>
                  </frame>
                </gui>
                "##
            ));
            // How far ink carries past the box's right edge at x=120.
            (120..200)
                .take_while(|x| page.get_pixel(*x, 60).0[0] <= 250)
                .count()
        };

        let filtered = reach(r##"<effect type="layer-blur" radius="8" />"##);
        let shadowed =
            reach(r##"<effect type="drop-shadow" x="0" y="0" radius="16" color="#000000" />"##);
        let halved = reach(r##"<effect type="layer-blur" radius="4" />"##);

        assert_eq!(
            filtered, shadowed,
            "a filter of radius 8 and a shadow of radius 16 are the same blur"
        );
        assert!(
            filtered > halved + 4,
            "and radius 8 is plainly not radius 4: {filtered} against {halved}"
        );
    }

    #[test]
    fn layer_blur_blurs_the_subtree_not_the_backdrop() {
        // The distinction that separates it from `background-blur`: what sits
        // behind the node is left alone.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="80" h="40" fill="#ffffff">
                <rect abs x="0" y="0" w="30" h="40" fill="#ff0000" />
                <frame abs x="40" y="10" w="30" h="20" fill="#000000">
                  <appearance>
                    <effect type="layer-blur" radius="6" />
                  </appearance>
                </frame>
              </frame>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(10, 20).0[0..3],
            [255, 0, 0],
            "the sibling behind is not blurred"
        );
        assert!(
            painted.get_pixel(55, 8).0[0] < 250,
            "but the blurred node spreads past its own box"
        );
    }

    #[test]
    fn layer_blur_reaches_a_nodes_children() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="60" h="60" fill="#ffffff">
                <frame abs x="0" y="0" w="60" h="60">
                  <appearance>
                    <effect type="layer-blur" radius="8" />
                  </appearance>
                  <rect abs x="15" y="15" w="30" h="30" fill="#000000" />
                </frame>
              </frame>
            </gui>
            "##,
        );

        assert!(
            painted.get_pixel(30, 12).0[0] < 225,
            "the child is blurred with its parent"
        );
    }

    #[test]
    fn an_invisible_layer_blur_does_nothing() {
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="60" h="60" fill="#ffffff">
                <rect abs x="15" y="15" w="30" h="30" fill="#000000">
                  <appearance>
                    <effect type="layer-blur" radius="8" visible="false" />
                  </appearance>
                </rect>
              </frame>
            </gui>
            "##,
        );

        assert_eq!(painted.get_pixel(30, 16).0[0], 0, "the edge stays hard");
        assert_eq!(painted.get_pixel(30, 12).0[0], 255);
    }

    #[test]
    fn paints_clipping_bounds() {
        let document = parse_gui_xml(
            r##"
            <gui version="0.2">
              <col w="100" h="100" fill="#ffffff" clip>
                <rect x="150" y="150" w="50" h="50" fill="#ff0000" />
              </col>
            </gui>
            "##,
        )
        .expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);

        let path = std::env::temp_dir().join("dotgui-renderer-clip-test.png");
        paint_scene_to_png(&scene, &path).expect("png paints");

        let bytes = std::fs::read(&path).expect("png readable");
        let _ = std::fs::remove_file(&path);
        assert!(!bytes.is_empty());
    }

    #[test]
    fn translucent_raster_pixels_composite_against_the_backdrop() {
        // A single white pixel at 50% alpha over black must land near mid grey.
        // Handing tiny-skia straight-alpha bytes would paint it pure white.
        let mut translucent = Vec::new();
        image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 255, 255, 128]))
            .write_to(
                &mut std::io::Cursor::new(&mut translucent),
                image::ImageFormat::Png,
            )
            .expect("test image encodes");

        let document = parse_gui_xml(
            r##"
            <gui version="0.2">
              <col w="4" h="4" fill="#000000">
                <img src="assets/translucent.png" w="4" h="4" fit="fill" />
              </col>
            </gui>
            "##,
        )
        .expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);

        let mut package_assets = std::collections::BTreeMap::new();
        package_assets.insert("assets/translucent.png".to_owned(), translucent);
        let cache = AssetCache::new(std::env::temp_dir()).with_package_assets(package_assets);

        let png = paint_scene_to_png_bytes(&scene, Some(&cache), None).expect("scene paints");
        let painted = image::load_from_memory(&png)
            .expect("painted png decodes")
            .to_rgba8();

        let pixel = painted.get_pixel(2, 2);
        assert!(
            (100..=155).contains(&pixel[0]),
            "expected mid grey, painted {pixel:?}"
        );
    }

    #[test]
    fn each_segment_paints_in_its_own_colour() {
        let document = parse_gui_xml(
            r##"
            <gui version="0.2">
              <col w="220" h="40" fill="#ffffff" p="4">
                <text font-size="20" fill="#000000">
                  <segment value="RRRR" fill="#ff0000" />
                  <segment value="BBBB" fill="#0000ff" />
                </text>
              </col>
            </gui>
            "##,
        )
        .expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);

        let png = paint_scene_to_png_bytes(&scene, None, None).expect("scene paints");
        let painted = image::load_from_memory(&png)
            .expect("painted png decodes")
            .to_rgba8();

        let mut has_red = false;
        let mut has_blue = false;
        for pixel in painted.pixels() {
            let [r, g, b, _] = pixel.0;
            has_red |= r > 120 && g < 90 && b < 90;
            has_blue |= b > 120 && r < 90 && g < 90;
        }

        assert!(has_red, "the first segment should paint red glyphs");
        assert!(has_blue, "the second segment should paint blue glyphs");
    }

    /// Renders a document and hands back the pixels.
    #[test]
    fn a_hidden_node_keeps_its_space_but_does_not_paint() {
        // Three 20x20 boxes stacked with no gap in a 40x80 white frame. The
        // middle one is hidden, so its band reads white — but the third still
        // paints at y = 40..60, which is where it sits only because the hidden
        // one still occupies 20..40. That is the whole difference between
        // `visibility: hidden` and removing the node.
        let painted = render(
            r##"
            <gui version="0.2">
              <col w="40" h="80" fill="#ffffff">
                <rect w="20" h="20" fill="#000000" />
                <rect w="20" h="20" fill="#000000" visible="false" />
                <rect w="20" h="20" fill="#000000" />
              </col>
            </gui>
            "##,
        );

        assert_eq!(painted.get_pixel(10, 10).0[0..3], [0, 0, 0], "first paints");
        assert_eq!(
            painted.get_pixel(10, 30).0[0..3],
            [255, 255, 255],
            "the hidden one does not paint"
        );
        assert_eq!(
            painted.get_pixel(10, 50).0[0..3],
            [0, 0, 0],
            "the third still sits below the space the hidden one kept"
        );
    }

    #[test]
    fn hiding_a_container_hides_its_children() {
        let painted = render(
            r##"
            <gui version="0.2">
              <col w="40" h="40" fill="#ffffff">
                <row w="40" h="40" fill="#ff0000" visible="false">
                  <rect w="20" h="20" fill="#000000" />
                </row>
              </col>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(10, 10).0[0..3],
            [255, 255, 255],
            "the child goes with the container that hid it"
        );
    }

    #[test]
    fn a_child_can_take_itself_back_out_of_a_hidden_container() {
        // `visibility` is the one CSS visibility value a descendant can undo.
        let painted = render(
            r##"
            <gui version="0.2">
              <col w="40" h="40" fill="#ffffff">
                <row w="40" h="40" fill="#ff0000" visible="false">
                  <rect w="20" h="20" fill="#000000" visible="true" />
                </row>
              </col>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(10, 10).0[0..3],
            [0, 0, 0],
            "the child paints again"
        );
        assert_eq!(
            painted.get_pixel(30, 30).0[0..3],
            [255, 255, 255],
            "the container that hid itself still does not"
        );
    }

    #[test]
    fn a_hidden_node_takes_its_border_and_outline_with_it() {
        // Border and outline are painted after the children, on their own
        // path, so they need the same gate as the fill.
        let painted = render(
            r##"
            <gui version="0.2">
              <frame w="60" h="60" fill="#ffffff">
                <rect abs x="20" y="20" w="20" h="20" fill="#ffffff"
                      border="2 #00ff00" outline="2 #ff0000" outline-offset="4"
                      visible="false" />
              </frame>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(21, 30).0[0..3],
            [255, 255, 255],
            "no border"
        );
        assert_eq!(
            painted.get_pixel(15, 30).0[0..3],
            [255, 255, 255],
            "no outline"
        );
    }

    #[test]
    fn reverse_z_paints_the_first_child_on_top() {
        // Siblings have to overlap for paint order to be visible at all, and
        // a container here lays its children out in flow, so the two are
        // stacked with `abs` rather than by nesting them in a `<stack>`.
        // Document order normally puts the last one on top.
        let plain = render(
            r##"
            <gui version="0.2">
              <col w="40" h="40" fill="#ffffff">
                <rect abs x="0" y="0" w="40" h="40" fill="#ff0000" />
                <rect abs x="0" y="0" w="40" h="40" fill="#0000ff" />
              </col>
            </gui>
            "##,
        );
        assert_eq!(
            plain.get_pixel(20, 20).0[0..3],
            [0, 0, 255],
            "the last child normally wins"
        );

        let reversed = render(
            r##"
            <gui version="0.2">
              <col w="40" h="40" fill="#ffffff" reverse-z="true">
                <rect abs x="0" y="0" w="40" h="40" fill="#ff0000" />
                <rect abs x="0" y="0" w="40" h="40" fill="#0000ff" />
              </col>
            </gui>
            "##,
        );
        assert_eq!(
            reversed.get_pixel(20, 20).0[0..3],
            [255, 0, 0],
            "reverse-z puts the first child on top"
        );
    }

    #[test]
    fn reverse_z_is_true_by_presence() {
        // The spec makes it a presence boolean, and the parser normalises a
        // bare attribute to "true", so the valueless form has to work too.
        let painted = render(
            r##"
            <gui version="0.2">
              <col w="40" h="40" fill="#ffffff" reverse-z>
                <rect abs x="0" y="0" w="40" h="40" fill="#ff0000" />
                <rect abs x="0" y="0" w="40" h="40" fill="#0000ff" />
              </col>
            </gui>
            "##,
        );

        assert_eq!(painted.get_pixel(20, 20).0[0..3], [255, 0, 0]);
    }

    #[test]
    fn reverse_z_does_not_move_anything() {
        // It is a paint-order property: the boxes stay where layout put them.
        let painted = render(
            r##"
            <gui version="0.2">
              <col w="40" h="60" fill="#ffffff" reverse-z="true">
                <rect w="40" h="20" fill="#ff0000" />
                <rect w="40" h="20" fill="#0000ff" />
              </col>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(20, 10).0[0..3],
            [255, 0, 0],
            "the first child is still first in the column"
        );
        assert_eq!(
            painted.get_pixel(20, 30).0[0..3],
            [0, 0, 255],
            "the second is still second"
        );
    }

    #[test]
    fn z_index_still_outranks_reverse_z() {
        // `reverse-z` only decides between siblings that share a z-index; an
        // explicit one is the stronger statement and keeps its child on top.
        let painted = render(
            r##"
            <gui version="0.2">
              <col w="40" h="40" fill="#ffffff" reverse-z="true">
                <rect abs x="0" y="0" w="40" h="40" fill="#ff0000" />
                <rect abs x="0" y="0" w="40" h="40" fill="#0000ff" z-index="1" />
              </col>
            </gui>
            "##,
        );

        assert_eq!(
            painted.get_pixel(20, 20).0[0..3],
            [0, 0, 255],
            "the raised child stays on top"
        );
    }

    /// How many pixels along a horizontal line carry the border colour.
    fn painted_run(image: &image::RgbaImage, y: u32, from_x: u32, to_x: u32) -> u32 {
        (from_x..to_x)
            .filter(|x| image.get_pixel(*x, y).0[0..3] != [255, 255, 255])
            .count() as u32
    }

    #[test]
    fn a_dashed_border_leaves_gaps_a_solid_one_does_not() {
        let solid = render(
            r##"
            <gui version="0.2">
              <frame w="80" h="40" fill="#ffffff">
                <rect abs x="10" y="10" w="60" h="20" fill="#ffffff"
                      border="2 #000000 solid" />
              </frame>
            </gui>
            "##,
        );
        let dashed = render(
            r##"
            <gui version="0.2">
              <frame w="80" h="40" fill="#ffffff">
                <rect abs x="10" y="10" w="60" h="20" fill="#ffffff"
                      border="2 #000000 dashed" />
              </frame>
            </gui>
            "##,
        );

        let solid_run = painted_run(&solid, 10, 10, 70);
        let dashed_run = painted_run(&dashed, 10, 10, 70);
        assert!(solid_run > 50, "the solid top edge is continuous");
        assert!(
            dashed_run < solid_run,
            "the dashed one paints less of the same edge: {dashed_run} of {solid_run}"
        );
        assert!(dashed_run > 0, "but it does paint");
    }

    #[test]
    fn a_dotted_border_paints_less_than_a_dashed_one() {
        let dotted = render(
            r##"
            <gui version="0.2">
              <frame w="80" h="40" fill="#ffffff">
                <rect abs x="10" y="10" w="60" h="20" fill="#ffffff"
                      border="2 #000000 dotted" />
              </frame>
            </gui>
            "##,
        );
        let dashed = render(
            r##"
            <gui version="0.2">
              <frame w="80" h="40" fill="#ffffff">
                <rect abs x="10" y="10" w="60" h="20" fill="#ffffff"
                      border="2 #000000 dashed" />
              </frame>
            </gui>
            "##,
        );

        assert!(
            painted_run(&dotted, 10, 10, 70) < painted_run(&dashed, 10, 10, 70),
            "dots are shorter than dashes at the same spacing"
        );
    }

    #[test]
    fn a_sided_border_dashes_too() {
        // A border with different widths per side takes the other painting
        // path, which had to learn the same trick.
        let solid = render(
            r##"
            <gui version="0.2">
              <frame w="80" h="40" fill="#ffffff">
                <rect abs x="10" y="10" w="60" h="20" fill="#ffffff"
                      border="2 0 4 0 #000000 solid" />
              </frame>
            </gui>
            "##,
        );
        let dashed = render(
            r##"
            <gui version="0.2">
              <frame w="80" h="40" fill="#ffffff">
                <rect abs x="10" y="10" w="60" h="20" fill="#ffffff"
                      border="2 0 4 0 #000000 dashed" />
              </frame>
            </gui>
            "##,
        );

        assert!(
            painted_run(&dashed, 10, 10, 70) < painted_run(&solid, 10, 10, 70),
            "the top edge breaks up on the sided path too"
        );
    }

    /// How many pixels in a box are neither the background nor solid ink —
    /// the partial coverage antialiasing leaves along a glyph's edge.
    fn soft_pixels(image: &image::RgbaImage, w: u32, h: u32) -> u32 {
        let mut soft = 0;
        for y in 0..h.min(image.height()) {
            for x in 0..w.min(image.width()) {
                let p = image.get_pixel(x, y).0;
                let grey = p[0];
                if p[0] == p[1] && p[1] == p[2] && grey > 8 && grey < 247 {
                    soft += 1;
                }
            }
        }
        soft
    }

    #[test]
    fn optimize_speed_draws_text_without_antialiasing() {
        let smooth = render(
            r##"
            <gui version="0.2">
              <col w="120" h="40" fill="#ffffff">
                <text value="Handgloves" font-size="20" fill="#000000" />
              </col>
            </gui>
            "##,
        );
        let fast = render(
            r##"
            <gui version="0.2">
              <col w="120" h="40" fill="#ffffff">
                <text value="Handgloves" font-size="20" fill="#000000"
                      text-rendering="optimizeSpeed" />
              </col>
            </gui>
            "##,
        );

        let smooth_edges = soft_pixels(&smooth, 120, 40);
        let fast_edges = soft_pixels(&fast, 120, 40);
        assert!(smooth_edges > 0, "the default smooths its glyph edges");
        assert!(
            fast_edges < smooth_edges,
            "optimizeSpeed leaves harder edges: {fast_edges} against {smooth_edges}"
        );
    }

    #[test]
    fn the_other_text_rendering_values_draw_what_auto_draws() {
        // `optimizeLegibility` wants a shaper and `geometricPrecision` wants
        // unrounded advances, which is what layout already computes in. Both
        // are the default drawing, and this pins that they have not quietly
        // become something else.
        let baseline = render(
            r##"
            <gui version="0.2">
              <col w="120" h="40" fill="#ffffff">
                <text value="Handgloves" font-size="20" fill="#000000" />
              </col>
            </gui>
            "##,
        );

        for value in ["auto", "optimizeLegibility", "geometricPrecision"] {
            let painted = render(&format!(
                r##"
                <gui version="0.2">
                  <col w="120" h="40" fill="#ffffff">
                    <text value="Handgloves" font-size="20" fill="#000000"
                          text-rendering="{value}" />
                  </col>
                </gui>
                "##
            ));
            assert_eq!(
                painted.as_raw(),
                baseline.as_raw(),
                "{value} should draw what auto draws"
            );
        }
    }

    /// The bounding box of everything darker than the background.
    fn ink_bounds(image: &image::RgbaImage) -> Option<(u32, u32, u32, u32)> {
        let mut found: Option<(u32, u32, u32, u32)> = None;
        for y in 0..image.height() {
            for x in 0..image.width() {
                if image.get_pixel(x, y).0[0] < 200 {
                    found = Some(match found {
                        None => (x, y, x, y),
                        Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                    });
                }
            }
        }
        found
    }

    #[test]
    fn a_vertical_writing_mode_runs_the_text_down_the_box() {
        // The same string horizontally and vertically. Horizontally its ink
        // is wider than it is tall; turned on its side that has to reverse.
        let across = render(
            r##"
            <gui version="0.2">
              <frame w="120" h="120" fill="#ffffff">
                <text abs x="10" y="10" value="Handgloves" font-size="14"
                      fill="#000000" />
              </frame>
            </gui>
            "##,
        );
        let down = render(
            r##"
            <gui version="0.2">
              <frame w="120" h="120" fill="#ffffff">
                <text abs x="10" y="10" value="Handgloves" font-size="14"
                      fill="#000000" writing-mode="vertical-rl" />
              </frame>
            </gui>
            "##,
        );

        let (ax0, ay0, ax1, ay1) = ink_bounds(&across).expect("horizontal text paints");
        let (dx0, dy0, dx1, dy1) = ink_bounds(&down).expect("vertical text paints");

        assert!(
            ax1 - ax0 > ay1 - ay0,
            "the horizontal run is wider than it is tall"
        );
        assert!(
            dy1 - dy0 > dx1 - dx0,
            "the vertical run is taller than it is wide"
        );
    }

    #[test]
    fn the_two_vertical_modes_stack_their_lines_from_opposite_edges() {
        // Two lines, so there is a stacking direction to see. `vertical-rl`
        // puts the first line on the right of the block, `vertical-lr` on the
        // left, and the difference is which half of the box carries more ink.
        let ink_split = |mode: &str| {
            let painted = render(&format!(
                r##"
                <gui version="0.2">
                  <frame w="140" h="140" fill="#ffffff">
                    <text abs x="10" y="10" w="60" h="120"
                          value="Handgloves wave" font-size="14"
                          fill="#000000" writing-mode="{mode}" />
                  </frame>
                </gui>
                "##
            ));
            let (x0, _, x1, _) = ink_bounds(&painted).expect("text paints");
            (x0 + x1) / 2
        };

        assert!(
            ink_split("vertical-rl") > ink_split("vertical-lr"),
            "rl stacks from the right, lr from the left"
        );
    }

    #[test]
    fn horizontal_tb_is_left_exactly_as_it_was() {
        let bare = render(
            r##"
            <gui version="0.2">
              <frame w="120" h="60" fill="#ffffff">
                <text abs x="10" y="10" value="Handgloves" font-size="14"
                      fill="#000000" />
              </frame>
            </gui>
            "##,
        );
        let declared = render(
            r##"
            <gui version="0.2">
              <frame w="120" h="60" fill="#ffffff">
                <text abs x="10" y="10" value="Handgloves" font-size="14"
                      fill="#000000" writing-mode="horizontal-tb" />
              </frame>
            </gui>
            "##,
        );

        assert_eq!(bare.as_raw(), declared.as_raw());
    }

    fn render(xml: &str) -> image::RgbaImage {
        let document = parse_gui_xml(xml).expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);
        let png = paint_scene_to_png_bytes(&scene, None, None).expect("scene paints");
        image::load_from_memory(&png)
            .expect("painted png decodes")
            .to_rgba8()
    }

    const SHADOW_CARD: &str = r##"
        <gui version="0.2">
          <col w="80" h="80" fill="#ffffff" p="20">
            <rect w="40" h="20" fill="#ffffff">
              <appearance>
                <effect type="drop-shadow" x="0" y="6" radius="8" color="#000000ff" EXTRA />
              </appearance>
            </rect>
          </col>
        </gui>
    "##;

    #[test]
    fn a_drop_shadow_darkens_the_canvas_below_its_node() {
        let painted = render(&SHADOW_CARD.replace("EXTRA", ""));

        // The card occupies y=20..40; the shadow is thrown 6px down.
        let below = painted.get_pixel(40, 48);
        assert!(
            below[0] < 240,
            "expected a shadow under the card, found {below:?}"
        );

        // Well away from the card the canvas stays white.
        let corner = painted.get_pixel(2, 2);
        assert!(corner[0] > 250, "the shadow should not reach the corner");
    }

    #[test]
    fn an_invisible_effect_is_not_drawn() {
        let painted = render(&SHADOW_CARD.replace("EXTRA", r#"visible="false""#));

        assert_eq!(
            painted.get_pixel(40, 48)[0],
            255,
            "visible=\"false\" should leave the canvas untouched"
        );
    }

    #[test]
    fn spread_widens_the_shadow() {
        let tight = render(&SHADOW_CARD.replace("EXTRA", ""));
        let wide = render(&SHADOW_CARD.replace("EXTRA", r#"spread="6""#));

        let darkness = |image: &image::RgbaImage| {
            image
                .pixels()
                .map(|pixel| 255u32 - u32::from(pixel[0]))
                .sum::<u32>()
        };

        assert!(
            darkness(&wide) > darkness(&tight),
            "a positive spread should cast more shadow"
        );
    }

    #[test]
    fn a_background_blur_saturates_its_backdrop_like_glass_does() {
        // kit emits `blur(<radius>px) saturate(<saturation>%)` for a plain
        // `background-blur` as much as for `glass`, defaulting to 180%. This
        // renderer applied the lift only to `glass`, so every frosted panel
        // came out flat — a third of `effects-blur.guix` differed from kit
        // for this one reason, and the existing blur tests all passed anyway
        // because they only ask whether the backdrop softened.
        let panel = |saturation: &str| {
            let painted = render(&format!(
                r##"
                <gui version="0.2">
                  <col w="80" h="60" fill="#1f4e79">
                    <rect w="80" h="60" fill="#ffffff59">
                      <appearance>
                        <effect type="background-blur" radius="8" {saturation} />
                      </appearance>
                    </rect>
                  </col>
                </gui>
                "##
            ));
            painted.get_pixel(40, 30).0
        };

        let default = panel("");
        let flat = panel(r#"saturation="100""#);

        // Saturation pushes a colour away from its own luma, so the blue
        // backdrop gets bluer and loses red. `saturate(100%)` is the identity.
        assert!(
            default[2] > flat[2] + 10,
            "the default lifts blue: {default:?} against {flat:?}"
        );
        assert!(
            default[0] < flat[0] - 10,
            "and drops red: {default:?} against {flat:?}"
        );
    }

    #[test]
    fn a_background_blur_softens_what_is_behind_it() {
        // A hard black/white edge behind a frosted panel must come out grey
        // where the panel covers it.
        let painted = render(
            r##"
            <gui version="0.2">
              <grid unit="10" w="100" h="60" fill="#ffffff">
                <rect gc="1/5" gr="1/6" fill="#000000" />
                <rect gc="1/10" gr="3/4" fill="#ffffff00">
                  <appearance>
                    <effect type="background-blur" radius="20" />
                  </appearance>
                </rect>
              </grid>
            </gui>
            "##,
        );

        // Just right of the black block, inside the panel: blurred, so grey.
        let inside = painted.get_pixel(52, 25)[0];
        // The same column above the panel keeps its hard white.
        let outside = painted.get_pixel(52, 5)[0];

        assert!(
            (10..245).contains(&inside),
            "expected a blurred edge inside the panel, found {inside}"
        );
        assert_eq!(outside, 255, "outside the panel the edge stays hard");
    }

    /// Like `render_with_asset`, but with the document's fonts resolved.
    ///
    /// SVG text needs them: resvg draws only with a face it has been handed.
    fn render_svg_with_fonts(xml: &str, src: &str, svg: &str) -> image::RgbaImage {
        let document = parse_gui_xml(xml).expect("valid gui");
        let mut package_assets = std::collections::BTreeMap::new();
        package_assets.insert(src.to_owned(), svg.as_bytes().to_vec());
        let cache = AssetCache::new(std::env::temp_dir()).with_package_assets(package_assets);
        let fonts = crate::FontStore::from_document(&document, &cache).expect("fonts resolve");

        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);
        let png =
            paint_scene_to_png_bytes(&scene, Some(&cache), Some(&fonts)).expect("scene paints");
        image::load_from_memory(&png)
            .expect("painted png decodes")
            .to_rgba8()
    }

    #[test]
    fn an_svg_honours_its_fit_instead_of_stretching() {
        // A 2:1 SVG in a square box. `contain` letterboxes it; the old code
        // scaled each axis to the box on its own, which is `fill` whatever the
        // document asked for.
        const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 50"><rect width="100" height="50" fill="#ff0000"/></svg>"##;
        let page = |fit: &str| {
            render_svg_with_fonts(
                &format!(
                    r##"
                    <gui version="0.2">
                      <frame w="100" h="100" fill="#ffffff">
                        <img abs x="0" y="0" w="100" h="100" src="assets/band.svg" fit="{fit}" />
                      </frame>
                    </gui>
                    "##
                ),
                "assets/band.svg",
                SVG,
            )
        };

        let red =
            |image: &image::RgbaImage, x: u32, y: u32| image.get_pixel(x, y).0[0..3] == [255, 0, 0];

        let contained = page("contain");
        assert!(red(&contained, 50, 50), "the band sits across the middle");
        assert!(!red(&contained, 50, 5), "and leaves the top bare");
        assert!(!red(&contained, 50, 95), "and the bottom");

        // `fill` is the old behaviour, and still reaches both edges.
        let filled = page("fill");
        assert!(red(&filled, 50, 5) && red(&filled, 50, 95));
    }

    #[test]
    #[cfg_attr(not(target_os = "macos"), ignore = "reads macOS font files")]
    fn text_inside_an_svg_is_drawn() {
        // usvg starts with an empty font database and silently drops any text
        // it cannot find a face for, so SVG text used to paint nothing at all.
        const WITH_TEXT: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 50"><text x="4" y="34" font-family="Helvetica" font-size="34" fill="#000000">HHH</text></svg>"##;
        const WITHOUT: &str =
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 50"></svg>"##;

        let page = |svg: &str| {
            render_svg_with_fonts(
                r##"
                <gui version="0.2">
                  <frame w="100" h="50" fill="#ffffff">
                    <img abs x="0" y="0" w="100" h="50" src="assets/label.svg" fit="fill" />
                  </frame>
                </gui>
                "##,
                "assets/label.svg",
                svg,
            )
        };

        let inked = |image: &image::RgbaImage| {
            (0..50)
                .flat_map(|y| (0..100).map(move |x| (x, y)))
                .filter(|(x, y)| image.get_pixel(*x, *y).0[0..3] != [255, 255, 255])
                .count()
        };

        assert_eq!(inked(&page(WITHOUT)), 0, "an empty SVG marks nothing");
        assert!(inked(&page(WITH_TEXT)) > 50, "the glyphs reach the canvas");
    }

    #[test]
    fn paints_raster_image_fit_modes() {
        const RED_PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 0, 0, 3, 1, 0, 2, 175, 172, 150, 14, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];

        let document = parse_gui_xml(
            r##"
            <gui version="0.2">
              <col w="100" h="100">
                <img src="assets/red.png" w="100" h="100" fit="cover" />
              </col>
            </gui>
            "##,
        )
        .expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);

        let mut package_assets = std::collections::BTreeMap::new();
        package_assets.insert("assets/red.png".to_owned(), RED_PNG.to_vec());
        let cache = AssetCache::new(std::env::temp_dir()).with_package_assets(package_assets);

        let path = std::env::temp_dir().join("dotgui-renderer-raster-test.png");
        paint_scene_to_png_with_assets(&scene, &path, &cache).expect("png paints");

        let bytes = std::fs::read(&path).expect("png readable");
        let _ = std::fs::remove_file(&path);
        assert!(!bytes.is_empty());
    }

    #[test]
    fn paints_stroke_alignments() {
        let document = parse_gui_xml(
            r##"
            <gui version="0.2">
              <col w="100" h="100" fill="#ffffff" border="2 #000000 solid outside">
                <rect w="50" h="50" border="2 #ff0000 solid center" />
              </col>
            </gui>
            "##,
        )
        .expect("valid gui");
        let layout = compute_taffy_layout(&document).expect("layout computes");
        let scene = build_scene(&document, &layout);

        let path = std::env::temp_dir().join("dotgui-renderer-stroke-test.png");
        paint_scene_to_png(&scene, &path).expect("png paints");

        let bytes = std::fs::read(&path).expect("png readable");
        let _ = std::fs::remove_file(&path);
        assert!(!bytes.is_empty());
    }

    #[test]
    fn a_layer_covers_what_its_subtree_paints_not_the_whole_canvas() {
        // A seven-pixel rotated square on a tall page: the layer it needs is a
        // few pixels across, not the page.
        let document = parse_gui_xml(
            r##"<gui version="0.2">
              <col w="400" h="12000" p="20">
                <rect w="7" h="7" rotation="45" fill="#9747ff" />
              </col>
            </gui>"##,
        )
        .unwrap();
        let layout = compute_taffy_layout(&document).unwrap();
        let scene = build_scene(&document, &layout);
        let canvas = Pixmap::new(400, 12000).unwrap();
        let square = &scene.root.children[0];

        let region =
            layer_region(square, paint_extent(square), &canvas).expect("it lands on the canvas");
        assert!(
            region.width < 40 && region.height < 40,
            "{}×{}",
            region.width,
            region.height
        );
    }

    #[test]
    fn a_layer_still_holds_a_shadow_that_reaches_past_its_box() {
        // Opacity puts the card through a layer; its shadow falls well outside
        // the card and has to survive the layer being cut to size.
        let faded = render(
            &SHADOW_CARD
                .replace(
                    r##"<rect w="40" h="20" fill="#ffffff">"##,
                    r##"<rect w="40" h="20" fill="#ffffff" opacity="0.99">"##,
                )
                .replace("EXTRA", ""),
        );
        let solid = render(&SHADOW_CARD.replace("EXTRA", ""));

        let below_card = faded.get_pixel(40, 47);
        assert!(below_card[0] < 250, "the shadow is painted: {below_card:?}");
        // A 1% fade moves a pixel a few levels; a shadow cut off at the layer's
        // edge would move it by a hundred or more.
        for (x, y, pixel) in solid.enumerate_pixels() {
            let other = faded.get_pixel(x, y);
            for channel in 0..3 {
                assert!(
                    (pixel[channel] as i16 - other[channel] as i16).abs() <= 8,
                    "({x}, {y}): {pixel:?} against {other:?}"
                );
            }
        }
    }

    #[test]
    fn a_rotated_node_draws_the_same_far_down_a_page_as_at_its_top() {
        let at = |top: f32| {
            render(&format!(
                r##"<gui version="0.2">
                  <col w="60" h="{height}" fill="#262626" pt="{top}" pl="20.3">
                    <rect w="7" h="7" rotation="45" fill="#9747ff" />
                  </col>
                </gui>"##,
                height = top + 40.0,
            ))
        };
        let near = at(20.5);
        let far = at(12020.5);
        for y in 15..35 {
            for x in 15..35 {
                let a = near.get_pixel(x, y);
                let b = far.get_pixel(x, y + 12000);
                for channel in 0..4 {
                    assert!(
                        (a[channel] as i16 - b[channel] as i16).abs() <= 1,
                        "({x}, {y}): {a:?} against {b:?}"
                    );
                }
            }
        }
    }
}
