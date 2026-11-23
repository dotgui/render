//! WASM bindings for the `.gui` renderer.
//!
//! The browser has no filesystem and no HTTP client we can reach from Rust, so
//! this crate builds `dotgui-renderer` with its `net` feature off. Assets and
//! fonts have to travel with the document: prefer the `*_from_package` entry
//! points, which read a packaged `.gui` from memory.

use dotgui_renderer::{
    build_scene, compute_taffy_layout_with_text, font_urls_in_stylesheet, google_stylesheet_urls,
    missing_system_font_files, normalize_presence_attrs, paint_scene_to_png_bytes, parse_gui_xml,
    parse_gui_xml_with, parse_library, parse_standalone_xml, read_gui_package, AssetCache,
    FontStore, GuiDocument, GuiNode, LayoutRect, Library, Modes, Page, ParseError, ParseOptions,
    PixelRect, SceneChanges, RENDERER_VERSION, SUPPORTED_VERSION,
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use wasm_bindgen::prelude::*;

/// A parsed document plus whatever assets came packaged with it.
struct Loaded {
    document: GuiDocument,
    cache: AssetCache,
}

fn to_js(err: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&err.to_string())
}

fn load_xml(xml: &str) -> Result<Loaded, JsValue> {
    Ok(Loaded {
        // Markup handed over on its own is a standalone document (RFC-0043).
        document: parse_standalone_xml(xml).map_err(to_js)?,
        // No packaged assets: `src` values that are not data URIs cannot be
        // resolved without a host filesystem.
        cache: in_memory_cache(BTreeMap::new()),
    })
}

/// A package's only document. These one-shot entry points draw one screen; a
/// package of several goes through [`Engine::load_package`].
fn load_package(bytes: &[u8]) -> Result<Loaded, JsValue> {
    let package = read_gui_package(bytes).map_err(to_js)?;
    let document = package.single_document().map_err(to_js)?;
    let library = package.parse_library();
    Ok(Loaded {
        document: package
            .parse_document(document, library.as_ref())
            .map_err(to_js)?,
        cache: in_memory_cache(package.assets),
    })
}

/// Re-encodes a painted PNG as `png`, `webp` or `jpeg`.
fn encode_png_as(png: Vec<u8>, format: &str) -> Result<Vec<u8>, String> {
    use image::{ImageFormat, Rgba, RgbaImage};
    let target = match format {
        "png" => return Ok(png),
        "webp" => ImageFormat::WebP,
        "jpeg" | "jpg" => ImageFormat::Jpeg,
        other => {
            return Err(format!(
                "unknown image format '{other}': use png, webp or jpeg"
            ))
        }
    };
    let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png)
        .map_err(|err| err.to_string())?
        .to_rgba8();
    let mut out = std::io::Cursor::new(Vec::new());
    if target == ImageFormat::Jpeg {
        // JPEG has no alpha: composite onto white, as a browser screenshot does.
        let mut flat = RgbaImage::from_pixel(
            decoded.width(),
            decoded.height(),
            Rgba([255, 255, 255, 255]),
        );
        image::imageops::overlay(&mut flat, &decoded, 0, 0);
        image::DynamicImage::ImageRgba8(flat)
            .to_rgb8()
            .write_to(&mut out, target)
            .map_err(|err| err.to_string())?;
    } else {
        decoded
            .write_to(&mut out, target)
            .map_err(|err| err.to_string())?;
    }
    Ok(out.into_inner())
}

/// An asset cache that never touches disk.
///
/// `AssetCache` only reads or writes its root when it has to fetch something
/// remote, which the `net` feature gates off in this build.
fn in_memory_cache(assets: BTreeMap<String, Vec<u8>>) -> AssetCache {
    AssetCache::new(".").with_package_assets(assets)
}

impl Loaded {
    fn render_png(&self) -> Result<Vec<u8>, JsValue> {
        let fonts = FontStore::from_document(&self.document, &self.cache).unwrap_or_default();
        let layout = compute_taffy_layout_with_text(&self.document, &fonts).map_err(to_js)?;
        let scene = build_scene(&self.document, &layout);
        paint_scene_to_png_bytes(&scene, Some(&self.cache), Some(&fonts)).map_err(to_js)
    }

    fn scene_json(&self) -> Result<String, JsValue> {
        let fonts = FontStore::from_document(&self.document, &self.cache).unwrap_or_default();
        let layout = compute_taffy_layout_with_text(&self.document, &fonts).map_err(to_js)?;
        let scene = build_scene(&self.document, &layout);
        serde_json::to_string_pretty(&scene).map_err(to_js)
    }

    fn layout_json(&self) -> Result<String, JsValue> {
        let fonts = FontStore::from_document(&self.document, &self.cache).unwrap_or_default();
        let layout = compute_taffy_layout_with_text(&self.document, &fonts).map_err(to_js)?;
        serde_json::to_string_pretty(&layout).map_err(to_js)
    }
}

/// A renderer that outlives one call, for a host that redraws as a document is
/// edited.
///
/// It holds the bytes a document needs and cannot fetch for itself: a package's
/// own assets, and whatever the host has fetched on its behalf — Google font
/// stylesheets and files, remote images, the host's system font files — each
/// kept under the exact URL or path the document resolves it by. The markup is
/// not held: the host owns it, edits it, and passes the current text to every
/// [`Engine::render`].
#[wasm_bindgen]
pub struct Engine {
    cache: AssetCache,
    /// The fonts the last render loaded, kept while the document declares the
    /// same fonts and no asset has arrived since. Parsing font files is the
    /// slowest step that does not depend on the design, and an edit almost
    /// never changes the declarations, so an edit should not pay for it again.
    fonts: RefCell<Option<LoadedFonts>>,
    /// The package the markup comes from, once one is loaded. Without one,
    /// markup is a standalone document.
    package: RefCell<Option<PackageContext>>,
    /// Pages laid out recently, most recent first. A view that zooms, pans or
    /// shows several pages at once paints the same markup over and over, and
    /// only the first paint should pay for parsing and layout.
    pages: RefCell<Vec<Rc<KeptPage>>>,
    /// The mode to render in, by axis (RFC-0037), as the host last set it.
    ///
    /// Empty means every axis takes the document's own default, which is what
    /// a host that never calls [`Engine::set_mode`] gets.
    mode: RefCell<Modes>,
    /// Bumped whenever something outside a document changes what it resolves
    /// to: the library, or the active mode.
    library_generation: std::cell::Cell<u64>,
}

/// How many laid-out pages the engine keeps: a deck's worth.
const KEPT_PAGES: usize = 48;

/// A page laid out for one piece of markup, and what it was laid out with.
struct KeptPage {
    xml: String,
    library: bool,
    library_generation: u64,
    fonts: Rc<FontStore>,
    page: Page,
    warnings: Vec<String>,
    /// The layout as JSON, made the first time a frame is asked for it.
    layout_json: RefCell<Option<Rc<str>>>,
}

impl KeptPage {
    fn layout_json(&self) -> Result<Rc<str>, JsValue> {
        if let Some(json) = self.layout_json.borrow().as_ref() {
            return Ok(Rc::clone(json));
        }
        let json: Rc<str> = serde_json::to_string(self.page.layout())
            .map_err(to_js)?
            .into();
        self.layout_json.replace(Some(Rc::clone(&json)));
        Ok(json)
    }
}

/// How a loaded package's documents are read.
struct PackageContext {
    /// `library.guix` as last loaded or edited, or why it did not parse.
    library: Option<Result<Library, String>>,
    /// The markup `library` was read from.
    library_xml: Option<String>,
    /// A library or several documents: every document must declare 0.3.
    multi_document: bool,
}

struct LoadedFonts {
    /// The `<fonts>` declarations these were loaded for.
    declarations: String,
    store: Rc<FontStore>,
    warnings: Vec<String>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            cache: in_memory_cache(BTreeMap::new()),
            fonts: RefCell::new(None),
            package: RefCell::new(None),
            pages: RefCell::new(Vec::new()),
            mode: RefCell::new(Modes::new()),
            library_generation: std::cell::Cell::new(0),
        }
    }
}

/// One render: the pixels, and the geometry a host needs to answer "what is
/// under this point".
#[wasm_bindgen]
pub struct Frame {
    width: u32,
    height: u32,
    /// Where the frame's top-left pixel sits in the page painted at its
    /// density: 0, 0 for a whole page.
    x: i32,
    y: i32,
    /// Device pixels per document pixel this frame was drawn at.
    density: f32,
    pixels: Vec<u8>,
    page: Rc<KeptPage>,
    warnings: Vec<String>,
}

#[wasm_bindgen]
impl Frame {
    #[wasm_bindgen(getter)]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[wasm_bindgen(getter)]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The frame's left edge in the page's pixels at [`Frame::density`].
    #[wasm_bindgen(getter)]
    pub fn x(&self) -> i32 {
        self.x
    }

    /// The frame's top edge in the page's pixels at [`Frame::density`].
    #[wasm_bindgen(getter)]
    pub fn y(&self) -> i32 {
        self.y
    }

    /// The density the frame was drawn at: the one asked for, or less when
    /// the page would not fit a canvas at it (see [`MAX_CANVAS_SIDE`]).
    #[wasm_bindgen(getter)]
    pub fn density(&self) -> f32 {
        self.density
    }

    /// Straight RGBA, row by row: the bytes of an `ImageData` of
    /// `width` x `height`, ready for `putImageData` with no PNG in between.
    #[wasm_bindgen(getter)]
    pub fn pixels(&self) -> Vec<u8> {
        self.pixels.clone()
    }

    /// The whole page's layout tree as JSON, in document pixels, with every
    /// node's attributes. The same for every frame of one page, so a host
    /// that already has it need not ask again.
    #[wasm_bindgen(getter)]
    pub fn layout(&self) -> Result<String, JsValue> {
        Ok(self.page.layout_json()?.to_string())
    }

    /// Fonts that did not resolve, and what was used instead.
    #[wasm_bindgen(getter)]
    pub fn warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }
}

#[wasm_bindgen]
impl Engine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Engine {
        Engine::default()
    }

    /// Holds `bytes` under `key`: a package path, a remote URL, or the path of
    /// a system font file the host listed.
    pub fn set_asset(&mut self, key: String, bytes: Vec<u8>) {
        self.cache.insert_package_asset(key, bytes);
        self.fonts.replace(None);
    }

    /// Reads a packaged `.gui`, keeps its assets and library, and returns its
    /// pages as JSON:
    ///
    /// ```json
    /// { "documents": [{ "name": "01-welcome.guix", "xml": "<gui …" }],
    ///   "library": { "name": "library.guix", "xml": "<gui …", "hasPage": true } }
    /// ```
    ///
    /// Documents are in presentation order. `library` is `null` when the
    /// package has none. A document that is not valid UTF-8 comes back with
    /// `xml: null` and an `error`, so the rest still open.
    pub fn load_package(&mut self, package: &[u8]) -> Result<String, JsValue> {
        let package = read_gui_package(package).map_err(to_js)?;
        let library = package.parse_library();

        let page = |document: &dotgui_renderer::PackageDocument| match document.xml() {
            Ok(xml) => serde_json::json!({ "name": document.name, "xml": xml }),
            Err(err) => {
                serde_json::json!({ "name": document.name, "xml": null, "error": err.to_string() })
            }
        };
        let mut library_json = package.library.as_ref().map(page);
        if let (Some(json), Some(Ok(parsed))) = (library_json.as_mut(), library.as_ref()) {
            json["hasPage"] = parsed.has_page().into();
        }
        let pages = serde_json::json!({
            "documents": package.documents.iter().map(page).collect::<Vec<_>>(),
            "library": library_json,
        });

        let library_xml = package
            .library
            .as_ref()
            .and_then(|file| file.xml().ok())
            .map(ToOwned::to_owned);
        self.library_generation
            .set(self.library_generation.get() + 1);
        self.package.replace(Some(PackageContext {
            library_xml,
            library: library.map(|result| result.map_err(|err| library_reason(&err))),
            multi_document: package.is_multi_document(),
        }));
        for (key, bytes) in package.assets {
            self.cache.insert_package_asset(key, bytes);
        }
        self.fonts.replace(None);
        serde_json::to_string(&pages).map_err(to_js)
    }

    /// The mode to render in, as `{"theme": "dark"}` (RFC-0037).
    ///
    /// It applies to every document read from here on, and only to the axes a
    /// document declares — asking for an axis it does not have changes
    /// nothing. A subtree that pins `mode-{axis}` keeps its own mode whatever
    /// is set here, so a light card stays light on a page turned dark.
    ///
    /// One axis at a time, because that is how a viewer uses it: a theme
    /// switch sets `theme`, and leaves `density` alone. `None` drops the axis
    /// and returns it to the document's own default.
    pub fn set_mode(&self, axis: &str, value: Option<String>) {
        let mut mode = self.mode.borrow_mut();
        let changed = match value {
            Some(value) => mode.insert(axis.to_owned(), value.clone()) != Some(value),
            None => mode.remove(axis).is_some(),
        };
        drop(mode);

        if changed {
            // Every laid-out page held was resolved in the old mode.
            self.library_generation
                .set(self.library_generation.get() + 1);
        }
    }

    /// Returns every axis to the document's own default.
    pub fn clear_modes(&self) {
        if self.mode.borrow().is_empty() {
            return;
        }
        self.mode.borrow_mut().clear();
        self.library_generation
            .set(self.library_generation.get() + 1);
    }

    /// The font files on the host, by path — what a native renderer would find
    /// in the host's font directories. `source="system"` families resolve
    /// against this list exactly as they would against those directories; the
    /// files' bytes arrive through [`Engine::set_asset`], as
    /// [`Engine::missing_font_files`] asks for them.
    pub fn set_host_font_files(&mut self, paths: Vec<String>) {
        let cache = std::mem::replace(&mut self.cache, AssetCache::new("."));
        self.cache = cache.with_host_font_files(paths.into_iter().map(Into::into).collect());
        self.fonts.replace(None);
    }

    /// The system font files this document needs whose bytes the engine does
    /// not hold yet. Like [`Engine::missing_font_urls`], ask again after supplying
    /// them: a family that is not installed falls back to the next UI font.
    pub fn missing_font_files(
        &self,
        xml: &str,
        library: Option<bool>,
    ) -> Result<Vec<String>, JsValue> {
        let document = self.read(xml, library)?;
        Ok(missing_system_font_files(&document, &self.cache))
    }

    /// The web font URLs this document needs that the engine does not hold
    /// yet: Google stylesheets, then the font files they name.
    ///
    /// Font files are only known once their stylesheet is held, so a host
    /// fetches what this returns and asks again until it comes back empty.
    /// Fonts decide where text breaks, so a host should wait for these before
    /// a first render, or the layout will jump when they arrive.
    pub fn missing_font_urls(
        &self,
        xml: &str,
        library: Option<bool>,
    ) -> Result<Vec<String>, JsValue> {
        let document = self.read(xml, library)?;
        let mut wanted = Vec::new();

        for stylesheet in google_stylesheet_urls(&document) {
            // Only a held stylesheet is read: resolving one that is not held
            // would try to fetch it, which this build cannot.
            if !self.cache.has_package_asset(&stylesheet) {
                wanted.push(stylesheet);
            } else if let Ok(css) = self.cache.resolve(&stylesheet) {
                wanted.extend(font_urls_in_stylesheet(&String::from_utf8_lossy(
                    &css.bytes,
                )));
            }
        }

        Ok(self.not_held(wanted))
    }

    /// The remote images this document needs that the engine does not hold
    /// yet: `src` values, `url(...)` fills, and tokens that name either.
    ///
    /// Images never move the layout — their boxes are sized by the markup — so
    /// a host can render first and fill these in when they arrive.
    pub fn missing_image_urls(
        &self,
        xml: &str,
        library: Option<bool>,
    ) -> Result<Vec<String>, JsValue> {
        let document = self.read(xml, library)?;
        let mut wanted = Vec::new();
        collect_remote_urls(&document.root, &mut wanted);
        wanted.extend(
            document
                .metadata
                .tokens
                .values()
                .flat_map(|value| remote_urls_in(value)),
        );
        Ok(self.not_held(wanted))
    }

    /// Renders at `density` device pixels per document pixel — pass the
    /// screen's `devicePixelRatio` for a sharp canvas. The layout stays in
    /// document pixels, so hit testing does not change with density.
    ///
    /// Pass `library: true` when `xml` is the package's `library.guix`: its
    /// page is drawn, and every later document resolves against this markup,
    /// so an edit to the library shows up in the documents that use it.
    ///
    /// The page is kept laid out, so rendering the same markup again — at
    /// another density, or by region — only paints.
    pub fn render(&self, xml: &str, density: f32, library: Option<bool>) -> Result<Frame, JsValue> {
        let kept = self.page_for(xml, library)?;
        let mut warnings = kept.warnings.clone();
        let (page_width, page_height) = kept.page.size();
        let requested = usable_density(density);
        let density = fitting_density(requested, page_width, page_height);
        if density < requested {
            warnings.push(format!(
                "drawn at {density:.2}x instead of {requested}x: at {requested}x this {}×{} page is larger than a browser canvas can draw",
                page_width.round(),
                page_height.round()
            ));
        }
        let (width, height, pixels) = kept
            .page
            .paint(density, Some(&self.cache), Some(&kept.fonts))
            .map_err(to_js)?;
        Ok(Frame {
            width,
            height,
            x: 0,
            y: 0,
            density,
            pixels,
            page: kept,
            warnings,
        })
    }

    /// Renders one rectangle of the page at `scale`: what a zoomed-in view or
    /// a screenshot of one area needs, without painting the rest.
    ///
    /// `x`, `y`, `width` and `height` are in the pixels of the page painted at
    /// `scale` — at 2, a 1280×720 page is 2560×1440 of them — so regions laid
    /// side by side tile the page exactly. Parts past the page are transparent.
    // Plain numbers cross into JavaScript as they are; a rectangle type would
    // be one more object for every caller to build per frame.
    #[allow(clippy::too_many_arguments)]
    pub fn render_region(
        &self,
        xml: &str,
        scale: f32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        library: Option<bool>,
    ) -> Result<Frame, JsValue> {
        drawable_region(width, height).map_err(to_js)?;
        let kept = self.page_for(xml, library)?;
        let scale = usable_density(scale);
        let region = PixelRect {
            x,
            y,
            width,
            height,
        };
        let (width, height, pixels) = kept
            .page
            .paint_region(scale, region, Some(&self.cache), Some(&kept.fonts))
            .map_err(to_js)?;
        Ok(Frame {
            width,
            height,
            x,
            y,
            density: scale,
            pixels,
            warnings: kept.warnings.clone(),
            page: kept,
        })
    }

    /// The box of the first element whose `attribute` is `value` — an `id`, a
    /// layer `name`, a `data-uid` — as `[x, y, width, height]` in document
    /// pixels, or nothing when no element has it.
    pub fn element_bounds(
        &self,
        xml: &str,
        attribute: &str,
        value: &str,
        library: Option<bool>,
    ) -> Result<Option<Vec<f32>>, JsValue> {
        let kept = self.page_for(xml, library)?;
        Ok(kept
            .page
            .element_bounds(attribute, value)
            .map(|rect| vec![rect.x, rect.y, rect.width, rect.height]))
    }

    /// The lines of the text element whose `attribute` is `value`, as JSON:
    /// `[{ top, height, baseline, text, carets }]` in document pixels, where
    /// `carets` holds a position before each character and after the last. What
    /// an editor puts its caret and selection on, so they sit on the
    /// renderer's own glyphs. `undefined` when no text element matches.
    pub fn text_lines(
        &self,
        xml: &str,
        attribute: &str,
        value: &str,
        library: Option<bool>,
    ) -> Result<Option<String>, JsValue> {
        let kept = self.page_for(xml, library)?;
        kept.page
            .text_lines(attribute, value, Some(&kept.fonts))
            .map(|lines| {
                serde_json::to_string(&lines).map_err(|err| JsValue::from_str(&err.to_string()))
            })
            .transpose()
    }

    /// An area of the page, in document pixels, drawn at `scale` — ready for a
    /// canvas. Its edges snap outward to whole pixels; the frame's `x` and `y`
    /// say where it landed.
    #[allow(clippy::too_many_arguments)]
    pub fn render_area(
        &self,
        xml: &str,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        scale: f32,
        library: Option<bool>,
    ) -> Result<Frame, JsValue> {
        let scale = usable_density(scale);
        let region = PixelRect::covering(
            LayoutRect {
                x,
                y,
                width,
                height,
            },
            scale,
        );
        self.render_region(
            xml,
            scale,
            region.x,
            region.y,
            region.width,
            region.height,
            library,
        )
    }

    /// One element as it appears on the page, grown by `padding` document
    /// pixels on each side, drawn at `scale` — ready for a canvas.
    pub fn render_element(
        &self,
        xml: &str,
        attribute: &str,
        value: &str,
        scale: f32,
        padding: f32,
        library: Option<bool>,
    ) -> Result<Frame, JsValue> {
        let area = self
            .page_for(xml, library)?
            .page
            .element_area(attribute, value, padding)
            .map_err(to_js)?;
        self.render_area(xml, area.x, area.y, area.width, area.height, scale, library)
    }

    /// The whole page at `scale`, as PNG bytes: a screenshot to save or send.
    /// Unlike [`Engine::render`], it is not held to a canvas's size limit.
    pub fn screenshot_page_png(
        &self,
        xml: &str,
        scale: f32,
        library: Option<bool>,
    ) -> Result<Vec<u8>, JsValue> {
        let kept = self.page_for(xml, library)?;
        let (width, height) = kept.page.size();
        let area = LayoutRect {
            x: 0.0,
            y: 0.0,
            width,
            height,
        };
        kept.page
            .paint_area_png(area, scale, Some(&self.cache), Some(&kept.fonts))
            .map_err(to_js)
    }

    /// The whole page at `scale`, encoded as `format`: `png`, `webp` (lossless)
    /// or `jpeg` (on white, since JPEG has no transparency). What a host needs
    /// for a preview or an export without a browser to encode it.
    pub fn screenshot_page_image(
        &self,
        xml: &str,
        scale: f32,
        library: Option<bool>,
        format: &str,
    ) -> Result<Vec<u8>, JsValue> {
        let png = self.screenshot_page_png(xml, scale, library)?;
        encode_png_as(png, format).map_err(to_js)
    }

    /// An area of the page, in document pixels, at `scale`, as PNG bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn screenshot_area_png(
        &self,
        xml: &str,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        scale: f32,
        library: Option<bool>,
    ) -> Result<Vec<u8>, JsValue> {
        let kept = self.page_for(xml, library)?;
        let area = LayoutRect {
            x,
            y,
            width,
            height,
        };
        kept.page
            .paint_area_png(area, scale, Some(&self.cache), Some(&kept.fonts))
            .map_err(to_js)
    }

    /// One element, grown by `padding` document pixels, at `scale`, as PNG
    /// bytes.
    pub fn screenshot_element_png(
        &self,
        xml: &str,
        attribute: &str,
        value: &str,
        scale: f32,
        padding: f32,
        library: Option<bool>,
    ) -> Result<Vec<u8>, JsValue> {
        let kept = self.page_for(xml, library)?;
        kept.page
            .paint_element_png(
                attribute,
                value,
                scale,
                padding,
                Some(&self.cache),
                Some(&kept.fonts),
            )
            .map_err(to_js)
    }

    /// What an edit changed: the areas, in document pixels, that paint
    /// differently in `after` than in `before`, as `[x, y, width, height, …]`.
    /// Empty when nothing changed; nothing at all when the whole page should be
    /// painted again — its size changed, most of it changed, or `library` is
    /// set, since a library edit reaches every document.
    pub fn changed_areas(
        &self,
        before: &str,
        after: &str,
        library: Option<bool>,
    ) -> Result<Option<Vec<f32>>, JsValue> {
        if library == Some(true) {
            return Ok(None);
        }
        let earlier = self.page_for(before, library)?;
        let later = self.page_for(after, library)?;
        Ok(match later.page.changes_since(&earlier.page) {
            SceneChanges::Nothing => Some(Vec::new()),
            SceneChanges::Everything => None,
            SceneChanges::Areas(areas) => Some(
                areas
                    .iter()
                    .flat_map(|area| [area.x, area.y, area.width, area.height])
                    .collect(),
            ),
        })
    }

    /// After an edit, the frames to put over the last frame of `before` at
    /// `scale` to show `after`: one per changed area, each at its own `x` and
    /// `y`. None when nothing changed; a single whole-page frame when the page
    /// should be painted again — check its `density`, since a page too large
    /// for a canvas is drawn smaller.
    pub fn repaint(
        &self,
        before: &str,
        after: &str,
        scale: f32,
        library: Option<bool>,
    ) -> Result<Vec<Frame>, JsValue> {
        let Some(areas) = self.changed_areas(before, after, library)? else {
            return Ok(vec![self.render(after, scale, library)?]);
        };
        let scale = usable_density(scale);
        areas
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[x, y, width, height]| {
                let region = PixelRect::covering(
                    LayoutRect {
                        x,
                        y,
                        width,
                        height,
                    },
                    scale,
                );
                self.render_region(
                    after,
                    scale,
                    region.x,
                    region.y,
                    region.width,
                    region.height,
                    library,
                )
            })
            .collect()
    }

    /// The page's size in document pixels, `[width, height]`, for a host
    /// planning which regions to ask for. Lays the page out if it is not yet.
    pub fn page_size(&self, xml: &str, library: Option<bool>) -> Result<Vec<f32>, JsValue> {
        let (width, height) = self.page_for(xml, library)?.page.size();
        Ok(vec![width, height])
    }
}

/// Whether a canvas can hold a `width` × `height` region.
fn drawable_region(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("a region needs a width and a height".to_owned());
    }
    if width as f32 > MAX_CANVAS_SIDE || height as f32 > MAX_CANVAS_SIDE {
        return Err(format!(
            "a {width}×{height} region is larger than a browser canvas can draw"
        ));
    }
    Ok(())
}

/// A density that paints something: anything else is 1.
fn usable_density(density: f32) -> f32 {
    if density.is_finite() && density > 0.0 {
        density
    } else {
        1.0
    }
}

impl Engine {
    /// Parses markup as what it is: a package document resolved against the
    /// library, the library's own page, or a standalone document.
    ///
    /// Reading the library's page also takes its declarations as the
    /// package's library from now on.
    fn read(&self, xml: &str, library: Option<bool>) -> Result<GuiDocument, JsValue> {
        if library == Some(true) {
            self.sync_library(xml)?;
            let mode = self.mode.borrow();
            return parse_gui_xml_with(
                xml,
                ParseOptions {
                    in_multi_document_package: true,
                    mode: (!mode.is_empty()).then_some(&mode),
                    ..ParseOptions::default()
                },
            )
            .map_err(to_js);
        }

        let mode = self.mode.borrow();
        let mode = (!mode.is_empty()).then_some(&*mode);

        let package = self.package.borrow();
        let Some(context) = package.as_ref() else {
            return parse_gui_xml_with(
                xml,
                ParseOptions {
                    form: dotgui_renderer::DocumentForm::Standalone,
                    mode,
                    ..ParseOptions::default()
                },
            )
            .map_err(to_js);
        };
        let library = match &context.library {
            Some(Ok(library)) => Some(library),
            Some(Err(reason)) => return Err(to_js(ParseError::Library(reason.clone()))),
            None => None,
        };
        parse_gui_xml_with(
            xml,
            ParseOptions {
                library,
                in_multi_document_package: context.multi_document,
                mode,
                ..ParseOptions::default()
            },
        )
        .map_err(to_js)
    }

    /// Takes `xml` as the package's library, when it differs from the one
    /// held: every document read after this resolves against it.
    fn sync_library(&self, xml: &str) -> Result<(), JsValue> {
        let mut package = self.package.borrow_mut();
        let unchanged = package
            .as_ref()
            .is_some_and(|context| context.library_xml.as_deref() == Some(xml));
        if !unchanged {
            let parsed = parse_library(xml).map_err(|err| library_reason(&err));
            match package.as_mut() {
                Some(context) => {
                    context.library = Some(parsed);
                    context.library_xml = Some(xml.to_owned());
                }
                None => {
                    *package = Some(PackageContext {
                        library: Some(parsed),
                        library_xml: Some(xml.to_owned()),
                        multi_document: true,
                    })
                }
            }
            self.library_generation
                .set(self.library_generation.get() + 1);
        }
        let failure = package
            .as_ref()
            .and_then(|context| context.library.as_ref())
            .and_then(|library| library.as_ref().err().cloned());
        match failure {
            Some(reason) => Err(to_js(ParseError::Library(reason))),
            None => Ok(()),
        }
    }

    /// The laid-out page for `xml`: a kept one when the markup, the library
    /// and the fonts are all what it was laid out with, or a new one.
    fn page_for(&self, xml: &str, library: Option<bool>) -> Result<Rc<KeptPage>, JsValue> {
        let is_library = library == Some(true);
        // The library's own markup may replace the library, so it is taken
        // before anything kept is trusted.
        if is_library {
            self.sync_library(xml)?;
        }
        let generation = self.library_generation.get();

        let kept = {
            let pages = self.pages.borrow();
            pages
                .iter()
                .position(|page| {
                    page.xml == xml
                        && page.library == is_library
                        && page.library_generation == generation
                })
                .map(|index| (index, Rc::clone(&pages[index])))
        };
        if let Some((index, page)) = kept {
            let (fonts, _) = self.fonts_for(page.page.document())?;
            if Rc::ptr_eq(&fonts, &page.fonts) {
                let mut pages = self.pages.borrow_mut();
                let page = pages.remove(index);
                pages.insert(0, Rc::clone(&page));
                return Ok(page);
            }
        }

        let document = self.read(xml, library)?;
        let (fonts, font_warnings) = self.fonts_for(&document)?;
        let mut warnings = document.warnings.clone();
        warnings.extend(font_warnings);
        warnings.dedup();
        let page = Page::new(document, &fonts).map_err(to_js)?;
        let kept = Rc::new(KeptPage {
            xml: xml.to_owned(),
            library: is_library,
            library_generation: generation,
            fonts,
            page,
            warnings,
            layout_json: RefCell::new(None),
        });

        let mut pages = self.pages.borrow_mut();
        pages.retain(|page| !(page.xml == xml && page.library == is_library));
        pages.insert(0, Rc::clone(&kept));
        pages.truncate(KEPT_PAGES);
        Ok(kept)
    }

    fn not_held(&self, mut urls: Vec<String>) -> Vec<String> {
        urls.retain(|url| !self.cache.has_package_asset(url));
        urls.sort();
        urls.dedup();
        urls
    }

    /// The document's fonts: the last render's, when its declarations match.
    fn fonts_for(&self, document: &GuiDocument) -> Result<(Rc<FontStore>, Vec<String>), JsValue> {
        let declarations = serde_json::to_string(&document.metadata.fonts).map_err(to_js)?;
        if let Some(loaded) = self.fonts.borrow().as_ref() {
            if loaded.declarations == declarations {
                return Ok((Rc::clone(&loaded.store), loaded.warnings.clone()));
            }
        }

        // A font the host could not fetch is a missing font, not a failed
        // render: draw without it and say so.
        let (store, warnings) = match FontStore::from_document(document, &self.cache) {
            Ok(store) => {
                let warnings = store.warnings().to_vec();
                (store, warnings)
            }
            Err(err) => (FontStore::default(), vec![err.to_string()]),
        };
        let store = Rc::new(store);
        self.fonts.replace(Some(LoadedFonts {
            declarations,
            store: Rc::clone(&store),
            warnings: warnings.clone(),
        }));
        Ok((store, warnings))
    }
}

/// The longest side, in device pixels, a canvas can be drawn at.
///
/// Browsers back a canvas with a GPU texture, and 16384 is the largest texture
/// side common hardware allows; past it, Chromium leaves the canvas blank or
/// showing the previous frame. A long page — a library's style guide — reaches
/// that at 2x density long before it runs out of memory.
pub const MAX_CANVAS_SIDE: f32 = 16384.0;

/// The density to draw a `width` × `height` page at: `requested`, or the
/// highest density at which its longest side still fits a canvas.
fn fitting_density(requested: f32, width: f32, height: f32) -> f32 {
    let side = width.max(height);
    if side <= 0.0 {
        return requested;
    }
    // One pixel of headroom: the painter rounds the frame's size up.
    requested.min((MAX_CANVAS_SIDE - 1.0) / side)
}

/// What went wrong with a library, without repeating that it was the library.
fn library_reason(err: &ParseError) -> String {
    match err {
        ParseError::Library(reason) => reason.clone(),
        other => other.to_string(),
    }
}

fn collect_remote_urls(node: &GuiNode, into: &mut Vec<String>) {
    for value in node.attributes.values() {
        into.extend(remote_urls_in(value));
    }
    for child in &node.children {
        collect_remote_urls(child, into);
    }
}

/// Every `http(s)://` URL in an attribute value: a bare `src`, or one inside a
/// `url(...)` fill.
fn remote_urls_in(value: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = value;
    while let Some(start) = [rest.find("http://"), rest.find("https://")]
        .into_iter()
        .flatten()
        .min()
    {
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\''))
            .unwrap_or(tail.len());
        urls.push(tail[..end].to_owned());
        rest = &tail[end..];
    }
    urls
}

/// This renderer's version, e.g. `0.3.1`. Its `major.minor` is the newest spec
/// version it reads.
#[wasm_bindgen]
pub fn renderer_version() -> String {
    RENDERER_VERSION.to_owned()
}

/// The newest spec version this renderer reads, e.g. `0.3`. A document
/// declaring a newer one is refused.
#[wasm_bindgen]
pub fn supported_spec_version() -> String {
    SUPPORTED_VERSION.to_owned()
}

/// The markup with presence attributes (`<frame clip>`) given values, so a
/// strict XML parser — the browser's `DOMParser` — accepts what `.gui` allows.
#[wasm_bindgen]
pub fn normalize_markup(xml: &str) -> String {
    normalize_presence_attrs(xml)
}

#[wasm_bindgen]
pub fn parse_gui_summary(xml: &str) -> Result<String, JsValue> {
    let document = parse_gui_xml(xml).map_err(to_js)?;
    serde_json::to_string_pretty(&document).map_err(to_js)
}

#[wasm_bindgen]
pub fn compute_layout_json(xml: &str) -> Result<String, JsValue> {
    load_xml(xml)?.layout_json()
}

#[wasm_bindgen]
pub fn build_scene_json(xml: &str) -> Result<String, JsValue> {
    load_xml(xml)?.scene_json()
}

#[wasm_bindgen]
pub fn render_png_from_xml(xml: &str) -> Result<Vec<u8>, JsValue> {
    load_xml(xml)?.render_png()
}

/// Reads a packaged `.gui` (a ZIP) from memory.
///
/// This is the entry point to prefer in a browser: images and fonts inside the
/// package resolve without any host I/O.
#[wasm_bindgen]
pub fn parse_package_summary(package: &[u8]) -> Result<String, JsValue> {
    let loaded = load_package(package)?;
    serde_json::to_string_pretty(&loaded.document).map_err(to_js)
}

#[wasm_bindgen]
pub fn compute_layout_json_from_package(package: &[u8]) -> Result<String, JsValue> {
    load_package(package)?.layout_json()
}

#[wasm_bindgen]
pub fn build_scene_json_from_package(package: &[u8]) -> Result<String, JsValue> {
    load_package(package)?.scene_json()
}

#[wasm_bindgen]
pub fn render_png_from_package(package: &[u8]) -> Result<Vec<u8>, JsValue> {
    load_package(package)?.render_png()
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r##"
    <gui version="0.2">
      <col w="100" h="100" fill="#ffffff">
        <rect w="50" h="50" fill="#ff0000" />
        <text value="hello" font-size="10" />
      </col>
    </gui>
    "##;

    #[test]
    fn exposes_document_layout_scene_and_png() {
        assert!(parse_gui_summary(XML).unwrap().contains("metadata"));
        assert!(compute_layout_json(XML).unwrap().contains("width"));
        assert!(build_scene_json(XML).unwrap().contains("root"));

        let png = render_png_from_xml(XML).unwrap();
        assert!(png.starts_with(b"\x89PNG"), "expected a PNG signature");
    }

    #[test]
    fn renders_without_touching_the_filesystem() {
        // The browser build has no cwd to fall back on, so rendering must not
        // depend on the cache root existing.
        let cache = in_memory_cache(BTreeMap::new());
        assert!(!cache.root().join("definitely-missing").exists());

        let png = render_png_from_xml(XML).unwrap();
        assert!(!png.is_empty());
    }

    #[test]
    fn engine_asks_for_a_stylesheet_then_the_fonts_it_names() {
        let xml = r##"
        <gui version="0.2">
          <fonts><font family="Inter" source="google" weights="400" styles="normal" /></fonts>
          <col w="100" h="100" fill="url(https://example.com/bg.png)">
            <img src="http://example.com/a.png" w="10" h="10" />
          </col>
        </gui>
        "##;
        let mut engine = Engine::new();

        let first = engine.missing_font_urls(xml, None).unwrap();
        let stylesheet = first
            .iter()
            .find(|url| url.starts_with("https://fonts.googleapis.com/"))
            .expect("the Google stylesheet is asked for")
            .clone();
        assert_eq!(first.len(), 1, "images are not fonts: {first:?}");
        assert_eq!(
            engine.missing_image_urls(xml, None).unwrap(),
            vec![
                "http://example.com/a.png".to_owned(),
                "https://example.com/bg.png".to_owned()
            ]
        );

        let css = "@font-face { font-style: normal; font-weight: 400; src: url(https://fonts.gstatic.com/inter.ttf) format('truetype'); }";
        engine.set_asset(stylesheet, css.as_bytes().to_vec());
        let second = engine.missing_font_urls(xml, None).unwrap();
        assert!(second.contains(&"https://fonts.gstatic.com/inter.ttf".to_owned()));
        assert!(!second
            .iter()
            .any(|url| url.starts_with("https://fonts.googleapis.com/")));
    }

    #[test]
    fn engine_frame_carries_attributes_a_host_can_select_by() {
        let xml = r##"<gui version="0.2"><col w="100" h="100"><rect data-uid="7" w="50" h="50" fill="#ff0000" /></col></gui>"##;
        let frame = Engine::new().render(xml, 1.0, None).unwrap();
        assert_eq!((frame.width(), frame.height()), (100, 100));
        assert_eq!(frame.pixels().len(), 100 * 100 * 4);
        // The red square's first pixel, straight RGBA.
        assert_eq!(&frame.pixels()[..4], &[255, 0, 0, 255]);
        assert!(frame.layout().unwrap().contains(r#""data-uid":"7""#));

        // Twice the pixels, the same layout.
        let dense = Engine::new().render(xml, 2.0, None).unwrap();
        assert_eq!((dense.width(), dense.height()), (200, 200));
        assert_eq!(dense.layout().unwrap(), frame.layout().unwrap());
    }

    #[test]
    fn engine_reloads_fonts_only_when_the_declarations_change() {
        let engine = Engine::new();
        // `unresolved` fonts are never fetched, so this stays off the network.
        let with = |family: &str| {
            format!(
                r#"<gui version="0.2"><fonts><font family="{family}" source="unresolved" weights="400" styles="normal" /></fonts><col w="10" h="10" /></gui>"#
            )
        };
        let first = parse_gui_xml(&with("Inter")).unwrap();
        let (a, _) = engine.fonts_for(&first).unwrap();
        let (b, _) = engine.fonts_for(&first).unwrap();
        assert!(
            Rc::ptr_eq(&a, &b),
            "same declarations reuse the loaded fonts"
        );

        let second = parse_gui_xml(&with("Roboto")).unwrap();
        let (c, _) = engine.fonts_for(&second).unwrap();
        assert!(!Rc::ptr_eq(&a, &c), "new declarations load again");
    }

    fn zip(entries: &[(&str, &str)]) -> Vec<u8> {
        use std::io::Write;
        let mut bytes = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut bytes);
            for (name, contents) in entries {
                zip.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(contents.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        bytes.into_inner()
    }

    const LIBRARY: &str = r##"<gui version="0.3">
      <tokens><color name="brand" value="#ff0000" /></tokens>
      <col w="20" h="20" fill="$brand" />
    </gui>"##;
    const SCREEN: &str = r##"<gui version="0.3"><col w="10" h="10" fill="$brand" /></gui>"##;

    #[test]
    fn engine_renders_every_page_of_a_multi_document_package() {
        let mut engine = Engine::new();
        let pages = engine
            .load_package(&zip(&[
                ("02-b.guix", SCREEN),
                ("library.guix", LIBRARY),
                ("01-a.guix", SCREEN),
            ]))
            .unwrap();
        let pages: serde_json::Value = serde_json::from_str(&pages).unwrap();
        assert_eq!(pages["documents"][0]["name"], "01-a.guix");
        assert_eq!(pages["documents"][1]["name"], "02-b.guix");
        assert_eq!(pages["library"]["hasPage"], true);

        // A document resolves the library's token without declaring it.
        let frame = engine.render(SCREEN, 1.0, None).unwrap();
        assert_eq!(&frame.pixels()[..4], &[255, 0, 0, 255]);

        // The library's own page draws too.
        let library = pages["library"]["xml"].as_str().unwrap();
        let page = engine.render(library, 1.0, Some(true)).unwrap();
        assert_eq!((page.width(), page.height()), (20, 20));

        // Editing the library reaches the documents that use it.
        let edited = LIBRARY.replace("#ff0000", "#0000ff");
        engine.render(&edited, 1.0, Some(true)).unwrap();
        let frame = engine.render(SCREEN, 1.0, None).unwrap();
        assert_eq!(&frame.pixels()[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn a_page_too_long_for_a_canvas_is_drawn_at_a_density_that_fits() {
        assert_eq!(fitting_density(2.0, 1280.0, 720.0), 2.0);

        let density = fitting_density(2.0, 1408.0, 10875.0);
        assert!(density < 2.0);
        assert!((10875.0 * density).ceil() <= MAX_CANVAS_SIDE);

        let xml = r##"<gui version="0.2"><col w="10" h="20000" fill="#ff0000" /></gui>"##;
        let frame = Engine::new().render(xml, 2.0, None).unwrap();
        assert!(
            frame.height() as f32 <= MAX_CANVAS_SIDE,
            "{}",
            frame.height()
        );
        assert!(frame.density() < 1.0);
        assert!(frame
            .warnings()
            .iter()
            .any(|w| w.contains("larger than a browser canvas")));
    }

    #[test]
    fn a_region_frame_is_that_part_of_the_whole_frame() {
        let engine = Engine::new();
        let xml = r##"<gui version="0.2"><col w="120" h="80" fill="#ffffff" p="10" gap="6">
            <rect w="60" h="20" radius="6" fill="#0f62fe" />
            <rect w="40" h="30" fill="#da1e28" rotation="20" />
          </col></gui>"##;
        let whole = engine.render(xml, 2.0, None).unwrap();
        let region = engine
            .render_region(xml, 2.0, 50, 30, 90, 70, None)
            .unwrap();
        assert_eq!(
            (region.width(), region.height(), region.x(), region.y()),
            (90, 70, 50, 30)
        );
        assert_eq!(region.layout().unwrap(), whole.layout().unwrap());

        let (whole_pixels, part) = (whole.pixels(), region.pixels());
        let mut differing = 0;
        for y in 0..70 {
            for x in 0..90 {
                let i = ((y * 90 + x) * 4) as usize;
                let j = (((y + 30) * whole.width() + x + 50) * 4) as usize;
                if part[i..i + 4] != whole_pixels[j..j + 4] {
                    differing += 1;
                }
            }
        }
        // Only an outline crossing the region's edge may differ, and only by
        // anti-aliasing (see the renderer's region tests).
        assert!(differing < 20, "{differing} pixels differ");
        assert_eq!(engine.page_size(xml, None).unwrap(), vec![120.0, 80.0]);
    }

    #[test]
    fn the_engine_keeps_a_page_laid_out_between_renders() {
        let engine = Engine::new();
        let xml = r##"<gui version="0.2"><col w="10" h="10" fill="#ff0000" /></gui>"##;
        let first = engine.render(xml, 1.0, None).unwrap();
        let again = engine.render_region(xml, 3.0, 0, 0, 5, 5, None).unwrap();
        assert!(
            Rc::ptr_eq(&first.page, &again.page),
            "same markup, same page"
        );

        let edited = xml.replace("#ff0000", "#0000ff");
        let other = engine.render(&edited, 1.0, None).unwrap();
        assert!(!Rc::ptr_eq(&first.page, &other.page));
        assert_eq!(&other.pixels()[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn a_library_edit_reaches_kept_pages() {
        let mut engine = Engine::new();
        engine
            .load_package(&zip(&[("library.guix", LIBRARY), ("01-a.guix", SCREEN)]))
            .unwrap();
        let before = engine.render(SCREEN, 1.0, None).unwrap();
        assert_eq!(&before.pixels()[..4], &[255, 0, 0, 255]);

        // The same library markup again changes nothing kept.
        engine.render(LIBRARY, 1.0, Some(true)).unwrap();
        let same = engine.render(SCREEN, 1.0, None).unwrap();
        assert!(Rc::ptr_eq(&before.page, &same.page));

        engine
            .render(&LIBRARY.replace("#ff0000", "#00ff00"), 1.0, Some(true))
            .unwrap();
        let after = engine.render_region(SCREEN, 1.0, 0, 0, 4, 4, None).unwrap();
        assert!(!Rc::ptr_eq(&before.page, &after.page));
        assert_eq!(&after.pixels()[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn a_region_too_large_for_a_canvas_is_refused() {
        assert!(drawable_region(20000, 10).is_err());
        assert!(drawable_region(0, 10).is_err());
        assert!(drawable_region(4096, 4096).is_ok());
    }

    #[test]
    fn the_engine_takes_screenshots_of_a_page_an_area_and_an_element() {
        let engine = Engine::new();
        let xml = r##"<gui version="0.2"><col w="100" h="80" fill="#ffffff" p="10">
            <rect id="hero" w="40" h="20" fill="#ff0000" />
          </col></gui>"##;

        assert_eq!(
            engine.element_bounds(xml, "id", "hero", None).unwrap(),
            Some(vec![10.0, 10.0, 40.0, 20.0])
        );
        assert_eq!(
            engine.element_bounds(xml, "id", "nope", None).unwrap(),
            None
        );

        let element = engine
            .render_element(xml, "id", "hero", 2.0, 2.0, None)
            .unwrap();
        assert_eq!((element.width(), element.height()), (88, 48));
        assert_eq!((element.x(), element.y()), (16, 16));
        assert_eq!(&element.pixels()[..4], &[255, 255, 255, 255]);

        let area = engine
            .render_area(xml, 10.5, 10.0, 5.0, 5.0, 1.0, None)
            .unwrap();
        assert_eq!((area.x(), area.width()), (10, 6));
        assert_eq!(&area.pixels()[..4], &[255, 0, 0, 255]);

        for png in [
            engine.screenshot_page_png(xml, 3.0, None).unwrap(),
            engine
                .screenshot_area_png(xml, 0.0, 0.0, 50.0, 50.0, 1.0, None)
                .unwrap(),
            engine
                .screenshot_element_png(xml, "id", "hero", 1.0, 0.0, None)
                .unwrap(),
        ] {
            assert!(png.starts_with(b"\x89PNG"));
        }
    }

    #[test]
    fn the_engine_repaints_only_what_an_edit_changed() {
        let engine = Engine::new();
        let before = r##"<gui version="0.2"><col w="200" h="100" fill="#ffffff" p="10" gap="10">
            <rect id="a" w="20" h="20" fill="#ff0000" />
            <rect id="b" w="20" h="20" fill="#00ff00" />
          </col></gui>"##;
        let after = before.replace("#00ff00", "#0000ff");

        assert_eq!(
            engine.changed_areas(before, before, None).unwrap(),
            Some(vec![])
        );
        let areas = engine.changed_areas(before, &after, None).unwrap().unwrap();
        assert_eq!(areas.len(), 4, "one area: {areas:?}");

        let old = engine.render(before, 2.0, None).unwrap();
        let mut patched = old.pixels();
        for frame in engine.repaint(before, &after, 2.0, None).unwrap() {
            for y in 0..frame.height() {
                for x in 0..frame.width() {
                    let from = ((y * frame.width() + x) * 4) as usize;
                    let to = (((frame.y() as u32 + y) * old.width() + frame.x() as u32 + x) * 4)
                        as usize;
                    patched[to..to + 4].copy_from_slice(&frame.pixels()[from..from + 4]);
                }
            }
        }
        assert_eq!(patched, engine.render(&after, 2.0, None).unwrap().pixels());

        let resized = before.replace(r#"h="100""#, r#"h="140""#);
        assert_eq!(engine.changed_areas(before, &resized, None).unwrap(), None);
        let whole = engine.repaint(before, &resized, 2.0, None).unwrap();
        assert_eq!((whole.len(), whole[0].height()), (1, 280));
    }
}
