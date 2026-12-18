use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{AssetSource, Result, SharedString};

gpui::assets::icon_assets!(
    ExtraIcons,
    [
        Keyboard,
        Monitor,
        Pin,
        Plug,
        Power,
        Server,
        SlidersHorizontal,
        Smartphone,
        Terminal,
    ]
);

pub struct Assets;

pub(super) struct ProgramIcon {
    pub(super) app: &'static str,
    pub(super) path: &'static str,
    svg: &'static [u8],
}

pub(super) static PROGRAM_ICONS: &[ProgramIcon] =
    include!(concat!(env!("OUT_DIR"), "/program_icons.rs"));

pub(crate) fn program_icon_path(app: &str) -> gpui::SharedString {
    PROGRAM_ICONS
        .iter()
        .find(|icon| icon.app == app)
        .map_or_else(
            || gpui::assets::IconName::Terminal.path(),
            |icon| icon.path.into(),
        )
}

fn load_program_svg(path: &str) -> Option<Cow<'static, [u8]>> {
    Assets.load(path).ok().flatten()
}

pub(crate) fn rasterize_program_svg(
    path: &str,
    target_px: u32,
    current_color_rgb: u32,
) -> Option<resvg::tiny_skia::Pixmap> {
    let bytes = load_program_svg(path)?;
    let owned;
    let data: &[u8] = if let Ok(text) = std::str::from_utf8(&bytes)
        && text.contains("currentColor")
    {
        owned = text.replace("currentColor", &format!("#{current_color_rgb:06x}"));
        owned.as_bytes()
    } else {
        &bytes
    };
    let tree = resvg::usvg::Tree::from_data(data, &resvg::usvg::Options::default()).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(target_px, target_px)?;
    let (w, h) = (tree.size().width(), tree.size().height());
    let scale = target_px as f32 / w.max(h);
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale).post_translate(
        (target_px as f32 - w * scale) / 2.0,
        (target_px as f32 - h * scale) / 2.0,
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(pixmap)
}

fn cached_program_image(
    path: gpui::SharedString,
    target_px: u32,
    fg_key: u32,
    packed_fg: u32,
) -> Option<Arc<gpui::RenderImage>> {
    type Cache = Mutex<HashMap<(gpui::SharedString, u32, u32), Arc<gpui::RenderImage>>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let key = (path.clone(), fg_key, target_px);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(image) = guard.get(&key)
    {
        return Some(image.clone());
    }
    let pixmap = rasterize_program_svg(&path, target_px, packed_fg)?;
    let (w, h) = (pixmap.width(), pixmap.height());
    let mut buffer = image::RgbaImage::from_raw(w, h, pixmap.take())?;
    for pixel in buffer.chunks_exact_mut(4) {
        gpui::swap_rgba_pa_to_bgra(pixel);
    }
    let image = Arc::new(gpui::RenderImage::new(smallvec::SmallVec::from_elem(
        image::Frame::new(buffer),
        1,
    )));
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, image.clone());
    }
    Some(image)
}

pub(crate) fn program_icon(app: &str, size: f32, fg: gpui::Hsla) -> gpui::AnyElement {
    use gpui::{IntoElement as _, Styled as _, px};
    let path = program_icon_path(app);
    let (has_color, uses_current_color) = load_program_svg(&path)
        .and_then(|bytes| {
            std::str::from_utf8(&bytes).ok().map(|s| {
                (
                    s.contains('#') || s.contains("rgb("),
                    s.contains("currentColor"),
                )
            })
        })
        .unwrap_or((false, true));
    if has_color {
        let fg_rgb = crate::terminal::palette::hsla_to_rgb(fg);
        let packed_fg = ((fg_rgb.r as u32) << 16) | ((fg_rgb.g as u32) << 8) | (fg_rgb.b as u32);
        let fg_key = if uses_current_color { packed_fg } else { 0 };
        let target_px = (size * 2.0).round().max(1.0) as u32;
        if let Some(image) = cached_program_image(path.clone(), target_px, fg_key, packed_fg) {
            return gpui::img(gpui::ImageSource::Render(image))
                .size(px(size))
                .into_any_element();
        }
    }
    gpui::svg()
        .path(path)
        .size(px(size))
        .text_color(fg)
        .into_any_element()
}

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(icon) = PROGRAM_ICONS.iter().find(|icon| icon.path == path) {
            return Ok(Some(Cow::Borrowed(icon.svg)));
        }
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut items = gpui::assets::Assets.list(path)?;
        items.extend(ExtraIcons.list(path)?);
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_program_icon_resolves() {
        for app in PROGRAM_ICONS
            .iter()
            .map(|icon| icon.app)
            .chain(["", "unlisted"])
        {
            let path = program_icon_path(app);
            assert!(
                Assets.load(&path).unwrap().is_some(),
                "{} points at {path}, which nothing serves",
                app
            );
        }
        assert_eq!(
            program_icon_path("unlisted"),
            gpui::assets::IconName::Terminal.path()
        );
    }
}
