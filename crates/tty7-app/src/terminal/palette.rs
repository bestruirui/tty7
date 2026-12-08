use gpui::Global;
use tty7_ghostty::GhosttyColorRgb as Rgb;

#[derive(Debug, Clone)]
pub struct ActivePalette {
    pub sel_bg: Rgb,
}

impl Global for ActivePalette {}

pub fn hsla_to_rgb(c: gpui::Hsla) -> Rgb {
    let rgba = gpui::Rgba::from(c);
    Rgb {
        r: (rgba.r * 255.0).round().clamp(0.0, 255.0) as u8,
        g: (rgba.g * 255.0).round().clamp(0.0, 255.0) as u8,
        b: (rgba.b * 255.0).round().clamp(0.0, 255.0) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsla_to_rgb_round_trips_a_known_color() {
        let rgb = hsla_to_rgb(gpui::rgb(0x123456).into());
        assert_eq!((rgb.r, rgb.g, rgb.b), (0x12, 0x34, 0x56));
        let black = hsla_to_rgb(gpui::rgb(0x000000).into());
        assert_eq!((black.r, black.g, black.b), (0, 0, 0));
        let white = hsla_to_rgb(gpui::rgb(0xffffff).into());
        assert_eq!((white.r, white.g, white.b), (255, 255, 255));
    }
}
