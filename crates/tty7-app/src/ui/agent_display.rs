use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub use tty7_client::v1::{AgentKind as CLIAgent, AgentState as AgentSessionState, AgentStatus};

pub trait AgentDisplay: Sized + Copy {
    fn icon_path(self) -> &'static str;
}

impl AgentDisplay for CLIAgent {
    fn icon_path(self) -> &'static str {
        let kind = self.as_str_name();
        crate::ui::assets::AGENT_ICONS
            .iter()
            .find(|icon| icon.kind == kind)
            .map_or("icons/bot.svg", |icon| icon.path)
    }
}

fn load_agent_svg(path: &str) -> Option<std::borrow::Cow<'static, [u8]>> {
    use gpui::AssetSource as _;
    crate::ui::assets::Assets.load(path).ok().flatten()
}

pub(crate) fn rasterize_agent_svg(
    agent: CLIAgent,
    target_px: u32,
    current_color_rgb: u32,
) -> Option<resvg::tiny_skia::Pixmap> {
    let bytes = load_agent_svg(agent.icon_path())?;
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

fn cached_agent_image(
    agent: CLIAgent,
    path: &'static str,
    target_px: u32,
    fg_key: u32,
    packed_fg: u32,
) -> Option<Arc<gpui::RenderImage>> {
    type Cache = Mutex<HashMap<(&'static str, u32, u32), Arc<gpui::RenderImage>>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();

    let key = (path, fg_key, target_px);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(image) = guard.get(&key)
    {
        return Some(image.clone());
    }

    let pixmap = rasterize_agent_svg(agent, target_px, packed_fg)?;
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

/// 彩色图标按原 SVG 颜色渲染（混合图标里的 `currentColor` 跟随 `fg`），纯单色图标走矢量遮罩。
pub(crate) fn agent_icon(agent: CLIAgent, size: f32, fg: gpui::Hsla) -> gpui::AnyElement {
    use gpui::{IntoElement as _, Styled as _, px};

    let path = agent.icon_path();
    let (has_color, uses_current_color) = load_agent_svg(path)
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
        if let Some(image) = cached_agent_image(agent, path, target_px, fg_key, packed_fg) {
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

pub trait StatusDisplay {
    fn dot_rgb(self) -> Option<u32>;
}
impl StatusDisplay for AgentStatus {
    fn dot_rgb(self) -> Option<u32> {
        match self {
            Self::Working => Some(0x3B82F6),
            Self::Waiting => Some(0xF59E0B),
            Self::Done => Some(0x22C55E),
            Self::Idle | Self::Unspecified => None,
        }
    }
}

pub trait AgentTiming {
    fn status_age_secs(&self, now_ms: u64) -> Option<u64>;
}
impl AgentTiming for AgentSessionState {
    fn status_age_secs(&self, now_ms: u64) -> Option<u64> {
        let since = self.status_since.as_ref()?;
        Some(
            now_ms.saturating_sub(since.seconds as u64 * 1000 + since.nanos as u64 / 1_000_000)
                / 1000,
        )
    }
}
