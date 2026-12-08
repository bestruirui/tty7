pub mod google {
    pub mod rpc {
        include!(concat!(env!("OUT_DIR"), "/google.rpc.rs"));
        include!(concat!(env!("OUT_DIR"), "/google.rpc.serde.rs"));
    }
}

pub mod tty7 {
    pub mod v1 {
        tonic::include_proto!("tty7.v1");
        include!(concat!(env!("OUT_DIR"), "/tty7.v1.serde.rs"));
    }
}

pub use tty7::v1;

pub const API_VERSION: u32 = 1;

impl v1::PaneLayout {
    pub fn pane_ids(&self) -> Vec<&str> {
        match self.node.as_ref().unwrap() {
            v1::pane_layout::Node::PaneId(id) => vec![id],
            v1::pane_layout::Node::Split(split) => {
                let mut ids = split.a.as_ref().unwrap().pane_ids();
                ids.extend(split.b.as_ref().unwrap().pane_ids());
                ids
            }
        }
    }
}

impl v1::AgentKind {
    pub const ALL: [v1::AgentKind; 23] = [
        v1::AgentKind::Claude,
        v1::AgentKind::Codex,
        v1::AgentKind::TraeCode,
        v1::AgentKind::Aider,
        v1::AgentKind::Amp,
        v1::AgentKind::OpenCode,
        v1::AgentKind::Copilot,
        v1::AgentKind::Cursor,
        v1::AgentKind::Goose,
        v1::AgentKind::Droid,
        v1::AgentKind::Pi,
        v1::AgentKind::Auggie,
        v1::AgentKind::Hermes,
        v1::AgentKind::Vibe,
        v1::AgentKind::Antigravity,
        v1::AgentKind::Grok,
        v1::AgentKind::Qwen,
        v1::AgentKind::OhMyPi,
        v1::AgentKind::Kimi,
        v1::AgentKind::QoderCli,
        v1::AgentKind::QoderCliCn,
        v1::AgentKind::Crush,
        v1::AgentKind::CodeBuddy,
    ];

    pub fn aliases(self) -> &'static [&'static str] {
        match self {
            v1::AgentKind::Claude => &["claude", "claude-code"],
            v1::AgentKind::Codex => &["codex", "codex-cli"],
            v1::AgentKind::TraeCode => &["traecli", "traex"],
            v1::AgentKind::Aider => &["aider", "aider-chat"],
            v1::AgentKind::Amp => &["amp"],
            v1::AgentKind::OpenCode => &["opencode"],
            v1::AgentKind::Copilot => &["copilot"],
            v1::AgentKind::Cursor => &["cursor-agent"],
            v1::AgentKind::Goose => &["goose"],
            v1::AgentKind::Droid => &["droid"],
            v1::AgentKind::Pi => &["pi"],
            v1::AgentKind::Auggie => &["auggie"],
            v1::AgentKind::Hermes => &["hermes"],
            v1::AgentKind::Vibe => &["vibe", "vibe-acp"],
            // Bare `antigravity` names the IDE launcher and Python's easter egg.
            v1::AgentKind::Antigravity => &["agy", "antigravity-cli"],
            v1::AgentKind::Grok => &["grok"],
            v1::AgentKind::Qwen => &["qwen", "qwen-code"],
            // Oh My Pi is a fork of Pi, but it ships one binary of its own and
            // never installs a `pi`, so the two names stay disjoint.
            v1::AgentKind::OhMyPi => &["omp"],
            // Both the standalone Kimi Code CLI and the legacy open-source
            // kimi-cli install a `kimi` — same vendor, same brand, so one
            // detection covers them. Only the standalone one has hooks.
            v1::AgentKind::Kimi => &["kimi", "kimi-code"],
            // The npm package installs two binaries and `qoder` is the one the
            // documentation tells people to run: it dispatches to the CLI for a
            // bare invocation, a flag, or a prompt, and only hands off to the
            // IDE for `ide`/`chat`/`serve-web`/`tunnel` or a path that exists.
            // Detecting only `qodercli` would miss every session started the
            // documented way, since the dispatcher is what the pty sees. An IDE
            // launch is the cost: it wears the CLI's avatar for as long as the
            // launcher takes to exit.
            v1::AgentKind::QoderCli => &["qoder", "qodercli"],
            // The mainland-China build of Qoder: the same vendor as the global
            // one, a separate install that keeps its state in `~/.qoder-cn`.
            // It ships the same dispatcher-plus-CLI pair under `-cn` names, so
            // `qoder-cn` is detected too. A bare `qoder` still belongs to the
            // global build.
            v1::AgentKind::QoderCliCn => &["qodercn", "qoderclicn", "qoder-cn"],
            // Charm's terminal agent. One binary, and the name on `PATH` is
            // the one it starts as.
            v1::AgentKind::Crush => &["crush"],
            // Tencent's terminal agent. The npm package installs `codebuddy`,
            // `codebuddy-code` and the short `cbc`, all pointing at one script.
            // `cbc` also names the COIN-OR solver; a solver run wearing the
            // avatar until it exits is the cost of catching the short name.
            v1::AgentKind::CodeBuddy => &["codebuddy", "codebuddy-code", "cbc"],
            v1::AgentKind::Unspecified => unreachable!("agent kind is required"),
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            v1::AgentKind::Claude => "claude",
            v1::AgentKind::Codex => "codex",
            v1::AgentKind::TraeCode => "traecli",
            v1::AgentKind::Aider => "aider",
            v1::AgentKind::Amp => "amp",
            v1::AgentKind::OpenCode => "opencode",
            v1::AgentKind::Copilot => "copilot",
            v1::AgentKind::Cursor => "cursor",
            v1::AgentKind::Goose => "goose",
            v1::AgentKind::Droid => "droid",
            v1::AgentKind::Pi => "pi",
            v1::AgentKind::Auggie => "auggie",
            v1::AgentKind::Hermes => "hermes",
            v1::AgentKind::Vibe => "vibe",
            v1::AgentKind::Antigravity => "antigravity",
            v1::AgentKind::Grok => "grok",
            v1::AgentKind::Qwen => "qwen",
            v1::AgentKind::OhMyPi => "omp",
            v1::AgentKind::Kimi => "kimi",
            v1::AgentKind::QoderCli => "qodercli",
            v1::AgentKind::Crush => "crush",
            v1::AgentKind::CodeBuddy => "codebuddy",
            v1::AgentKind::QoderCliCn => "qoderclicn",
            v1::AgentKind::Unspecified => unreachable!("agent kind is required"),
        }
    }

    pub fn from_slug(name: &str) -> Option<v1::AgentKind> {
        let name = name.trim().to_ascii_lowercase();
        v1::AgentKind::ALL.into_iter().find(|a| a.slug() == name)
    }

    pub fn display_name(self) -> &'static str {
        match self {
            v1::AgentKind::Claude => "Claude Code",
            v1::AgentKind::Codex => "Codex",
            v1::AgentKind::TraeCode => "TraeCode",
            v1::AgentKind::Aider => "Aider",
            v1::AgentKind::Amp => "Amp",
            v1::AgentKind::OpenCode => "OpenCode",
            v1::AgentKind::Copilot => "Copilot",
            v1::AgentKind::Cursor => "Cursor",
            v1::AgentKind::Goose => "Goose",
            v1::AgentKind::Droid => "Droid",
            v1::AgentKind::Pi => "Pi",
            v1::AgentKind::Auggie => "Auggie",
            v1::AgentKind::Hermes => "Hermes",
            v1::AgentKind::Vibe => "Vibe",
            v1::AgentKind::Antigravity => "Antigravity",
            v1::AgentKind::Grok => "Grok",
            v1::AgentKind::Qwen => "Qwen Code",
            v1::AgentKind::OhMyPi => "Oh My Pi",
            v1::AgentKind::Kimi => "Kimi Code",
            v1::AgentKind::QoderCli => "Qoder CLI",
            v1::AgentKind::Crush => "Crush",
            v1::AgentKind::CodeBuddy => "CodeBuddy",
            v1::AgentKind::QoderCliCn => "Qoder CN CLI",
            v1::AgentKind::Unspecified => unreachable!("agent kind is required"),
        }
    }

    pub fn binary(self) -> &'static str {
        self.aliases()[0]
    }

    pub fn launch_command(self, overrides: &std::collections::HashMap<String, String>) -> String {
        overrides
            .iter()
            .find(|(slug, _)| v1::AgentKind::from_slug(slug) == Some(self))
            .map(|(_, line)| line.trim())
            .filter(|line| !line.is_empty())
            .map_or_else(|| self.binary().to_string(), str::to_string)
    }
}
