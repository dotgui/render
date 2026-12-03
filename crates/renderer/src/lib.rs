//! Native renderer core for `.gui`.
//!
//! This crate intentionally starts with parsing and a Rust-owned document model.
//! Layout, scene construction, and painting should build on this model rather
//! than depending on DOM, CSS, SVG, or browser primitives.

mod assets;
mod blur;
mod changes;
mod clip_path;
mod components;
pub mod coverage;
mod filter;
mod fonts;
mod gradient;
mod grid;
mod issues;
mod layout;
mod model;
pub mod modes;
mod package;
mod page;
mod paint;
mod parser;
mod scale;
mod scene;
mod taffy_layout;
mod text;
mod text_style;
mod validate;

pub use assets::{AssetCache, AssetError, ResolvedAsset};
pub use changes::{scene_changes, SceneChanges};
pub use fonts::{
    font_urls_in_stylesheet, google_stylesheet_urls, missing_system_font_files, FontAxes,
    FontError, FontFace, FontStore,
};
pub use layout::{ApproxTextMeasurer, LayoutBox, LayoutRect, TextMeasurer};
pub use model::{FontInfo, GuiDocument, GuiMetadata, GuiNode};
pub use modes::{ModeAxis, Modes};
#[cfg(not(target_arch = "wasm32"))]
pub use package::read_gui_directory;
pub use package::{
    read_gui_entries, read_gui_input, read_gui_package, read_gui_package_xml, GuiInput, GuiPackage,
    PackageDocument, PackageError, PackagePage, LIBRARY_FILENAME,
};
pub use page::Page;
pub use paint::{
    paint_scene_region_to_png_bytes, paint_scene_region_to_rgba, paint_scene_to_png,
    paint_scene_to_png_bytes, paint_scene_to_png_with_assets,
    paint_scene_to_png_with_assets_and_fonts, paint_scene_to_rgba, scene_pixel_size,
    text_line_geometry, PaintError, PixelRect, TextLineGeometry,
};
pub use parser::{
    normalize_presence_attrs, parse_gui_xml, parse_gui_xml_with, parse_library,
    parse_library_files, parse_standalone_xml, DocumentForm, Library, ParseError, ParseOptions,
    RENDERER_VERSION, SUPPORTED_VERSION,
};
pub use scene::{
    build_scene, Border, BorderWidths, Effect, Fill, ImageMask, Outline, PaintContent, Scene,
    SceneNode, TextSegment, Transform2D,
};
pub use taffy_layout::{compute_taffy_layout, compute_taffy_layout_with_text, TaffyLayoutError};
pub use text_style::{DecorationLine, DecorationStyle, TextDecoration};

#[cfg(test)]
mod examples_tests {
    use super::{build_scene, compute_taffy_layout, parse_gui_xml, read_gui_package_xml};
    use std::{fs, path::PathBuf};

    #[test]
    fn parses_all_workspace_gui_examples() {
        let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("examples");

        assert!(
            examples_dir.exists(),
            "{} is missing; this test would otherwise pass without checking anything",
            examples_dir.display()
        );

        let mut count = 0;
        for entry in fs::read_dir(&examples_dir).expect("examples dir is readable") {
            let path = entry.expect("example entry is readable").path();
            if path.extension().is_none_or(|ext| ext != "gui") {
                continue;
            }

            let bytes = fs::read(&path).expect("example can be read");
            let xml = read_gui_package_xml(&bytes).unwrap_or_else(|err| {
                panic!("{} did not open as .gui package: {err}", path.display())
            });
            parse_gui_xml(&xml)
                .unwrap_or_else(|err| panic!("{} did not parse: {err}", path.display()));
            count += 1;
        }

        assert!(count > 0, "expected at least one .gui example");
    }

    #[test]
    fn computes_taffy_layout_for_all_workspace_gui_examples() {
        let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("examples");

        assert!(
            examples_dir.exists(),
            "{} is missing; this test would otherwise pass without checking anything",
            examples_dir.display()
        );

        let mut count = 0;
        for entry in fs::read_dir(&examples_dir).expect("examples dir is readable") {
            let path = entry.expect("example entry is readable").path();
            if path.extension().is_none_or(|ext| ext != "gui") {
                continue;
            }

            let bytes = fs::read(&path).expect("example can be read");
            let xml = read_gui_package_xml(&bytes).unwrap_or_else(|err| {
                panic!("{} did not open as .gui package: {err}", path.display())
            });
            let document = parse_gui_xml(&xml)
                .unwrap_or_else(|err| panic!("{} did not parse: {err}", path.display()));
            compute_taffy_layout(&document).unwrap_or_else(|err| {
                panic!("{} did not layout with Taffy: {err}", path.display())
            });
            count += 1;
        }

        assert!(count > 0, "expected at least one .gui example");
    }

    #[test]
    fn builds_scene_for_all_workspace_gui_examples() {
        let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("examples");

        assert!(
            examples_dir.exists(),
            "{} is missing; this test would otherwise pass without checking anything",
            examples_dir.display()
        );

        let mut count = 0;
        for entry in fs::read_dir(&examples_dir).expect("examples dir is readable") {
            let path = entry.expect("example entry is readable").path();
            if path.extension().is_none_or(|ext| ext != "gui") {
                continue;
            }

            let bytes = fs::read(&path).expect("example can be read");
            let xml = read_gui_package_xml(&bytes).unwrap_or_else(|err| {
                panic!("{} did not open as .gui package: {err}", path.display())
            });
            let document = parse_gui_xml(&xml)
                .unwrap_or_else(|err| panic!("{} did not parse: {err}", path.display()));
            let layout = compute_taffy_layout(&document).unwrap_or_else(|err| {
                panic!("{} did not layout with Taffy: {err}", path.display())
            });
            let scene = build_scene(&document, &layout);
            assert!(
                scene.root.bounds.width >= 0.0,
                "{} scene root has invalid width",
                path.display()
            );
            count += 1;
        }

        assert!(count > 0, "expected at least one .gui example");
    }
}
