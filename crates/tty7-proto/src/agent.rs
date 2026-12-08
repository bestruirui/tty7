use std::collections::HashMap;

use crate::v1::AgentKind;

impl AgentKind {
    pub const ALL: [Self; 23] = [
        Self::Claude,
        Self::Codex,
        Self::TraeCode,
        Self::Aider,
        Self::Amp,
        Self::OpenCode,
        Self::Copilot,
        Self::Cursor,
        Self::Goose,
        Self::Droid,
        Self::Pi,
        Self::Auggie,
        Self::Hermes,
        Self::Vibe,
        Self::Antigravity,
        Self::Grok,
        Self::Qwen,
        Self::OhMyPi,
        Self::Kimi,
        Self::QoderCli,
        Self::QoderCliCn,
        Self::Crush,
        Self::CodeBuddy,
    ];

    pub fn aliases(self) -> &'static [&'static str] {
        let (_, _, aliases) = self.metadata();
        aliases
    }

    pub fn slug(self) -> &'static str {
        let (slug, _, _) = self.metadata();
        slug
    }

    pub fn from_slug(name: &str) -> Option<Self> {
        let name = name.trim();
        Self::ALL
            .into_iter()
            .find(|agent| agent.slug().eq_ignore_ascii_case(name))
    }

    pub fn display_name(self) -> &'static str {
        let (_, display_name, _) = self.metadata();
        display_name
    }

    pub fn binary(self) -> &'static str {
        self.aliases()[0]
    }

    pub fn launch_command(self, overrides: &HashMap<String, String>) -> String {
        overrides
            .iter()
            .find(|(slug, _)| slug.trim().eq_ignore_ascii_case(self.slug()))
            .map(|(_, line)| line.trim())
            .filter(|line| !line.is_empty())
            .map_or_else(|| self.binary().to_string(), str::to_string)
    }

    fn metadata(self) -> (&'static str, &'static str, &'static [&'static str]) {
        match self {
            Self::Claude => ("claude", "Claude Code", &["claude", "claude-code"]),
            Self::Codex => ("codex", "Codex", &["codex", "codex-cli"]),
            Self::TraeCode => ("traecli", "TraeCode", &["traecli", "traex"]),
            Self::Aider => ("aider", "Aider", &["aider", "aider-chat"]),
            Self::Amp => ("amp", "Amp", &["amp"]),
            Self::OpenCode => ("opencode", "OpenCode", &["opencode"]),
            Self::Copilot => ("copilot", "Copilot", &["copilot"]),
            Self::Cursor => ("cursor", "Cursor", &["cursor-agent"]),
            Self::Goose => ("goose", "Goose", &["goose"]),
            Self::Droid => ("droid", "Droid", &["droid"]),
            Self::Pi => ("pi", "Pi", &["pi"]),
            Self::Auggie => ("auggie", "Auggie", &["auggie"]),
            Self::Hermes => ("hermes", "Hermes", &["hermes"]),
            Self::Vibe => ("vibe", "Vibe", &["vibe", "vibe-acp"]),
            // Bare `antigravity` names the IDE launcher and Python's easter egg.
            Self::Antigravity => ("antigravity", "Antigravity", &["agy", "antigravity-cli"]),
            Self::Grok => ("grok", "Grok", &["grok"]),
            Self::Qwen => ("qwen", "Qwen Code", &["qwen", "qwen-code"]),
            // Oh My Pi is a fork of Pi, but it ships one binary of its own and
            // never installs a `pi`, so the two names stay disjoint.
            Self::OhMyPi => ("omp", "Oh My Pi", &["omp"]),
            // Both the standalone Kimi Code CLI and the legacy open-source
            // kimi-cli install a `kimi` — same vendor, same brand, so one
            // detection covers them. Only the standalone one has hooks.
            Self::Kimi => ("kimi", "Kimi Code", &["kimi", "kimi-code"]),
            // The npm package installs two binaries and `qoder` is the one the
            // documentation tells people to run: it dispatches to the CLI for a
            // bare invocation, a flag, or a prompt, and only hands off to the
            // IDE for `ide`/`chat`/`serve-web`/`tunnel` or a path that exists.
            // Detecting only `qodercli` would miss every session started the
            // documented way, since the dispatcher is what the pty sees. An IDE
            // launch is the cost: it wears the CLI's avatar for as long as the
            // launcher takes to exit.
            Self::QoderCli => ("qodercli", "Qoder CLI", &["qoder", "qodercli"]),
            // The mainland-China build of Qoder: the same vendor as the global
            // one, a separate install that keeps its state in `~/.qoder-cn`.
            // It ships the same dispatcher-plus-CLI pair under `-cn` names, so
            // `qoder-cn` is detected too. A bare `qoder` still belongs to the
            // global build.
            Self::QoderCliCn => (
                "qoderclicn",
                "Qoder CN CLI",
                &["qodercn", "qoderclicn", "qoder-cn"],
            ),
            // Charm's terminal agent. One binary, and the name on `PATH` is
            // the one it starts as.
            Self::Crush => ("crush", "Crush", &["crush"]),
            // Tencent's terminal agent. The npm package installs `codebuddy`,
            // `codebuddy-code` and the short `cbc`, all pointing at one script.
            // `cbc` also names the COIN-OR solver; a solver run wearing the
            // avatar until it exits is the cost of catching the short name.
            Self::CodeBuddy => (
                "codebuddy",
                "CodeBuddy",
                &["codebuddy", "codebuddy-code", "cbc"],
            ),
            Self::Unspecified => unreachable!("agent kind is required"),
        }
    }
}
