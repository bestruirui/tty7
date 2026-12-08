use gpui::{Bounds, Pixels, point, px};

use serde::{Deserialize, Serialize};

const MIN_SIZE: f32 = 200.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowState {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl WindowState {
    pub fn from_bounds(bounds: Bounds<Pixels>) -> Self {
        Self {
            x: bounds.origin.x.into(),
            y: bounds.origin.y.into(),
            width: bounds.size.width.into(),
            height: bounds.size.height.into(),
        }
    }

    pub fn bounds(&self) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(self.x), px(self.y)),
            size: gpui::size(px(self.width), px(self.height)),
        }
    }
    pub(crate) fn is_usable(&self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite())
            && self.width >= MIN_SIZE
            && self.height >= MIN_SIZE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_degenerate_geometry() {
        let usable =
            |json: &str| serde_json::from_str::<WindowState>(json).is_ok_and(|s| s.is_usable());
        assert!(usable(r#"{"x":-120.5,"y":42,"width":1440,"height":900}"#));
        assert!(!usable(r#"{"x":0,"y":0,"width":50,"height":900}"#));
        assert!(!usable(r#"{"x":null,"y":0,"width":1440,"height":900}"#));
        assert!(!usable("not json"));
    }
    #[test]
    fn round_trips_through_bounds() {
        let state = WindowState {
            x: -120.5,
            y: 42.0,
            width: 1440.0,
            height: 900.0,
        };
        assert_eq!(WindowState::from_bounds(state.bounds()), state);
    }
}
