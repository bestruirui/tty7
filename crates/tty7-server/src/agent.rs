use serde::Deserialize;
use std::collections::HashMap;
pub use tty7_proto::v1::{
    AgentEventKind, AgentKind, AgentSettings, AgentState as AgentSessionState, AgentStatus,
    ReportAgentEventRequest,
};

pub trait AgentExt: Sized + Copy + PartialEq {
    const ALL: [AgentKind; 28];
    fn aliases(self) -> &'static [&'static str];
    fn slug(self) -> &'static str;
    fn from_slug(name: &str) -> Option<AgentKind>;
    fn display_name(self) -> &'static str;
    fn resume_command(self, session_id: &str, launch_argv: Option<&[String]>) -> Option<String>;
    fn opts_out_of_sessions(self, argv: &[String]) -> bool;
    fn start_command(self, session_id: &str, launch_argv: Option<&[String]>) -> Option<String>;
    fn restore_command(
        self,
        session_id: &str,
        launch_argv: Option<&[String]>,
        shell_program: Option<&str>,
    ) -> Option<String>;
    fn session_command_flags(
        self,
        session_id: &str,
        launch_argv: Option<&[String]>,
    ) -> Option<String>;
    fn replay_flags(self, argv: &[String]) -> Option<Vec<String>>;
    fn session_free_tail(self, argv: &[String]) -> Option<Vec<&str>>;
    fn match_token(token: &str) -> Option<AgentKind>;
    fn binary(self) -> &'static str;
    fn launch_command(self, overrides: &HashMap<String, String>) -> String;
    fn detect_from_argv(argv: &[String]) -> Option<AgentKind>;
    fn detect_from_argv_with(
        argv: &[String],
        custom: &HashMap<String, String>,
    ) -> Option<AgentKind>;
    fn detect_from_command_with(
        command: &str,
        custom: &HashMap<String, String>,
    ) -> Option<AgentKind>;
}

impl AgentExt for AgentKind {
    const ALL: [AgentKind; 28] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::TraeCode,
        AgentKind::Gemini,
        AgentKind::Aider,
        AgentKind::Amp,
        AgentKind::OpenCode,
        AgentKind::Copilot,
        AgentKind::Cursor,
        AgentKind::Goose,
        AgentKind::Droid,
        AgentKind::Pi,
        AgentKind::Auggie,
        AgentKind::Hermes,
        AgentKind::Vibe,
        AgentKind::Antigravity,
        AgentKind::Grok,
        AgentKind::Qwen,
        AgentKind::OhMyPi,
        AgentKind::Kimi,
        AgentKind::QoderCli,
        AgentKind::QoderCliCn,
        AgentKind::Crush,
        AgentKind::CodeBuddy,
        AgentKind::Empryo,
        AgentKind::PrimeAgent,
        AgentKind::Muse,
        AgentKind::Jcode,
    ];

    fn aliases(self) -> &'static [&'static str] {
        match self {
            AgentKind::Claude => &["claude", "claude-code"],
            AgentKind::Codex => &["codex", "codex-cli"],
            AgentKind::TraeCode => &["traecli", "traex"],
            AgentKind::Gemini => &["gemini", "gemini-cli"],
            AgentKind::Aider => &["aider", "aider-chat"],
            AgentKind::Amp => &["amp"],
            AgentKind::OpenCode => &["opencode"],
            AgentKind::Copilot => &["copilot"],
            AgentKind::Cursor => &["cursor-agent"],
            AgentKind::Goose => &["goose"],
            AgentKind::Droid => &["droid"],
            AgentKind::Pi => &["pi"],
            AgentKind::Auggie => &["auggie"],
            AgentKind::Hermes => &["hermes"],
            AgentKind::Vibe => &["vibe", "vibe-acp"],
            // `agy` only. The `antigravity` binary the IDE installs is a
            // launcher shim in the shape of VS Code's `code`, not the terminal
            // agent — and the name also collides with `python3 -m antigravity`,
            // the standard way to trigger Python's own easter egg.
            AgentKind::Antigravity => &["agy"],
            AgentKind::Grok => &["grok"],
            AgentKind::Qwen => &["qwen", "qwen-code"],
            // Oh My Pi is a fork of Pi, but it ships one binary of its own and
            // never installs a `pi`, so the two names stay disjoint.
            AgentKind::OhMyPi => &["omp"],
            // Both the standalone Kimi Code CLI and the legacy open-source
            // kimi-cli install a `kimi` — same vendor, same brand, so one
            // detection covers them. Only the standalone one has hooks.
            AgentKind::Kimi => &["kimi", "kimi-code"],
            // The npm package installs two binaries and `qoder` is the one the
            // documentation tells people to run: it dispatches to the CLI for a
            // bare invocation, a flag, or a prompt, and only hands off to the
            // IDE for `ide`/`chat`/`serve-web`/`tunnel` or a path that exists.
            // Detecting only `qodercli` would miss every session started the
            // documented way, since the dispatcher is what the pty sees. An IDE
            // launch is the cost: it wears the CLI's avatar for as long as the
            // launcher takes to exit.
            AgentKind::QoderCli => &["qoder", "qodercli"],
            // The mainland-China build of Qoder: the same vendor as the global
            // one, a separate install that keeps its state in `~/.qoder-cn`.
            // It ships the same dispatcher-plus-CLI pair under `-cn` names, so
            // `qoder-cn` is detected too. A bare `qoder` still belongs to the
            // global build.
            AgentKind::QoderCliCn => &["qodercn", "qoderclicn", "qoder-cn"],
            // Charm's terminal agent. One binary, and the name on `PATH` is
            // the one it starts as.
            AgentKind::Crush => &["crush"],
            // Tencent's terminal agent. The npm package installs `codebuddy`,
            // `codebuddy-code` and the short `cbc`, all pointing at one script.
            // `cbc` also names the COIN-OR solver; a solver run wearing the
            // avatar until it exits is the cost of catching the short name.
            AgentKind::CodeBuddy => &["codebuddy", "codebuddy-code", "cbc"],
            AgentKind::Empryo => &["empryo"],
            AgentKind::Muse => &["muse"],
            AgentKind::Jcode => &["jcode"],
            AgentKind::PrimeAgent => &["prime-agent"],
            AgentKind::Unspecified => unreachable!("agent kind is required"),
        }
    }

    fn slug(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::TraeCode => "traecli",
            AgentKind::Gemini => "gemini",
            AgentKind::Aider => "aider",
            AgentKind::Amp => "amp",
            AgentKind::OpenCode => "opencode",
            AgentKind::Copilot => "copilot",
            AgentKind::Cursor => "cursor",
            AgentKind::Goose => "goose",
            AgentKind::Droid => "droid",
            AgentKind::Pi => "pi",
            AgentKind::Auggie => "auggie",
            AgentKind::Hermes => "hermes",
            AgentKind::Vibe => "vibe",
            AgentKind::Antigravity => "antigravity",
            AgentKind::Grok => "grok",
            AgentKind::Qwen => "qwen",
            AgentKind::OhMyPi => "omp",
            AgentKind::Kimi => "kimi",
            AgentKind::QoderCli => "qodercli",
            AgentKind::Crush => "crush",
            AgentKind::CodeBuddy => "codebuddy",
            AgentKind::Empryo => "empryo",
            AgentKind::Muse => "muse",
            AgentKind::Jcode => "jcode",
            AgentKind::PrimeAgent => "prime-agent",
            AgentKind::QoderCliCn => "qoderclicn",
            AgentKind::Unspecified => unreachable!("agent kind is required"),
        }
    }

    fn from_slug(name: &str) -> Option<AgentKind> {
        let name = name.trim().to_ascii_lowercase();
        AgentKind::ALL.into_iter().find(|a| a.slug() == name)
    }

    fn display_name(self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude Code",
            AgentKind::Codex => "Codex",
            AgentKind::TraeCode => "TraeCode",
            AgentKind::Gemini => "Gemini",
            AgentKind::Aider => "Aider",
            AgentKind::Amp => "Amp",
            AgentKind::OpenCode => "OpenCode",
            AgentKind::Copilot => "Copilot",
            AgentKind::Cursor => "Cursor",
            AgentKind::Goose => "Goose",
            AgentKind::Droid => "Droid",
            AgentKind::Pi => "Pi",
            AgentKind::Auggie => "Auggie",
            AgentKind::Hermes => "Hermes",
            AgentKind::Vibe => "Vibe",
            AgentKind::Antigravity => "Antigravity",
            AgentKind::Grok => "Grok",
            AgentKind::Qwen => "Qwen Code",
            AgentKind::OhMyPi => "Oh My Pi",
            AgentKind::Kimi => "Kimi Code",
            AgentKind::QoderCli => "Qoder CLI",
            AgentKind::Crush => "Crush",
            AgentKind::CodeBuddy => "CodeBuddy",
            AgentKind::Empryo => "Empryo",
            AgentKind::Muse => "Muse Code",
            AgentKind::Jcode => "jcode",
            AgentKind::PrimeAgent => "Prime Agent",
            AgentKind::QoderCliCn => "Qoder CN CLI",
            AgentKind::Unspecified => unreachable!("agent kind is required"),
        }
    }

    fn resume_command(self, session_id: &str, launch_argv: Option<&[String]>) -> Option<String> {
        if launch_argv.is_some_and(|argv| self.opts_out_of_sessions(argv)) {
            return None;
        }
        let flags = self.session_command_flags(session_id, launch_argv)?;
        match self {
            AgentKind::Claude => Some(format!("claude{flags} --resume {session_id}")),
            AgentKind::Codex => Some(format!("codex resume {session_id}{flags}")),
            AgentKind::TraeCode => Some(format!("traecli resume {session_id}{flags}")),
            AgentKind::Gemini => Some(format!("gemini{flags} --resume {session_id}")),
            AgentKind::OpenCode => Some(format!("opencode{flags} --session {session_id}")),
            AgentKind::Amp => Some(format!("amp threads continue {session_id}{flags}")),
            AgentKind::Auggie => Some(format!("auggie{flags} --resume {session_id}")),
            AgentKind::Hermes => Some(format!("hermes chat{flags} --resume {session_id}")),
            AgentKind::Qwen => Some(format!("qwen{flags} --resume {session_id}")),
            AgentKind::Goose => Some(format!(
                "goose session{flags} --resume --session-id {session_id}"
            )),
            AgentKind::Vibe => Some(format!("vibe{flags} --resume {session_id}")),
            AgentKind::Antigravity => Some(format!("agy{flags} --conversation {session_id}")),
            AgentKind::Cursor => Some(format!("cursor-agent{flags} --resume {session_id}")),
            AgentKind::Droid => Some(format!("droid{flags} --resume {session_id}")),
            AgentKind::Copilot => Some(format!("copilot{flags} --resume {session_id}")),
            AgentKind::Grok => Some(format!("grok{flags} --resume {session_id}")),
            AgentKind::QoderCli => Some(format!("qodercli{flags} --resume {session_id}")),
            AgentKind::QoderCliCn => Some(format!("qodercn{flags} --resume {session_id}")),
            AgentKind::Pi => Some(format!("pi{flags} --session {session_id}")),
            AgentKind::OhMyPi => Some(format!("omp{flags} --resume {session_id}")),
            AgentKind::Kimi => Some(format!("kimi{flags} --session {session_id}")),
            AgentKind::Crush => Some(format!("crush{flags} --session {session_id}")),
            AgentKind::CodeBuddy => Some(format!("codebuddy{flags} --resume {session_id}")),
            AgentKind::Empryo => Some(format!("empryo{flags} --session {session_id}")),
            // Root options may sit on either side of `resume`.
            AgentKind::Muse => Some(format!("muse{flags} resume {session_id}")),
            AgentKind::Jcode => Some(format!("jcode{flags} --resume {session_id}")),
            AgentKind::PrimeAgent => Some(format!("prime-agent{flags} --resume {session_id}")),
            _ => None,
        }
    }

    fn opts_out_of_sessions(self, argv: &[String]) -> bool {
        let ephemeral: &[&str] = match self {
            AgentKind::Pi | AgentKind::OhMyPi | AgentKind::PrimeAgent => &["--no-session"],
            // "Do not save conversation history" — nothing is persisted, so
            // there is no session left to resume from.
            AgentKind::Auggie => &["--dont-save-session"],
            // "If false, chat history is not saved and --continue/--resume
            // will not work" — the yargs negation of `--chat-recording`.
            AgentKind::Qwen => &["--no-chat-recording"],
            // Print mode still emits a session id in hooks when persistence
            // is disabled, but there is no saved conversation to reopen.
            AgentKind::QoderCli | AgentKind::CodeBuddy | AgentKind::QoderCliCn => {
                &["--no-session-persistence"]
            }
            _ => &[],
        };
        argv.iter().any(|t| ephemeral.contains(&t.as_str()))
    }

    fn start_command(self, session_id: &str, launch_argv: Option<&[String]>) -> Option<String> {
        if self != AgentKind::Claude || uuid::Uuid::parse_str(session_id).is_err() {
            return None;
        }
        let flags = self.session_command_flags(session_id, launch_argv)?;
        Some(format!("claude{flags} --session-id {session_id}"))
    }

    fn restore_command(
        self,
        session_id: &str,
        launch_argv: Option<&[String]>,
        shell_program: Option<&str>,
    ) -> Option<String> {
        let resume = self.resume_command(session_id, launch_argv)?;
        let fresh = shell_program
            .filter(|shell| tty7_common::shell_quote::runs_or_list(shell))
            .and_then(|_| self.start_command(session_id, launch_argv));
        Some(match fresh {
            Some(fresh) => format!("{resume} || {fresh}"),
            None => resume,
        })
    }

    fn session_command_flags(
        self,
        session_id: &str,
        launch_argv: Option<&[String]>,
    ) -> Option<String> {
        // A leading `-` would be read as a flag, not the id: `--resume
        // --dangerously-skip-permissions`. No agent writes such an id, but
        // the listing takes ids from file and directory names on disk.
        if session_id.is_empty()
            || session_id.starts_with('-')
            || !session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        {
            return None;
        }
        Some(
            launch_argv
                .and_then(|argv| self.replay_flags(argv))
                .map(|flags| {
                    flags.iter().fold(String::new(), |mut s, f| {
                        s.push(' ');
                        s.push_str(f);
                        s
                    })
                })
                .unwrap_or_default(),
        )
    }

    fn replay_flags(self, argv: &[String]) -> Option<Vec<String>> {
        let tail = self.session_free_tail(argv)?;
        let safe = |t: &str| {
            !t.is_empty()
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_=./,:@+~".contains(&b))
        };
        if !tail.iter().all(|t| safe(t)) {
            return None;
        }
        let mut prev_was_flag = false;
        for t in &tail {
            let is_flag = t.starts_with('-');
            if !is_flag && !prev_was_flag {
                return None;
            }
            prev_was_flag = is_flag;
        }
        Some(tail.into_iter().map(String::from).collect())
    }

    fn session_free_tail(self, argv: &[String]) -> Option<Vec<&str>> {
        let names_self = |token: &str| {
            token.split(['/', '\\']).any(|seg| {
                AgentKind::match_token(&base_stem(seg).to_ascii_lowercase()) == Some(self)
            })
        };
        let argv = &argv[argv.iter().take_while(|t| is_env_assignment(t)).count()..];
        let named = argv.iter().position(|t| names_self(t))?;
        let mut tail: Vec<&str> = argv[named + 1..].iter().map(String::as_str).collect();

        if matches!(
            self,
            AgentKind::Codex | AgentKind::TraeCode | AgentKind::Muse
        ) && matches!(tail.first(), Some(&"resume") | Some(&"fork"))
        {
            tail.remove(0);
            if tail.first().is_some_and(|t| !t.starts_with('-')) {
                tail.remove(0);
            }
        }

        // Agents that reach their session through subcommands leave `stale`
        // nothing to drop — `amp threads continue <id>` names the thread with a
        // positional argument, and `goose session --resume` hides the flags one
        // level down. Either way the prefix has to come off here, because the
        // "a bare token must follow a flag" check below would otherwise reject
        // the tail wholesale and take every launch flag down with it. The
        // replacement command spells the subcommand out again itself.
        let (groups, verbs): (&[&str], &[&str]) = match self {
            AgentKind::Amp => (
                &["threads", "t"],
                &["continue", "c", "fork", "f", "handoff", "h"],
            ),
            AgentKind::Auggie => (&["session"], &["resume", "continue"]),
            AgentKind::Goose => (&["session", "s"], &[]),
            AgentKind::Hermes => (&["chat"], &[]),
            _ => (&[], &[]),
        };
        if tail.first().is_some_and(|t| groups.contains(t)) {
            tail.remove(0);
            if tail.first().is_some_and(|t| verbs.contains(t)) {
                tail.remove(0);
                if tail.first().is_some_and(|t| !t.starts_with('-')) {
                    tail.remove(0);
                }
            }
        }

        let stale: &[&str] = match self {
            AgentKind::Claude => &[
                "--resume",
                "-r",
                "--continue",
                "-c",
                "--session-id",
                "--from-pr",
                "--fork-session",
            ],
            // `--session-id` and `--session-file` name a session too, and Gemini
            // rejects them outright alongside `--resume`.
            AgentKind::Gemini => &["--resume", "-r", "--session-id", "--session-file"],
            AgentKind::Cursor => &["--resume", "-r", "--continue"],
            AgentKind::Copilot | AgentKind::Auggie | AgentKind::Hermes => {
                &["--resume", "-r", "--continue", "-c"]
            }
            // `--session-id` names a *new* session and Qwen rejects it
            // alongside `--resume`, so it is as stale as the resume flags.
            AgentKind::Qwen => &[
                "--resume",
                "-r",
                "--continue",
                "-c",
                "--fork-session",
                "--session-id",
            ],
            AgentKind::Droid => &["--resume", "-r", "--fork", "--session-id", "-s"],
            // `--session-id`/`--id`, `-n`/`--name` and the legacy `--path` are
            // one mutually-exclusive clap group in Goose; any of them surviving
            // next to the `--session-id` this command appends is a parse error.
            AgentKind::Goose => &[
                "--resume",
                "-r",
                "--fork",
                "--session-id",
                "--id",
                "--name",
                "-n",
                "--path",
            ],
            AgentKind::Vibe => &["--resume", "--continue", "-c"],
            AgentKind::Antigravity => &["--conversation", "--continue", "-c"],
            AgentKind::OpenCode => &["--session", "-s", "--continue", "-c", "--fork"],
            AgentKind::Codex => &["--last"],
            AgentKind::TraeCode => &["--last", "--resume", "--session-id"],
            AgentKind::Pi => &[
                "--session",
                "--session-id",
                "--fork",
                "--resume",
                "-r",
                "--continue",
                "-c",
            ],
            // `--resume`, `-r` and `--session` are three spellings of one flag
            // in Oh My Pi; `--session-dir` is a different one and survives.
            AgentKind::OhMyPi => &["--resume", "-r", "--session", "--fork", "--continue", "-c"],
            // Prime Agent is a Pi fork with the same session switches;
            // `--session-dir` is a different option and survives.
            AgentKind::PrimeAgent => &["--resume", "-r", "--fork", "--continue", "-c"],
            // empryo resumes with `--session <id>`; `--save-session` only
            // applies to headless runs and is not a session selector.
            AgentKind::Empryo => &["--session"],
            // `muse resume --last` picks the newest session instead of the id.
            AgentKind::Muse => &["--last"],
            AgentKind::Jcode => &["--resume"],
            // `--resume`/`-r` is Kimi's hidden alias for `--session`/`-S`.
            // `--agent`/`--agent-file` bind the main agent at session creation
            // and Kimi rejects either next to `--session` outright; resuming
            // restores the bound agent by itself, so replaying them would only
            // turn a working resume into a startup error.
            AgentKind::Kimi => &[
                "--session",
                "-S",
                "--resume",
                "-r",
                "--continue",
                "-c",
                "--agent",
                "--agent-file",
            ],
            AgentKind::Grok => &[
                "--resume",
                "-r",
                "--load",
                "--continue",
                "-c",
                "--session-id",
                "-s",
                "--fork-session",
                "--worktree",
                "-w",
                "--worktree-ref",
                "--ref",
            ],
            // `--resume`/`-r` restores a past session and `--continue`/`-c` the
            // most recent one; `--session-id` is a third spelling of the same
            // thing. All three clash with the `--resume {id}` this command
            // appends, and `--fork-session` is the flag the fork variant
            // appends itself. `--worktree` would create or switch trees again;
            // Qoder's `-w` means `--cwd` and must survive.
            AgentKind::QoderCli | AgentKind::QoderCliCn => &[
                "--resume",
                "-r",
                "--continue",
                "-c",
                "--session-id",
                "--fork-session",
                "--worktree",
            ],
            // `--session`/`-s` names the conversation to restore and
            // `--continue`/`-C` the most recent one; both clash with the
            // `--session {id}` this command appends. `-c` is *not* in that
            // group here — Crush spells `--cwd` with it, and it must survive.
            AgentKind::Crush => &["--session", "-s", "--continue", "-C"],
            // CodeBuddy keeps Claude Code's session flags. `--resume-session-at`
            // cuts a resumed conversation short and only makes sense next to
            // the resume it came with. Unlike Qoder, `-w` *is* `--worktree`
            // here, and replaying either would branch off a fresh tree.
            AgentKind::CodeBuddy => &[
                "--resume",
                "-r",
                "--continue",
                "-c",
                "--session-id",
                "--fork-session",
                "--resume-session-at",
                "--worktree",
                "-w",
                "--worktree-branch",
            ],
            _ => &[],
        };
        let mut i = 0;
        while i < tail.len() {
            let t = tail[i];
            if stale.contains(&t)
                || stale
                    .iter()
                    .any(|f| f.len() > 2 && t.starts_with(&format!("{f}=")))
            {
                tail.remove(i);
                if i < tail.len() && !tail[i].starts_with('-') {
                    tail.remove(i);
                }
            } else {
                i += 1;
            }
        }
        Some(tail)
    }

    fn match_token(token: &str) -> Option<AgentKind> {
        // Muse Code's `muse` launcher execs a versioned binary,
        // `muse-bin-<version>`, so that is the name the process runs under.
        let token = if token.starts_with("muse-bin-") {
            "muse"
        } else {
            token
        };
        AgentKind::ALL
            .into_iter()
            .find(|a| a.aliases().contains(&token))
    }

    fn binary(self) -> &'static str {
        self.aliases()[0]
    }

    fn launch_command(self, overrides: &HashMap<String, String>) -> String {
        overrides
            .iter()
            .find(|(slug, _)| AgentKind::from_slug(slug) == Some(self))
            .map(|(_, line)| line.trim())
            .filter(|line| !line.is_empty())
            .map_or_else(|| self.binary().to_string(), str::to_string)
    }

    fn detect_from_argv(argv: &[String]) -> Option<AgentKind> {
        Self::detect_from_argv_with(argv, &HashMap::new())
    }

    fn detect_from_argv_with(
        argv: &[String],
        custom: &HashMap<String, String>,
    ) -> Option<AgentKind> {
        let mut rest = argv
            .iter()
            .map(String::as_str)
            .skip_while(|t| is_env_assignment(t));

        let launcher = rest.next()?;
        let launcher_stem = base_stem(launcher);

        if let Some(agent) = AgentKind::match_token(launcher_stem) {
            return Some(agent);
        }
        if let Some(agent) = custom
            .get(&launcher_stem.to_ascii_lowercase())
            .and_then(|slug| AgentKind::from_slug(slug))
        {
            return Some(agent);
        }

        // A wrapper that is a script runs as its interpreter, so the name the
        // user mapped is the script's, one token in: `bash ~/bin/cc`,
        // `node ~/bin/cc.js`. Only the mapped names are looked for there — the
        // built-in ones already have the scan below.
        if (is_interpreter(launcher_stem) || is_shell(launcher_stem))
            && let Some(agent) = rest
                .clone()
                .find(|a| !a.starts_with('-') && !is_env_assignment(a))
                .and_then(|script| custom.get(&base_stem(script).to_ascii_lowercase()))
                .and_then(|slug| AgentKind::from_slug(slug))
        {
            return Some(agent);
        }

        if is_interpreter(launcher_stem) {
            for arg in rest {
                if arg.starts_with('-') {
                    continue;
                }
                for segment in arg.split(['/', '\\']) {
                    if let Some(agent) =
                        AgentKind::match_token(&base_stem(segment).to_ascii_lowercase())
                    {
                        return Some(agent);
                    }
                }
            }
        }

        None
    }

    fn detect_from_command_with(
        command: &str,
        custom: &HashMap<String, String>,
    ) -> Option<AgentKind> {
        let argv: Vec<String> = command_argv(command)
            .iter()
            .map(|t| t.to_ascii_lowercase())
            .collect();
        Self::detect_from_argv_with(&argv, custom)
    }
}
pub fn command_argv(command: &str) -> Vec<String> {
    let mut argv: Vec<String> = command
        .split_whitespace()
        .map(|t| t.trim_matches(['"', '\'']).to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if argv.first().is_some_and(|t| t == "&") {
        argv.remove(0);
    }
    argv
}

fn is_env_assignment(token: &str) -> bool {
    match token.split_once('=') {
        Some((key, _)) => {
            let mut bytes = key.bytes();
            bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }
        None => false,
    }
}

fn base_stem(token: &str) -> &str {
    let trimmed = token.trim_end_matches(['/', '\\']);
    let name = match trimmed.rfind(['/', '\\']) {
        Some(i) => &trimmed[i + 1..],
        None => trimmed,
    };
    for ext in [
        ".js", ".mjs", ".cjs", ".ts", ".py", ".rb", ".sh", ".exe", ".cmd", ".bat", ".ps1",
    ] {
        if let Some(stem) = name.strip_suffix(ext) {
            return stem;
        }
    }
    name
}

fn is_interpreter(stem: &str) -> bool {
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "node"
            | "nodejs"
            | "bun"
            | "deno"
            | "npx"
            | "pnpm"
            | "yarn"
            | "python"
            | "python3"
            | "ruby"
            | "uv"
            | "uvx"
            | "env"
    )
}

fn is_shell(stem: &str) -> bool {
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish"
    )
}

/// The program a launch command line runs: its first word that is not an
/// environment assignment.
pub fn launch_program(command: &str) -> Option<String> {
    command_argv(command)
        .into_iter()
        .find(|t| !is_env_assignment(t))
}

/// The wrapper names `agent_launch` implies, in the shape `agent_commands`
/// takes: `{"claude": "cc --fast"}` means a `cc` in a pane is Claude Code.
///
/// This is how a pane opened by a quick launch through a wrapper is still
/// recognised without the user also writing an `agent_commands` entry: the
/// launch typed exactly this command, so its program is known to be that
/// agent. A program that is already an agent's own name needs no entry, and
/// an interpreter (`npx`, `node`, `env`, …) or a shell is never mapped
/// wholesale — `npx` is not Claude Code just because Claude Code is one of the
/// things it can run.
pub fn launch_aliases(overrides: &HashMap<String, String>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (slug, line) in overrides {
        let Some(agent) = AgentKind::from_slug(slug) else {
            continue;
        };
        let Some(program) = launch_program(line) else {
            continue;
        };
        let stem = base_stem(&program).to_ascii_lowercase();
        if stem.is_empty()
            || AgentKind::match_token(&stem).is_some()
            || is_interpreter(&stem)
            || is_shell(&stem)
        {
            continue;
        }
        out.insert(stem, agent.slug().to_string());
    }
    out
}

pub fn parse_agent_event_body(json: &[u8]) -> Option<ReportAgentEventRequest> {
    #[derive(Deserialize)]
    struct Wire {
        agent: Option<String>,
        event: String,
        session_id: Option<String>,
        message: Option<String>,
        cwd: Option<String>,
        source: Option<String>,
        permission_mode: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    }
    let wire: Wire = serde_json::from_slice(json).ok()?;
    let event = match wire.event.as_str() {
        "session-start" => AgentEventKind::SessionStart,
        "prompt-submit" => AgentEventKind::PromptSubmit,
        "permission-request" => AgentEventKind::PermissionRequest,
        "question-asked" => AgentEventKind::QuestionAsked,
        "tool-complete" => AgentEventKind::ToolComplete,
        "notification" => AgentEventKind::Notification,
        "stop" => AgentEventKind::Stop,
        "session-end" => AgentEventKind::SessionEnd,
        _ => return None,
    };
    Some(ReportAgentEventRequest {
        agent: wire
            .agent
            .as_deref()
            .and_then(AgentKind::from_slug)
            .map(|agent| agent as i32),
        event: Some(event as i32),
        session_id: wire.session_id.filter(|value| !value.trim().is_empty()),
        message: wire.message.filter(|value| !value.trim().is_empty()),
        cwd: wire.cwd.filter(|value| !value.trim().is_empty()),
        source: wire.source.filter(|value| !value.trim().is_empty()),
        settings: Some(AgentSettings {
            permission_mode: wire.permission_mode,
            model: wire.model,
            effort: wire.effort,
        }),
        ..Default::default()
    })
}

fn program_on_path(program: &str, path: &std::ffi::OsStr) -> bool {
    let program = program.trim();
    if program.is_empty() {
        return false;
    }
    if program.contains(['/', '\\']) {
        // The launch is typed into a shell, which expands a leading `~/`.
        let home = program
            .strip_prefix("~/")
            .and_then(|rest| Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(rest)));
        return is_executable(home.as_deref().unwrap_or(std::path::Path::new(program)));
    }
    let exts: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat", ".ps1"]
    } else {
        &[""]
    };
    std::env::split_paths(path).any(|dir| {
        exts.iter()
            .any(|ext| is_executable(&dir.join(format!("{program}{ext}"))))
    })
}

fn is_executable(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod executable_tests {
    use super::*;
    #[test]
    fn program_on_path_finds_only_executables() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join("claude");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(dir.path().join("codex"), "not executable").unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(!program_on_path("codex", dir.path().as_os_str()));
        }
        std::fs::create_dir(dir.path().join("gemini")).unwrap();
        let path =
            std::env::join_paths([std::path::Path::new("/nonexistent"), dir.path()]).unwrap();
        assert!(program_on_path("claude", &path));
        assert!(
            !program_on_path("gemini", &path),
            "a directory is not a program"
        );
        assert!(!program_on_path("aider", &path));
        assert!(program_on_path(
            bin.to_str().unwrap(),
            std::ffi::OsStr::new("")
        ));
        assert!(!program_on_path("", &path));
    }
}

/// The agents whose launch program is on `path`, in [`AgentKind::ALL`] order.
/// An agent with an `agent_launch` override is looked up by the override's
/// program, since that is what the launch will run.
pub(crate) fn installed_on(
    path: &std::ffi::OsStr,
    overrides: &HashMap<String, String>,
) -> Vec<AgentKind> {
    AgentKind::ALL
        .into_iter()
        .filter(|agent| {
            launch_program(&agent.launch_command(overrides))
                .is_some_and(|program| program_on_path(&program, path))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_agents_whose_launch_program_is_on_path_are_offered() {
        let dir = tempfile::TempDir::new().unwrap();
        for name in ["codex", "cc"] {
            let path = dir.path().join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let path = dir.path().as_os_str();
        assert_eq!(installed_on(path, &HashMap::new()), vec![AgentKind::Codex]);
        // With an override, the override's program is what has to be there.
        let overrides: HashMap<String, String> = [
            ("claude".to_string(), "cc --fast".to_string()),
            ("codex".to_string(), "codex-nightly".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(installed_on(path, &overrides), vec![AgentKind::Claude]);
    }
}

pub fn set_detected(
    pane: &mut tty7_proto::v1::Pane,
    detected: Option<AgentKind>,
    argv: Vec<String>,
) {
    if pane.agent.as_ref().and_then(|agent| agent.kind) != detected.map(|kind| kind as i32) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        pane.agent = detected.map(|kind| tty7_proto::v1::AgentState {
            kind: Some(kind as i32),
            status: Some(tty7_proto::v1::AgentStatus::Idle as i32),
            status_since: Some(pbjson_types::Timestamp {
                seconds: now.as_secs() as i64,
                nanos: now.subsec_nanos() as i32,
            }),
            ..Default::default()
        });
    }
    if let Some(agent) = &mut pane.agent {
        agent.launch_argv = argv;
    }
}

#[cfg(test)]
mod behavior_tests {
    use super::*;

    #[test]
    fn claude_starts_fresh_under_the_same_id_with_its_flags() {
        const ID: &str = "0b5c3a5e-6d0e-4c1f-9a4b-2f7f1d9e8c11";
        let launched = argv(&["claude", "--model", "opus", "--session-id", ID]);
        assert_eq!(
            AgentKind::Claude
                .start_command(ID, Some(&launched))
                .as_deref(),
            Some(format!("claude --model opus --session-id {ID}").as_str())
        );
        assert_eq!(AgentKind::Claude.start_command("not-a-uuid", None), None);
        assert_eq!(AgentKind::Codex.start_command(ID, None), None);
    }

    #[test]
    fn a_restore_falls_back_to_a_fresh_start_only_where_the_shell_has_or() {
        const ID: &str = "0b5c3a5e-6d0e-4c1f-9a4b-2f7f1d9e8c11";
        let launched = argv(&["claude", "--model", "opus"]);
        let resume = AgentKind::Claude
            .resume_command(ID, Some(&launched))
            .unwrap();
        let restore = |shell| AgentKind::Claude.restore_command(ID, Some(&launched), shell);
        let chained = format!("{resume} || claude --model opus --session-id {ID}");
        assert_eq!(restore(Some("/bin/zsh")).as_deref(), Some(chained.as_str()));
        assert_eq!(restore(Some("pwsh.exe")).as_deref(), Some(chained.as_str()));
        // Windows PowerShell 5.1 and nu reject the whole line over `||`, and a
        // shell nobody could name might be either.
        assert_eq!(restore(Some("powershell.exe")), Some(resume.clone()));
        assert_eq!(restore(Some("nu")), Some(resume.clone()));
        assert_eq!(restore(None), Some(resume));
        // Agents with no way to name a new session keep the bare resume.
        assert_eq!(
            AgentKind::Codex.restore_command(ID, None, Some("bash")),
            AgentKind::Codex.resume_command(ID, None)
        );
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn detects_native_binaries() {
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["claude"])),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["/opt/homebrew/bin/codex", "--model", "o3"])),
            Some(AgentKind::Codex)
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["/Users/me/.local/bin/traecli"])),
            Some(AgentKind::TraeCode)
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["traex"])),
            Some(AgentKind::TraeCode)
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["/usr/local/bin/gemini"])),
            Some(AgentKind::Gemini)
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["cursor-agent"])),
            Some(AgentKind::Cursor)
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["claude/"])),
            Some(AgentKind::Claude)
        );
    }

    #[test]
    fn strips_leading_env_assignments() {
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["FOO=1", "BAR=baz", "claude"])),
            Some(AgentKind::Claude)
        );
    }

    #[test]
    fn detects_node_wrapped_claude_by_package_dir() {
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&[
                "node",
                "/Users/x/.npm/_npx/node_modules/@anthropic-ai/claude-code/cli.js",
            ])),
            Some(AgentKind::Claude)
        );
    }

    #[test]
    fn qoder_is_detected_through_either_of_its_binaries() {
        for launcher in [
            "qoder",
            "qodercli",
            "/opt/homebrew/bin/qoder",
            "/opt/homebrew/bin/qodercli",
        ] {
            assert_eq!(
                AgentKind::detect_from_argv(&argv(&["node", launcher])),
                Some(AgentKind::QoderCli),
                "on {launcher}"
            );
            assert_eq!(
                AgentKind::detect_from_argv(&argv(&[launcher])),
                Some(AgentKind::QoderCli),
                "on {launcher}"
            );
        }
    }

    #[test]
    fn qoder_cn_is_detected_through_either_of_its_binaries() {
        for launcher in [
            "qodercn",
            "qoderclicn",
            "qoder-cn",
            "/c/Users/me/.qoder-cn/entry/qodercn.cmd",
        ] {
            assert_eq!(
                AgentKind::detect_from_argv(&argv(&[launcher])),
                Some(AgentKind::QoderCliCn),
                "on {launcher}"
            );
        }
        for other in ["qoder", "qodercli"] {
            assert_eq!(
                AgentKind::detect_from_argv(&argv(&[other])),
                Some(AgentKind::QoderCli),
                "the global build keeps {other}"
            );
        }
        assert_eq!(
            AgentKind::from_slug("qoderclicn"),
            Some(AgentKind::QoderCliCn)
        );
    }

    #[test]
    fn codebuddy_is_detected_through_each_of_its_binaries() {
        for launcher in [
            "codebuddy",
            "codebuddy-code",
            "cbc",
            "/opt/homebrew/bin/codebuddy",
            "/usr/local/bin/cbc",
        ] {
            assert_eq!(
                AgentKind::detect_from_argv(&argv(&["node", launcher])),
                Some(AgentKind::CodeBuddy),
                "on {launcher}"
            );
            assert_eq!(
                AgentKind::detect_from_argv(&argv(&[launcher])),
                Some(AgentKind::CodeBuddy),
                "on {launcher}"
            );
        }
        assert_eq!(
            AgentKind::from_slug("codebuddy"),
            Some(AgentKind::CodeBuddy),
            "hook events name the agent by this slug"
        );
    }

    #[test]
    fn detects_npx_package_form() {
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["npx", "@anthropic-ai/claude-code"])),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["npx", "@google/gemini-cli"])),
            Some(AgentKind::Gemini)
        );
    }

    #[test]
    fn detects_python_wrapped_aider() {
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&[
                "python3",
                "/usr/lib/python3.12/site-packages/aider/__main__.py",
            ])),
            Some(AgentKind::Aider)
        );
    }

    #[test]
    fn non_interpreter_does_not_match_on_arguments() {
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["cat", "codex.md"])),
            None
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["vim", "claude-code/notes.txt"])),
            None
        );
        assert_eq!(AgentKind::detect_from_argv(&argv(&["less", "aider"])), None);
    }

    #[test]
    fn unrelated_commands_are_none() {
        assert_eq!(AgentKind::detect_from_argv(&argv(&["zsh"])), None);
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["node", "server.js"])),
            None
        );
        assert_eq!(AgentKind::detect_from_argv(&argv(&[])), None);
    }

    #[test]
    fn muse_and_jcode_are_detected_and_resume() {
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["muse", "--yolo"])),
            Some(AgentKind::Muse)
        );
        // The `muse` launcher execs a versioned binary.
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&[
                "/home/me/.local/share/muse/muse-bin-1.4.2",
                "--yolo"
            ])),
            Some(AgentKind::Muse)
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["/home/me/.jcode/builds/stable/jcode"])),
            Some(AgentKind::Jcode)
        );
        assert_eq!(AgentKind::from_slug("muse"), Some(AgentKind::Muse));
        assert_eq!(AgentKind::from_slug("jcode"), Some(AgentKind::Jcode));
        assert_eq!(
            AgentKind::Muse
                .resume_command("s-1", Some(&argv(&["muse", "--yolo"])))
                .as_deref(),
            Some("muse --yolo resume s-1")
        );
        assert_eq!(
            AgentKind::Muse
                .resume_command("s-1", Some(&argv(&["muse", "resume", "old", "--yolo"])))
                .as_deref(),
            Some("muse --yolo resume s-1")
        );
        assert_eq!(
            AgentKind::Muse
                .resume_command("s-1", Some(&argv(&["muse", "resume", "--last", "--yolo"])))
                .as_deref(),
            Some("muse --yolo resume s-1")
        );
        assert_eq!(
            AgentKind::Jcode
                .resume_command("s-1", Some(&argv(&["jcode", "--resume", "old"])))
                .as_deref(),
            Some("jcode --resume s-1")
        );
    }

    #[test]
    fn empryo_and_prime_agent_are_detected_and_resume() {
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&[
                "/home/me/.empryo/bin/empryo",
                "--session",
                "750adff9"
            ])),
            Some(AgentKind::Empryo)
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["prime-agent", "--model", "x"])),
            Some(AgentKind::PrimeAgent)
        );
        assert_eq!(AgentKind::from_slug("empryo"), Some(AgentKind::Empryo));
        assert_eq!(
            AgentKind::from_slug("prime-agent"),
            Some(AgentKind::PrimeAgent)
        );
        assert_eq!(
            AgentKind::Empryo
                .resume_command(
                    "750adff9-f366",
                    Some(&argv(&["empryo", "--session", "old"]))
                )
                .as_deref(),
            Some("empryo --session 750adff9-f366")
        );
        assert_eq!(
            AgentKind::PrimeAgent
                .resume_command(
                    "s-1",
                    Some(&argv(&["prime-agent", "-r", "old", "--model", "m"]))
                )
                .as_deref(),
            Some("prime-agent --model m --resume s-1")
        );
        assert_eq!(
            AgentKind::PrimeAgent
                .resume_command("s-1", Some(&argv(&["prime-agent", "--no-session"]))),
            None
        );
    }

    #[test]
    fn detects_newer_agents_by_command() {
        for (cmd, agent) in [
            ("auggie", AgentKind::Auggie),
            ("agy", AgentKind::Antigravity),
            ("vibe-acp", AgentKind::Vibe),
            ("grok", AgentKind::Grok),
            ("/usr/local/bin/qwen", AgentKind::Qwen),
            ("pi", AgentKind::Pi),
            ("hermes", AgentKind::Hermes),
            ("omp", AgentKind::OhMyPi),
            ("/opt/homebrew/bin/omp", AgentKind::OhMyPi),
            ("kimi", AgentKind::Kimi),
            ("/usr/local/bin/kimi", AgentKind::Kimi),
            ("crush", AgentKind::Crush),
            ("/opt/homebrew/bin/crush", AgentKind::Crush),
        ] {
            assert_eq!(AgentKind::detect_from_argv(&argv(&[cmd])), Some(agent));
        }
    }

    #[test]
    fn custom_rules_map_wrappers_to_agents() {
        let custom: HashMap<String, String> = [("cc".to_string(), "claude".to_string())].into();
        assert_eq!(
            AgentKind::detect_from_argv_with(&argv(&["/home/x/bin/cc", "-c"]), &custom),
            Some(AgentKind::Claude)
        );
        let bogus: HashMap<String, String> = [("cc".to_string(), "hal9000".to_string())].into();
        assert_eq!(
            AgentKind::detect_from_argv_with(&argv(&["cc"]), &bogus),
            None
        );
        assert_eq!(
            AgentKind::detect_from_argv_with(&argv(&["node", "cc/cli.js"]), &custom),
            None
        );
        let shadow: HashMap<String, String> = [("codex".to_string(), "claude".to_string())].into();
        assert_eq!(
            AgentKind::detect_from_argv_with(&argv(&["codex"]), &shadow),
            Some(AgentKind::Codex)
        );
    }

    #[test]
    fn detects_from_typed_command_lines() {
        let none = HashMap::new();
        assert_eq!(
            AgentKind::detect_from_command_with("claude --resume abc", &none),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            AgentKind::detect_from_command_with("claude.exe", &none),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            AgentKind::detect_from_command_with(
                r"C:\Users\x\AppData\Roaming\npm\claude.cmd --model opus",
                &none
            ),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            AgentKind::detect_from_command_with("CLAUDE", &none),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            AgentKind::detect_from_command_with(r#"& "C:\tools\codex.exe""#, &none),
            Some(AgentKind::Codex)
        );
        assert_eq!(
            AgentKind::detect_from_command_with(
                r"node C:\x\node_modules\@anthropic-ai\claude-code\cli.js",
                &none
            ),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            AgentKind::detect_from_command_with("npx.cmd @google/gemini-cli", &none),
            Some(AgentKind::Gemini)
        );
        assert_eq!(
            AgentKind::detect_from_command_with("notepad claude.txt", &none),
            None
        );
        assert_eq!(
            AgentKind::detect_from_command_with("cat codex.md", &none),
            None
        );
        assert_eq!(AgentKind::detect_from_command_with("", &none), None);
        let custom: HashMap<String, String> = [("cc".to_string(), "claude".to_string())].into();
        assert_eq!(
            AgentKind::detect_from_command_with("cc -c", &custom),
            Some(AgentKind::Claude)
        );
    }

    #[test]
    fn command_argv_preserves_case_for_flag_replay() {
        assert_eq!(
            command_argv("claude --dangerously-skip-permissions"),
            ["claude", "--dangerously-skip-permissions"]
        );
        assert_eq!(
            command_argv("claude --model Opus --resume Abc-123"),
            ["claude", "--model", "Opus", "--resume", "Abc-123"]
        );
        assert_eq!(
            command_argv(r#"& "C:\Tools\claude.exe" --continue"#),
            [r"C:\Tools\claude.exe", "--continue"]
        );
        assert_eq!(command_argv("  "), [""; 0]);
        assert_eq!(
            AgentKind::Claude
                .resume_command(
                    "abc",
                    Some(&command_argv("claude --dangerously-skip-permissions"))
                )
                .as_deref(),
            Some("claude --dangerously-skip-permissions --resume abc"),
            "a shell-integration command capture must round-trip into a resume \
             command that keeps the launch flags"
        );
    }

    #[test]
    fn resume_commands_are_shell_safe() {
        assert_eq!(
            AgentKind::Claude.resume_command("abc-123", None).as_deref(),
            Some("claude --resume abc-123")
        );
        assert_eq!(
            AgentKind::Codex
                .resume_command("th_read.9", None)
                .as_deref(),
            Some("codex resume th_read.9")
        );
        assert_eq!(
            AgentKind::TraeCode
                .resume_command("019c-123", None)
                .as_deref(),
            Some("traecli resume 019c-123")
        );
        assert_eq!(
            AgentKind::Pi
                .resume_command("0199c3f2-1b0e-7c3a-9f21-6d4b8e2a5c17", None)
                .as_deref(),
            Some("pi --session 0199c3f2-1b0e-7c3a-9f21-6d4b8e2a5c17")
        );
        assert_eq!(
            AgentKind::Kimi.resume_command("abc-123", None).as_deref(),
            Some("kimi --session abc-123")
        );
        assert_eq!(AgentKind::Aider.resume_command("abc", None), None);
        assert_eq!(
            AgentKind::Claude.resume_command("abc; rm -rf /", None),
            None
        );
        assert_eq!(AgentKind::Claude.resume_command("$(boom)", None), None);
        assert_eq!(AgentKind::Claude.resume_command("", None), None);
    }

    #[test]
    fn resume_carries_launch_flags() {
        let argv = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert_eq!(
            AgentKind::Claude
                .resume_command(
                    "abc-123",
                    Some(&argv(&["claude", "--dangerously-skip-permissions"]))
                )
                .as_deref(),
            Some("claude --dangerously-skip-permissions --resume abc-123")
        );
        assert_eq!(
            AgentKind::Claude
                .resume_command("abc", Some(&argv(&["claude", "--model", "opus"])))
                .as_deref(),
            Some("claude --model opus --resume abc")
        );
        assert_eq!(
            AgentKind::Kimi
                .resume_command(
                    "abc-123",
                    Some(&argv(&["kimi", "--session", "old", "--yolo"]))
                )
                .as_deref(),
            Some("kimi --yolo --session abc-123"),
            "a stale --session flag comes off before the new one goes on"
        );
        assert_eq!(
            AgentKind::Kimi
                .resume_command("abc-123", Some(&argv(&["kimi", "--session=old", "--yolo"])))
                .as_deref(),
            Some("kimi --yolo --session abc-123"),
            "and so does the one-token spelling of it"
        );
        assert_eq!(
            AgentKind::Kimi
                .resume_command(
                    "abc-123",
                    Some(&argv(&["kimi", "--resume", "--model", "kimi-k2"]))
                )
                .as_deref(),
            Some("kimi --model kimi-k2 --session abc-123"),
            "`--session` takes an optional id, so a bare one must not eat the flag after it"
        );
        assert_eq!(
            AgentKind::Kimi
                .resume_command(
                    "abc-123",
                    Some(&argv(&["kimi", "--continue", "--model", "kimi-k2"]))
                )
                .as_deref(),
            Some("kimi --model kimi-k2 --session abc-123"),
            "`--continue` is mutually exclusive with `--session` and takes no value"
        );
        assert_eq!(
            AgentKind::Kimi
                .resume_command(
                    "abc-123",
                    Some(&argv(&["kimi", "--agent", "reviewer", "--yolo"]))
                )
                .as_deref(),
            Some("kimi --yolo --session abc-123"),
            "Kimi rejects `--agent` next to `--session`, and resume rebinds the agent itself"
        );
        assert_eq!(
            AgentKind::Claude
                .resume_command(
                    "abc",
                    Some(&argv(&[
                        "node",
                        "/x/node_modules/@anthropic-ai/claude-code/cli.js",
                        "--dangerously-skip-permissions",
                    ]))
                )
                .as_deref(),
            Some("claude --dangerously-skip-permissions --resume abc")
        );
        assert_eq!(
            AgentKind::Claude
                .resume_command(
                    "new-id",
                    Some(&argv(&["claude", "--resume", "old-id", "--model", "opus"]))
                )
                .as_deref(),
            Some("claude --model opus --resume new-id")
        );
        assert_eq!(
            AgentKind::Codex
                .resume_command("id-1", Some(&argv(&["codex", "--yolo"])))
                .as_deref(),
            Some("codex resume id-1 --yolo")
        );
        assert_eq!(
            AgentKind::Codex
                .resume_command("id-2", Some(&argv(&["codex", "resume", "id-1", "--yolo"])))
                .as_deref(),
            Some("codex resume id-2 --yolo")
        );
        assert_eq!(
            AgentKind::Claude
                .resume_command(
                    "abc",
                    Some(&argv(&["claude", "--allowedTools", "Bash(git:*)"]))
                )
                .as_deref(),
            Some("claude --resume abc")
        );
        assert_eq!(
            AgentKind::Claude
                .resume_command("abc", Some(&argv(&["claude", "fix-the-bug"])))
                .as_deref(),
            Some("claude --resume abc")
        );
        assert_eq!(
            AgentKind::Claude
                .resume_command(
                    "abc",
                    Some(&argv(&[
                        "CLAUDE_CONFIG_DIR=/opt/claude",
                        "claude",
                        "--dangerously-skip-permissions",
                    ]))
                )
                .as_deref(),
            Some("claude --dangerously-skip-permissions --resume abc")
        );
        assert_eq!(
            AgentKind::Claude
                .resume_command(
                    "abc",
                    Some(&argv(&["claude", "--model", "opus", "review", "this"]))
                )
                .as_deref(),
            Some("claude --resume abc")
        );
        assert_eq!(
            AgentKind::Codex
                .resume_command(
                    "id-3",
                    Some(&argv(&["codex", "resume", "--last", "--yolo"]))
                )
                .as_deref(),
            Some("codex resume id-3 --yolo")
        );
        assert_eq!(
            AgentKind::Pi
                .resume_command("id-a", Some(&argv(&["pi", "--model", "opus"])))
                .as_deref(),
            Some("pi --model opus --session id-a")
        );
        assert_eq!(
            AgentKind::Pi
                .resume_command(
                    "id-b",
                    Some(&argv(&[
                        "pi",
                        "--session",
                        "old-id",
                        "--fork",
                        "old",
                        "-c",
                        "--model",
                        "opus"
                    ]))
                )
                .as_deref(),
            Some("pi --model opus --session id-b")
        );
        assert_eq!(
            AgentKind::Pi.resume_command(
                "id-x",
                Some(&argv(&["pi", "--no-session", "--model", "opus"]))
            ),
            None
        );
        assert_eq!(
            AgentKind::Pi
                .resume_command(
                    "id-c",
                    Some(&argv(&[
                        "pi",
                        "--session-dir",
                        "/w/.sessions",
                        "--fork",
                        "old"
                    ]))
                )
                .as_deref(),
            Some("pi --session-dir /w/.sessions --session id-c")
        );
        assert_eq!(
            AgentKind::Claude
                .resume_command(
                    "abc",
                    Some(&argv(&["cc", "--dangerously-skip-permissions"]))
                )
                .as_deref(),
            Some("claude --resume abc")
        );
        assert_eq!(
            AgentKind::Amp
                .resume_command("t-1", Some(&argv(&["amp", "--dangerously-allow-all"])))
                .as_deref(),
            Some("amp threads continue t-1 --dangerously-allow-all")
        );
        assert_eq!(
            AgentKind::Amp
                .resume_command("t-2", Some(&argv(&["amp", "threads", "continue", "t-1"])))
                .as_deref(),
            Some("amp threads continue t-2")
        );
        assert_eq!(
            AgentKind::Copilot
                .resume_command(
                    "s-9",
                    Some(&argv(&["copilot", "--resume", "s-1", "--allow-all-tools"]))
                )
                .as_deref(),
            Some("copilot --allow-all-tools --resume s-9")
        );
        assert_eq!(
            AgentKind::Copilot.resume_command("s-9", None).as_deref(),
            Some("copilot --resume s-9")
        );
        assert_eq!(
            AgentKind::Grok
                .resume_command("g-2", Some(&argv(&["grok", "--model", "grok-code"])))
                .as_deref(),
            Some("grok --model grok-code --resume g-2")
        );
        assert_eq!(
            AgentKind::Grok
                .resume_command(
                    "g-2",
                    Some(&argv(&["grok", "--resume", "g-1", "--fork-session"]))
                )
                .as_deref(),
            Some("grok --resume g-2")
        );
        assert_eq!(
            AgentKind::Grok
                .resume_command(
                    "g-3",
                    Some(&argv(&["grok", "-w", "--worktree-ref", "main", "--yolo"]))
                )
                .as_deref(),
            Some("grok --yolo --resume g-3")
        );
        assert_eq!(
            AgentKind::QoderCli
                .resume_command("q-1", Some(&argv(&["qodercli", "--model", "qoder-1"])))
                .as_deref(),
            Some("qodercli --model qoder-1 --resume q-1")
        );
        assert_eq!(
            AgentKind::QoderCli
                .resume_command(
                    "q-2",
                    Some(&argv(&["qodercli", "--resume", "q-1", "--fork-session"]))
                )
                .as_deref(),
            Some("qodercli --resume q-2"),
            "a stale --resume id and --fork-session come off before the new one goes on"
        );
        assert_eq!(
            AgentKind::QoderCli
                .resume_command(
                    "q-3",
                    Some(&argv(&["qodercli", "--session-id", "old", "--yolo"]))
                )
                .as_deref(),
            Some("qodercli --yolo --resume q-3"),
            "`--session-id` names a new session and is rejected next to `--resume`"
        );
    }

    #[test]
    fn qoder_resume_do_not_recreate_worktrees() {
        for worktree in [
            vec!["--worktree"],
            vec!["--worktree", "old-tree"],
            vec!["--worktree=old-tree"],
        ] {
            for cwd_flag in ["-w", "--cwd"] {
                let mut launch = argv(&["qodercli", "--model", "qoder-1"]);
                launch.extend(argv(&worktree));
                launch.extend(argv(&[cwd_flag, "/repo/current-tree"]));
                assert_eq!(
                    AgentKind::QoderCli.resume_command("q-1", Some(&launch)),
                    Some(format!(
                        "qodercli --model qoder-1 {cwd_flag} /repo/current-tree --resume q-1"
                    )),
                    "launch argv: {launch:?}"
                );
            }
        }
    }

    #[test]
    fn qoder_session_commands_require_persistence() {
        let ephemeral = argv(&["qodercli", "--print", "--no-session-persistence"]);
        assert_eq!(
            AgentKind::QoderCli.resume_command("q-1", Some(&ephemeral)),
            None
        );

        let persistent = argv(&["qodercli", "--model", "qoder-1"]);
        assert_eq!(
            AgentKind::QoderCli
                .resume_command("q-1", Some(&persistent))
                .as_deref(),
            Some("qodercli --model qoder-1 --resume q-1")
        );
    }

    #[test]
    fn crush_resumes_by_session_and_keeps_its_cwd_flag() {
        let argv = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert_eq!(
            AgentKind::Crush.resume_command("c-1", None).as_deref(),
            Some("crush --session c-1")
        );
        assert_eq!(
            AgentKind::Crush
                .resume_command("c-2", Some(&argv(&["crush", "--session", "c-1", "--yolo"])))
                .as_deref(),
            Some("crush --yolo --session c-2"),
            "a stale --session and its id come off before the new one goes on"
        );
        assert_eq!(
            AgentKind::Crush
                .resume_command("c-3", Some(&argv(&["crush", "--continue", "-C", "--yolo"])))
                .as_deref(),
            Some("crush --yolo --session c-3"),
            "both spellings of continue are stale with it"
        );
        // `-c` is `--cwd` in Crush, not `--continue`, and must survive.
        assert_eq!(
            AgentKind::Crush
                .resume_command("c-4", Some(&argv(&["crush", "-c", "/repo/tree", "--yolo"])))
                .as_deref(),
            Some("crush -c /repo/tree --yolo --session c-4")
        );
    }

    #[test]
    fn codebuddy_resume_drop_stale_session_and_worktree_flags() {
        assert_eq!(
            AgentKind::CodeBuddy.resume_command("cb-1", None).as_deref(),
            Some("codebuddy --resume cb-1")
        );
        for stale in [
            vec!["--resume", "cb-0"],
            vec!["-r", "cb-0"],
            vec!["--continue"],
            vec!["-c"],
            vec!["--session-id", "cb-0"],
            vec!["--resume", "cb-0", "--resume-session-at", "m-9"],
            vec!["--worktree"],
            vec!["--worktree", "old-tree", "--worktree-branch", "main"],
            vec!["-w", "old-tree"],
            vec!["--worktree=old-tree"],
            vec!["--resume", "cb-0", "--fork-session"],
        ] {
            let mut launch = argv(&["codebuddy", "--model", "m-1"]);
            launch.extend(argv(&stale));
            launch.extend(argv(&["--permission-mode", "acceptEdits"]));
            assert_eq!(
                AgentKind::CodeBuddy
                    .resume_command("cb-2", Some(&launch))
                    .as_deref(),
                Some("codebuddy --model m-1 --permission-mode acceptEdits --resume cb-2"),
                "launch argv: {launch:?}"
            );
        }

        let ephemeral = argv(&["codebuddy", "-p", "--no-session-persistence"]);
        assert_eq!(
            AgentKind::CodeBuddy.resume_command("cb-1", Some(&ephemeral)),
            None,
            "nothing was saved, so there is nothing to reopen"
        );
    }

    #[test]
    fn oh_my_pi_resume_use_its_own_flags() {
        let argv = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert_eq!(
            AgentKind::OhMyPi.resume_command("s-1", None).as_deref(),
            Some("omp --resume s-1")
        );
        assert_eq!(
            AgentKind::OhMyPi
                .resume_command(
                    "s-2",
                    Some(&argv(&["omp", "--session", "s-1", "--model", "opus"]))
                )
                .as_deref(),
            Some("omp --model opus --resume s-2"),
            "--session is a third spelling of --resume and sheds with it"
        );
        assert_eq!(
            AgentKind::OhMyPi
                .resume_command(
                    "s-3",
                    Some(&argv(&["omp", "--session-dir", "/w/.sessions"]))
                )
                .as_deref(),
            Some("omp --session-dir /w/.sessions --resume s-3"),
            "--session-dir is a different flag and rides along"
        );

        // `--no-session` means the run never persisted one, so there is
        // nothing to resume from and Oh My Pi rejects `--fork` outright.
        for id in ["s-4"] {
            assert_eq!(
                AgentKind::OhMyPi.resume_command(id, Some(&argv(&["omp", "--no-session"]))),
                None
            );
        }
    }

    #[test]
    fn newly_wired_agents_resume_the_way_their_own_cli_spells_it() {
        let argv = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        for (agent, id, want) in [
            (
                AgentKind::Droid,
                "session-abc",
                "droid --resume session-abc",
            ),
            (AgentKind::Qwen, "q-1", "qwen --resume q-1"),
            (AgentKind::Auggie, "a-1", "auggie --resume a-1"),
            (
                AgentKind::Goose,
                "20260213_9",
                "goose session --resume --session-id 20260213_9",
            ),
            (
                AgentKind::Hermes,
                "20260812_213234_5de948",
                "hermes chat --resume 20260812_213234_5de948",
            ),
            (AgentKind::Vibe, "v-1", "vibe --resume v-1"),
            (
                AgentKind::Antigravity,
                "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
                "agy --conversation a1b2c3d4-e5f6-7890-abcd-ef1234567890",
            ),
        ] {
            assert_eq!(
                agent.resume_command(id, None).as_deref(),
                Some(want),
                "{} resumes with the wrong command",
                agent.slug()
            );
        }

        // A subcommand-addressed session leaves nothing in `stale` to strip, so
        // the prefix has to be dropped structurally — otherwise the launch flags
        // go down with it.
        assert_eq!(
            AgentKind::Amp
                .resume_command(
                    "T-2",
                    Some(&argv(&[
                        "amp",
                        "threads",
                        "continue",
                        "T-1",
                        "--dangerously-allow-all",
                    ]))
                )
                .as_deref(),
            Some("amp threads continue T-2 --dangerously-allow-all")
        );
        assert_eq!(
            AgentKind::Goose
                .resume_command(
                    "20260213_9",
                    Some(&argv(&["goose", "session", "--resume", "--name", "old"]))
                )
                .as_deref(),
            Some("goose session --resume --session-id 20260213_9")
        );
        assert_eq!(
            AgentKind::Auggie
                .resume_command(
                    "a-2",
                    Some(&argv(&["auggie", "session", "resume", "a-1", "--verbose"]))
                )
                .as_deref(),
            Some("auggie --verbose --resume a-2")
        );
        assert_eq!(
            AgentKind::Droid
                .resume_command(
                    "s-2",
                    Some(&argv(&["droid", "--fork", "s-1", "--auto", "low"]))
                )
                .as_deref(),
            Some("droid --auto low --resume s-2")
        );

        // `--id` is an alias of `--session-id` and `-n` of `--name`, and the
        // three share one exclusive clap group — any of them surviving next to
        // the `--session-id` the command appends would fail to parse.
        assert_eq!(
            AgentKind::Goose
                .resume_command(
                    "20260213_9",
                    Some(&argv(&["goose", "s", "--resume", "--id", "20260101_1"]))
                )
                .as_deref(),
            Some("goose session --resume --session-id 20260213_9")
        );
        assert_eq!(
            AgentKind::Goose
                .resume_command(
                    "20260213_9",
                    Some(&argv(&["goose", "session", "-r", "-n", "old"]))
                )
                .as_deref(),
            Some("goose session --resume --session-id 20260213_9")
        );
        // Qwen rejects `--session-id` alongside `--resume`; Vibe spells
        // `--continue` as `-c` too.
        assert_eq!(
            AgentKind::Qwen
                .resume_command("q-2", Some(&argv(&["qwen", "--session-id", "old"])))
                .as_deref(),
            Some("qwen --resume q-2")
        );
        assert_eq!(
            AgentKind::Vibe
                .resume_command("v-2", Some(&argv(&["vibe", "-c"])))
                .as_deref(),
            Some("vibe --resume v-2")
        );

        // Nothing was persisted, so there is nothing to resume or fork.
        for id in ["a-1"] {
            assert_eq!(
                AgentKind::Auggie
                    .resume_command(id, Some(&argv(&["auggie", "--dont-save-session"]))),
                None
            );
        }
        // "If false, chat history is not saved and --continue/--resume will
        // not work" — so neither resume nor fork is offered.
        let no_recording = argv(&["qwen", "--no-chat-recording"]);
        assert_eq!(
            AgentKind::Qwen.resume_command("q-1", Some(&no_recording)),
            None
        );
    }

    #[test]
    fn the_python_easter_egg_is_not_a_coding_agent() {
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["python3", "-m", "antigravity"])),
            None
        );
        assert_eq!(
            AgentKind::detect_from_argv(&argv(&["agy"])),
            Some(AgentKind::Antigravity)
        );
    }

    fn overrides(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_launch_is_the_bare_binary_unless_overridden() {
        let none = HashMap::new();
        assert_eq!(AgentKind::Claude.launch_command(&none), "claude");
        assert_eq!(AgentKind::Codex.launch_command(&none), "codex");
        assert_eq!(AgentKind::Cursor.launch_command(&none), "cursor-agent");
        assert_eq!(AgentKind::Antigravity.launch_command(&none), "agy");
        assert_eq!(AgentKind::QoderCli.launch_command(&none), "qoder");

        let set = overrides(&[
            ("claude", "  claude --dangerously-skip-permissions "),
            // Keys are read the way `from_slug` reads them.
            ("Codex", "codex --model o3"),
            // A blank entry is no override at all.
            ("gemini", "   "),
        ]);
        assert_eq!(
            AgentKind::Claude.launch_command(&set),
            "claude --dangerously-skip-permissions"
        );
        assert_eq!(AgentKind::Codex.launch_command(&set), "codex --model o3");
        assert_eq!(AgentKind::Gemini.launch_command(&set), "gemini");
        assert_eq!(AgentKind::Aider.launch_command(&set), "aider");
    }

    #[test]
    fn every_agent_launches_as_a_name_it_is_detected_by() {
        let none = HashMap::new();
        for agent in AgentKind::ALL {
            let argv = command_argv(&agent.launch_command(&none));
            assert_eq!(
                AgentKind::detect_from_argv(&argv),
                Some(agent),
                "{agent:?} would launch as something detection does not know"
            );
        }
    }

    #[test]
    fn a_wrapper_named_by_a_launch_override_is_detected_as_its_agent() {
        let aliases = launch_aliases(&overrides(&[("claude", "FOO=1 cc --fast")]));
        // Run as a binary, and run as a script under its interpreter.
        for run in [
            argv(&["cc", "--fast"]),
            argv(&["/Users/me/bin/cc", "--fast"]),
            argv(&["/bin/bash", "/Users/me/bin/cc", "--fast"]),
            argv(&["node", "/Users/me/bin/cc.js", "--fast"]),
        ] {
            assert_eq!(
                AgentKind::detect_from_argv_with(&run, &aliases),
                Some(AgentKind::Claude),
                "{run:?}"
            );
        }
        // Without the override the same wrapper is nobody.
        assert_eq!(
            AgentKind::detect_from_argv_with(&argv(&["cc", "--fast"]), &HashMap::new()),
            None
        );
    }

    #[test]
    fn a_launch_override_never_maps_an_interpreter_or_a_real_agent_name() {
        let aliases = launch_aliases(&overrides(&[
            ("claude", "npx @anthropic-ai/claude-code"),
            ("codex", "bash -lc codex"),
            // Already detected as itself; mapping it would add nothing.
            ("gemini", "gemini --yolo"),
            ("not-an-agent", "cc"),
        ]));
        assert!(aliases.is_empty(), "{aliases:?}");
        // A shell running something else is still nobody.
        assert_eq!(
            AgentKind::detect_from_argv_with(
                &argv(&["bash", "./build.sh"]),
                &launch_aliases(&overrides(&[("claude", "cc")]))
            ),
            None
        );
    }
}

pub trait AgentStateExt {
    fn apply_event(&mut self, request: &ReportAgentEventRequest);
}
impl AgentStateExt for AgentSessionState {
    fn apply_event(&mut self, request: &ReportAgentEventRequest) {
        let agent = self;
        let kind = request.event();
        if agent.status.is_none() {
            agent.status = Some(AgentStatus::Idle as i32);
        }
        let before = agent.status;
        agent.hook_reported = true;
        if let Some(kind) = request.agent {
            agent.kind = Some(kind);
        }
        if let Some(session) = request.session_id.as_ref() {
            agent.session_id = Some(session.clone());
        }
        if let Some(settings) = &request.settings {
            let current = agent.settings.get_or_insert_with(AgentSettings::default);
            if settings.model.is_some() {
                current.model = settings.model.clone();
            }
            if settings.permission_mode.is_some() {
                current.permission_mode = settings.permission_mode.clone();
            }
            if settings.effort.is_some() {
                current.effort = settings.effort.clone();
            }
        }
        match kind {
            AgentEventKind::SessionStart | AgentEventKind::SessionEnd => {
                agent.status = Some(AgentStatus::Idle as i32);
                agent.message = None;
            }
            AgentEventKind::PromptSubmit => {
                agent.status = Some(AgentStatus::Working as i32);
                agent.message = None;
            }
            AgentEventKind::PermissionRequest | AgentEventKind::QuestionAsked => {
                agent.status = Some(AgentStatus::Waiting as i32);
                agent.message = request.message.clone();
            }
            AgentEventKind::Notification => {
                if agent.status == Some(AgentStatus::Working as i32) {
                    agent.status = Some(AgentStatus::Waiting as i32);
                    agent.message = request.message.clone();
                }
            }
            AgentEventKind::ToolComplete => {
                agent.tool_completions += 1;
                if agent.status == Some(AgentStatus::Waiting as i32) {
                    agent.status = Some(AgentStatus::Working as i32);
                    agent.message = None;
                }
            }
            AgentEventKind::Stop => {
                if agent.status != Some(AgentStatus::Done as i32) {
                    agent.completed_turns += 1;
                }
                agent.status = Some(AgentStatus::Done as i32);
                agent.message = request.message.clone();
            }
            AgentEventKind::Unspecified => unreachable!(),
        }
        if before != agent.status {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            agent.status_since = Some(pbjson_types::Timestamp {
                seconds: now.as_secs() as i64,
                nanos: now.subsec_nanos() as i32,
            });
        }
    }
}
