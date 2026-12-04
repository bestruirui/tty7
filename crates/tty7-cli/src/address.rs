use anyhow::{Result, bail};

#[derive(Debug, Clone, Default)]
pub struct Context {
    pub pane: Option<String>,
    pub ws: Option<String>,
}

impl Context {
    pub fn from_env() -> Self {
        Self {
            pane: std::env::var("TTY7_PANE").ok(),
            ws: std::env::var("TTY7_WS").ok(),
        }
    }
}

pub fn pane(explicit: Option<&str>, context: &Context) -> Result<String> {
    let value = explicit
        .or(context.pane.as_deref())
        .ok_or_else(|| anyhow::anyhow!("pass a pane UUID or run inside a tty7 terminal"))?;
    let value = value.strip_prefix('%').unwrap_or(value);
    Ok(uuid::Uuid::parse_str(value)?.to_string())
}

pub fn workspace<'a>(
    state: &'a tty7_client::v1::State,
    value: Option<&str>,
) -> Result<&'a tty7_client::v1::Workspace> {
    let value = value.ok_or_else(|| anyhow::anyhow!("workspace is required"))?;
    let matches: Vec<_> = state
        .workspaces
        .iter()
        .filter(|workspace| {
            workspace.id.as_deref() == Some(value)
                || workspace.name.as_deref() == Some(value)
                || workspace.id.as_ref().unwrap().starts_with(value)
        })
        .collect();
    match matches.as_slice() {
        [workspace] => Ok(workspace),
        [] => bail!("workspace not found: {value}"),
        _ => bail!("workspace is ambiguous: {value}"),
    }
}

pub async fn workspace_id(
    client: &mut tty7_client::Client,
    value: Option<&str>,
    context: &Context,
) -> Result<String> {
    let value = value
        .or(context.ws.as_deref())
        .ok_or_else(|| anyhow::anyhow!("workspace is required"))?;
    if let Ok(id) = uuid::Uuid::parse_str(value) {
        return Ok(id.to_string());
    }
    let state = client
        .rpc
        .get_state(tty7_client::v1::GetStateRequest {})
        .await?
        .into_inner();
    Ok(workspace(&state, Some(value))?.id.clone().unwrap())
}

pub async fn tab_id(client: &mut tty7_client::Client, value: &str) -> Result<String> {
    let value = value.strip_prefix('@').unwrap_or(value);
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(uuid::Uuid::parse_str(value)?.to_string());
    }
    let position = value
        .parse::<usize>()?
        .checked_sub(1)
        .ok_or_else(|| anyhow::anyhow!("tab positions start at 1"))?;
    let state = client
        .rpc
        .get_state(tty7_client::v1::GetStateRequest {})
        .await?
        .into_inner();
    state
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.tab_ids)
        .nth(position)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("tab not found"))
}

pub fn pane_ids(layout: &tty7_client::v1::PaneLayout) -> Vec<&str> {
    use tty7_client::v1::pane_layout::Node;
    match layout.node.as_ref().unwrap() {
        Node::PaneId(id) => vec![id],
        Node::Split(split) => {
            let mut ids = pane_ids(split.a.as_ref().unwrap());
            ids.extend(pane_ids(split.b.as_ref().unwrap()));
            ids
        }
    }
}
