pub use tty7_client::v1::{AgentKind as CLIAgent, AgentState as AgentSessionState, AgentStatus};

pub trait AgentDisplay: Sized + Copy {
    const ALL: [CLIAgent; 28];
    fn slug(self) -> &'static str;
    fn from_slug(name: &str) -> Option<CLIAgent>;
    fn display_name(self) -> &'static str;
    fn accent_rgb(self) -> u32;
    fn icon_rgb(self) -> u32;
    fn icon_path(self) -> &'static str;
    fn launch_command(self, overrides: &std::collections::HashMap<String, String>) -> String;
}

impl AgentDisplay for CLIAgent {
    const ALL: [CLIAgent; 28] = [
        CLIAgent::Claude,
        CLIAgent::Codex,
        CLIAgent::TraeCode,
        CLIAgent::Gemini,
        CLIAgent::Aider,
        CLIAgent::Amp,
        CLIAgent::OpenCode,
        CLIAgent::Copilot,
        CLIAgent::Cursor,
        CLIAgent::Goose,
        CLIAgent::Droid,
        CLIAgent::Pi,
        CLIAgent::Auggie,
        CLIAgent::Hermes,
        CLIAgent::Vibe,
        CLIAgent::Antigravity,
        CLIAgent::Grok,
        CLIAgent::Qwen,
        CLIAgent::OhMyPi,
        CLIAgent::Kimi,
        CLIAgent::QoderCli,
        CLIAgent::QoderCliCn,
        CLIAgent::Crush,
        CLIAgent::CodeBuddy,
        CLIAgent::Empryo,
        CLIAgent::PrimeAgent,
        CLIAgent::Muse,
        CLIAgent::Jcode,
    ];
    fn slug(self) -> &'static str {
        match self {
            CLIAgent::Unspecified => unreachable!("agent kind was validated by server"),
            CLIAgent::Claude => "claude",
            CLIAgent::Codex => "codex",
            CLIAgent::TraeCode => "traecli",
            CLIAgent::Gemini => "gemini",
            CLIAgent::Aider => "aider",
            CLIAgent::Amp => "amp",
            CLIAgent::OpenCode => "opencode",
            CLIAgent::Copilot => "copilot",
            CLIAgent::Cursor => "cursor",
            CLIAgent::Goose => "goose",
            CLIAgent::Droid => "droid",
            CLIAgent::Pi => "pi",
            CLIAgent::Auggie => "auggie",
            CLIAgent::Hermes => "hermes",
            CLIAgent::Vibe => "vibe",
            CLIAgent::Antigravity => "antigravity",
            CLIAgent::Grok => "grok",
            CLIAgent::Qwen => "qwen",
            CLIAgent::OhMyPi => "omp",
            CLIAgent::Kimi => "kimi",
            CLIAgent::QoderCli => "qodercli",
            CLIAgent::Crush => "crush",
            CLIAgent::CodeBuddy => "codebuddy",
            CLIAgent::Empryo => "empryo",
            CLIAgent::Muse => "muse",
            CLIAgent::Jcode => "jcode",
            CLIAgent::PrimeAgent => "prime-agent",
            CLIAgent::QoderCliCn => "qoderclicn",
        }
    }

    fn from_slug(name: &str) -> Option<CLIAgent> {
        let name = name.trim().to_ascii_lowercase();
        CLIAgent::ALL.into_iter().find(|a| a.slug() == name)
    }

    fn display_name(self) -> &'static str {
        match self {
            CLIAgent::Unspecified => unreachable!("agent kind was validated by server"),
            CLIAgent::Claude => "Claude Code",
            CLIAgent::Codex => "Codex",
            CLIAgent::TraeCode => "TraeCode",
            CLIAgent::Gemini => "Gemini",
            CLIAgent::Aider => "Aider",
            CLIAgent::Amp => "Amp",
            CLIAgent::OpenCode => "OpenCode",
            CLIAgent::Copilot => "Copilot",
            CLIAgent::Cursor => "Cursor",
            CLIAgent::Goose => "Goose",
            CLIAgent::Droid => "Droid",
            CLIAgent::Pi => "Pi",
            CLIAgent::Auggie => "Auggie",
            CLIAgent::Hermes => "Hermes",
            CLIAgent::Vibe => "Vibe",
            CLIAgent::Antigravity => "Antigravity",
            CLIAgent::Grok => "Grok",
            CLIAgent::Qwen => "Qwen Code",
            CLIAgent::OhMyPi => "Oh My Pi",
            CLIAgent::Kimi => "Kimi Code",
            CLIAgent::QoderCli => "Qoder CLI",
            CLIAgent::Crush => "Crush",
            CLIAgent::CodeBuddy => "CodeBuddy",
            CLIAgent::Empryo => "Empryo",
            CLIAgent::Muse => "Muse Code",
            CLIAgent::Jcode => "jcode",
            CLIAgent::PrimeAgent => "Prime Agent",
            CLIAgent::QoderCliCn => "Qoder CN CLI",
        }
    }

    fn accent_rgb(self) -> u32 {
        match self {
            CLIAgent::Unspecified => unreachable!("agent kind was validated by server"),
            CLIAgent::Claude => 0xD97757,
            CLIAgent::Codex => 0x000000,
            // The brand mark carries its own green foreground on a black
            // field, so the surrounding tab avatar needs to stay black too.
            CLIAgent::TraeCode => 0x000000,
            CLIAgent::Gemini => 0x4285F4,
            CLIAgent::Aider => 0x14B014,
            CLIAgent::Amp => 0xF34E3F,
            CLIAgent::OpenCode => 0x6E56CF,
            CLIAgent::Copilot => 0x8957E5,
            CLIAgent::Cursor => 0x9AA0A6,
            CLIAgent::Goose => 0x3ECC5F,
            CLIAgent::Droid => 0xEF6F2E,
            CLIAgent::Pi => 0x0EA5E9,
            CLIAgent::Auggie => 0x16A34A,
            CLIAgent::Hermes => 0x8B5CF6,
            CLIAgent::Vibe => 0xFA520F,
            CLIAgent::Antigravity => 0x3186FF,
            CLIAgent::Grok => 0x000000,
            CLIAgent::Qwen => 0x6D44E8,
            CLIAgent::OhMyPi => 0xF97316,
            // The blue of the flame in Kimi's brand mark; the glyph itself is
            // black, which Codex and Grok already have covered.
            CLIAgent::Kimi => 0x027AFF,
            CLIAgent::QoderCli => 0xFFFFFF,
            // qoder-cn ships the same mark on the same black field.
            CLIAgent::QoderCliCn => 0xFFFFFF,
            // The blue-violet field Charm ships the Crush heart on.
            CLIAgent::Crush => 0x6B50FF,
            CLIAgent::Empryo => 0xE8663D,
            CLIAgent::Muse => 0x0866FF,
            CLIAgent::Jcode => 0x111111,
            CLIAgent::PrimeAgent => 0x111111,
            // The near-black field CodeBuddy's own app icon sits on.
            CLIAgent::CodeBuddy => 0x1F1F1F,
        }
    }

    fn icon_rgb(self) -> u32 {
        match self {
            CLIAgent::Unspecified => unreachable!("agent kind was validated by server"),
            CLIAgent::TraeCode => 0x32F08C,
            CLIAgent::QoderCli | CLIAgent::QoderCliCn => 0x000000,
            _ => 0xFFFFFF,
        }
    }

    fn icon_path(self) -> &'static str {
        match self {
            CLIAgent::Unspecified => unreachable!("agent kind was validated by server"),
            CLIAgent::Claude => "icons/agents/claude.svg",
            CLIAgent::Codex => "icons/agents/codex.svg",
            CLIAgent::TraeCode => "icons/agents/traecli.svg",
            CLIAgent::Gemini => "icons/agents/gemini.svg",
            CLIAgent::Amp => "icons/agents/amp.svg",
            CLIAgent::OpenCode => "icons/agents/opencode.svg",
            CLIAgent::Copilot => "icons/agents/copilot.svg",
            CLIAgent::Cursor => "icons/agents/cursor.svg",
            CLIAgent::Goose => "icons/agents/goose.svg",
            CLIAgent::Droid => "icons/agents/droid.svg",
            CLIAgent::Grok => "icons/agents/grok.svg",
            CLIAgent::Pi => "icons/agents/pi.svg",
            CLIAgent::OhMyPi => "icons/agents/omp.svg",
            CLIAgent::Qwen => "icons/agents/qwen.svg",
            CLIAgent::Kimi => "icons/agents/kimi.svg",
            CLIAgent::QoderCli => "icons/agents/qodercli.svg",
            CLIAgent::QoderCliCn => "icons/agents/qoderclicn.svg",
            CLIAgent::Crush => "icons/agents/crush.svg",
            CLIAgent::CodeBuddy => "icons/agents/codebuddy.svg",
            CLIAgent::Aider
            | CLIAgent::Auggie
            | CLIAgent::Hermes
            | CLIAgent::Vibe
            | CLIAgent::Antigravity
            | CLIAgent::Empryo
            | CLIAgent::PrimeAgent
            | CLIAgent::Muse
            | CLIAgent::Jcode => "icons/bot.svg",
        }
    }
    fn launch_command(self, overrides: &std::collections::HashMap<String, String>) -> String {
        overrides
            .get(self.slug())
            .cloned()
            .unwrap_or_else(|| match self {
                Self::Cursor => "cursor-agent".into(),
                Self::Antigravity => "agy".into(),
                Self::QoderCli => "qoder".into(),
                Self::QoderCliCn => "qodercn".into(),
                _ => self.slug().to_owned(),
            })
    }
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
