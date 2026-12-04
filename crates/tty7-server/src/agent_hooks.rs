use std::io;
use std::io::{IsTerminal as _, Read as _};
use std::path::{Path, PathBuf};

use crate::agent::AgentExt;
#[cfg(test)]
use crate::agent::AgentKind as CLIAgent;
#[cfg(test)]
use crate::agent::AgentStateExt;

pub const TTY7_ENV_MARKER: &str = "TTY7";

const GROK_HOOK_ENV: &str = "GROK_HOOK_EVENT";

const MAX_STDIN: u64 = 64 * 1024;

pub async fn run_agent_hook(agent: &str, event: &str) {
    if std::env::var_os(TTY7_ENV_MARKER).is_none() {
        return;
    }
    let agent = effective_agent(agent, std::env::var_os(GROK_HOOK_ENV).is_some());
    let mut input = String::new();
    if !std::io::stdin().is_terminal() {
        let _ = std::io::stdin().take(MAX_STDIN).read_to_string(&mut input);
    }
    let input = hook_payload(agent, input, |k| std::env::var(k).ok());
    let Some(event) = effective_event(agent, event, &input) else {
        return;
    };
    let _ = report_to_daemon(&build_hook_body(agent, event, &input)).await;
}

async fn report_to_daemon(body: &str) -> io::Result<()> {
    use tty7_proto::v1::tty7_service_client::Tty7ServiceClient;
    let pane = match std::env::var("TTY7_PANE")
        .ok()
        .and_then(|value| uuid::Uuid::parse_str(&value).ok())
    {
        Some(pane) => pane.to_string(),
        None => return Ok(()),
    };
    let mut event = crate::agent::parse_agent_event_body(body.as_bytes())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid agent report"))?;
    let path = tty7_common::paths::config_path("runtime.json")
        .ok_or_else(|| io::Error::other("configuration directory is unavailable"))?;
    let runtime: tty7_common::config::ServerRuntime = tty7_common::config::read_json(&path)?
        .ok_or_else(|| io::Error::other("server is not running"))?;
    let (Some(port), Some(token)) = (runtime.port, runtime.token) else {
        return Err(io::Error::other("server is not running"));
    };
    use tty7_transport::{Loopback, Transport};
    let channel = Loopback(port.get())
        .connect()
        .await
        .map_err(std::io::Error::other)?;
    let mut client = Tty7ServiceClient::new(channel);
    event.pane_id = Some(pane);
    event.pid = Some(std::process::id());
    let mut request = tonic::Request::new(event);
    request.set_timeout(std::time::Duration::from_secs(2));
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    client
        .report_agent_event(request)
        .await
        .map_err(io::Error::other)?;
    Ok(())
}

/// The event's payload: what the agent wrote on stdin, or — for jcode, which
/// leaves stdin closed and describes the event in its environment instead —
/// the JSON mirror it exports as `JCODE_HOOK_PAYLOAD` (`session_id`, `cwd`,
/// and the event's own fields).
fn hook_payload(agent: &str, stdin: String, env: impl Fn(&str) -> Option<String>) -> String {
    if agent == "jcode"
        && stdin.trim().is_empty()
        && let Some(payload) = env("JCODE_HOOK_PAYLOAD").filter(|p| !p.trim().is_empty())
    {
        return payload;
    }
    stdin
}

fn effective_agent(agent: &str, ran_by_grok: bool) -> &str {
    if ran_by_grok { "grok" } else { agent }
}

/// The tools that stop a turn to ask the user a question: Claude's
/// `AskUserQuestion` and Codex's `request_user_input`. Neither goes through a
/// permission prompt, so their `PreToolUse` is the only sign the turn is now
/// waiting on the user.
const QUESTION_TOOLS: &[&str] = &["AskUserQuestion", "request_user_input"];

fn effective_event<'a>(agent: &str, event: &'a str, stdin_json: &str) -> Option<&'a str> {
    // `tool-start` is not an event of its own: it fires before every tool
    // call, and only the ones that ask the user something change the status.
    if event == "tool-start" {
        let payload = serde_json::from_str::<serde_json::Value>(stdin_json).ok()?;
        let tool = payload.get("tool_name").and_then(|t| t.as_str())?;
        return QUESTION_TOOLS.contains(&tool).then_some("question-asked");
    }
    // Antigravity has no turn-start event, only `PreInvocation` before every
    // model call. The first call of a turn starts it; later ones are the same
    // turn still working, and must not count as new prompts. `Stop` with
    // `fullyIdle: false` ends one execution loop while more are queued.
    if agent == "antigravity"
        && let Ok(payload) = serde_json::from_str::<serde_json::Value>(stdin_json)
    {
        if event == "prompt-submit"
            && payload
                .get("invocationNum")
                .and_then(|n| n.as_u64())
                .unwrap_or(0)
                > 0
        {
            return Some("tool-complete");
        }
        if event == "stop" && payload.get("fullyIdle").and_then(|v| v.as_bool()) == Some(false) {
            return None;
        }
    }
    // Qoder, its China build and CodeBuddy also emit SessionStart after
    // compacting the active turn. Preserve its status until a real turn or
    // session boundary arrives.
    if matches!(agent, "qodercli" | "qoderclicn" | "codebuddy")
        && event == "session-start"
        && let Ok(payload) = serde_json::from_str::<serde_json::Value>(stdin_json)
        && payload.get("source").and_then(|value| value.as_str()) == Some("compact")
    {
        return None;
    }
    if matches!(agent, "copilot" | "grok" | "droid" | "gemini") && event == "notification" {
        let blocks = stdin_json.contains("elicitation_dialog")
            || (matches!(agent, "copilot" | "droid") && stdin_json.contains("permission_prompt"))
            // Gemini's only notification kind so far, but naming it keeps a
            // future non-blocking one from being read as a block.
            || (agent == "gemini" && stdin_json.contains("ToolPermission"));
        return blocks.then_some("permission-request");
    }
    Some(event)
}

/// The report itself, as JSON — see [`crate::agent::parse_agent_event_body`].
fn build_hook_body(agent: &str, event: &str, stdin_json: &str) -> String {
    let payload: serde_json::Value =
        serde_json::from_str(stdin_json).unwrap_or(serde_json::json!({}));
    let mut body = serde_json::json!({
        "v": 1,
        "agent": agent,
        "event": event,
    });
    for (key, alias) in [
        ("session_id", "sessionId"),
        // Cursor names it after the conversation; only its `sessionStart`
        // repeats the same id as `session_id`.
        ("session_id", "conversation_id"),
        ("message", "message"),
        ("cwd", "cwd"),
        // Goose spells the working directory its own way.
        ("cwd", "working_dir"),
        // What started a session — see `ReportAgentEventRequest.source`.
        ("source", "source"),
    ] {
        if let Some(v) = payload
            .get(key)
            .or_else(|| payload.get(alias))
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
        {
            body[key] = serde_json::Value::String(v.to_string());
        }
    }
    if let Some(message) = body.get_mut("message")
        && let Some(text) = message.as_str()
    {
        *message = clip_chars(text, MESSAGE_MAX).into();
    }
    // Antigravity names the session after the conversation, in camelCase.
    // Scoped to it: the alias table is last-write-wins, and another agent's
    // unrelated `conversationId` must not replace its real session id.
    if agent == "antigravity"
        && body.get("session_id").is_none()
        && let Some(id) = payload
            .get("conversationId")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
    {
        body["session_id"] = serde_json::Value::String(id.to_string());
    }
    // Cursor puts `cwd` only on its tool events; the rest carry the workspace
    // roots instead, and the first of those is where the session runs.
    // Antigravity's `workspacePaths` is the same list under its own name.
    if body.get("cwd").is_none()
        && let Some(root) = payload
            .get("workspace_roots")
            .or_else(|| payload.get("workspacePaths"))
            .and_then(|r| r.as_array())
            .and_then(|r| r.first())
            .and_then(|r| r.as_str())
            .filter(|r| !r.is_empty())
    {
        body["cwd"] = serde_json::Value::String(root.to_string());
    }
    if agent == "claude" {
        claude_readout(event, &payload, &mut body);
    }
    body.to_string()
}

/// How much of the end of a transcript is read for the latest reply. One
/// assistant entry is a few KiB; this is room for a long tool result after it.
const TRANSCRIPT_TAIL: u64 = 512 * 1024;

/// How long `Stop` waits for its turn's reply to reach the transcript, and
/// how often it looks meanwhile.
const TRANSCRIPT_CATCH_UP: std::time::Duration = std::time::Duration::from_millis(600);
const TRANSCRIPT_POLL: std::time::Duration = std::time::Duration::from_millis(40);

/// What Claude Code says about its settings, for the composer's toolbar:
/// permission mode, model, the effort level.
///
/// Worked out here, in the hook, because the hook runs where the agent runs —
/// on a remote host its transcript and settings are only readable there.
fn claude_readout(event: &str, payload: &serde_json::Value, body: &mut serde_json::Value) {
    let str_of = |v: Option<&serde_json::Value>| {
        v.and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(mode) = str_of(payload.get("permission_mode")) {
        body["permission_mode"] = mode.into();
    }
    // A new session names its model. After that only a finished turn says
    // which it is: the model that wrote the reply `Stop` carries. Any other
    // reply in the transcript may be from before a `/model`, or from before
    // a resume under another `--model` — and saying nothing beats that.
    let model = str_of(payload.get("model")).or_else(|| {
        if event != "stop" {
            return None;
        }
        let reply = str_of(payload.get("last_assistant_message"))?;
        let path = str_of(payload.get("transcript_path"))?;
        let prompt_id = str_of(payload.get("prompt_id"));
        turn_reply_model(Path::new(&path), &reply, prompt_id.as_deref())
    });
    if let Some(model) = &model {
        body["model"] = model.clone().into();
    }
    // Claude says the level it is running at, when it says it — and at the
    // end of a turn it says it whenever the model takes one, so a finished
    // turn without it ran on a model that does not: that is reported as an
    // empty level. So is one for a model Claude's own model catalog lists
    // without effort levels. Otherwise the environment wins over the settings
    // file, as it does for Claude — read only for a model this event names,
    // since the file may set it per model.
    let effort = str_of(payload.get("effort").and_then(|e| e.get("level"))).or_else(|| {
        let model = model.as_deref()?;
        if event == "stop" || catalog_says_no_effort(&claude_model_catalogs(), model) {
            return Some(String::new());
        }
        std::env::var("CLAUDE_CODE_EFFORT_LEVEL")
            .ok()
            .filter(|e| !e.is_empty())
            .or_else(|| configured_effort(&claude_settings(), Some(model)))
    });
    if let Some(effort) = effort {
        body["effort"] = effort.into();
    }
}

/// The effort level Claude's settings give a model: the one set for that
/// model if there is one, the general one otherwise.
fn configured_effort(settings: &serde_json::Value, model: Option<&str>) -> Option<String> {
    let level = |v: Option<&serde_json::Value>| {
        v.and_then(|v| v.get("effortLevel"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let per_model = settings.get("modelSettings");
    model
        .and_then(|m| {
            let per_model = per_model?;
            level(
                per_model
                    .get(m)
                    .or_else(|| per_model.get(m.trim_end_matches("[1m]"))),
            )
        })
        .or_else(|| level(Some(settings)))
}

fn claude_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".claude")))
}

fn claude_settings() -> serde_json::Value {
    claude_config_dir()
        .and_then(|d| std::fs::read(d.join("settings.json")).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(serde_json::json!({}))
}

/// The model catalogs Claude Code keeps in its cache, one per account it
/// has signed in with, as parsed JSON. None, if it has not fetched any.
fn claude_model_catalogs() -> Vec<serde_json::Value> {
    let Some(dir) = claude_config_dir().map(|d| d.join("cache").join("model-catalog")) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter(|e| e.metadata().is_ok_and(|m| m.len() <= MAX_CONFIG_BYTES))
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice(&b).ok())
        .collect()
}

/// Whether Claude's model catalogs list `model` as taking no effort level —
/// Haiku, say. Only a model they list counts, and only when every catalog
/// that lists it agrees: a model they do not know may well take one.
fn catalog_says_no_effort(catalogs: &[serde_json::Value], model: &str) -> bool {
    let model = model.trim_end_matches("[1m]");
    let mut listed = catalogs
        .iter()
        .filter_map(|c| c.pointer("/catalog/config/models")?.as_array())
        .flatten()
        .filter(|m| m.get("id").and_then(|id| id.as_str()) == Some(model))
        .peekable();
    listed.peek().is_some()
        && listed.all(|m| {
            m.pointer("/thinking/effort_options")
                .and_then(|o| o.as_array())
                .is_none_or(|o| o.is_empty())
        })
}

/// The model that wrote `reply` to the prompt `prompt_id`, once the
/// transcript has it as its latest words. Claude Code runs `Stop` before
/// that write is always on disk, so this waits a little for it — reading
/// the tail again only once the transcript has grown.
fn turn_reply_model(path: &Path, reply: &str, prompt_id: Option<&str>) -> Option<String> {
    let deadline = std::time::Instant::now() + TRANSCRIPT_CATCH_UP;
    let mut read = None;
    loop {
        if let Some(model) =
            transcript_tail(path, &mut read).and_then(|t| reply_model_in(&t, reply, prompt_id))
        {
            return Some(model);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(TRANSCRIPT_POLL);
    }
}

/// The transcript's last [`TRANSCRIPT_TAIL`] bytes, unless it is still the
/// length `read` last saw — then nothing new is in it.
fn transcript_tail(path: &Path, read: &mut Option<u64>) -> Option<String> {
    use std::io::{Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if read.replace(len) == Some(len) {
        return None;
    }
    file.seek(SeekFrom::Start(len.saturating_sub(TRANSCRIPT_TAIL)))
        .ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    Some(String::from_utf8_lossy(&tail).into_owned())
}

/// The model of the transcript's latest main-thread words, when those words
/// are `reply` and come after the prompt `prompt_id` names — the same words
/// can close an earlier turn too. Subagents' entries are skipped — they may
/// run on a model of their own — and so are the notices Claude Code writes
/// as replies.
fn reply_model_in(jsonl: &str, reply: &str, prompt_id: Option<&str>) -> Option<String> {
    let mut words = None;
    let mut prompted = prompt_id.is_none();
    for line in jsonl.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let kind = entry.get("type").and_then(|t| t.as_str());
        if kind == Some("user") {
            if prompt_id.is_some() && entry.get("promptId").and_then(|p| p.as_str()) == prompt_id {
                prompted = true;
                words = None;
            }
            continue;
        }
        if kind != Some("assistant")
            || entry.get("isSidechain").and_then(|v| v.as_bool()) == Some(true)
        {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        let model = message.get("model").and_then(|m| m.as_str());
        let text: String = message
            .get("content")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect();
        if let Some(model) = model.filter(|m| *m != "<synthetic>")
            && !text.trim().is_empty()
        {
            words = Some((model.to_string(), text));
        }
    }
    let (model, text) = words.filter(|_| prompted)?;
    (text.trim() == reply.trim()).then_some(model)
}

/// How much of an agent's message is kept for the status line.
const MESSAGE_MAX: usize = 200;

fn clip_chars(text: &str, max: usize) -> &str {
    text.char_indices()
        .nth(max)
        .map_or(text, |(i, _)| &text[..i])
}

use tty7_proto::v1::{
    AgentKind, HookStatus as HooksState, set_hook_response::Result as HookOutcome,
};
pub const HOOK_AGENTS: [AgentKind; 23] = [
    AgentKind::Claude,
    AgentKind::Codex,
    AgentKind::TraeCode,
    AgentKind::Copilot,
    AgentKind::OpenCode,
    AgentKind::Pi,
    AgentKind::Grok,
    AgentKind::OhMyPi,
    AgentKind::Gemini,
    AgentKind::Droid,
    AgentKind::Qwen,
    AgentKind::Goose,
    AgentKind::Kimi,
    AgentKind::QoderCli,
    AgentKind::QoderCliCn,
    AgentKind::Crush,
    AgentKind::CodeBuddy,
    AgentKind::Cursor,
    AgentKind::PrimeAgent,
    AgentKind::Antigravity,
    AgentKind::Empryo,
    AgentKind::Jcode,
    AgentKind::Muse,
];

fn hook_map_events(agent: AgentKind) -> Option<&'static [(&'static str, &'static str)]> {
    match agent {
        AgentKind::Claude => Some(CLAUDE_HOOK_EVENTS),
        AgentKind::Codex => Some(CODEX_HOOK_EVENTS),
        AgentKind::TraeCode => Some(TRAE_CODE_HOOK_EVENTS),
        AgentKind::Gemini => Some(GEMINI_HOOK_EVENTS),
        AgentKind::Droid => Some(DROID_HOOK_EVENTS),
        AgentKind::Qwen => Some(QWEN_HOOK_EVENTS),
        AgentKind::QoderCli | AgentKind::QoderCliCn => Some(QODER_HOOK_EVENTS),
        AgentKind::Empryo => Some(EMPRYO_HOOK_EVENTS),
        AgentKind::Jcode => Some(JCODE_HOOK_EVENTS),
        AgentKind::Crush => Some(CRUSH_HOOK_EVENTS),
        AgentKind::CodeBuddy => Some(CODEBUDDY_HOOK_EVENTS),
        AgentKind::Cursor => Some(CURSOR_HOOK_EVENTS),
        AgentKind::Copilot
        | AgentKind::OpenCode
        | AgentKind::Pi
        | AgentKind::Grok
        | AgentKind::OhMyPi
        | AgentKind::PrimeAgent
        | AgentKind::Antigravity
        | AgentKind::Goose
        | AgentKind::Kimi
        | AgentKind::Muse => None,
        _ => None,
    }
}

fn toml_hook_events(agent: AgentKind) -> Option<&'static [(&'static str, &'static str)]> {
    match agent {
        AgentKind::Kimi => Some(KIMI_HOOK_EVENTS),
        _ => None,
    }
}

fn flat_hook_map(agent: AgentKind) -> bool {
    matches!(agent, AgentKind::Crush | AgentKind::Cursor)
}

fn hook_entry_name(agent: AgentKind) -> Option<&'static str> {
    match agent {
        AgentKind::Gemini => Some("tty7"),
        _ => None,
    }
}

fn hook_map_version(agent: AgentKind) -> Option<u64> {
    match agent {
        AgentKind::Cursor => Some(1),
        _ => None,
    }
}

pub fn target_display(agent: AgentKind, target: &HookTarget) -> String {
    target.abbreviate_home(&target_path(agent, target))
}

fn target_path(agent: AgentKind, target: &HookTarget) -> PathBuf {
    match agent {
        AgentKind::Claude => target.claude_settings_path(),
        AgentKind::Codex => target.codex_hooks_path(),
        AgentKind::TraeCode => target.traecli_hooks_path(),
        AgentKind::Copilot => target.under_home(&[".copilot", "hooks", OWNED_FILE_STEM_JSON]),
        AgentKind::OpenCode => target.under(
            &target.xdg_config_dir(),
            &["opencode", "plugins", OWNED_FILE_STEM_JS],
        ),
        AgentKind::Pi => target.under_home(&[".pi", "agent", "extensions", "tty7", "index.ts"]),
        AgentKind::PrimeAgent => {
            target.under_home(&[".prime", "agent", "extensions", "tty7", "index.ts"])
        }
        AgentKind::Antigravity => target.under_home(&[".gemini", "config", "hooks.json"]),
        AgentKind::Empryo => target.under_home(&[".empryo", "hooks.json"]),
        AgentKind::Jcode => target.jcode_config_path(),
        AgentKind::Muse => target.under_home(if cfg!(debug_assertions) {
            &[
                ".tty7",
                "dev",
                "agent-hooks",
                "muse",
                ".muse-plugin",
                "plugin.json",
            ]
        } else {
            &[
                ".tty7",
                "agent-hooks",
                "muse",
                ".muse-plugin",
                "plugin.json",
            ]
        }),
        AgentKind::Grok => target.under_home(&[".grok", "hooks", OWNED_FILE_STEM_JSON]),
        AgentKind::OhMyPi => {
            target.under_home(&[".omp", "agent", "extensions", "tty7", "index.ts"])
        }
        AgentKind::Gemini => target.gemini_settings_path(),
        AgentKind::Droid => target.under_home(&[".factory", "settings.json"]),
        AgentKind::Qwen => target.under_home(&[".qwen", "settings.json"]),
        // The Open Plugins layout, which Goose implements rather than
        // inventing its own: any `.agents/plugins/<name>/hooks/hooks.json`
        // is picked up at startup.
        AgentKind::Goose => {
            target.under_home(&[".agents", "plugins", "tty7", "hooks", "hooks.json"])
        }
        AgentKind::Kimi => target.kimi_config_path(),
        AgentKind::QoderCli => target.qoder_settings_path(),
        AgentKind::QoderCliCn => target.qoder_cn_settings_path(),
        AgentKind::Crush => target.crush_settings_path(),
        AgentKind::CodeBuddy => target.codebuddy_settings_path(),
        // The user-level file; Cursor merges it under any project one.
        AgentKind::Cursor => target.under_home(&[".cursor", "hooks.json"]),
        _ => unreachable!("agent hook support is checked at the RPC boundary"),
    }
}

fn marker(agent: AgentKind) -> String {
    format!("agent-hook {}", agent.slug())
}

const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

pub struct HookTarget {
    home: PathBuf,
    exe: PathBuf,
    config_dirs: std::collections::HashMap<&'static str, PathBuf>,
}

impl HookTarget {
    pub fn local() -> Option<HookTarget> {
        Some(HookTarget {
            home: home_dir()?,
            exe: std::env::current_exe().ok()?,
            config_dirs: [
                "CLAUDE_CONFIG_DIR",
                "CODEX_HOME",
                "GEMINI_CLI_HOME",
                "XDG_CONFIG_HOME",
                "JCODE_HOME",
                "KIMI_CODE_HOME",
                "QODER_CONFIG_DIR",
                "QODERCN_CONFIG_DIR",
                "CRUSH_GLOBAL_CONFIG",
                "CODEBUDDY_CONFIG_DIR",
                "TRAECLI_HOME",
                "TRAE_HOME",
            ]
            .into_iter()
            .filter_map(|name| {
                std::env::var_os(name)
                    .filter(|dir| !dir.is_empty())
                    .map(|dir| (name, PathBuf::from(dir)))
            })
            .collect(),
        })
    }

    #[cfg(test)]
    fn at_home(home: PathBuf) -> HookTarget {
        HookTarget {
            home,
            exe: std::env::current_exe().expect("local hook executable"),
            config_dirs: Default::default(),
        }
    }

    fn under(&self, base: &Path, parts: &[&str]) -> PathBuf {
        let mut p = base.to_path_buf();
        for part in parts {
            p.push(part);
        }
        p
    }

    fn under_home(&self, parts: &[&str]) -> PathBuf {
        self.under(&self.home, parts)
    }

    fn claude_settings_path(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("CLAUDE_CONFIG_DIR") {
            return dir.join("settings.json");
        }
        self.under_home(&[".claude", "settings.json"])
    }

    /// Codex keeps its whole home, `hooks.json` included, in `CODEX_HOME`
    /// when that is set.
    fn codex_hooks_path(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("CODEX_HOME") {
            return dir.join("hooks.json");
        }
        self.under_home(&[".codex", "hooks.json"])
    }

    /// Gemini CLI roots its user-level `.gemini` directory, settings included,
    /// at `GEMINI_CLI_HOME` in place of the user's home when that is set.
    fn gemini_settings_path(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("GEMINI_CLI_HOME") {
            return dir.join(".gemini").join("settings.json");
        }
        self.under_home(&[".gemini", "settings.json"])
    }

    fn xdg_config_dir(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("XDG_CONFIG_HOME") {
            return dir.clone();
        }
        self.under_home(&[".config"])
    }

    fn jcode_config_path(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("JCODE_HOME") {
            return dir.join("config.toml");
        }
        self.under_home(&[".jcode", "config.toml"])
    }

    fn kimi_config_path(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("KIMI_CODE_HOME") {
            return dir.join("config.toml");
        }
        self.under_home(&[".kimi-code", "config.toml"])
    }

    fn qoder_settings_path(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("QODER_CONFIG_DIR") {
            return dir.join("settings.json");
        }
        self.under_home(&[".qoder", "settings.json"])
    }

    /// The China build keeps its settings in `~/.qoder-cn`. It resolves the
    /// directory the same way the global build does, under a `-cn` name:
    /// `QODERCN_CONFIG_DIR` wins, otherwise the home falls back through
    /// `QODERCN_CLI_HOME` and `GEMINI_CLI_HOME` before the user's own, with
    /// `.qoder-cn` as the directory name. Only the first is honoured here.
    fn qoder_cn_settings_path(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("QODERCN_CONFIG_DIR") {
            return dir.join("settings.json");
        }
        self.under_home(&[".qoder-cn", "settings.json"])
    }

    /// The global `crush.json`. Crush resolves it through `CRUSH_GLOBAL_CONFIG`
    /// when set, otherwise `$XDG_CONFIG_HOME/crush/crush.json` (and `~/.config`
    /// when that is unset) — which is exactly what [`Self::xdg_config_dir`]
    /// answers.
    fn crush_settings_path(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("CRUSH_GLOBAL_CONFIG") {
            return dir.join("crush.json");
        }
        self.under(&self.xdg_config_dir(), &["crush", "crush.json"])
    }

    /// CodeBuddy moves its whole home, `settings.json` included, to
    /// `CODEBUDDY_CONFIG_DIR` when that is set and not blank.
    fn codebuddy_settings_path(&self) -> PathBuf {
        if let Some(dir) = self
            .config_dirs
            .get("CODEBUDDY_CONFIG_DIR")
            .filter(|d| !d.to_string_lossy().trim().is_empty())
        {
            return dir.join("settings.json");
        }
        self.under_home(&[".codebuddy", "settings.json"])
    }

    fn traecli_hooks_path(&self) -> PathBuf {
        if let Some(dir) = self.config_dirs.get("TRAECLI_HOME") {
            return dir.join("hooks.json");
        }
        if let Some(dir) = self.config_dirs.get("TRAE_HOME") {
            return dir.join("cli").join("hooks.json");
        }
        self.under_home(&[".trae", "cli", "hooks.json"])
    }

    fn hook_command(&self, agent: AgentKind, event: &str) -> String {
        if let Some(exe) = self.hook_command_exe() {
            return format!("{exe} agent-hook {} {event}", agent.slug());
        }
        format!(
            "\"{}\" agent-hook {} {event}",
            self.exe.display(),
            agent.slug()
        )
    }

    /// A shell-safe executable path for generated hook commands.
    ///
    /// On Windows, Codex runs hook commands through the session's shell, which
    /// is frequently PowerShell. `pwsh -Command` drops the quotes around a
    /// path containing spaces, so the usual `"C:\Program Files\..."` form is
    /// parsed as `C:\Program` and fails — and even a quoted path without
    /// spaces is a syntax error in PowerShell (invoking a quoted path requires
    /// the `&` call operator). When the executable resolves by its bare file
    /// name from PATH, we can emit the name without any quoting, which every
    /// shell (`cmd.exe`, PowerShell, bash) executes correctly.
    ///
    /// Returns `None` when the executable is not resolvable by name from PATH,
    /// or when the first PATH match is a different binary; callers then fall
    /// back to the quoted full path.
    fn hook_command_exe(&self) -> Option<String> {
        #[cfg(windows)]
        if let Some(name) = path_resolvable_name(&self.exe) {
            return Some(name);
        }
        None
    }

    fn read(&self, p: &Path) -> io::Result<String> {
        let md = std::fs::metadata(p)?;
        if md.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("{} is a directory", p.display()),
            ));
        }
        if md.len() > MAX_CONFIG_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!(
                    "{} is {} bytes, over the {MAX_CONFIG_BYTES} limit",
                    p.display(),
                    md.len()
                ),
            ));
        }
        let bytes = std::fs::read(p)?;
        String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn write(&self, p: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        tty7_common::config::write_atomic(p, bytes)?;
        Ok(())
    }

    fn abbreviate_home(&self, path: &Path) -> String {
        match path.strip_prefix(&self.home) {
            Ok(rest) => format!(
                "~/{}",
                rest.to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/")
            ),
            Err(_) => path.display().to_string(),
        }
    }
}

pub fn hooks_state(target: &HookTarget, agent: AgentKind) -> HooksState {
    let path = target_path(agent, target);
    if agent == AgentKind::Muse {
        return muse_hooks_state(target);
    }
    if agent == AgentKind::Antigravity {
        return named_hook_set_state(target, &path, &antigravity_hook_set(target));
    }
    if agent == AgentKind::Jcode {
        return jcode_hooks_state(target, &path);
    }
    if let Some(events) = toml_hook_events(agent) {
        return toml_hooks_state(target, &path, agent, events);
    }
    if let Some(events) = hook_map_events(agent) {
        return hook_map_state(target, &path, agent, events);
    }
    let Some(expected) = owned_file_content(target, agent) else {
        return HooksState::NotInstalled;
    };
    owned_file_state(target, &path, &expected, &marker(agent))
}

pub fn install_hooks(target: &HookTarget, agent: AgentKind) -> anyhow::Result<HookOutcome> {
    let path = target_path(agent, target);
    if agent == AgentKind::Muse {
        return muse_install_with(target, &path, muse_cli);
    }
    if agent == AgentKind::Antigravity {
        named_hook_set_install(target, &path, antigravity_hook_set(target))?;
        return Ok(HookOutcome::Installed(Default::default()));
    }
    if agent == AgentKind::Jcode {
        jcode_hooks_install(target, &path)?;
        return Ok(HookOutcome::Installed(Default::default()));
    }
    if let Some(events) = toml_hook_events(agent) {
        toml_hooks_install(target, &path, agent, events)?;
        return Ok(HookOutcome::Installed(Default::default()));
    }
    if let Some(events) = hook_map_events(agent) {
        hook_map_install(target, &path, agent, events)?;
        if agent != AgentKind::Codex {
            return Ok(HookOutcome::Installed(Default::default()));
        }
        return Ok(match enable_codex_hooks_feature() {
            Ok(()) => HookOutcome::Installed(Default::default()),
            Err(e) => HookOutcome::EnableFailed(e.to_string()),
        });
    }
    let content = owned_file_content(target, agent)
        .ok_or_else(|| anyhow::anyhow!("{agent:?} has no owned file"))?;
    owned_file_install(target, &path, &content, &marker(agent))?;
    Ok(HookOutcome::Installed(Default::default()))
}

pub fn uninstall_hooks(target: &HookTarget, agent: AgentKind) -> anyhow::Result<HookOutcome> {
    let path = target_path(agent, target);
    if agent == AgentKind::Muse {
        return muse_hooks_uninstall(target, &path);
    }
    if agent == AgentKind::Antigravity {
        return named_hook_set_uninstall(target, &path);
    }
    if agent == AgentKind::Jcode {
        return jcode_hooks_uninstall(target, &path);
    }
    if toml_hook_events(agent).is_some() {
        return toml_hooks_uninstall(target, &path, agent);
    }
    match hook_map_events(agent) {
        Some(_) => hook_map_uninstall(target, &path, agent),
        None => owned_file_uninstall(target, &path, &marker(agent)),
    }
}

pub fn refresh_hooks(target: &HookTarget) -> usize {
    let mut refreshed = 0;
    for agent in HOOK_AGENTS {
        if hooks_state(target, agent) != HooksState::Outdated {
            continue;
        }
        match install_hooks(target, agent) {
            Ok(summary) => {
                refreshed += 1;
                log::info!(
                    "refreshed stale {} hooks at {}: {summary:?}",
                    agent.display_name(),
                    target_display(agent, target)
                );
            }
            Err(e) => log::warn!(
                "could not refresh stale {} hooks: {e}",
                agent.display_name()
            ),
        }
    }
    refreshed
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
    #[cfg(not(unix))]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
}

const OWNED_FILE_STEM_JSON: &str = "tty7.json";
const OWNED_FILE_STEM_JS: &str = "tty7.js";

/// `PermissionRequest` fires the moment the permission dialog opens; the
/// `Notification` that also reports it can trail by seconds, and stays as the
/// fallback for older Claude builds that do not know the event. A hook that
/// prints nothing leaves the decision to the dialog. `PreToolUse` is there for
/// `AskUserQuestion` alone (see [`QUESTION_TOOLS`]).
const CLAUDE_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PreToolUse", "tool-start"),
    ("Notification", "notification"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

/// Codex's `PermissionRequest` answered with no output falls through to its
/// own approval prompt, so it reports the wait without deciding anything.
/// `PostToolUse` is what takes the pane off waiting once the approved tool has
/// run, and `PreToolUse` catches `request_user_input` (see
/// [`QUESTION_TOOLS`]), which Codex runs without asking for approval.
const CODEX_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PreToolUse", "tool-start"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
];

const TRAE_CODE_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

/// Gemini names the turn boundaries after the agent rather than the user, and
/// omitting `matcher` matches everything (`hookPlanner.ts`, `!entry.matcher`),
/// so the bare entries [`hook_map_install`] already writes are enough.
const GEMINI_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("BeforeAgent", "prompt-submit"),
    ("Notification", "notification"),
    ("AfterTool", "tool-complete"),
    ("AfterAgent", "stop"),
    ("SessionEnd", "session-end"),
];

/// Empryo uses Claude-compatible lifecycle hooks in ~/.empryo/hooks.json.
const EMPRYO_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("StopFailure", "stop"),
    ("SessionEnd", "session-end"),
];

const DROID_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("Notification", "notification"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

/// Qwen is the only agent here with a first-class permission event, so it needs
/// none of the notification sniffing in [`effective_event`] — and it gets no
/// `Notification` hook at all, which would only muddy a status the dedicated
/// event already reports precisely.
const QWEN_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

/// jcode's lifecycle keys under `[hooks]` in its `config.toml`, each holding
/// one command or an ordered list of them. jcode runs these as detached
/// observers and describes the event in `JCODE_HOOK_*` environment variables
/// rather than on stdin — see [`hook_payload`].
const JCODE_HOOK_EVENTS: &[(&str, &str)] = &[
    ("turn_start", "prompt-submit"),
    ("turn_end", "stop"),
    ("session_start", "session-start"),
    ("session_end", "session-end"),
    ("post_tool", "tool-complete"),
];

/// Kimi Code's hooks live as `[[hooks]]` entries in its main `config.toml` —
/// the same file that holds the user's providers and models — so they go
/// through the TOML merge strategy rather than a JSON map or an owned file.
/// Like Qwen it has a first-class permission event, so it needs no
/// `Notification` hook and none of the sniffing in [`effective_event`].
///
/// `Stop` alone does not cover every way a turn ends here: Kimi's own event
/// reference says `Stop` "does not fire on interrupts, so this event fires
/// instead" of `Interrupt`, and a turn that dies on an error reports
/// `StopFailure`. Without those two an <kbd>Esc</kbd> or a failed turn would
/// leave the pane on "working" forever and `tty7 wait` would only ever time
/// out, so both report the same end-of-turn as `Stop` does. All three are
/// observation-only events, and a doubled `stop` is idempotent.
const KIMI_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("Interrupt", "stop"),
    ("StopFailure", "stop"),
    ("SessionEnd", "session-end"),
];

const GROK_HOOK_TIMEOUT_SECS: u32 = 10;

const GROK_HOOK_EVENTS: &[(&str, &str, Option<&str>)] = &[
    ("SessionStart", "session-start", None),
    ("UserPromptSubmit", "prompt-submit", None),
    ("Notification", "notification", Some("elicitation_dialog")),
    ("PostToolUse", "tool-complete", None),
    ("Stop", "stop", None),
    ("SessionEnd", "session-end", None),
];

const QODER_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    // An authorized MCP tool can still pause for user input mid-call.
    ("Elicitation", "question-asked"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("StopFailure", "stop"),
    ("SessionEnd", "session-end"),
];

/// CodeBuddy's hooks are Claude Code's, file layout and event names alike, but
/// like Qoder it has a first-class `PermissionRequest`, so it takes Qoder's
/// table rather than Claude's `Notification` sniffing. A turn that dies on an
/// API error reports `StopFailure` instead of `Stop`; without it the pane
/// would stay on working.
const CODEBUDDY_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    // An authorized MCP tool can still pause for user input mid-call.
    ("Elicitation", "question-asked"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("StopFailure", "stop"),
    ("SessionEnd", "session-end"),
];

/// Crush currently fires exactly one hook, `PreToolUse`, before every
/// top-level tool call and before its permission check. Its payload still
/// carries `session_id` and `cwd`, which is what resume needs.
///
/// It maps to `tool-complete`, not `prompt-submit`: with no `Stop` to follow,
/// a turn started here would never end, and a pane stuck on working asks
/// before every close and holds the tray and `tty7 wait` on a turn long over.
/// `tool-complete` records the session and bumps the activity counter while
/// leaving the status alone. When Crush ships `UserPromptSubmit`/`Stop` and
/// friends, they slot in here.
const CRUSH_HOOK_EVENTS: &[(&str, &str)] = &[("PreToolUse", "tool-complete")];

/// Cursor's `hooks.json` events, camel-cased and flat (see
/// [`AgentKind::flat_hook_map`]). The payloads name the session
/// `conversation_id`, which [`build_hook_body`] reads as the session id.
///
/// The interactive `cursor-agent` TUI — what runs in a tty7 pane — fires the
/// editor's turn hooks: `beforeSubmitPrompt` opens a turn and `stop` closes
/// it, with a status of `completed`, `aborted` or `error`. `postToolUse` is
/// plain tool activity. Print mode (`cursor-agent -p`) sends neither
/// `beforeSubmitPrompt` nor `stop` (a known gap per Cursor staff, 2026-08),
/// so a `-p` run records its session but shows no status.
///
/// None of these are Cursor's permission hooks, which would block the agent
/// on the empty stdout `tty7 agent-hook` prints.
const CURSOR_HOOK_EVENTS: &[(&str, &str)] = &[
    ("sessionStart", "session-start"),
    ("beforeSubmitPrompt", "prompt-submit"),
    ("postToolUse", "tool-complete"),
    ("stop", "stop"),
    ("sessionEnd", "session-end"),
];

fn hook_map_state(
    target: &HookTarget,
    path: &Path,
    agent: AgentKind,
    events: &[(&str, &str)],
) -> HooksState {
    let Ok(text) = target.read(path) else {
        return HooksState::NotInstalled;
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) else {
        return HooksState::NotInstalled;
    };
    let marker = marker(agent);
    let (mut any, mut complete) = (false, true);
    // A file without the version Cursor demands is ignored by it, hooks and
    // all. Only a missing one counts: install never overwrites the user's.
    if hook_map_version(agent).is_some() && root.get("version").is_none() {
        complete = false;
    }
    for (hook_event, tty7_event) in events {
        let ours = root
            .get("hooks")
            .and_then(|h| h.get(hook_event))
            .and_then(|e| e.as_array())
            .and_then(|list| list.iter().find_map(|m| marker_hook(m, &marker)));
        match ours {
            Some(hook) => {
                any = true;
                let command = hook.get("command").and_then(|c| c.as_str());
                let name = hook.get("name").and_then(|n| n.as_str());
                if command != Some(target.hook_command(agent, tty7_event).as_str())
                    || name != hook_entry_name(agent)
                {
                    complete = false;
                }
            }
            None => complete = false,
        }
    }
    match (any, complete) {
        (false, _) => HooksState::NotInstalled,
        (true, true) => HooksState::Installed,
        (true, false) => HooksState::Outdated,
    }
}

fn hook_map_install(
    target: &HookTarget,
    path: &Path,
    agent: AgentKind,
    events: &[(&str, &str)],
) -> anyhow::Result<()> {
    let mut root: serde_json::Value = match target.read(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| {
            anyhow::anyhow!(
                "{} is not valid JSON ({e}); not touching it",
                path.display()
            )
        })?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    if !root.is_object() {
        return Err(anyhow::anyhow!(
            "{} is not a JSON object; not touching it",
            path.display()
        ));
    }

    if let Some(version) = hook_map_version(agent) {
        root.as_object_mut()
            .unwrap()
            .entry("version")
            .or_insert_with(|| serde_json::json!(version));
    }

    let hooks = root
        .as_object_mut()
        .unwrap()
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    if !hooks.is_object() {
        return Err(anyhow::anyhow!(
            "\"hooks\" in {} is not an object; not touching it",
            path.display()
        ));
    }

    let marker = marker(agent);
    for (hook_event, tty7_event) in events {
        let command = target.hook_command(agent, tty7_event);
        let entries = hooks
            .as_object_mut()
            .unwrap()
            .entry(*hook_event)
            .or_insert_with(|| serde_json::json!([]));
        let Some(list) = entries.as_array_mut() else {
            continue;
        };
        list.retain(|matcher| marker_command(matcher, &marker).is_none());
        if flat_hook_map(agent) {
            list.push(serde_json::json!({ "command": command }));
        } else {
            let mut hook = serde_json::json!({ "type": "command", "command": command });
            if let Some(name) = hook_entry_name(agent) {
                hook["name"] = serde_json::Value::String(name.to_string());
            }
            list.push(serde_json::json!({ "hooks": [hook] }));
        }
    }

    target.write(path, serde_json::to_string_pretty(&root)?.as_bytes())
}

fn hook_map_uninstall(
    target: &HookTarget,
    path: &Path,
    agent: AgentKind,
) -> anyhow::Result<HookOutcome> {
    let text = match target.read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(HookOutcome::NoConfig(Default::default()));
        }
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    let mut root: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid JSON ({e}); not touching it",
            path.display()
        )
    })?;

    let marker = marker(agent);
    let mut removed = 0;
    if let Some(hooks) = root.get_mut("hooks").and_then(|h| h.as_object_mut()) {
        for entries in hooks.values_mut() {
            if let Some(list) = entries.as_array_mut() {
                let before = list.len();
                list.retain(|matcher| marker_command(matcher, &marker).is_none());
                removed += before - list.len();
            }
        }
        hooks.retain(|_, entries| entries.as_array().is_none_or(|list| !list.is_empty()));
    }
    if removed == 0 {
        return Ok(HookOutcome::NoHooks(Default::default()));
    }
    target.write(path, serde_json::to_string_pretty(&root)?.as_bytes())?;
    Ok(HookOutcome::Removed(Default::default()))
}

/// The tty7 command an entry in a hook map carries, if it is one of ours.
///
/// Two shapes reach here. Claude and its imitators nest it at
/// `entry.hooks[].command`; Crush lifts `command` to the entry itself, the
/// same level as its `matcher`. Both are one list under `hooks.<Event>`, so
/// the state reader, the installer and the uninstaller all stay shared.
fn marker_command<'a>(entry: &'a serde_json::Value, marker: &str) -> Option<&'a str> {
    marker_hook(entry, marker)?.get("command")?.as_str()
}

/// The object that holds tty7's command in an entry of a hook map — the
/// entry itself when it is flat, else the hook nested in it — so the state
/// reader can check the fields beside the command too.
fn marker_hook<'a>(entry: &'a serde_json::Value, marker: &str) -> Option<&'a serde_json::Value> {
    let ours = |h: &serde_json::Value| {
        h.get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|c| c.contains(marker))
    };
    if ours(entry) {
        return Some(entry);
    }
    entry
        .get("hooks")
        .and_then(|h| h.as_array())?
        .iter()
        .find(|h| ours(h))
}

const MUSE_PLUGIN_ID: &str = "tty7-presence";
const MUSE_HOOK_EVENTS: &[(&str, &str, &str)] = &[
    ("session-start", "SessionStart", "session-start"),
    ("prompt-submit", "UserPromptSubmit", "prompt-submit"),
    (
        "permission-request",
        "PermissionRequest",
        "permission-request",
    ),
    ("tool-complete", "PostToolUse", "tool-complete"),
    ("stop", "Stop", "stop"),
    ("stop-failure", "StopFailure", "stop"),
    ("interrupt", "Interrupt", "stop"),
    ("session-end", "SessionEnd", "session-end"),
];

fn muse_plugin_manifest(target: &HookTarget) -> serde_json::Value {
    let hooks: Vec<_> = MUSE_HOOK_EVENTS
        .iter()
        .map(|(id, event, tty7_event)| {
            serde_json::json!({
                "id": id, "event": event,
                "command": [target.exe.to_string_lossy(), "agent-hook", "muse", tty7_event],
                "timeoutMs": 5000, "async": *event == "Interrupt",
            })
        })
        .collect();
    serde_json::json!({
        "schemaVersion": 1, "name": MUSE_PLUGIN_ID, "displayName": "tty7 presence",
        "version": "1.0.0", "description": "tty7 agent-hook muse presence",
        "compat": {"source": "native", "manifestDir": ".muse-plugin"},
        "capabilities": {"hooks": hooks},
    })
}

/// Muse's native CLI owns its cache and approval records; do not write those directly.
fn muse_cli(args: &[String]) -> anyhow::Result<serde_json::Value> {
    let mut cmd = std::process::Command::new("muse");
    cmd.env("MUSE_NO_AUTO_UPDATE", "1")
        .args(["plugins"])
        .args(args)
        .arg("--json");
    // Settings and `tty7 doctor` both wait on this; a Muse that hangs (a
    // login prompt, a stuck update check) must not take either down with it.
    let out = tty7_common::proc::output_within(
        tty7_common::proc::hide_console(&mut cmd),
        std::time::Duration::from_secs(30),
    )?;
    if !out.status.success() {
        anyhow::bail!(
            "muse plugins {} failed ({}): {}",
            args.first().map(String::as_str).unwrap_or(""),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn muse_inspected_state(target: &HookTarget, inspected: &serde_json::Value) -> HooksState {
    if inspected["plugin"]["id"] != MUSE_PLUGIN_ID {
        return HooksState::NotInstalled;
    }
    let expected = muse_plugin_manifest(target);
    let complete = inspected["active"] == true
        && inspected["valid"] == true
        && expected["capabilities"]["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|hook| {
                let declared = inspected["plugin"]["capabilities"]["hooks"]
                    .as_array()
                    .is_some_and(|hooks| {
                        hooks.iter().any(|installed| {
                            installed["id"] == hook["id"]
                                && installed["event"] == hook["event"]
                                && installed["command"] == hook["command"]
                                && installed["async"] == hook["async"]
                        })
                    });
                let approved =
                    inspected["runtime_capabilities"]
                        .as_array()
                        .is_some_and(|entries| {
                            entries.iter().any(|entry| {
                                entry["candidate"]["kind"] == "hook"
                                    && entry["candidate"]["capability_id"] == hook["id"]
                                    && entry["status"] == "trusted_enabled"
                            })
                        });
                declared && approved
            });
    if complete {
        HooksState::Installed
    } else {
        HooksState::Outdated
    }
}

fn muse_hooks_state(target: &HookTarget) -> HooksState {
    muse_cli(&["inspect".into(), MUSE_PLUGIN_ID.into()])
        .map(|value| muse_inspected_state(target, &value))
        .unwrap_or(HooksState::NotInstalled)
}

fn muse_install_with(
    target: &HookTarget,
    path: &Path,
    mut run: impl FnMut(&[String]) -> anyhow::Result<serde_json::Value>,
) -> anyhow::Result<HookOutcome> {
    let bundle = path
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| anyhow::anyhow!("invalid Muse bundle path"))?;
    let content = serde_json::to_string_pretty(&muse_plugin_manifest(target))?;
    owned_file_install(target, path, &content, &marker(AgentKind::Muse))?;
    run(&[
        "install".into(),
        bundle.to_string_lossy().into_owned(),
        "--scope".into(),
        "user".into(),
    ])?;
    run(&["approve".into(), MUSE_PLUGIN_ID.into()])?;
    run(&["enable".into(), MUSE_PLUGIN_ID.into()])?;
    let inspected = run(&["inspect".into(), MUSE_PLUGIN_ID.into()])?;
    if muse_inspected_state(target, &inspected) != HooksState::Installed {
        anyhow::bail!("Muse plugin was not activated; inspect {MUSE_PLUGIN_ID} before retrying");
    }
    Ok(HookOutcome::Installed(Default::default()))
}

fn muse_hooks_uninstall(target: &HookTarget, path: &Path) -> anyhow::Result<HookOutcome> {
    if muse_hooks_state(target) != HooksState::NotInstalled {
        muse_cli(&["remove".into(), MUSE_PLUGIN_ID.into()])?;
    }
    owned_file_uninstall(target, path, &marker(AgentKind::Muse))
}

/// jcode accepts either one command or an ordered list (HookCommands).
fn jcode_commands(item: &toml_edit::Item) -> anyhow::Result<Vec<String>> {
    if let Some(command) = item.as_str() {
        return Ok(vec![command.to_owned()]);
    }
    if let Some(array) = item.as_array() {
        return array
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).ok_or_else(|| {
                    anyhow::anyhow!("jcode hook commands must be strings; not touching it")
                })
            })
            .collect();
    }
    anyhow::bail!("jcode hook must be a string or an array of strings; not touching it")
}

fn set_jcode_commands(table: &mut toml_edit::Table, key: &str, commands: &[String]) {
    match commands {
        [] => {
            table.remove(key);
        }
        [command] => {
            table[key] = toml_edit::value(command.clone());
        }
        _ => {
            let mut array = toml_edit::Array::new();
            for command in commands {
                array.push(command.as_str());
            }
            table[key] = toml_edit::value(array);
        }
    }
}

fn jcode_hooks_state(target: &HookTarget, path: &Path) -> HooksState {
    let Ok(text) = target.read(path) else {
        return HooksState::NotInstalled;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return HooksState::NotInstalled;
    };
    let Some(table) = doc.get("hooks").and_then(|item| item.as_table()) else {
        return HooksState::NotInstalled;
    };
    let marker = marker(AgentKind::Jcode);
    let commands: Vec<_> = JCODE_HOOK_EVENTS
        .iter()
        .map(|(key, _)| {
            table
                .get(*key)
                .map(jcode_commands)
                .transpose()
                .ok()
                .flatten()
                .unwrap_or_default()
        })
        .collect();
    let ours = commands
        .iter()
        .flatten()
        .any(|command| command.contains(&marker));
    let complete = JCODE_HOOK_EVENTS
        .iter()
        .zip(&commands)
        .all(|((_, event), list)| {
            let expected = target.hook_command(AgentKind::Jcode, event);
            let marked: Vec<_> = list
                .iter()
                .filter(|command| command.contains(&marker))
                .collect();
            marked.len() == 1 && marked[0] == &expected
        });
    if complete {
        HooksState::Installed
    } else if ours {
        HooksState::Outdated
    } else {
        HooksState::NotInstalled
    }
}

fn jcode_hooks_install(target: &HookTarget, path: &Path) -> anyhow::Result<()> {
    let mut doc: toml_edit::DocumentMut = match target.read(path) {
        Ok(text) => text.parse().map_err(|e| {
            anyhow::anyhow!(
                "{} is not valid TOML ({e}); not touching it",
                path.display()
            )
        })?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => toml_edit::DocumentMut::new(),
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    let hooks = doc.entry("hooks").or_insert(toml_edit::table());
    let table = hooks.as_table_mut().ok_or_else(|| {
        anyhow::anyhow!("{} hooks is not a table; not touching it", path.display())
    })?;
    let marker = marker(AgentKind::Jcode);
    for (key, event) in JCODE_HOOK_EVENTS {
        let mut commands = table
            .get(*key)
            .map(jcode_commands)
            .transpose()?
            .unwrap_or_default();
        commands.retain(|command| !command.contains(&marker));
        commands.push(target.hook_command(AgentKind::Jcode, event));
        set_jcode_commands(table, key, &commands);
    }
    target.write(path, doc.to_string().as_bytes())
}

fn jcode_hooks_uninstall(target: &HookTarget, path: &Path) -> anyhow::Result<HookOutcome> {
    let text = match target.read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(HookOutcome::NoConfig(Default::default()));
        }
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid TOML ({e}); not touching it",
            path.display()
        )
    })?;
    let Some(table) = doc.get_mut("hooks").and_then(|v| v.as_table_mut()) else {
        return Ok(HookOutcome::NoHooks(Default::default()));
    };
    let marker = marker(AgentKind::Jcode);
    let mut removed = false;
    for (key, _) in JCODE_HOOK_EVENTS {
        let Some(item) = table.get(*key) else {
            continue;
        };
        let mut commands = jcode_commands(item)?;
        let before = commands.len();
        commands.retain(|command| !command.contains(&marker));
        if commands.len() != before {
            set_jcode_commands(table, key, &commands);
            removed = true;
        }
    }
    if !removed {
        return Ok(HookOutcome::NoHooks(Default::default()));
    }
    target.write(path, doc.to_string().as_bytes())?;
    Ok(HookOutcome::Removed(Default::default()))
}

fn toml_hooks_state(
    target: &HookTarget,
    path: &Path,
    agent: AgentKind,
    events: &[(&str, &str)],
) -> HooksState {
    let Ok(text) = target.read(path) else {
        return HooksState::NotInstalled;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return HooksState::NotInstalled;
    };
    let marker = marker(agent);
    let marked: Vec<&toml_edit::Table> = doc
        .get("hooks")
        .and_then(|h| h.as_array_of_tables())
        .into_iter()
        .flatten()
        .filter(|entry| toml_command_is_marked(entry, &marker))
        .collect();
    if marked.is_empty() {
        return HooksState::NotInstalled;
    }
    // Every marked entry counts towards the total, `event` or no `event`: a
    // hand-edit that drops the key leaves an entry that is ours and is broken,
    // which is exactly what Outdated means. Reporting NotInstalled instead
    // would hide it from `refresh_hooks`, which only ever revisits Outdated.
    let complete = marked.len() == events.len()
        && events.iter().all(|(hook_event, tty7_event)| {
            let command = target.hook_command(agent, tty7_event);
            marked.iter().any(|entry| {
                entry.get("event").and_then(|e| e.as_str()) == Some(*hook_event)
                    && entry.get("command").and_then(|c| c.as_str()) == Some(command.as_str())
            })
        });
    if complete {
        HooksState::Installed
    } else {
        HooksState::Outdated
    }
}

fn toml_hooks_install(
    target: &HookTarget,
    path: &Path,
    agent: AgentKind,
    events: &[(&str, &str)],
) -> anyhow::Result<()> {
    let mut doc: toml_edit::DocumentMut = match target.read(path) {
        Ok(text) => text.parse().map_err(|e| {
            anyhow::anyhow!(
                "{} is not valid TOML ({e}); not touching it",
                path.display()
            )
        })?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => toml_edit::DocumentMut::new(),
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };

    // `hooks = []` and no `hooks` key at all say the same thing, but toml_edit
    // keeps an empty inline array and an array of tables apart. Promote the
    // one to the other rather than refusing over a difference that carries no
    // configuration and that the user cannot see.
    if doc
        .get("hooks")
        .and_then(|h| h.as_array())
        .is_some_and(|a| a.is_empty())
    {
        doc.remove("hooks");
    }

    let hooks = doc.entry("hooks").or_insert(toml_edit::Item::ArrayOfTables(
        toml_edit::ArrayOfTables::new(),
    ));
    let Some(list) = hooks.as_array_of_tables_mut() else {
        return Err(anyhow::anyhow!(
            "\"hooks\" in {} is not an array of tables; not touching it",
            path.display()
        ));
    };

    let marker = marker(agent);
    list.retain(|entry| !toml_command_is_marked(entry, &marker));
    for (hook_event, tty7_event) in events {
        let mut entry = toml_edit::Table::new();
        entry["event"] = toml_edit::value(*hook_event);
        entry["command"] = toml_edit::value(target.hook_command(agent, tty7_event));
        list.push(entry);
    }

    target.write(path, doc.to_string().as_bytes())
}

fn toml_hooks_uninstall(
    target: &HookTarget,
    path: &Path,
    agent: AgentKind,
) -> anyhow::Result<HookOutcome> {
    let text = match target.read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(HookOutcome::NoConfig(Default::default()));
        }
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid TOML ({e}); not touching it",
            path.display()
        )
    })?;

    let marker = marker(agent);
    let mut removed = 0;
    if let Some(list) = doc
        .get_mut("hooks")
        .and_then(|h| h.as_array_of_tables_mut())
    {
        let before = list.len();
        list.retain(|entry| !toml_command_is_marked(entry, &marker));
        removed = before - list.len();
        if list.is_empty() {
            doc.remove("hooks");
        }
    }
    if removed == 0 {
        return Ok(HookOutcome::NoHooks(Default::default()));
    }
    target.write(path, doc.to_string().as_bytes())?;
    Ok(HookOutcome::Removed(Default::default()))
}

fn toml_command_is_marked(entry: &toml_edit::Table, marker: &str) -> bool {
    entry
        .get("command")
        .and_then(|c| c.as_str())
        .is_some_and(|c| c.contains(marker))
}

/// Returns the bare file name of `exe` when resolving that name from PATH
/// yields the same binary. Returns `None` when the name does not resolve, or
/// when an earlier PATH entry contains a different file with the same name
/// (a bare-name command would then invoke the wrong binary).
#[cfg(windows)]
fn path_resolvable_name(exe: &Path) -> Option<String> {
    let name = exe.file_name()?.to_str()?;
    let path_var = std::env::var_os("PATH")?;
    let exe_canonical = std::fs::canonicalize(exe).ok()?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        let Ok(candidate_canonical) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if same_windows_path(&candidate_canonical, &exe_canonical) {
            return Some(name.to_string());
        }
        return None;
    }
    None
}

#[cfg(windows)]
fn same_windows_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

fn enable_codex_hooks_feature() -> Result<(), String> {
    let candidates = [
        PathBuf::from("/opt/homebrew/bin/codex"),
        PathBuf::from("/usr/local/bin/codex"),
    ]
    .into_iter()
    .chain(home_dir().map(|h| h.join(".local/bin/codex")))
    .find(|p| p.exists());
    let program = candidates.unwrap_or_else(|| PathBuf::from("codex"));
    let mut cmd = std::process::Command::new(&program);
    cmd.args(["features", "enable", "hooks"]);
    match tty7_common::proc::hide_console(&mut cmd).output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => Err(format!(
            "codex exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => Err(format!("{}: {e}", program.display())),
    }
}

/// The key tty7's entry lives under in Antigravity's `hooks.json`.
///
/// Antigravity names every hook set at the root of the file —
/// `{"<name>": {"<Event>": [...]}}` — rather than grouping handlers under a
/// shared `hooks` object the way Claude does, so tty7 owns one named set and
/// never has to pick its commands out of the user's lists.
const ANTIGRAVITY_HOOK_SET: &str = "tty7";

/// Antigravity CLI's lifecycle events, mapped onto tty7's.
///
/// It has no session-start or session-end event. `PreInvocation` fires before
/// every model call of a turn, so `effective_event` keeps only the first one
/// as the turn start; `Stop` fires when the execution loop ends. The
/// `PreToolUse` gate is left alone: it must answer with a `decision`, and an
/// empty reply from a status hook has no business deciding anything.
fn antigravity_hook_set(target: &HookTarget) -> serde_json::Value {
    let handler = |event: &str| {
        serde_json::json!({
            "type": "command",
            "command": target.hook_command(AgentKind::Antigravity, event),
            "timeout": 5,
        })
    };
    serde_json::json!({
        "PreInvocation": [handler("prompt-submit")],
        "PostToolUse": [{ "matcher": "*", "hooks": [handler("tool-complete")] }],
        "Stop": [handler("stop")],
    })
}

fn read_json_object(target: &HookTarget, path: &Path) -> anyhow::Result<Option<serde_json::Value>> {
    let text = match target.read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Some(serde_json::json!({})));
    }
    let root: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid JSON ({e}); not touching it",
            path.display()
        )
    })?;
    if !root.is_object() {
        return Err(anyhow::anyhow!(
            "{} is not a JSON object; not touching it",
            path.display()
        ));
    }
    Ok(Some(root))
}

fn named_hook_set_state(
    target: &HookTarget,
    path: &Path,
    expected: &serde_json::Value,
) -> HooksState {
    match read_json_object(target, path) {
        Ok(Some(root)) => match root.get(ANTIGRAVITY_HOOK_SET) {
            None => HooksState::NotInstalled,
            Some(set) if set == expected => HooksState::Installed,
            Some(_) => HooksState::Outdated,
        },
        _ => HooksState::NotInstalled,
    }
}

fn named_hook_set_install(
    target: &HookTarget,
    path: &Path,
    set: serde_json::Value,
) -> anyhow::Result<()> {
    let mut root = read_json_object(target, path)?.unwrap_or_else(|| serde_json::json!({}));
    root.as_object_mut()
        .unwrap()
        .insert(ANTIGRAVITY_HOOK_SET.to_string(), set);
    target.write(path, serde_json::to_string_pretty(&root)?.as_bytes())
}

fn named_hook_set_uninstall(target: &HookTarget, path: &Path) -> anyhow::Result<HookOutcome> {
    let Some(mut root) = read_json_object(target, path)? else {
        return Ok(HookOutcome::NoConfig(Default::default()));
    };
    if root
        .as_object_mut()
        .unwrap()
        .remove(ANTIGRAVITY_HOOK_SET)
        .is_none()
    {
        return Ok(HookOutcome::NoHooks(Default::default()));
    }
    target.write(path, serde_json::to_string_pretty(&root)?.as_bytes())?;
    Ok(HookOutcome::Removed(Default::default()))
}

fn owned_file_content(target: &HookTarget, agent: AgentKind) -> Option<String> {
    match agent {
        AgentKind::Copilot => copilot_hooks_json(target),
        AgentKind::OpenCode => opencode_plugin_js(target),
        AgentKind::Pi | AgentKind::OhMyPi | AgentKind::PrimeAgent => pi_extension_ts(target, agent),
        AgentKind::Grok => grok_hooks_json(target),
        AgentKind::Goose => goose_hooks_json(target),
        AgentKind::Claude
        | AgentKind::Codex
        | AgentKind::TraeCode
        | AgentKind::Gemini
        | AgentKind::Droid
        | AgentKind::Qwen
        | AgentKind::QoderCli
        | AgentKind::QoderCliCn
        | AgentKind::Crush
        | AgentKind::CodeBuddy
        | AgentKind::Cursor
        | AgentKind::Antigravity
        | AgentKind::Kimi
        | AgentKind::Empryo
        | AgentKind::Jcode
        | AgentKind::Muse => None,
        _ => None,
    }
}

fn owned_file_state(target: &HookTarget, path: &Path, expected: &str, marker: &str) -> HooksState {
    let Ok(contents) = target.read(path) else {
        return HooksState::NotInstalled;
    };
    if contents == expected {
        HooksState::Installed
    } else if contents.contains(marker) {
        HooksState::Outdated
    } else {
        HooksState::NotInstalled
    }
}

fn owned_file_install(
    target: &HookTarget,
    path: &Path,
    content: &str,
    marker: &str,
) -> anyhow::Result<()> {
    if let Ok(existing) = target.read(path)
        && !existing.contains(marker)
    {
        return Err(anyhow::anyhow!(
            "{} exists but wasn't written by tty7; not touching it",
            path.display()
        ));
    }
    target.write(path, content.as_bytes())
}

fn owned_file_uninstall(
    target: &HookTarget,
    path: &Path,
    marker: &str,
) -> anyhow::Result<HookOutcome> {
    let contents = match target.read(path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(HookOutcome::NoConfig(Default::default()));
        }
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    if !contents.contains(marker) {
        return Err(anyhow::anyhow!(
            "{} wasn't written by tty7; not touching it",
            path.display()
        ));
    }
    std::fs::remove_file(path)?;
    // Take the directories tty7 generated with it, innermost first, stopping at
    // the one named after tty7. `remove_dir` is not recursive, so a directory still
    // holding someone else's file simply survives the attempt. Goose nests one
    // level deeper than the rest (`.../tty7/hooks/hooks.json`), which is why
    // this walks rather than checking a single parent.
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d.file_name().is_some_and(|n| n == "tty7") {
            let _ = std::fs::remove_dir(d);
            break;
        }
        if !d
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "tty7")
        {
            break;
        }
        let _ = std::fs::remove_dir(d);
        dir = d.parent();
    }
    Ok(HookOutcome::Removed(Default::default()))
}

fn copilot_hooks_json(target: &HookTarget) -> Option<String> {
    let hook = |event: &str, timeout: u32| {
        serde_json::json!([{
            "type": "command",
            "bash": target.hook_command(AgentKind::Copilot, event),
            "timeoutSec": timeout,
        }])
    };
    let root = serde_json::json!({
        "version": 1,
        "hooks": {
            "sessionStart": hook("session-start", 5),
            "userPromptSubmitted": hook("prompt-submit", 5),
            "agentStop": hook("stop", 10),
            "sessionEnd": hook("session-end", 5),
            "notification": hook("notification", 5),
        }
    });
    serde_json::to_string_pretty(&root).ok()
}

fn grok_hooks_json(target: &HookTarget) -> Option<String> {
    let mut hooks = serde_json::Map::new();
    for (event, sentinel, matcher) in GROK_HOOK_EVENTS {
        let mut group = serde_json::json!({
            "hooks": [{
                "type": "command",
                "command": target.hook_command(AgentKind::Grok, sentinel),
                "timeout": GROK_HOOK_TIMEOUT_SECS,
            }]
        });
        if let Some(matcher) = matcher {
            group["matcher"] = serde_json::Value::String((*matcher).to_string());
        }
        hooks.insert((*event).to_string(), serde_json::json!([group]));
    }
    serde_json::to_string_pretty(&serde_json::json!({ "hooks": hooks })).ok()
}

/// Goose has no permission hook — `PreToolUse` fires on every call, approved or
/// not, so there is nothing here that could report a blocked turn. The four
/// events it does have still carry the pane from idle to working to done.
const GOOSE_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

fn goose_hooks_json(target: &HookTarget) -> Option<String> {
    let mut hooks = serde_json::Map::new();
    for (event, sentinel) in GOOSE_HOOK_EVENTS {
        hooks.insert(
            (*event).to_string(),
            serde_json::json!([{
                "hooks": [{
                    "type": "command",
                    "command": target.hook_command(AgentKind::Goose, sentinel),
                }]
            }]),
        );
    }
    serde_json::to_string_pretty(&serde_json::json!({ "hooks": hooks })).ok()
}

/// The OpenCode plugin bridge — one file that both plugin loaders accept.
///
/// OpenCode 1.x (since 1.3.4) takes a default export `{ id, server }`, and
/// OpenCode 2.x takes `{ id, setup }` (or `{ id, effect }`) and rejects
/// anything else with "Plugin must export a default definition with an id
/// and an effect or setup function" (#999). Each loader ignores the key the
/// other one reads, so a default export carrying all three loads on both.
/// The named `Tty7Presence` export is the same 1.x factory, for 1.x builds
/// older than 1.3.4 that call every export; newer loaders never look at it.
///
/// The two majors differ in more than the export: 2.x hands `setup` no Bun
/// `$` and no `event` hook — events come from `ctx.event.subscribe()`, with
/// their fields under `data` rather than `properties`, and permission prompts
/// arrive as `permission.asked`. Both feed one tracker, so the session-id,
/// subagent and busy/idle rules are written once.
///
/// The emitter is spawned directly (no shell): `sh` is not there on Windows,
/// and 2.x may run on Node rather than Bun.
fn opencode_plugin_js(target: &HookTarget) -> Option<String> {
    let exe = serde_json::to_string(&target.exe.display().to_string()).ok()?;
    Some(
        r#"// tty7 agent-hook opencode bridge — generated by tty7, do not edit.
// Bridges OpenCode plugin events onto `tty7 agent-hook opencode <event>`,
// which is inert outside tty7 (gated on the TTY7 env var).
// Loads on OpenCode 1.x (default `{ id, server }`) and 2.x (`{ id, setup }`).
import { spawn } from "node:child_process"

const EXE = __EXE__

// Spawned directly, not through a shell: there is no `sh` on Windows.
function run(event, sessionId) {
  return new Promise((resolve) => {
    try {
      const payload = sessionId ? JSON.stringify({ session_id: sessionId }) : ""
      const child = spawn(EXE, ["agent-hook", "opencode", event], {
        stdio: [payload ? "pipe" : "ignore", "ignore", "ignore"],
        windowsHide: true,
      })
      child.on("error", () => resolve())
      child.on("close", () => resolve())
      if (payload) {
        child.stdin.on("error", () => {})
        child.stdin.end(payload)
      }
    } catch {
      resolve()
    }
  })
}

// One pane's view of the event stream, shared by both plugin APIs.
function presence() {
  let sessionId = ""
  let announced = ""
  // A subagent runs in a child session on the *same* event stream, and its
  // status events are indistinguishable from the pane's own — only session
  // creation names a parent. Remember the children, so a task tool cannot
  // hand the pane the wrong session to resume, nor call the pane done when
  // only the subagent is.
  const children = new Set()
  // Every event carries the session id, so a pane that restarts can resume
  // the same session with `opencode --session`.
  const emit = (event) => run(event, sessionId)
  // The session id is only known once opencode creates the session; the
  // session-start report rides on the first event that names one, so a
  // restored pane can reattach to it.
  const capture = async (id) => {
    if (id && !children.has(id)) sessionId = id
    if (sessionId && sessionId !== announced) {
      announced = sessionId
      await emit("session-start")
    }
  }
  const ACTION = {
    "session.status.busy": "prompt-submit",
    "session.status.idle": "stop",
    "session.idle": "stop",
    "permission.asked": "permission-request",
    "permission.replied": "prompt-submit",
  }
  // `fields` is 1.x's `event.properties` or 2.x's `event.data`.
  const observe = async (type, fields) => {
    const info = fields.info
    // 1.x: `session.created`/`session.updated` carry the whole session.
    if (info?.id && info.parentID) children.add(info.id)
    // 2.x: `session.created` names the session and its parent directly.
    if (type === "session.created" && fields.sessionID && fields.parentID) children.add(fields.sessionID)
    if (fields.sessionID && children.has(fields.sessionID)) return
    await capture(fields.sessionID)
    const key = type === "session.status" ? `session.status.${fields.status?.type}` : type
    const action = ACTION[key]
    if (action) await emit(action)
  }
  return { emit, capture, observe }
}

// OpenCode 1.x: a factory returning hooks, run in the TUI's own process.
const server = async () => {
  if (!process.env["TTY7"]) return {}
  const pane = presence()
  return {
    dispose: async () => {
      await pane.emit("session-end")
    },
    "tool.execute.before": async (input) => {
      await pane.capture(input?.sessionID)
      await pane.emit("prompt-submit")
    },
    "permission.ask": async (input) => {
      await pane.capture(input?.sessionID)
      await pane.emit("permission-request")
    },
    event: async ({ event }) => {
      await pane.observe(event.type, event.properties ?? {})
    },
  }
}

// OpenCode 2.x: `setup` subscribes to the event stream and returns cleanup.
const setup = async (ctx) => {
  if (!process.env["TTY7"]) return
  // By default 2.x runs plugins in one background service shared by every
  // opencode on the machine: its sessions are not this pane's, and the
  // emitter it spawns has no way back to the pane's terminal. Only a server
  // the TUI started for itself (`--standalone`, or `opencode serve` run in
  // the pane) belongs to one pane.
  if (process.argv.includes("--service")) return
  if (typeof ctx?.event?.subscribe !== "function") return
  const pane = presence()
  const abort = new AbortController()
  // Not awaited: setup has to return for the plugin to finish loading.
  ;(async () => {
    try {
      for await (const event of ctx.event.subscribe({ signal: abort.signal })) {
        if (event?.type) await pane.observe(event.type, event.data ?? {})
      }
    } catch {}
  })()
  return async () => {
    abort.abort()
    await pane.emit("session-end")
  }
}

export const Tty7Presence = server

export default { id: "tty7", server, setup }
"#
        .replace("__EXE__", &exe),
    )
}

/// The Pi extension bridge, shared with Oh My Pi.
///
/// Oh My Pi is a fork of Pi and kept the extension contract intact — same
/// default-exported factory, same four lifecycle events, same
/// `ctx.sessionManager.getSessionId()`. Only the package it is imported from
/// and the slug the emitter is called with differ, so one template serves both
/// rather than two copies drifting apart.
fn pi_extension_ts(target: &HookTarget, agent: AgentKind) -> Option<String> {
    let (slug, package) = match agent {
        // Pi moved from `@mariozechner/` to `@earendil-works/`. Current Pi
        // resolves both names for extensions, and the import is type-only, so
        // it is erased before an older Pi that knows only the old name runs it.
        AgentKind::Pi => ("pi", "@earendil-works/pi-coding-agent"),
        AgentKind::OhMyPi => ("omp", "@oh-my-pi/pi-coding-agent"),
        AgentKind::PrimeAgent => ("prime-agent", "@earendil-works/pi-coding-agent"),
        _ => return None,
    };
    let exe = serde_json::to_string(&target.exe.display().to_string()).ok()?;
    Some(format!(
        r#"/* tty7 agent-hook {slug} bridge — generated by tty7, do not edit. */
import type {{ ExtensionAPI }} from "{package}";
import {{ spawnSync }} from "node:child_process";

const EXE = {exe};

/** The slice of Pi's handler context we read — structural, so this bridge does
 *  not depend on the context type staying exported. */
type SessionCtx = {{ sessionManager?: {{ getSessionId?(): string | undefined }} }};

function emit(event: string, ctx?: SessionCtx): void {{
  try {{
    let payload = "";
    try {{
      const id = ctx?.sessionManager?.getSessionId?.();
      if (id) payload = JSON.stringify({{ session_id: id }});
    }} catch {{}}
    const args = ["agent-hook", "{slug}", event];
    // Nothing to send → leave stdin closed rather than handing the emitter a
    // pipe it has to read to EOF.
    if (payload) {{
      spawnSync(EXE, args, {{ input: payload, stdio: ["pipe", "ignore", "ignore"] }});
    }} else {{
      spawnSync(EXE, args, {{ stdio: ["ignore", "ignore", "ignore"] }});
    }}
  }} catch {{}}
}}

export default function (pi: ExtensionAPI) {{
  if (!process.env["TTY7"]) return;
  // Extension load = the agent is running in this pane. No context here yet,
  // so the id rides on session_start instead.
  emit("session-start");
  // What the pane showed before a UI prompt put it on "waiting", so closing
  // the prompt can put it back.
  let turn = "session-start";
  // Whether this build says when a run is over for good. agent_end also ends
  // each attempt an automatic retry, a compaction or a queued message picks
  // up again, and reading that as "done" calls the pane finished while it
  // still works. Pi's agent_settled comes once the run is really over, and a
  // build that sends it shows so the first time it does. Nothing earlier
  // tells: on() returns nothing in Pi or Oh My Pi, and a build that takes the
  // name without ever sending it must still end its turns on agent_end.
  let settles = false;
  pi.on("agent_start", (_event, ctx) => emit((turn = "prompt-submit"), ctx));
  pi.on("agent_end", (_event, ctx) => {{
    if (!settles) emit((turn = "stop"), ctx);
  }});
  pi.on("session_shutdown", (_event, ctx) => emit("session-end", ctx));
  // Last, and guarded: the three above already worked, so a Pi build that
  // rejects this event name must not take them — or the whole extension —
  // down with it.
  try {{
    pi.on("session_start", (_event, ctx) => emit("session-start", ctx));
  }} catch {{}}
  // Pi-only: Oh My Pi may not expose the UI-prompt hooks, so each one is
  // guarded on its own — a fork that rejects the event name must not take the
  // rest of the bridge down with it. Without these the pane never reports
  // "waiting for you" while a dialog is open, and the event vocabulary already
  // carries question-asked / permission-request for exactly that.
  try {{
    pi.on("ui_prompt_start", (event, ctx) => {{
      emit(event.kind === "confirm" ? "permission-request" : "question-asked", ctx);
    }});
  }} catch {{}}
  // The dialog closed: restore what it interrupted. Not a blanket
  // prompt-submit — Pi also prompts while idle (/model, a command's select),
  // and that would leave a finished pane reading "working" with no turn to
  // ever end it.
  try {{
    pi.on("ui_prompt_end", (_event, ctx) => emit(turn, ctx));
  }} catch {{}}
  try {{
    pi.on("agent_settled" as any, (_event: unknown, ctx: SessionCtx) => {{
      settles = true;
      emit((turn = "stop"), ctx);
    }});
  }} catch {{}}
  // Oh My Pi asks before running a tool through events of its own rather
  // than Pi's UI-prompt pair, and announces its retries — which follow an
  // agent_end — where Pi does not.
  try {{
    pi.on("tool_approval_requested" as any, (_event: unknown, ctx: SessionCtx) =>
      emit("permission-request", ctx),
    );
    pi.on("tool_approval_resolved" as any, (_event: unknown, ctx: SessionCtx) => emit(turn, ctx));
    pi.on("auto_retry_start" as any, (_event: unknown, ctx: SessionCtx) =>
      emit((turn = "prompt-submit"), ctx),
    );
  }} catch {{}}
}}
"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The turn's reply names the model: a subagent's entry after it and
    /// Claude Code's own synthetic notices are not the conversation's, and
    /// the thinking entry before the words carries none.
    #[test]
    fn the_readout_takes_the_model_that_wrote_the_turns_reply() {
        let jsonl = [
            r#"{"type":"assistant","message":{"model":"claude-haiku-4-5","content":[{"type":"text","text":"Earlier."}]}}"#,
            r#"{"type":"user","promptId":"p2","message":{"content":"hi"}}"#,
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"thinking","thinking":""}]}}"#,
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"Hi there!\n"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"model":"claude-haiku-4-5","content":[{"type":"text","text":"Hi there!"}]}}"#,
            r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":"No response requested."}]}}"#,
            "not json",
        ]
        .join("\n");
        assert_eq!(
            reply_model_in(&jsonl, "Hi there!", Some("p2")).as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            reply_model_in(&jsonl, "Hi there!", None).as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(reply_model_in("", "Hi there!", Some("p2")), None);
    }

    /// Until the reply is written, the transcript's latest words are the
    /// previous turn's — possibly under another model, possibly the very
    /// same words — and say nothing.
    #[test]
    fn a_transcript_behind_the_turn_names_no_model() {
        let jsonl = [
            r#"{"type":"user","promptId":"p1","message":{"content":"say hi"}}"#,
            r#"{"type":"assistant","message":{"model":"claude-haiku-4-5","content":[{"type":"text","text":"Hi!"}]}}"#,
        ]
        .join("\n");
        assert_eq!(reply_model_in(&jsonl, "Hello.", Some("p1")), None);
        assert_eq!(reply_model_in(&jsonl, "Hi!", Some("p2")), None);
        let asked =
            jsonl + "\n" + r#"{"type":"user","promptId":"p2","message":{"content":"say hi"}}"#;
        assert_eq!(reply_model_in(&asked, "Hi!", Some("p2")), None);
    }

    #[test]
    fn the_readout_rides_the_hook_body() {
        let dir = std::env::temp_dir().join(format!("tty7-readout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("t.jsonl");
        std::fs::write(
            &transcript,
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"Done."}]}}"#,
        )
        .unwrap();
        let stdin = |extra: serde_json::Value| {
            let mut payload = serde_json::json!({
                "session_id": "s",
                "permission_mode": "plan",
                "transcript_path": transcript,
            });
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            payload.to_string()
        };
        let readout =
            |event: &str, stdin: &str| round_trip("claude", event, stdin).settings.unwrap();
        let stop = readout(
            "stop",
            &stdin(serde_json::json!({
                "last_assistant_message": "Done.",
                "effort": { "level": "xhigh" },
            })),
        );
        let submit = readout("prompt-submit", &stdin(serde_json::json!({})));
        let no_effort = readout(
            "stop",
            &stdin(serde_json::json!({ "last_assistant_message": "Done." })),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(stop.permission_mode.as_deref(), Some("plan"));
        assert_eq!(stop.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(
            stop.effort.as_deref(),
            Some("xhigh"),
            "the level Claude reports is the one it runs at"
        );
        assert_eq!(
            (submit.model, submit.effort),
            (None, None),
            "before its reply a turn says nothing of the model it runs on"
        );
        assert_eq!(
            no_effort.effort.as_deref(),
            Some(""),
            "a turn that ends without a level ran on a model that takes none"
        );
    }

    #[test]
    fn a_model_the_catalog_lists_without_effort_levels_takes_none() {
        let catalog = serde_json::json!({
            "version": 2,
            "catalog": { "config": { "models": [
                {
                    "id": "claude-opus-5-5",
                    "thinking": {
                        "type": "effort",
                        "effort_options": [{ "id": "low" }, { "id": "high" }],
                    },
                },
                { "id": "claude-haiku-4-5-20251001", "thinking": { "type": "none" } },
            ] } },
        });
        let catalogs = [catalog];
        assert!(catalog_says_no_effort(
            &catalogs,
            "claude-haiku-4-5-20251001"
        ));
        assert!(!catalog_says_no_effort(&catalogs, "claude-opus-5-5"));
        assert!(!catalog_says_no_effort(&catalogs, "claude-opus-5-5[1m]"));
        assert!(
            !catalog_says_no_effort(&catalogs, "claude-new-model"),
            "a model the catalog does not know may take a level"
        );
        assert!(!catalog_says_no_effort(&[], "claude-haiku-4-5-20251001"));
    }

    #[test]
    fn an_effort_set_for_the_model_wins_over_the_general_one() {
        let settings = serde_json::json!({
            "effortLevel": "high",
            "modelSettings": { "claude-opus-5-5": { "effortLevel": "medium" } },
        });
        assert_eq!(
            configured_effort(&settings, Some("claude-opus-5-5")).as_deref(),
            Some("medium")
        );
        assert_eq!(
            configured_effort(&settings, Some("claude-opus-5-5[1m]")).as_deref(),
            Some("medium")
        );
        assert_eq!(
            configured_effort(&settings, Some("claude-sonnet-5-5")).as_deref(),
            Some("high")
        );
        assert_eq!(configured_effort(&settings, None).as_deref(), Some("high"));
        assert_eq!(configured_effort(&serde_json::json!({}), None), None);
    }

    #[test]
    fn other_agents_carry_no_readout() {
        let stdin = r#"{"session_id":"s","permission_mode":"plan"}"#;
        let ev = round_trip("codex", "stop", stdin);
        assert_eq!(ev.settings.clone().unwrap(), Default::default());
    }

    /// The exhaustive match keeps every detected agent mapped; this keeps the
    /// other direction honest, so a hooked agent cannot become unreachable
    /// from detection and silently stop being diagnosed.
    #[test]
    fn every_hooked_agent_is_reachable_from_detection() {
        for hooked in HOOK_AGENTS {
            assert!(
                CLIAgent::ALL.into_iter().any(|detected| detected == hooked),
                "{hooked:?} has hooks but no detected agent maps to it"
            );
        }
    }

    #[test]
    fn hook_body_round_trips_through_the_daemon_parser() {
        use crate::agent::{AgentEventKind, AgentKind as CLIAgent};

        let ev = round_trip(
            "claude",
            "notification",
            r#"{"session_id":"abc-123","message":"Claude needs your permission","cwd":"/w"}"#,
        );
        assert_eq!(
            ev.agent.map(|value| AgentKind::try_from(value).unwrap()),
            Some(CLIAgent::Claude)
        );
        assert_eq!(ev.event(), AgentEventKind::Notification);
        assert_eq!(ev.session_id.as_deref(), Some("abc-123"));
        assert!(ev.message.as_deref().unwrap().contains("permission"));
        assert_eq!(ev.cwd.as_deref(), Some("/w"));

        let ev = round_trip("claude", "stop", "not json at all");
        assert_eq!(ev.event(), AgentEventKind::Stop);
        assert_eq!(ev.session_id, None);

        let ev = round_trip(
            "grok",
            "session-start",
            r#"{"hookEventName":"session_start","sessionId":"g-42","cwd":"/w"}"#,
        );
        assert_eq!(
            ev.agent.map(|value| AgentKind::try_from(value).unwrap()),
            Some(CLIAgent::Grok)
        );
        assert_eq!(ev.session_id.as_deref(), Some("g-42"));
        assert_eq!(ev.cwd.as_deref(), Some("/w"));
    }

    /// Parses a hook's JSON body the way the daemon does.
    fn round_trip(
        agent: &str,
        event: &str,
        stdin_json: &str,
    ) -> crate::agent::ReportAgentEventRequest {
        crate::agent::parse_agent_event_body(build_hook_body(agent, event, stdin_json).as_bytes())
            .expect("parses")
    }

    /// What the user typed never rides along: nothing downstream reads it.
    #[test]
    fn a_submitted_prompt_stays_out_of_the_body() {
        let prompt = "x".repeat(64 * 1024);
        let body = build_hook_body(
            "claude",
            "prompt-submit",
            &serde_json::json!({ "prompt": prompt, "session_id": "s-1" }).to_string(),
        );
        assert!(!body.contains("xxxx"));
        assert!(body.len() < 200, "{} bytes", body.len());
        let ev = round_trip(
            "claude",
            "prompt-submit",
            r#"{"prompt":"hi","session_id":"s-1"}"#,
        );
        assert_eq!(ev.event(), crate::agent::AgentEventKind::PromptSubmit);
        assert_eq!(ev.message, None, "a prompt is not a message");
    }

    #[test]
    fn a_long_message_is_cut_on_a_character_boundary() {
        let ev = round_trip(
            "gemini",
            "permission-request",
            &serde_json::json!({ "message": "允许".repeat(1000) }).to_string(),
        );
        assert_eq!(ev.message.map(|m| m.chars().count()), Some(MESSAGE_MAX));
        assert_eq!(clip_chars("short", MESSAGE_MAX), "short");
    }

    #[test]
    fn grok_run_hooks_are_relabeled_to_grok() {
        assert_eq!(effective_agent("claude", true), "grok");
        assert_eq!(effective_agent("grok", true), "grok");
        assert_eq!(effective_agent("claude", false), "claude");
        assert_eq!(effective_agent("grok", false), "grok");
    }

    #[test]
    fn tool_start_only_speaks_for_question_tools() {
        for (agent, tool) in [
            ("claude", "AskUserQuestion"),
            ("codex", "request_user_input"),
        ] {
            let input = format!(r#"{{"tool_name":"{tool}","tool_input":{{}}}}"#);
            assert_eq!(
                effective_event(agent, "tool-start", &input),
                Some("question-asked"),
                "{agent} {tool}"
            );
        }
        for input in [
            r#"{"tool_name":"Bash"}"#,
            r#"{"tool_name":"shell"}"#,
            "{}",
            "not json",
        ] {
            assert_eq!(
                effective_event("claude", "tool-start", input),
                None,
                "{input}"
            );
        }
    }

    #[test]
    fn claude_and_codex_report_permission_prompts_first_hand() {
        for events in [CLAUDE_HOOK_EVENTS, CODEX_HOOK_EVENTS] {
            for (hook, sentinel) in [
                ("PermissionRequest", "permission-request"),
                ("PreToolUse", "tool-start"),
                ("PostToolUse", "tool-complete"),
            ] {
                assert!(events.contains(&(hook, sentinel)), "{hook}");
            }
        }
    }

    #[test]
    fn every_installed_event_parses_as_an_event_kind() {
        let mut events: Vec<&str> = CLAUDE_HOOK_EVENTS
            .iter()
            .chain(CODEX_HOOK_EVENTS)
            .chain(TRAE_CODE_HOOK_EVENTS)
            .chain(GEMINI_HOOK_EVENTS)
            .chain(DROID_HOOK_EVENTS)
            .chain(QODER_HOOK_EVENTS)
            .chain(QWEN_HOOK_EVENTS)
            .chain(GOOSE_HOOK_EVENTS)
            .chain(KIMI_HOOK_EVENTS)
            .chain(CRUSH_HOOK_EVENTS)
            .chain(CODEBUDDY_HOOK_EVENTS)
            .chain(CURSOR_HOOK_EVENTS)
            .map(|(_, e)| *e)
            .chain(GROK_HOOK_EVENTS.iter().map(|(_, e, _)| *e))
            // Never sent as itself: `effective_event` turns it into a real
            // kind or drops it (`tool_start_only_speaks_for_question_tools`).
            .filter(|e| *e != "tool-start")
            .collect();
        events.extend([
            "prompt-submit",
            "permission-request",
            "stop",
            "session-end",
            "session-start",
        ]);
        for event in events {
            let ev = round_trip("codex", event, "{}");
            assert_ne!(
                ev.event(),
                tty7_proto::v1::AgentEventKind::Unspecified,
                "{event}"
            );
        }
    }

    #[test]
    fn the_new_hook_agents_target_the_paths_their_clis_read() {
        let t = HookTarget::at_home(PathBuf::from("/home/me"));

        for (agent, want) in [
            (AgentKind::Gemini, "/home/me/.gemini/settings.json"),
            (AgentKind::Droid, "/home/me/.factory/settings.json"),
            (AgentKind::Qwen, "/home/me/.qwen/settings.json"),
            (AgentKind::TraeCode, "/home/me/.trae/cli/hooks.json"),
            (
                AgentKind::Goose,
                "/home/me/.agents/plugins/tty7/hooks/hooks.json",
            ),
            (AgentKind::Kimi, "/home/me/.kimi-code/config.toml"),
            (AgentKind::QoderCli, "/home/me/.qoder/settings.json"),
            (AgentKind::QoderCliCn, "/home/me/.qoder-cn/settings.json"),
            (AgentKind::Crush, "/home/me/.config/crush/crush.json"),
            (AgentKind::CodeBuddy, "/home/me/.codebuddy/settings.json"),
            (AgentKind::Cursor, "/home/me/.cursor/hooks.json"),
            (AgentKind::Empryo, "/home/me/.empryo/hooks.json"),
            (AgentKind::Jcode, "/home/me/.jcode/config.toml"),
            (
                AgentKind::PrimeAgent,
                "/home/me/.prime/agent/extensions/tty7/index.ts",
            ),
        ] {
            assert_eq!(
                target_path(agent, &t),
                PathBuf::from(want),
                "{} writes somewhere its CLI does not read",
                agent.slug()
            );
        }

        let dir = std::env::temp_dir().join(format!("tty7-new-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = HookTarget::at_home(dir.clone());

        for agent in [
            AgentKind::Gemini,
            AgentKind::Droid,
            AgentKind::Qwen,
            AgentKind::Goose,
            AgentKind::Kimi,
            AgentKind::QoderCli,
            AgentKind::QoderCliCn,
            AgentKind::Crush,
            AgentKind::CodeBuddy,
            AgentKind::Cursor,
        ] {
            assert_eq!(hooks_state(&real, agent), HooksState::NotInstalled);
            install_hooks(&real, agent).unwrap_or_else(|e| panic!("{}: {e}", agent.slug()));
            assert_eq!(
                hooks_state(&real, agent),
                HooksState::Installed,
                "{} does not read back what it wrote",
                agent.slug()
            );
            let written = std::fs::read_to_string(target_path(agent, &real)).unwrap();
            assert!(
                written.contains(&format!("agent-hook {}", agent.slug())),
                "{} wrote a config without its own emitter",
                agent.slug()
            );
            uninstall_hooks(&real, agent).unwrap_or_else(|e| panic!("{}: {e}", agent.slug()));
            assert_eq!(hooks_state(&real, agent), HooksState::NotInstalled);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qoder_compaction_preserves_the_active_turn() {
        use crate::agent::{AgentSessionState, AgentStatus};

        let mut state = AgentSessionState::default();
        state.apply_event(&round_trip(
            "qodercli",
            "prompt-submit",
            r#"{"session_id":"q-1","cwd":"/repo","prompt":"Continue the task"}"#,
        ));
        let before = state.clone();
        let compact = r#"{"session_id":"q-1","cwd":"/repo","source":"compact"}"#;
        if let Some(event) = effective_event("qodercli", "session-start", compact) {
            state.apply_event(&round_trip("qodercli", event, compact));
        }
        assert_eq!(state, before, "compaction must preserve the active turn");

        state.apply_event(&round_trip("qodercli", "tool-complete", "{}"));
        assert_eq!(state.status(), AgentStatus::Working);
        state.apply_event(&round_trip("qodercli", "stop", "{}"));
        assert_eq!(state.status(), AgentStatus::Done);

        for input in [
            r#"{"source":"startup","message":"compact"}"#,
            r#"{"source":"resume"}"#,
            r#"{"source":"clear"}"#,
            "{}",
            "not JSON",
        ] {
            let event = effective_event("qodercli", "session-start", input)
                .expect("ordinary session starts still reach the state machine");
            let mut session = before.clone();
            session.apply_event(&round_trip("qodercli", event, input));
            assert_eq!(session.status(), AgentStatus::Idle, "{input}");
        }
        assert_eq!(
            effective_event("claude", "session-start", compact),
            Some("session-start"),
            "the filter is specific to Qoder"
        );
        assert_eq!(
            effective_event("qodercli", "prompt-submit", compact),
            Some("prompt-submit")
        );
    }

    #[test]
    fn qoder_mcp_elicitation_waits_for_user_input() {
        use crate::agent::{AgentSessionState, AgentStatus};

        let apply_hook = |state: &mut AgentSessionState, hook: &str, input: &str| {
            let event = hook_map_events(AgentKind::QoderCli)
                .unwrap()
                .iter()
                .find_map(|(name, event)| (*name == hook).then_some(*event))
                .and_then(|event| effective_event("qodercli", event, input));
            if let Some(event) = event {
                state.apply_event(&round_trip("qodercli", event, input));
            }
        };
        let mut state = AgentSessionState::default();
        apply_hook(
            &mut state,
            "UserPromptSubmit",
            r#"{"session_id":"q-1","prompt":"Look up my tickets"}"#,
        );
        assert_eq!(state.status(), AgentStatus::Working);
        // Qoder says outright when it is blocked — `PermissionRequest` and
        // `Elicitation` — so it must not also carry `Notification`, which
        // fires for non-blocking alerts and would strand the pane on
        // "waiting". Asserting the map has no seat for it is the check; a
        // `Notification` payload put through `apply_hook` would be dropped
        // for want of one and prove nothing.
        assert!(
            !hook_map_events(AgentKind::QoderCli)
                .unwrap()
                .iter()
                .any(|(hook, _)| *hook == "Notification"),
            "an unblocking alert must not read as a question"
        );

        // The MCP tool is already authorized, so no PermissionRequest precedes
        // its request for more information from the user.
        apply_hook(
            &mut state,
            "Elicitation",
            r#"{
                "session_id":"q-1",
                "hook_event_name":"Elicitation",
                "mcp_server_name":"tickets",
                "message":"Choose a project",
                "mode":"form"
            }"#,
        );
        assert_eq!(state.status(), AgentStatus::Waiting);
        assert_eq!(state.message.as_deref(), Some("Choose a project"));
        assert_eq!(state.session_id.as_deref(), Some("q-1"));

        apply_hook(&mut state, "PostToolUse", r#"{"session_id":"q-1"}"#);
        assert_eq!(state.status(), AgentStatus::Working);
        assert_eq!(state.message, None);
        apply_hook(&mut state, "Stop", r#"{"session_id":"q-1"}"#);
        assert_eq!(state.status(), AgentStatus::Done);
    }

    /// CodeBuddy reuses Claude Code's hook shape and payload, so a turn walks
    /// the same way — but it fires `SessionStart` with `source: "compact"`
    /// in the middle of a turn, which must not reset the pane to idle.
    #[test]
    fn codebuddy_turns_survive_compaction_and_record_the_session() {
        use crate::agent::{AgentKind as CLIAgent, AgentSessionState, AgentStatus};

        let apply_hook = |state: &mut AgentSessionState, hook: &str, input: &str| {
            let event = hook_map_events(AgentKind::CodeBuddy)
                .unwrap()
                .iter()
                .find_map(|(name, event)| (*name == hook).then_some(*event))
                .unwrap_or_else(|| panic!("CodeBuddy installs no {hook} hook"));
            if let Some(event) = effective_event("codebuddy", event, input) {
                let ev = round_trip("codebuddy", event, input);
                assert_eq!(
                    ev.agent.map(|value| AgentKind::try_from(value).unwrap()),
                    Some(CLIAgent::CodeBuddy)
                );
                state.apply_event(&ev);
            }
        };
        let mut state = AgentSessionState::default();
        apply_hook(
            &mut state,
            "SessionStart",
            r#"{"session_id":"cb-1","cwd":"/repo","source":"startup"}"#,
        );
        assert_eq!(state.status(), AgentStatus::Idle);
        apply_hook(
            &mut state,
            "UserPromptSubmit",
            r#"{"session_id":"cb-1","cwd":"/repo","prompt":"Fix the build"}"#,
        );
        assert_eq!(state.status(), AgentStatus::Working);

        let before = state.clone();
        apply_hook(
            &mut state,
            "SessionStart",
            r#"{"session_id":"cb-1","cwd":"/repo","source":"compact"}"#,
        );
        assert_eq!(state, before, "compaction must preserve the active turn");

        apply_hook(
            &mut state,
            "PermissionRequest",
            r#"{"session_id":"cb-1","tool_name":"Bash"}"#,
        );
        assert_eq!(state.status(), AgentStatus::Waiting);
        apply_hook(&mut state, "PostToolUse", r#"{"session_id":"cb-1"}"#);
        assert_eq!(state.status(), AgentStatus::Working);
        apply_hook(&mut state, "StopFailure", r#"{"session_id":"cb-1"}"#);
        assert_eq!(
            state.status(),
            AgentStatus::Done,
            "a failed turn still ends"
        );
        assert_eq!(state.session_id.as_deref(), Some("cb-1"));

        assert!(
            !hook_map_events(AgentKind::CodeBuddy)
                .unwrap()
                .iter()
                .any(|(hook, _)| *hook == "Notification"),
            "PermissionRequest reports the block; Notification would only muddy it"
        );
    }

    /// Cursor calls the session a conversation, and only its tool events say
    /// where they ran. Both still have to reach the pane, or Copy Session ID
    /// and resume stay dark.
    #[test]
    fn cursor_payloads_name_the_session_and_its_workspace() {
        let ev = round_trip(
            "cursor",
            "stop",
            r#"{"conversation_id":"cur-1","generation_id":"g-1","status":"completed",
                "workspace_roots":["/repo","/other"],"hook_event_name":"stop"}"#,
        );
        assert_eq!(
            ev.agent.map(|value| AgentKind::try_from(value).unwrap()),
            Some(CLIAgent::Cursor)
        );
        assert_eq!(ev.session_id.as_deref(), Some("cur-1"));
        assert_eq!(ev.cwd.as_deref(), Some("/repo"));

        let ev = round_trip(
            "cursor",
            "prompt-submit",
            r#"{"conversation_id":"cur-1","cwd":"/repo/sub","workspace_roots":["/repo"],
                "tool_name":"Shell"}"#,
        );
        assert_eq!(
            ev.cwd.as_deref(),
            Some("/repo/sub"),
            "a real cwd beats the workspace root"
        );

        let ev = round_trip(
            "cursor",
            "session-start",
            r#"{"session_id":"cur-2","conversation_id":"cur-2","workspace_roots":[]}"#,
        );
        assert_eq!(ev.session_id.as_deref(), Some("cur-2"));
        assert_eq!(ev.cwd, None, "an empty root list names no directory");
    }

    /// A `cursor-agent` turn opens on `beforeSubmitPrompt` and closes on
    /// `stop`; tool calls in between only move the activity counter.
    #[test]
    fn cursor_cli_turns_open_on_submit_and_close_on_stop() {
        use crate::agent::{AgentSessionState, AgentStatus};

        let apply_hook = |state: &mut AgentSessionState, hook: &str, input: &str| {
            let event = hook_map_events(AgentKind::Cursor)
                .unwrap()
                .iter()
                .find_map(|(name, event)| (*name == hook).then_some(*event))
                .unwrap_or_else(|| panic!("Cursor installs no {hook} hook"));
            let event = effective_event("cursor", event, input).unwrap();
            state.apply_event(&round_trip("cursor", event, input));
        };
        let mut state = AgentSessionState::default();
        apply_hook(
            &mut state,
            "sessionStart",
            r#"{"session_id":"cur-1","conversation_id":"cur-1","workspace_roots":["/repo"]}"#,
        );
        assert_eq!(state.status(), AgentStatus::Idle);
        assert_eq!(state.session_id.as_deref(), Some("cur-1"));

        for turn in 1..=2 {
            apply_hook(
                &mut state,
                "beforeSubmitPrompt",
                r#"{"conversation_id":"cur-1","prompt":"Fix the build"}"#,
            );
            assert_eq!(state.status(), AgentStatus::Working, "turn {turn}");
            let before = state.tool_completions;
            apply_hook(
                &mut state,
                "postToolUse",
                r#"{"conversation_id":"cur-1","tool_name":"Shell","cwd":"/repo"}"#,
            );
            assert_eq!(state.status(), AgentStatus::Working, "turn {turn}");
            assert_eq!(
                state.tool_completions,
                before + 1,
                "a tool call is activity"
            );
            apply_hook(
                &mut state,
                "stop",
                r#"{"conversation_id":"cur-1","status":"completed"}"#,
            );
            assert_eq!(state.status(), AgentStatus::Done, "turn {turn}");
            assert_eq!(state.completed_turns, turn, "each turn is counted once");
        }

        // A turn that answers without a tool still shows as working.
        apply_hook(
            &mut state,
            "beforeSubmitPrompt",
            r#"{"conversation_id":"cur-1","prompt":"Explain this"}"#,
        );
        assert_eq!(state.status(), AgentStatus::Working);
        apply_hook(
            &mut state,
            "stop",
            r#"{"conversation_id":"cur-1","status":"aborted"}"#,
        );
        assert_eq!(state.status(), AgentStatus::Done);

        apply_hook(
            &mut state,
            "sessionEnd",
            r#"{"session_id":"cur-1","conversation_id":"cur-1","reason":"user_close"}"#,
        );
        assert_eq!(state.status(), AgentStatus::Idle);
        assert_eq!(state.session_id.as_deref(), Some("cur-1"));
    }

    /// A Pi bridge written before Pi changed its package name is ours but
    /// stale, so launch's refresh rewrites it with the current import.
    #[test]
    fn a_pi_bridge_importing_the_old_package_is_refreshed() {
        let base = std::env::temp_dir().join(format!("tty7-pi-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::at_home(base.clone());
        let path = target_path(AgentKind::Pi, &target);
        let current = pi_extension_ts(&target, AgentKind::Pi).expect("pi bridge builds");
        let old = current.replace(
            "@earendil-works/pi-coding-agent",
            "@mariozechner/pi-coding-agent",
        );
        assert_ne!(old, current);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &old).unwrap();

        assert_eq!(hooks_state(&target, AgentKind::Pi), HooksState::Outdated);
        assert_eq!(refresh_hooks(&target), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), current);
        assert_eq!(hooks_state(&target, AgentKind::Pi), HooksState::Installed);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cursor's `hooks.json` is flat like Crush's, but it is also ignored
    /// outright without `"version": 1` at the root — so a file tty7 creates
    /// has to carry one, and a user's own file keeps whatever it declares.
    #[test]
    fn cursor_hooks_file_is_versioned_flat_and_preserves_user_entries() {
        let base = std::env::temp_dir().join(format!("tty7-cursor-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::at_home(base.clone());
        let config = target_path(AgentKind::Cursor, &target);
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap()
        };

        // From nothing: tty7 creates the file, so it declares the version.
        install_hooks(&target, AgentKind::Cursor).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, AgentKind::Cursor),
            HooksState::Installed
        );
        let created = read();
        assert_eq!(created["version"], 1);
        for (hook, event) in CURSOR_HOOK_EVENTS {
            let entries = created["hooks"][*hook].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{hook}");
            assert_eq!(
                entries[0],
                serde_json::json!({ "command": target.hook_command(AgentKind::Cursor, event) }),
                "{hook} is one flat entry naming its emitter"
            );
        }
        uninstall_hooks(&target, AgentKind::Cursor).unwrap();
        assert_eq!(
            hooks_state(&target, AgentKind::Cursor),
            HooksState::NotInstalled
        );

        // A user's file with hooks of their own and a version already set.
        let user_config = serde_json::json!({
            "version": 1,
            "hooks": {
                "stop": [{ "command": "./audit.sh", "timeout": 5 }],
                "beforeShellExecution": [{ "command": "./guard.sh", "matcher": "rm" }]
            }
        });
        std::fs::write(&config, user_config.to_string()).unwrap();
        install_hooks(&target, AgentKind::Cursor).unwrap();
        install_hooks(&target, AgentKind::Cursor).expect("re-install succeeds");
        let merged = read();
        let stop = merged["hooks"]["stop"].as_array().unwrap();
        assert_eq!(
            stop.len(),
            2,
            "one tty7 entry beside the user's after two installs"
        );
        assert_eq!(stop[0], user_config["hooks"]["stop"][0]);
        assert_eq!(
            merged["hooks"]["beforeShellExecution"], user_config["hooks"]["beforeShellExecution"],
            "a permission hook tty7 does not install is left alone"
        );
        assert_eq!(
            uninstall_hooks(&target, AgentKind::Cursor).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert_eq!(read(), user_config, "uninstall restores the user's file");

        // Hooks written into a file Cursor would ignore are not installed yet.
        let mut unversioned = serde_json::json!({ "hooks": {} });
        for (hook, event) in CURSOR_HOOK_EVENTS {
            unversioned["hooks"][*hook] = serde_json::json!([
                { "command": target.hook_command(AgentKind::Cursor, event) }
            ]);
        }
        std::fs::write(&config, unversioned.to_string()).unwrap();
        assert_eq!(
            hooks_state(&target, AgentKind::Cursor),
            HooksState::Outdated
        );
        assert_eq!(refresh_hooks(&target), 1);
        assert_eq!(read()["version"], 1);
        assert_eq!(
            hooks_state(&target, AgentKind::Cursor),
            HooksState::Installed
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Gemini shows a running hook by its `name`, else by its whole command,
    /// so tty7's entries carry a short one — and an install from before they
    /// did reads as outdated, for the launch-time refresh to name it.
    #[test]
    fn gemini_hooks_carry_a_short_name_and_unnamed_ones_are_refreshed() {
        let base = std::env::temp_dir().join(format!("tty7-gemini-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::at_home(base.clone());
        let config = target_path(AgentKind::Gemini, &target);
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap()
        };

        install_hooks(&target, AgentKind::Gemini).expect("install succeeds");
        for (hook, event) in GEMINI_HOOK_EVENTS {
            assert_eq!(
                read()["hooks"][*hook][0]["hooks"][0],
                serde_json::json!({
                    "type": "command",
                    "command": target.hook_command(AgentKind::Gemini, event),
                    "name": "tty7",
                }),
                "{hook}"
            );
        }

        // What an earlier tty7 wrote: the same commands, no name.
        let mut unnamed = serde_json::json!({ "ui": { "theme": "Default" }, "hooks": {} });
        for (hook, event) in GEMINI_HOOK_EVENTS {
            unnamed["hooks"][*hook] = serde_json::json!([{
                "hooks": [{
                    "type": "command",
                    "command": target.hook_command(AgentKind::Gemini, event),
                }]
            }]);
        }
        std::fs::write(&config, unnamed.to_string()).unwrap();
        assert_eq!(
            hooks_state(&target, AgentKind::Gemini),
            HooksState::Outdated
        );
        assert_eq!(refresh_hooks(&target), 1);
        let refreshed = read();
        assert_eq!(refreshed["ui"], unnamed["ui"]);
        for (hook, _) in GEMINI_HOOK_EVENTS {
            let entries = refreshed["hooks"][*hook].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{hook}: replaced, not doubled");
            assert_eq!(entries[0]["hooks"][0]["name"], "tty7", "{hook}");
        }
        assert_eq!(
            hooks_state(&target, AgentKind::Gemini),
            HooksState::Installed
        );

        // Nobody else's entries get a name, and a named one of theirs is no
        // reason to call Claude's hooks outdated.
        install_hooks(&target, AgentKind::Claude).unwrap();
        let claude = target_path(AgentKind::Claude, &target);
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&claude).unwrap()).unwrap();
        assert!(
            written["hooks"]["Stop"][0]["hooks"][0]
                .get("name")
                .is_none()
        );
        assert_eq!(
            hooks_state(&target, AgentKind::Claude),
            HooksState::Installed
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Crush's lone `PreToolUse` has no `Stop` to close a turn behind it, so it
    /// must not open one: the pane would read as busy until Crush exits.
    #[test]
    fn crush_tool_calls_record_the_session_without_starting_a_turn() {
        use crate::agent::{AgentSessionState, AgentStatus};

        let mut state = AgentSessionState::default();
        for (hook, event) in hook_map_events(AgentKind::Crush).unwrap() {
            assert_eq!(*hook, "PreToolUse");
            let input =
                r#"{"event":"PreToolUse","session_id":"c-1","cwd":"/repo","tool_name":"bash"}"#;
            let event = effective_event("crush", event, input).unwrap();
            state.apply_event(&round_trip("crush", event, input));
        }
        assert_eq!(state.status(), AgentStatus::Idle);
        assert_eq!(state.session_id.as_deref(), Some("c-1"));
        assert_eq!(state.tool_completions, 1);
    }

    /// Qwen is the one agent that reports a blocked turn outright, so it must
    /// not also carry the `Notification` hook the others need — that event fires
    /// for non-blocking alerts too and would strand the pane on "waiting".
    #[test]
    fn qwen_reports_permission_requests_natively() {
        assert!(
            QWEN_HOOK_EVENTS
                .iter()
                .any(|(hook, tty7)| *hook == "PermissionRequest" && *tty7 == "permission-request")
        );
        assert!(
            !QWEN_HOOK_EVENTS
                .iter()
                .any(|(hook, _)| *hook == "Notification")
        );
        assert_eq!(
            effective_event("qwen", "permission-request", "{}"),
            Some("permission-request")
        );
    }

    #[test]
    fn gemini_and_droid_notifications_filter_to_permission_requests() {
        assert_eq!(
            effective_event(
                "gemini",
                "notification",
                r#"{"notification_type":"ToolPermission"}"#
            ),
            Some("permission-request")
        );
        assert_eq!(
            effective_event(
                "droid",
                "notification",
                r#"{"notification_type":"permission_prompt"}"#
            ),
            Some("permission-request")
        );
        // A non-blocking alert must not strand the pane on "waiting".
        for agent in ["gemini", "droid"] {
            assert_eq!(
                effective_event(
                    agent,
                    "notification",
                    r#"{"notification_type":"auth_success"}"#
                ),
                None,
                "{agent} reported an idle notification as a block"
            );
        }
    }

    #[test]
    fn uninstalling_goose_takes_its_generated_plugin_dirs_with_it() {
        let root = std::env::temp_dir().join(format!("tty7-goose-test-{}", std::process::id()));
        let plugins = root.join("plugins");
        let plugin = plugins.join("tty7");
        let hooks_dir = plugin.join("hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        let path = hooks_dir.join("hooks.json");

        let t = HookTarget::local().expect("home resolves in tests");
        let content = goose_hooks_json(&t).expect("goose content builds");
        assert!(content.contains("agent-hook goose"));
        let marker = "agent-hook goose";

        owned_file_install(&t, &path, &content, marker).expect("install");
        owned_file_uninstall(&t, &path, marker).expect("uninstall");

        assert!(!path.exists());
        assert!(!hooks_dir.exists(), "the generated hooks/ dir goes too");
        assert!(!plugin.exists(), "and the tty7 plugin dir above it");
        assert!(plugins.exists(), "but never the shared plugins/ dir");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copilot_notifications_filter_to_permission_requests() {
        assert_eq!(
            effective_event("copilot", "notification", r#"{"type":"permission_prompt"}"#),
            Some("permission-request")
        );
        assert_eq!(
            effective_event(
                "copilot",
                "notification",
                r#"{"type":"elicitation_dialog"}"#
            ),
            Some("permission-request")
        );
        assert_eq!(
            effective_event("copilot", "notification", r#"{"type":"turn_summary"}"#),
            None
        );
        assert_eq!(
            effective_event(
                "grok",
                "notification",
                r#"{"notificationType":"elicitation_dialog","message":"User question requested"}"#
            ),
            Some("permission-request")
        );
        for noisy in ["permission_prompt", "task_complete", "agent_error"] {
            assert_eq!(
                effective_event(
                    "grok",
                    "notification",
                    &format!(r#"{{"notificationType":"{noisy}"}}"#)
                ),
                None,
                "grok {noisy} is not a block"
            );
        }
        assert_eq!(
            effective_event("claude", "notification", "{}"),
            Some("notification")
        );
        assert_eq!(effective_event("copilot", "stop", "{}"), Some("stop"));
        assert_eq!(effective_event("grok", "stop", "{}"), Some("stop"));
    }

    #[test]
    fn marker_detection_matches_our_entries_only() {
        let ours = serde_json::json!({
            "hooks": [{ "type": "command", "command": "\"/x/tty7\" agent-hook claude stop" }]
        });
        assert!(marker_command(&ours, "agent-hook claude").is_some());
        assert!(marker_command(&ours, "agent-hook codex").is_none());
        let theirs = serde_json::json!({
            "hooks": [{ "type": "command", "command": "afplay /System/Library/Sounds/Glass.aiff" }]
        });
        assert!(marker_command(&theirs, "agent-hook claude").is_none());
        assert!(marker_command(&serde_json::json!({}), "agent-hook claude").is_none());

        // Crush flattens the same entry: `command` sits beside `matcher` rather
        // than inside a nested `hooks` array, and the reader has to see it.
        let flat = serde_json::json!({
            "matcher": "^bash$",
            "command": "\"/x/tty7\" agent-hook crush prompt-submit"
        });
        assert_eq!(
            marker_command(&flat, "agent-hook crush"),
            Some("\"/x/tty7\" agent-hook crush prompt-submit")
        );
        assert!(marker_command(&flat, "agent-hook claude").is_none());
    }

    #[test]
    fn hook_command_quotes_the_exe_path() {
        let target = HookTarget::local().expect("home resolves in tests");
        let cmd = target.hook_command(AgentKind::Claude, "stop");
        // On Windows the executable may be emitted as a bare PATH-resolvable
        // name: PowerShell cannot invoke a quoted path without the `&` call
        // operator, so quoting is avoided whenever possible.
        #[cfg(not(windows))]
        assert!(cmd.starts_with('"'));
        assert!(cmd.ends_with("agent-hook claude stop"));
    }

    #[test]
    fn hook_paths_are_built_under_the_target_home() {
        let target = HookTarget::at_home(PathBuf::from("/home/me"));

        for (agent, expected) in [
            (AgentKind::Claude, "/home/me/.claude/settings.json"),
            (AgentKind::Codex, "/home/me/.codex/hooks.json"),
            (AgentKind::TraeCode, "/home/me/.trae/cli/hooks.json"),
            (AgentKind::Copilot, "/home/me/.copilot/hooks/tty7.json"),
            (
                AgentKind::OpenCode,
                "/home/me/.config/opencode/plugins/tty7.js",
            ),
            (AgentKind::Pi, "/home/me/.pi/agent/extensions/tty7/index.ts"),
            (AgentKind::Grok, "/home/me/.grok/hooks/tty7.json"),
            (
                AgentKind::OhMyPi,
                "/home/me/.omp/agent/extensions/tty7/index.ts",
            ),
            (AgentKind::Kimi, "/home/me/.kimi-code/config.toml"),
            (AgentKind::QoderCli, "/home/me/.qoder/settings.json"),
            (AgentKind::QoderCliCn, "/home/me/.qoder-cn/settings.json"),
            (AgentKind::Crush, "/home/me/.config/crush/crush.json"),
            (AgentKind::CodeBuddy, "/home/me/.codebuddy/settings.json"),
            (AgentKind::Cursor, "/home/me/.cursor/hooks.json"),
            (AgentKind::Empryo, "/home/me/.empryo/hooks.json"),
            (AgentKind::Jcode, "/home/me/.jcode/config.toml"),
        ] {
            assert_eq!(
                target_path(agent, &target),
                PathBuf::from(expected),
                "{agent:?} target path"
            );
            assert_eq!(
                target_display(agent, &target),
                expected.replacen("/home/me/", "~/", 1),
                "{agent:?} display path"
            );
        }
    }

    #[test]
    fn the_hook_command_names_the_current_executable() {
        let here = HookTarget::local().expect("home resolves in tests");
        let command_exe = here
            .hook_command_exe()
            .unwrap_or_else(|| format!("\"{}\"", here.exe.display()));
        assert_eq!(
            here.hook_command(AgentKind::Claude, "stop"),
            format!("{command_exe} agent-hook claude stop")
        );
    }

    fn installed_muse_fixture(target: &HookTarget) -> serde_json::Value {
        let mut hooks = muse_plugin_manifest(target)["capabilities"]["hooks"].clone();
        for hook in hooks.as_array_mut().unwrap() {
            let timeout = hook.as_object_mut().unwrap().remove("timeoutMs").unwrap();
            hook["timeout_ms"] = timeout;
        }
        let runtime: Vec<_> = MUSE_HOOK_EVENTS
            .iter()
            .map(|(id, _, _)| {
                serde_json::json!({
                    "candidate": {"kind": "hook", "capability_id": id}, "status": "trusted_enabled"
                })
            })
            .collect();
        serde_json::json!({"active": true, "valid": true, "plugin": {"id": MUSE_PLUGIN_ID,
            "capabilities": {"hooks": hooks}}, "runtime_capabilities": runtime})
    }

    #[test]
    fn muse_install_uses_native_cli_and_requires_approved_hooks() {
        let dir = std::env::temp_dir().join(format!("tty7-muse-install-{}", std::process::id()));
        let target = HookTarget {
            home: dir.clone(),
            exe: PathBuf::from("/tty7 bin/tty7-server"),
            config_dirs: Default::default(),
        };
        let path = target_path(AgentKind::Muse, &target);
        let fixture = installed_muse_fixture(&target);
        let mut calls = Vec::new();
        let outcome = muse_install_with(&target, &path, |args| {
            calls.push(args.to_vec());
            Ok(if args[0] == "inspect" {
                fixture.clone()
            } else {
                serde_json::json!({})
            })
        })
        .unwrap();
        assert_eq!(outcome, HookOutcome::Installed(Default::default()));
        let bundle = path
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            calls,
            vec![
                vec![
                    "install".to_owned(),
                    bundle,
                    "--scope".into(),
                    "user".into()
                ],
                vec!["approve".into(), "tty7-presence".into()],
                vec!["enable".into(), "tty7-presence".into()],
                vec!["inspect".into(), "tty7-presence".into()],
            ]
        );
        assert_eq!(
            muse_inspected_state(&target, &fixture),
            HooksState::Installed
        );
        let mut unapproved = fixture.clone();
        unapproved["runtime_capabilities"][0]["status"] = "needs_review".into();
        assert_eq!(
            muse_inspected_state(&target, &unapproved),
            HooksState::Outdated
        );
        assert!(
            muse_install_with(&target, &path, |args| {
                if args[0] == "approve" {
                    anyhow::bail!("approval failed");
                }
                Ok(serde_json::json!({}))
            })
            .is_err(),
            "a failed approval is not reported as installed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn muse_manifest_and_events_preserve_session_ids() {
        let target = HookTarget::at_home(PathBuf::from("/home/me"));
        let manifest = muse_plugin_manifest(&target);
        let hooks = manifest["capabilities"]["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 8);
        let interrupt = hooks
            .iter()
            .find(|hook| hook["event"] == "Interrupt")
            .unwrap();
        assert_eq!(
            interrupt["async"], true,
            "Muse admits only asynchronous cancellation hooks"
        );
        let permission = hooks
            .iter()
            .find(|hook| hook["event"] == "PermissionRequest")
            .unwrap();
        assert_eq!(permission["command"][3], "permission-request");
        let event = round_trip(
            "muse",
            "session-start",
            r#"{"session_id":"muse-session-42","cwd":"/workspace"}"#,
        );
        assert_eq!(
            event.agent.map(|value| AgentKind::try_from(value).unwrap()),
            Some(CLIAgent::Muse)
        );
        assert_eq!(event.session_id.as_deref(), Some("muse-session-42"));
    }

    #[test]
    fn empryo_hooks_merge_with_existing_lifecycle_hooks() {
        let dir = std::env::temp_dir().join(format!("tty7-empryo-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = HookTarget::at_home(dir.clone());
        let path = target_path(AgentKind::Empryo, &target);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"hooks":{"SessionStart":[]}}"#).unwrap();
        assert_eq!(
            hooks_state(&target, AgentKind::Empryo),
            HooksState::NotInstalled
        );
        install_hooks(&target, AgentKind::Empryo).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, AgentKind::Empryo),
            HooksState::Installed
        );
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root["hooks"]["SessionStart"].as_array().unwrap().len() >= 1);
        assert!(
            root["hooks"]["SessionEnd"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with("agent-hook empryo session-end")
        );
        install_hooks(&target, AgentKind::Empryo).expect("reinstall succeeds");
        assert_eq!(
            hooks_state(&target, AgentKind::Empryo),
            HooksState::Installed
        );
        assert_eq!(
            uninstall_hooks(&target, AgentKind::Empryo).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert_eq!(
            uninstall_hooks(&target, AgentKind::Empryo).unwrap(),
            HookOutcome::NoHooks(Default::default())
        );
        assert!(path.exists(), "uninstall preserves the shared config file");
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root, serde_json::json!({"hooks": {}}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_jcode_report_reads_its_session_from_the_environment() {
        let env = |k: &str| {
            (k == "JCODE_HOOK_PAYLOAD").then(|| {
                r#"{"event":"session_start","session_id":"j-7","cwd":"/work"}"#.to_string()
            })
        };
        let input = hook_payload("jcode", String::new(), env);
        let event = round_trip("jcode", "session-start", &input);
        assert_eq!(
            event.agent.map(|value| AgentKind::try_from(value).unwrap()),
            Some(CLIAgent::Jcode)
        );
        assert_eq!(event.session_id.as_deref(), Some("j-7"));
        assert_eq!(event.cwd.as_deref(), Some("/work"));
        // Only jcode is read from there, and stdin still wins when it has
        // something to say.
        assert_eq!(hook_payload("claude", String::new(), env), "");
        assert_eq!(hook_payload("jcode", "{}".into(), env), "{}");
    }

    #[test]
    fn jcode_hooks_use_native_config_lifecycle_keys() {
        let dir = std::env::temp_dir().join(format!("tty7-jcode-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = HookTarget::at_home(dir.clone());
        let path = target_path(AgentKind::Jcode, &target);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[hooks]\nturn_start = \"user-hook\"\n").unwrap();
        install_hooks(&target, AgentKind::Jcode).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, AgentKind::Jcode),
            HooksState::Installed
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let doc: toml_edit::DocumentMut = text.parse().unwrap();
        let commands = jcode_commands(&doc["hooks"]["turn_start"]).unwrap();
        assert_eq!(
            commands,
            vec![
                "user-hook".to_owned(),
                target.hook_command(AgentKind::Jcode, "prompt-submit")
            ]
        );
        install_hooks(&target, AgentKind::Jcode).expect("reinstall succeeds");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            text,
            "reinstall adds no duplicates"
        );
        assert!(text.contains("agent-hook jcode prompt-submit"));
        assert_eq!(
            uninstall_hooks(&target, AgentKind::Jcode).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("user-hook")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_owns_a_named_hook_set_beside_the_users() {
        let dir = std::env::temp_dir().join(format!("tty7-agy-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = HookTarget::at_home(dir.clone());
        let path = target_path(AgentKind::Antigravity, &target);
        assert_eq!(path, dir.join(".gemini/config/hooks.json"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let theirs = serde_json::json!({
            "my-linter-hook": {
                "PostToolUse": [{ "matcher": "run_command", "hooks": [{ "command": "./lint.sh" }] }]
            }
        });
        std::fs::write(&path, theirs.to_string()).unwrap();

        assert_eq!(
            hooks_state(&target, AgentKind::Antigravity),
            HooksState::NotInstalled
        );
        install_hooks(&target, AgentKind::Antigravity).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, AgentKind::Antigravity),
            HooksState::Installed
        );
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            root["my-linter-hook"], theirs["my-linter-hook"],
            "the user's set survives"
        );
        let set = &root[ANTIGRAVITY_HOOK_SET];
        assert!(
            set["PreInvocation"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with("agent-hook antigravity prompt-submit")
        );
        assert_eq!(set["PostToolUse"][0]["matcher"], "*");
        assert!(
            set["Stop"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with("agent-hook antigravity stop")
        );
        assert!(
            set.get("PreToolUse").is_none(),
            "a status hook must not gate tools"
        );

        root_set_to(&path, serde_json::json!({ "Stop": [] }), &root);
        assert_eq!(
            hooks_state(&target, AgentKind::Antigravity),
            HooksState::Outdated
        );
        install_hooks(&target, AgentKind::Antigravity).expect("reinstall succeeds");
        assert_eq!(
            hooks_state(&target, AgentKind::Antigravity),
            HooksState::Installed
        );

        assert_eq!(
            uninstall_hooks(&target, AgentKind::Antigravity).expect("uninstall succeeds"),
            HookOutcome::Removed(Default::default())
        );
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            root, theirs,
            "uninstall leaves exactly what was there before"
        );
        assert_eq!(
            uninstall_hooks(&target, AgentKind::Antigravity).expect("second uninstall"),
            HookOutcome::NoHooks(Default::default())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn root_set_to(path: &Path, set: serde_json::Value, root: &serde_json::Value) {
        let mut root = root.clone();
        root[ANTIGRAVITY_HOOK_SET] = set;
        std::fs::write(path, root.to_string()).unwrap();
    }

    #[test]
    fn antigravity_payloads_map_onto_turns() {
        let first = r#"{"conversationId":"c-1","invocationNum":0,"workspacePaths":["/repo"]}"#;
        let later = r#"{"conversationId":"c-1","invocationNum":2,"workspacePaths":["/repo"]}"#;
        assert_eq!(
            effective_event("antigravity", "prompt-submit", first),
            Some("prompt-submit")
        );
        assert_eq!(
            effective_event("antigravity", "prompt-submit", later),
            Some("tool-complete")
        );
        assert_eq!(
            effective_event(
                "antigravity",
                "stop",
                r#"{"conversationId":"c-1","fullyIdle":true}"#
            ),
            Some("stop")
        );
        assert_eq!(
            effective_event(
                "antigravity",
                "stop",
                r#"{"conversationId":"c-1","fullyIdle":false}"#
            ),
            None
        );
        let ev = round_trip("antigravity", "prompt-submit", first);
        assert_eq!(ev.session_id.as_deref(), Some("c-1"));
        assert_eq!(ev.cwd.as_deref(), Some("/repo"));
        assert_eq!(
            ev.agent.map(|value| AgentKind::try_from(value).unwrap()),
            Some(crate::agent::AgentKind::Antigravity)
        );
    }

    #[test]
    fn installation_round_trips_through_the_host() {
        let dir = std::env::temp_dir().join(format!("tty7-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = HookTarget::at_home(dir.clone());

        for agent in [AgentKind::Claude, AgentKind::Grok, AgentKind::OhMyPi] {
            assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
            install_hooks(&target, agent).expect("install succeeds");
            assert_eq!(hooks_state(&target, agent), HooksState::Installed);
            let path = target_path(agent, &target);
            let content = std::fs::read_to_string(&path).unwrap();
            if agent == AgentKind::OhMyPi {
                let exe = content
                    .lines()
                    .find_map(|line| line.strip_prefix("const EXE = "))
                    .unwrap()
                    .trim_end_matches(';');
                assert_eq!(
                    serde_json::from_str::<String>(exe).unwrap(),
                    target.exe.to_string_lossy()
                );
                assert!(content.contains(r#"const args = ["agent-hook", "omp", event];"#));
                assert!(content.contains(r#"emit((turn = "stop"), ctx)"#));
            } else {
                let root: serde_json::Value = serde_json::from_str(&content).unwrap();
                assert!(
                    root["hooks"]["Stop"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| {
                            marker_command(entry, &marker(agent))
                                == Some(target.hook_command(agent, "stop").as_str())
                        })
                );
            }
            uninstall_hooks(&target, agent).expect("uninstall succeeds");
            assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owned_file_contents_carry_marker_and_exe() {
        let target = HookTarget::local().expect("home resolves in tests");
        let exe_raw = target.exe.display().to_string();
        let exe_json = serde_json::to_string(&exe_raw).unwrap();
        let exe = exe_json.trim_matches('"').to_string();
        let hook_exe_raw = target.hook_command_exe().unwrap_or_else(|| exe_raw.clone());
        let hook_exe_json = serde_json::to_string(&hook_exe_raw).unwrap();
        let hook_exe = hook_exe_json.trim_matches('"');

        let copilot = copilot_hooks_json(&target).expect("copilot content builds");
        let parsed: serde_json::Value = serde_json::from_str(&copilot).expect("valid JSON");
        for event in [
            "sessionStart",
            "userPromptSubmitted",
            "agentStop",
            "sessionEnd",
            "notification",
        ] {
            assert!(
                parsed["hooks"][event][0]["bash"]
                    .as_str()
                    .is_some_and(|c| c.contains("agent-hook copilot")),
                "copilot {event} carries the emitter"
            );
        }
        assert!(copilot.contains(hook_exe));

        let opencode = opencode_plugin_js(&target).expect("opencode content builds");
        assert!(opencode.contains("agent-hook opencode"));
        assert!(opencode.contains(&format!("const EXE = {exe_json}")));
        assert!(opencode.contains(r#"process.env["TTY7"]"#));
        for (needle, message) in [
            (
                r#"export default { id: "tty7", server, setup }"#,
                "opencode default-exports one definition both plugin loaders accept (#999)",
            ),
            (
                "export const Tty7Presence = server",
                "opencode keeps the named factory for 1.x loaders that call every export",
            ),
            (
                r#"spawn(EXE, ["agent-hook", "opencode", event]"#,
                "opencode spawns the emitter without a shell, which Windows lacks",
            ),
            (
                "event.properties ?? {}",
                "opencode 1.x reads event fields from properties",
            ),
            (
                "ctx.event.subscribe(",
                "opencode 2.x reads events from the subscribe stream",
            ),
            (
                "event.data ?? {}",
                "opencode 2.x reads event fields from data",
            ),
            (
                r#"process.argv.includes("--service")"#,
                "opencode 2.x stays inert in the machine-wide background service",
            ),
            (
                r#"session_id: sessionId"#,
                "opencode forwards the session id to the emitter",
            ),
            (
                r#""session.status.busy": "prompt-submit""#,
                "opencode maps busy status to prompt-submit",
            ),
            (
                r#""session.status.idle": "stop""#,
                "opencode maps idle status to stop",
            ),
            (
                r#""session.idle": "stop""#,
                "opencode still maps the session.idle event to stop",
            ),
            (
                r#""permission.asked": "permission-request""#,
                "opencode 2.x reports its permission.asked event as a permission request",
            ),
            (
                r#""permission.ask": async"#,
                "opencode 1.x keeps the permission.ask hook",
            ),
            (
                "info.parentID",
                "opencode 1.x tells a subagent's child session apart from the pane's own",
            ),
            (
                "fields.parentID",
                "opencode 2.x tells a subagent's child session apart from the pane's own",
            ),
            (
                "children.has(fields.sessionID)",
                "opencode lets a child session's events pass without touching the pane",
            ),
        ] {
            assert!(opencode.contains(needle), "{message}");
        }
        assert!(
            !opencode.contains("sh -c"),
            "opencode no longer routes the emitter through sh"
        );

        for (agent, slug, package) in [
            (AgentKind::Pi, "pi", "@earendil-works/pi-coding-agent"),
            (AgentKind::OhMyPi, "omp", "@oh-my-pi/pi-coding-agent"),
            (
                AgentKind::PrimeAgent,
                "prime-agent",
                "@earendil-works/pi-coding-agent",
            ),
        ] {
            let bridge =
                pi_extension_ts(&target, agent).unwrap_or_else(|| panic!("{slug} content builds"));
            assert!(bridge.contains(&format!("agent-hook {slug}")));
            assert!(bridge.contains(&format!(r#"["agent-hook", "{slug}", event]"#)));
            assert!(bridge.contains(&format!(r#"from "{package}""#)));
            assert!(bridge.contains(&exe));
            assert!(bridge.contains(r#"process.env["TTY7"]"#));
            assert!(bridge.contains("getSessionId"));
            assert!(bridge.contains("session_id"));
            assert!(bridge.contains(r#"stdio: ["pipe", "ignore", "ignore"]"#));
            for event in [
                "session_start",
                "agent_start",
                "agent_end",
                "session_shutdown",
                "ui_prompt_start",
                "ui_prompt_end",
                "agent_settled",
                "tool_approval_requested",
                "tool_approval_resolved",
                "auto_retry_start",
            ] {
                assert!(
                    bridge.contains(&format!(r#"pi.on("{event}""#)),
                    "{slug} bridge subscribes to {event}"
                );
            }
            assert!(
                bridge.contains(r#"pi.on("ui_prompt_end", (_event, ctx) => emit(turn, ctx))"#),
                "{slug} restores the pre-prompt status rather than forcing working"
            );
        }
        assert!(
            pi_extension_ts(&target, AgentKind::Claude).is_none(),
            "only the two Pi-shaped agents get this bridge"
        );

        let grok = grok_hooks_json(&target).expect("grok content builds");
        let parsed: serde_json::Value = serde_json::from_str(&grok).expect("valid JSON");
        for (event, sentinel, matcher) in GROK_HOOK_EVENTS {
            let group = &parsed["hooks"][*event][0];
            let cmd = group["hooks"][0]["command"]
                .as_str()
                .unwrap_or_else(|| panic!("grok {event} carries a command"));
            assert!(
                cmd.ends_with(&format!("agent-hook grok {sentinel}")),
                "grok {event} runs the emitter with {sentinel}, got {cmd}"
            );
            assert_eq!(
                group.get("matcher").and_then(|m| m.as_str()),
                *matcher,
                "grok {event} matcher"
            );
        }
        assert!(grok.contains(hook_exe));
    }

    #[test]
    fn owned_file_round_trip_and_ownership_guard() {
        let dir = std::env::temp_dir().join(format!("tty7-owned-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tty7.json");
        let marker = "agent-hook copilot";
        let t = HookTarget::local().expect("home resolves in tests");
        let content = copilot_hooks_json(&t).unwrap();

        assert_eq!(
            owned_file_state(&t, &path, &content, marker),
            HooksState::NotInstalled
        );
        owned_file_install(&t, &path, &content, marker).expect("fresh install succeeds");
        assert_eq!(
            owned_file_state(&t, &path, &content, marker),
            HooksState::Installed
        );

        std::fs::write(&path, content.replace(marker, "agent-hook copilot --old")).unwrap();
        assert_eq!(
            owned_file_state(&t, &path, &content, marker),
            HooksState::Outdated
        );
        owned_file_install(&t, &path, &content, marker).expect("reinstall over our own file");
        assert_eq!(
            owned_file_state(&t, &path, &content, marker),
            HooksState::Installed
        );

        std::fs::write(&path, "// my own hooks, hands off").unwrap();
        assert!(owned_file_install(&t, &path, &content, marker).is_err());
        assert!(owned_file_uninstall(&t, &path, marker).is_err());

        std::fs::write(&path, &content).unwrap();
        owned_file_uninstall(&t, &path, marker).expect("uninstall succeeds");
        assert!(!path.exists());
        owned_file_uninstall(&t, &path, marker).expect("uninstall is idempotent");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qoder_config_dir_controls_local_hook_lifecycle() {
        const CASE_ENV: &str = "TTY7_TEST_QODER_CONFIG_CASE";
        const ROOT_ENV: &str = "TTY7_TEST_QODER_CONFIG_ROOT";
        let Ok(case) = std::env::var(CASE_ENV) else {
            // Each case gets its own environment, without changing the one
            // shared by the other tests or touching the user's settings.
            for case in ["override", "empty", "unset"] {
                let sandbox = tempfile::tempdir().unwrap();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "agent_hooks::tests::qoder_config_dir_controls_local_hook_lifecycle",
                        "--nocapture",
                    ])
                    .env(CASE_ENV, case)
                    .env(ROOT_ENV, sandbox.path());
                match case {
                    "override" => {
                        child.env("QODER_CONFIG_DIR", sandbox.path().join("custom config"))
                    }
                    "empty" => child.env("QODER_CONFIG_DIR", ""),
                    _ => child.env_remove("QODER_CONFIG_DIR"),
                };
                let output = tty7_common::proc::output_within(
                    tty7_common::proc::hide_console(&mut child),
                    std::time::Duration::from_secs(30),
                )
                .expect("run the isolated Qoder hook test");
                assert!(
                    output.status.success(),
                    "{case}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };

        let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        let target = HookTarget {
            home: root.join("home"),
            ..HookTarget::local().expect("local hook target")
        };
        let default_settings = target.home.join(".qoder").join("settings.json");
        let custom_settings = root.join("custom config").join("settings.json");
        let (settings, untouched) = if case == "override" {
            (&custom_settings, &default_settings)
        } else {
            (&default_settings, &custom_settings)
        };
        let user_config = serde_json::json!({
            "model": "qoder-test",
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "echo user-hook" }] }]
            }
        });
        for path in [settings, untouched] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, user_config.to_string()).unwrap();
        }

        let agent = AgentKind::QoderCli;
        assert_eq!(target_path(agent, &target), *settings);

        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        assert_eq!(
            install_hooks(&target, agent).unwrap(),
            HookOutcome::Installed(Default::default())
        );
        assert_eq!(hooks_state(&target, agent), HooksState::Installed);
        assert!(
            std::fs::read_to_string(settings)
                .unwrap()
                .contains("agent-hook qodercli")
        );
        assert_eq!(
            uninstall_hooks(&target, agent).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        for path in [settings, untouched] {
            let actual: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(actual, user_config, "{}", path.display());
        }
    }

    #[test]
    fn qoder_cn_config_dir_controls_local_hook_lifecycle() {
        const CASE_ENV: &str = "TTY7_TEST_QODER_CN_CONFIG_CASE";
        const ROOT_ENV: &str = "TTY7_TEST_QODER_CN_CONFIG_ROOT";
        let Ok(case) = std::env::var(CASE_ENV) else {
            for case in ["override", "empty", "unset"] {
                let sandbox = tempfile::tempdir().unwrap();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "agent_hooks::tests::qoder_cn_config_dir_controls_local_hook_lifecycle",
                        "--nocapture",
                    ])
                    .env(CASE_ENV, case)
                    .env(ROOT_ENV, sandbox.path());
                match case {
                    "override" => {
                        child.env("QODERCN_CONFIG_DIR", sandbox.path().join("custom config"))
                    }
                    "empty" => child.env("QODERCN_CONFIG_DIR", ""),
                    _ => child.env_remove("QODERCN_CONFIG_DIR"),
                };
                let output = tty7_common::proc::output_within(
                    tty7_common::proc::hide_console(&mut child),
                    std::time::Duration::from_secs(30),
                )
                .expect("run the isolated Qoder CN hook test");
                assert!(
                    output.status.success(),
                    "{case}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };

        let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        let target = HookTarget {
            home: root.join("home"),
            ..HookTarget::local().expect("local hook target")
        };
        let default_settings = target.home.join(".qoder-cn").join("settings.json");
        let custom_settings = root.join("custom config").join("settings.json");
        let (settings, untouched) = if case == "override" {
            (&custom_settings, &default_settings)
        } else {
            (&default_settings, &custom_settings)
        };
        let user_config = serde_json::json!({
            "model": "qoder-cn-test",
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "echo user-hook" }] }]
            }
        });
        for path in [settings, untouched] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, user_config.to_string()).unwrap();
        }

        let agent = AgentKind::QoderCliCn;
        assert_eq!(target_path(agent, &target), *settings);

        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        assert_eq!(
            install_hooks(&target, agent).unwrap(),
            HookOutcome::Installed(Default::default())
        );
        assert_eq!(hooks_state(&target, agent), HooksState::Installed);
        assert!(
            std::fs::read_to_string(settings)
                .unwrap()
                .contains("agent-hook qoderclicn")
        );
        assert_eq!(
            uninstall_hooks(&target, agent).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        for path in [settings, untouched] {
            let actual: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(actual, user_config, "{}", path.display());
        }
    }

    #[test]
    fn codebuddy_config_dir_controls_local_hook_lifecycle() {
        const CASE_ENV: &str = "TTY7_TEST_CODEBUDDY_CONFIG_CASE";
        const ROOT_ENV: &str = "TTY7_TEST_CODEBUDDY_CONFIG_ROOT";
        let Ok(case) = std::env::var(CASE_ENV) else {
            // Each case gets its own environment, without changing the one
            // shared by the other tests or touching the user's settings.
            for case in ["override", "blank", "unset"] {
                let sandbox = tempfile::tempdir().unwrap();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "agent_hooks::tests::codebuddy_config_dir_controls_local_hook_lifecycle",
                        "--nocapture",
                    ])
                    .env(CASE_ENV, case)
                    .env(ROOT_ENV, sandbox.path());
                match case {
                    "override" => {
                        child.env("CODEBUDDY_CONFIG_DIR", sandbox.path().join("custom config"))
                    }
                    // CodeBuddy trims the value, so whitespace is as unset as empty.
                    "blank" => child.env("CODEBUDDY_CONFIG_DIR", "  "),
                    _ => child.env_remove("CODEBUDDY_CONFIG_DIR"),
                };
                let output = tty7_common::proc::output_within(
                    tty7_common::proc::hide_console(&mut child),
                    std::time::Duration::from_secs(30),
                )
                .expect("run the isolated CodeBuddy hook test");
                assert!(
                    output.status.success(),
                    "{case}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };

        let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        let target = HookTarget {
            home: root.join("home"),
            ..HookTarget::local().expect("local hook target")
        };
        let default_settings = target.home.join(".codebuddy").join("settings.json");
        let custom_settings = root.join("custom config").join("settings.json");
        let (settings, untouched) = if case == "override" {
            (&custom_settings, &default_settings)
        } else {
            (&default_settings, &custom_settings)
        };
        let user_config = serde_json::json!({
            "model": "codebuddy-test",
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "echo user-hook" }] }]
            }
        });
        for path in [settings, untouched] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, user_config.to_string()).unwrap();
        }

        let agent = AgentKind::CodeBuddy;
        assert_eq!(target_path(agent, &target), *settings);

        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        assert_eq!(
            install_hooks(&target, agent).unwrap(),
            HookOutcome::Installed(Default::default())
        );
        assert_eq!(hooks_state(&target, agent), HooksState::Installed);
        assert!(
            std::fs::read_to_string(settings)
                .unwrap()
                .contains("agent-hook codebuddy")
        );
        assert_eq!(
            uninstall_hooks(&target, agent).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        for path in [settings, untouched] {
            let actual: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(actual, user_config, "{}", path.display());
        }
    }

    /// Crush's hook map is one list under `hooks.PreToolUse` like Claude's, but
    /// each entry carries `command` and `matcher` directly instead of wrapping
    /// them in a nested `hooks` array. The merge has to write the flat shape and
    /// still leave a user's own hooks and the rest of `crush.json` alone.
    #[test]
    fn crush_installs_a_flat_hook_and_preserves_user_entries() {
        let base = std::env::temp_dir().join(format!("tty7-crush-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::at_home(base.clone());
        let config = target_path(AgentKind::Crush, &target);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let user_config = serde_json::json!({
            "model": "crush-test",
            "hooks": {
                "PreToolUse": [
                    { "matcher": "^bash$", "command": "echo user-hook", "timeout": 5 }
                ]
            }
        });
        std::fs::write(&config, serde_json::to_string_pretty(&user_config).unwrap()).unwrap();

        assert_eq!(
            hooks_state(&target, AgentKind::Crush),
            HooksState::NotInstalled
        );
        install_hooks(&target, AgentKind::Crush).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, AgentKind::Crush),
            HooksState::Installed
        );
        install_hooks(&target, AgentKind::Crush).expect("re-install succeeds");

        let merged: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(merged["model"], "crush-test");
        let entries = merged["hooks"]["PreToolUse"].as_array().unwrap();
        let ours: Vec<&serde_json::Value> = entries
            .iter()
            .filter(|e| {
                e.get("command")
                    .and_then(|c| c.as_str())
                    .is_some_and(|c| c.contains("agent-hook crush"))
            })
            .collect();
        assert_eq!(ours.len(), 1, "exactly one tty7 entry after two installs");
        assert_eq!(
            ours[0]["command"].as_str(),
            Some(
                target
                    .hook_command(AgentKind::Crush, "tool-complete")
                    .as_str()
            ),
            "the entry is flat and names the tool-complete emitter"
        );
        assert!(
            ours[0].get("hooks").is_none(),
            "Crush does not nest a hooks array inside the entry"
        );
        assert!(
            entries.iter().any(|e| e
                .get("command")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.contains("user-hook"))),
            "the user's own PreToolUse hook survives"
        );

        assert_eq!(
            uninstall_hooks(&target, AgentKind::Crush).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert_eq!(
            hooks_state(&target, AgentKind::Crush),
            HooksState::NotInstalled
        );
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after, user_config,
            "uninstall restores the user's file exactly"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn crush_global_config_controls_local_hook_lifecycle() {
        const CASE_ENV: &str = "TTY7_TEST_CRUSH_CONFIG_CASE";
        const ROOT_ENV: &str = "TTY7_TEST_CRUSH_CONFIG_ROOT";
        let Ok(case) = std::env::var(CASE_ENV) else {
            // Each case gets its own environment, without changing the one
            // shared by the other tests or touching the user's settings.
            for case in ["override", "empty", "unset"] {
                let sandbox = tempfile::tempdir().unwrap();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "agent_hooks::tests::crush_global_config_controls_local_hook_lifecycle",
                        "--nocapture",
                    ])
                    .env(CASE_ENV, case)
                    .env(ROOT_ENV, sandbox.path())
                    // `crush_settings_path` falls back to `$XDG_CONFIG_HOME`
                    // before the sandbox home, and CI exports it. Neutralise it
                    // so the default lands under the home this test owns.
                    .env_remove("XDG_CONFIG_HOME");
                match case {
                    "override" => {
                        child.env("CRUSH_GLOBAL_CONFIG", sandbox.path().join("custom config"))
                    }
                    "empty" => child.env("CRUSH_GLOBAL_CONFIG", ""),
                    _ => child.env_remove("CRUSH_GLOBAL_CONFIG"),
                };
                let output = tty7_common::proc::output_within(
                    tty7_common::proc::hide_console(&mut child),
                    std::time::Duration::from_secs(30),
                )
                .expect("run the isolated Crush hook test");
                assert!(
                    output.status.success(),
                    "{case}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };

        let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        let target = HookTarget {
            home: root.join("home"),
            ..HookTarget::local().expect("local hook target")
        };
        let default_config = target.home.join(".config").join("crush").join("crush.json");
        let custom_config = root.join("custom config").join("crush.json");
        let (config, untouched) = if case == "override" {
            (&custom_config, &default_config)
        } else {
            (&default_config, &custom_config)
        };
        let user_config = serde_json::json!({
            "model": "crush-test",
            "hooks": {
                "PreToolUse": [
                    { "command": "echo user-hook" }
                ]
            }
        });
        for path in [config, untouched] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, serde_json::to_string(&user_config).unwrap()).unwrap();
        }

        let agent = AgentKind::Crush;
        assert_eq!(target_path(agent, &target), *config);

        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        assert_eq!(
            install_hooks(&target, agent).unwrap(),
            HookOutcome::Installed(Default::default())
        );
        assert_eq!(hooks_state(&target, agent), HooksState::Installed);
        assert!(
            std::fs::read_to_string(config)
                .unwrap()
                .contains("agent-hook crush")
        );
        assert_eq!(
            uninstall_hooks(&target, agent).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        for path in [config, untouched] {
            let actual: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(actual, user_config, "{}", path.display());
        }
    }

    #[test]
    fn install_is_idempotent_and_preserves_user_hooks() {
        let dir = std::env::temp_dir().join(format!("tty7-hooks-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        std::fs::write(
            &settings,
            serde_json::json!({
                "model": "opus",
                "hooks": {
                    "Stop": [{ "hooks": [{ "type": "command", "command": "afplay ding.aiff" }] }]
                }
            })
            .to_string(),
        )
        .unwrap();
        let mut t = HookTarget::at_home(dir.join("home"));
        t.config_dirs.insert("CLAUDE_CONFIG_DIR", dir.clone());

        assert_eq!(hooks_state(&t, AgentKind::Claude), HooksState::NotInstalled);
        install_hooks(&t, AgentKind::Claude).expect("install succeeds");
        assert_eq!(hooks_state(&t, AgentKind::Claude), HooksState::Installed);

        install_hooks(&t, AgentKind::Claude).expect("re-install succeeds");
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(root["model"], "opus");
        let stop = root["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(
            stop.iter()
                .filter(|m| marker_command(m, "agent-hook claude").is_some())
                .count(),
            1,
            "exactly one tty7 entry after two installs"
        );
        assert!(
            stop.iter()
                .any(|m| m.to_string().contains("afplay ding.aiff")),
            "the user's own Stop hook survives"
        );
        for (event, _) in CLAUDE_HOOK_EVENTS {
            assert!(
                root["hooks"][*event]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| marker_command(m, "agent-hook claude").is_some()),
                "{event} carries the tty7 hook"
            );
        }

        let healthy = std::fs::read_to_string(&settings).unwrap();
        std::fs::write(
            &settings,
            healthy.replace("agent-hook claude stop", "agent-hook claude stop --stale"),
        )
        .unwrap();
        assert_eq!(hooks_state(&t, AgentKind::Claude), HooksState::Outdated);
        install_hooks(&t, AgentKind::Claude).expect("reinstall over an outdated entry succeeds");
        assert_eq!(hooks_state(&t, AgentKind::Claude), HooksState::Installed);

        uninstall_hooks(&t, AgentKind::Claude).expect("uninstall succeeds");
        assert_eq!(hooks_state(&t, AgentKind::Claude), HooksState::NotInstalled);
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(root["model"], "opus");
        let stop = root["hooks"]["Stop"].as_array().unwrap();
        assert!(
            stop.iter()
                .any(|m| m.to_string().contains("afplay ding.aiff")),
            "the user's own Stop hook survives uninstall"
        );
        assert!(
            root["hooks"].get("SessionStart").is_none(),
            "an event list that held only the tty7 hook is dropped"
        );
        uninstall_hooks(&t, AgentKind::Claude).expect("uninstall is idempotent");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Codex moved to `CODEX_HOME` reads its hooks from there, and a
    /// `hooks.json` under `~/.codex` is one it never looks at.
    #[test]
    fn codex_hooks_live_in_codex_home_when_it_is_set() {
        let dir = std::env::temp_dir().join(format!("tty7-codex-home-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut t = HookTarget::at_home(dir.join("home"));
        t.config_dirs.insert("CODEX_HOME", dir.clone());
        assert_eq!(target_path(AgentKind::Codex, &t), dir.join("hooks.json"));
        assert_eq!(hooks_state(&t, AgentKind::Codex), HooksState::NotInstalled);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Gemini CLI moved to `GEMINI_CLI_HOME` keeps its `.gemini` directory
    /// there, and `~/.gemini/settings.json` is a file it never reads.
    #[test]
    fn gemini_hooks_live_under_gemini_cli_home_when_it_is_set() {
        let dir =
            std::env::temp_dir().join(format!("tty7-gemini-home-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut t = HookTarget::at_home(dir.join("home"));
        t.config_dirs.insert("GEMINI_CLI_HOME", dir.clone());
        assert_eq!(
            target_path(AgentKind::Gemini, &t),
            dir.join(".gemini").join("settings.json")
        );
        assert_eq!(hooks_state(&t, AgentKind::Gemini), HooksState::NotInstalled);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Kimi's hooks share `config.toml` with the user's providers and models,
    /// so the merge must leave everything that is not ours — including
    /// comments and formatting — byte-for-byte alone.
    #[test]
    fn kimi_install_preserves_the_user_s_config_toml() {
        let dir = std::env::temp_dir().join(format!("tty7-kimi-hooks-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        let user_half = concat!(
            "# my providers\n",
            "default_model = \"kimi-k2\"\n",
            "\n",
            "[[hooks]]\n",
            "event = \"Stop\"\n",
            "command = \"afplay ding.aiff\"\n",
        );
        std::fs::write(&config, user_half).unwrap();
        let mut t = HookTarget::at_home(dir.join("home"));
        t.config_dirs.insert("KIMI_CODE_HOME", dir.clone());
        assert_eq!(target_path(AgentKind::Kimi, &t), config);

        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::NotInstalled);
        install_hooks(&t, AgentKind::Kimi).expect("install succeeds");
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Installed);
        install_hooks(&t, AgentKind::Kimi).expect("re-install succeeds");

        let written = std::fs::read_to_string(&config).unwrap();
        assert!(
            written.starts_with(user_half),
            "the user's half of config.toml — comment included — survives untouched"
        );
        let doc: toml_edit::DocumentMut = written.parse().expect("still valid TOML");
        let hooks = doc["hooks"].as_array_of_tables().unwrap();
        assert_eq!(
            hooks
                .iter()
                .filter(|e| toml_command_is_marked(e, "agent-hook kimi"))
                .count(),
            KIMI_HOOK_EVENTS.len(),
            "exactly one tty7 entry per event after two installs"
        );
        for (event, _) in KIMI_HOOK_EVENTS {
            assert!(
                hooks.iter().any(|e| {
                    toml_command_is_marked(e, "agent-hook kimi")
                        && e.get("event").and_then(|v| v.as_str()) == Some(*event)
                }),
                "{event} carries the tty7 hook"
            );
        }

        let healthy = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            healthy.replace("agent-hook kimi stop", "agent-hook kimi stop --stale"),
        )
        .unwrap();
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Outdated);
        install_hooks(&t, AgentKind::Kimi).expect("reinstall over an outdated entry succeeds");
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Installed);

        uninstall_hooks(&t, AgentKind::Kimi).expect("uninstall succeeds");
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::NotInstalled);
        let after = std::fs::read_to_string(&config).unwrap();
        assert!(
            after.contains("afplay ding.aiff"),
            "the user's own Stop hook survives uninstall"
        );
        assert!(!after.contains("agent-hook kimi"));
        uninstall_hooks(&t, AgentKind::Kimi).expect("uninstall is idempotent");

        std::fs::write(&config, "not = valid = toml").unwrap();
        assert!(
            install_hooks(&t, AgentKind::Kimi).is_err(),
            "a config.toml that does not parse is left alone"
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "not = valid = toml",
            "and is not rewritten on the way out"
        );
        assert!(
            uninstall_hooks(&t, AgentKind::Kimi).is_err(),
            "uninstall refuses the same file"
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "not = valid = toml"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `config.toml` that parses but spells `hooks` as something other than
    /// an array of tables is a file we do not understand. Every one of these
    /// must come back as a refusal with the file untouched — the one thing
    /// that must never happen to the file holding the user's API keys is a
    /// silent rewrite.
    #[test]
    fn kimi_refuses_a_hooks_key_of_the_wrong_toml_type() {
        let base = std::env::temp_dir().join(format!("tty7-kimi-shapes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        for (name, text) in [
            ("a_string", "hooks = \"nope\"\n"),
            ("a_table", "[hooks]\nfoo = 1\n"),
            (
                "an_inline_array",
                "hooks = [{ event = \"Stop\", command = \"afplay a.aiff\" }]\n",
            ),
        ] {
            let home = base.join(name);
            let t = HookTarget::at_home(home.clone());
            let config = target_path(AgentKind::Kimi, &t);
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(&config, text).unwrap();

            assert_eq!(
                hooks_state(&t, AgentKind::Kimi),
                HooksState::NotInstalled,
                "{name}: nothing of ours is in there"
            );
            assert!(
                install_hooks(&t, AgentKind::Kimi).is_err(),
                "{name}: install refuses"
            );
            assert_eq!(
                uninstall_hooks(&t, AgentKind::Kimi).unwrap(),
                HookOutcome::NoHooks(Default::default()),
                "{name}: uninstall finds nothing of ours"
            );
            assert_eq!(
                std::fs::read_to_string(&config).unwrap(),
                text,
                "{name}: the file is byte-for-byte what it was"
            );
        }

        // `hooks = []` is the one shape that carries no configuration at all,
        // so it is promoted instead of refused.
        let home = base.join("an_empty_array");
        let t = HookTarget::at_home(home.clone());
        let config = target_path(AgentKind::Kimi, &t);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "model = \"k2\"\nhooks = []\n").unwrap();
        install_hooks(&t, AgentKind::Kimi).expect("an empty inline array is promoted, not refused");
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Installed);
        let written = std::fs::read_to_string(&config).unwrap();
        assert!(written.starts_with("model = \"k2\"\n"), "{written}");
        assert!(!written.contains("hooks = []"), "{written}");
        assert_eq!(
            uninstall_hooks(&t, AgentKind::Kimi).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert!(
            !std::fs::read_to_string(&config).unwrap().contains("hooks"),
            "the key goes when the last entry in it does"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The rest of the TOML merge contract: a file that does not exist yet, a
    /// second install that changes nothing, entries a hand-edit has mangled,
    /// and an uninstall that has to thread its removals between the user's own
    /// entries and the tables that follow them.
    #[test]
    fn kimi_toml_merge_holds_up_across_the_awkward_shapes() {
        let base = std::env::temp_dir().join(format!("tty7-kimi-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let marker = "agent-hook kimi";

        // Nothing there at all: install creates the directory and the file.
        let t = HookTarget::at_home(base.join("fresh"));
        let config = target_path(AgentKind::Kimi, &t);
        assert!(!config.exists());
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::NotInstalled);
        assert_eq!(
            uninstall_hooks(&t, AgentKind::Kimi).unwrap(),
            HookOutcome::NoConfig(Default::default()),
            "there is no file to take anything out of"
        );
        install_hooks(&t, AgentKind::Kimi).expect("install writes a fresh config.toml");
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Installed);
        let once = std::fs::read_to_string(&config).unwrap();
        install_hooks(&t, AgentKind::Kimi).expect("re-install succeeds");
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            once,
            "a second install is byte-for-byte the first — no churn, no growth"
        );

        // A hand-edit that drops `event` leaves an entry that is ours and is
        // broken. That is Outdated, not NotInstalled: `refresh_hooks` only
        // ever revisits Outdated, so anything else hides the damage.
        let mangled = once.replacen("event = \"SessionStart\"\n", "", 1);
        assert_ne!(mangled, once);
        std::fs::write(&config, &mangled).unwrap();
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Outdated);
        install_hooks(&t, AgentKind::Kimi).expect("install repairs it");
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Installed);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), once);

        // One marked entry too many is Outdated too, and install prunes it.
        // This one has no `event` at all, so counting only the entries that
        // still name one would find the full roster and call it Installed
        // while a broken ninth entry sat there.
        let mut extra = std::fs::read_to_string(&config).unwrap();
        extra.push_str("\n[[hooks]]\ncommand = \"tty7 agent-hook kimi stop\"\n");
        std::fs::write(&config, &extra).unwrap();
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Outdated);
        install_hooks(&t, AgentKind::Kimi).expect("install prunes the stray");
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Installed);
        let doc: toml_edit::DocumentMut =
            std::fs::read_to_string(&config).unwrap().parse().unwrap();
        assert_eq!(
            doc["hooks"]
                .as_array_of_tables()
                .unwrap()
                .iter()
                .filter(|e| toml_command_is_marked(e, marker))
                .count(),
            KIMI_HOOK_EVENTS.len()
        );

        // The user's own entry comes first and another table follows ours:
        // uninstall has to take out the middle and leave both ends alone.
        let t = HookTarget::at_home(base.join("sandwich"));
        let config = target_path(AgentKind::Kimi, &t);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let user_half = concat!(
            "# mine\n",
            "[[hooks]]\n",
            "event = \"Stop\"\n",
            "command = \"afplay a.aiff\"  # ding\n",
            "\n",
            "[providers.moonshot]\n",
            "api_key = \"secret\"\n",
        );
        std::fs::write(&config, user_half).unwrap();
        install_hooks(&t, AgentKind::Kimi).expect("install");
        assert_eq!(hooks_state(&t, AgentKind::Kimi), HooksState::Installed);
        let merged = std::fs::read_to_string(&config).unwrap();
        assert!(
            merged.starts_with(
                "# mine\n[[hooks]]\nevent = \"Stop\"\ncommand = \"afplay a.aiff\"  # ding\n"
            ),
            "the user's entry and its trailing comment come through verbatim:\n{merged}"
        );
        assert!(merged.contains("[providers.moonshot]\napi_key = \"secret\"\n"));
        assert_eq!(
            uninstall_hooks(&t, AgentKind::Kimi).unwrap(),
            HookOutcome::Removed(Default::default())
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            user_half,
            "uninstall puts the file back exactly as the user left it"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Kimi's `Stop` does not fire when the user interrupts a turn or when one
    /// dies on an error, so the pane would sit on "working" forever without
    /// the two events that do.
    #[test]
    fn kimi_reports_every_way_a_turn_ends() {
        for event in ["Stop", "Interrupt", "StopFailure"] {
            assert_eq!(
                KIMI_HOOK_EVENTS
                    .iter()
                    .find(|(hook_event, _)| *hook_event == event)
                    .map(|(_, tty7_event)| *tty7_event),
                Some("stop"),
                "{event} has to end the turn like Stop does"
            );
        }
        assert!(
            !KIMI_HOOK_EVENTS
                .iter()
                .any(|(hook_event, _)| *hook_event == "Notification"),
            "Notification fires for background-task chatter and would strand the pane on waiting"
        );
    }
}
