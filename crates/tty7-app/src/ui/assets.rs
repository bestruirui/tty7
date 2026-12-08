use std::borrow::Cow;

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

pub(super) struct AgentIcon {
    pub(super) kind: &'static str,
    pub(super) path: &'static str,
    svg: &'static [u8],
}

pub(super) static AGENT_ICONS: &[AgentIcon] = include!(concat!(env!("OUT_DIR"), "/agent_icons.rs"));

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(icon) = AGENT_ICONS.iter().find(|icon| icon.path == path) {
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
    use crate::ui::agent_display::AgentDisplay as _;

    #[test]
    fn every_agent_icon_resolves() {
        for agent in crate::ui::agent_display::CLIAgent::ALL {
            let path = agent.icon_path();
            assert!(
                Assets.load(path).unwrap().is_some(),
                "{} points at {path}, which nothing serves",
                agent.display_name()
            );
        }
    }
}
