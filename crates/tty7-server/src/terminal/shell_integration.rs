use base64::Engine as _;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const ZSH_INTEGRATION: &str = r#"
# --- tty7 shell integration (zsh) ---
if [[ -o interactive ]] && [[ -z "$TTY7_SHELL_INTEGRATION" ]]; then
  export TTY7_SHELL_INTEGRATION=1

  __tty7_osc() { builtin printf '\e]%s\a' "$1"; }

  # Vi mode links the `main` keymap to `viins` (`bindkey -A viins main`);
  # emacs mode links it to `emacs`. The link survives plugins like
  # zsh-vi-mode that rebind `^[` to their own widgets, so it beats sniffing
  # the Esc widget name.
  __tty7_report_edit_mode() {
    if [[ "$(builtin bindkey -lL main)" == *viins* ]]; then
      __tty7_osc "133;V;1"
    else
      __tty7_osc "133;V;0"
    fi
  }

  # OSC 7: report the working directory so the app tracks it precisely (used for
  # opening new tabs / splits in the same place). The daemon percent-DECODES the
  # payload (OSC 7 carries a file: URI), so a literal `%` in the path must be
  # escaped as %25 or a dir like `/tmp/a%20b` would decode to `/tmp/a b`.
  __tty7_report_cwd() { builtin printf '\e]7;file://%s%s\a' "${HOST:-localhost}" "${PWD//\%/%25}"; }

  # D (command finished + its exit code) gets its own hook, *prepended* to
  # precmd_functions rather than bundled into __tty7_precmd below: the app only
  # switches back to prompt-editing when D arrives, so every hook that runs
  # before it is a window where keystrokes go raw to the PTY, get kernel-echoed
  # into the grid, and bait zsh's PROMPT_SP into leaving a stray `char + %` line.
  # The user's precmd chain (git-status prompts, conda, …) can take hundreds of
  # ms — D must not wait for it.
  __tty7_precmd_d() {
    local ret=$?
    if [[ -n "$__tty7_cmd_active" ]]; then
      __tty7_osc "133;D;$ret"
      unset __tty7_cmd_active
    fi
  }

  # The rest of the prompt bookkeeping runs right before the prompt is drawn,
  # *after* the user's hooks: report cwd, then open a fresh prompt (A).
  __tty7_precmd() {
    __tty7_report_cwd
    __tty7_report_edit_mode
    __tty7_osc "133;A"
    # Prompt-end marker (B): emitted at the very end of the prompt — exactly where
    # input begins — by living in PS1 (wrapped in %{...%} so zsh excludes it from
    # prompt width). We (re)append it here in precmd rather than once at load,
    # because prompt frameworks (powerlevel10k / starship / oh-my-zsh) rebuild
    # PS1 in their own precmd and would otherwise drop it. This precmd runs last
    # (added after the user's), and the sentinel check keeps a static PS1 from
    # accumulating duplicate markers.
    [[ "$PS1" != *$'\e]133;B\a'* ]] && PS1="$PS1"$'%{\e]133;B\a%}'
  }

  # preexec runs after the user hits Enter, before the command runs: mark the
  # start of command output (C). We track an "active" flag so the very first
  # prompt (no command yet) doesn't emit a bogus D. The C mark carries the
  # submitted line ($1), truncated (detection only reads the front) and with
  # the bytes that would break OSC framing or the daemon's percent-decode
  # escaped (% ESC BEL CR NL) — the coding-agent detection input on Windows,
  # where ConPTY has no process table to poll (see core::cli_agent).
  __tty7_preexec() {
    __tty7_cmd_active=1
    local cmd=$1
    cmd=${cmd[1,512]}
    cmd=${cmd//\%/%25}
    cmd=${cmd//;/%3B}
    cmd=${cmd//$'\e'/%1B}
    cmd=${cmd//$'\a'/%07}
    cmd=${cmd//$'\r'/%0D}
    cmd=${cmd//$'\n'/%0A}
    __tty7_osc "133;C;cmdline_url=$cmd"
  }

  autoload -Uz add-zsh-hook
  add-zsh-hook precmd __tty7_precmd
  add-zsh-hook preexec __tty7_preexec
  # add-zsh-hook can only append, and the user's hooks are all registered by now
  # (their .zshrc ran before this file) — prepend the D emitter by hand so it's
  # the first thing to run when a command exits. Users who define a classic
  # `precmd()` function still get ahead of us (zsh calls it before the array);
  # that's out of reach without wrapping their function.
  precmd_functions=(__tty7_precmd_d $precmd_functions)

  # Startup kept ZDOTDIR aimed at our throwaway redirector dir so zsh read every
  # one of our startup files. Now they've all run, point it back at the user's
  # real config dir for the live session: tools that resolve state via
  # ${ZDOTDIR:-$HOME} *at runtime* (compinit's .zcompdump, lazily-compiled plugin
  # caches) — and a nested plain `zsh` — must land in the user's dir, not our
  # empty temp one. One-shot: fires on the first precmd, then removes itself.
  __tty7_restore_zdotdir() {
    ZDOTDIR=${TTY7_USER_ZDOTDIR:-$HOME}
    add-zsh-hook -d precmd __tty7_restore_zdotdir
    unfunction __tty7_restore_zdotdir
  }
  add-zsh-hook precmd __tty7_restore_zdotdir
fi
# --- end tty7 shell integration ---
"#;

const FISH_INTEGRATION: &str = r#"
# --- tty7 shell integration (fish) ---
# Guard on *emptiness* (`test -z`), not definedness (`set -q`): `setup()` resets the
# sentinel to an empty-but-exported "" at each spawn boundary, and fish reports an
# empty exported var as *set*, so `not set -q` would skip the install on every fish
# launch (OSC 133 never arms). `-z` matches the zsh/bash guards and the empty reset —
# it installs once for a fresh top-level shell while an inherited `1` still blocks it.
if status is-interactive; and test -z "$TTY7_SHELL_INTEGRATION"
  set -gx TTY7_SHELL_INTEGRATION 1

  function __tty7_osc
    printf '\e]%s\a' $argv[1]
  end

  function __tty7_report_edit_mode
    switch $fish_key_bindings
      case '*vi*'
        __tty7_osc "133;V;1"
      case '*'
        __tty7_osc "133;V;0"
    end
  end

  # The daemon percent-decodes the OSC 7 payload; escape literal `%` as %25 so
  # a path like /tmp/a%20b round-trips instead of decoding to /tmp/a b.
  function __tty7_report_cwd
    printf '\e]7;file://%s%s\a' (hostname) (string replace --all '%' '%25' -- $PWD)
  end

  # The C mark carries the submitted line, truncated and with the bytes that
  # would break OSC framing or the daemon's percent-decode escaped (% ESC BEL
  # CR NL) — the Windows agent-detection input (see core::cli_agent). fish
  # command substitution splits output on newlines, so a multi-line command
  # arrives as a list; the final `string join` re-joins it with the escaped
  # newline. `%` must be escaped first (the other escapes introduce `%`).
  function __tty7_preexec --on-event fish_preexec
    set -g __tty7_cmd_active 1
    set -l cmd (string sub -l 512 -- $argv[1] | string replace -a '%' '%25' | string replace -a ';' '%3B' | string replace -a \e '%1B' | string replace -a \a '%07' | string replace -a \r '%0D' | string join '%0A')
    __tty7_osc "133;C;cmdline_url=$cmd"
  end

  # Runs on the fish_prompt *event*, which fires before fish calls the
  # fish_prompt *function* to render the prompt text — i.e. exactly where A
  # (prompt start) belongs.
  function __tty7_precmd --on-event fish_prompt
    set -l ret $status
    if set -q __tty7_cmd_active
      __tty7_osc "133;D;$ret"
      set -e __tty7_cmd_active
    end
    __tty7_report_cwd
    __tty7_report_edit_mode
    __tty7_osc "133;A"
  end

  functions -c fish_prompt __tty7_original_fish_prompt
  function fish_prompt
    __tty7_original_fish_prompt
    __tty7_osc "133;B"
  end
end
# --- end tty7 shell integration ---
"#;

const BASH_INTEGRATION: &str = r#"
# --- tty7 shell integration (bash) ---
if [[ $- == *i* ]] && [[ -z "$TTY7_SHELL_INTEGRATION" ]]; then
  export TTY7_SHELL_INTEGRATION=1

  __tty7_osc() { builtin printf '\e]%s\a' "$1"; }
  # `bind -v` reports readline's actual editing mode; `[[ -o vi ]]` misses
  # vi mode configured only in ~/.inputrc (`set editing-mode vi` flips
  # readline without setting the shell option).
  __tty7_report_edit_mode() {
    if [[ "$(builtin bind -v 2>/dev/null)" == *"set editing-mode vi"* ]]; then
      __tty7_osc "133;V;1"
    else
      __tty7_osc "133;V;0"
    fi
  }
  # Escape literal `%` as %25 — the daemon percent-decodes the OSC 7 payload.
  #
  # Under Git Bash (msys) `$PWD` is an msys path — `/c/Users/x`, and `/tmp` for
  # mounts with no drive at all. The daemon runs Windows-side, where `/c/Users/x`
  # is not absolute but *drive-relative*, so it resolves to a bogus `C:\c\Users\x`
  # (see `pane::strip_uri_drive_slash`, which only un-prefixes `/C:/…`). `pwd -W`
  # is msys's own translation to the real Windows path, and it resolves mounts
  # that have a real backing directory (`/tmp` -> `C:/Users/x/AppData/Local/Temp`).
  # It has no leading slash, so add one to make it the absolute-path shape a
  # file: URI expects.
  #
  # For msys-only virtual mounts (`/proc`, `/dev`) there *is* no Windows path
  # and `pwd -W` is the identity, so require a drive letter and stay silent
  # otherwise — a `/proc` payload would land as drive-relative `C:\proc` and
  # fail the next spawn, whereas reporting nothing leaves the daemon holding
  # the last usable cwd. Testing the shape beats testing for a leading slash,
  # which cannot tell a translated path from an untranslated one.
  #
  # The branch is resolved once at install time; the `$(…)` inside still forks
  # per prompt (~6.8 ms under msys, vs ~0.3 ms for the plain `$PWD` path), which
  # is the price of a correct path and only paid by Git Bash panes.
  if [[ "$OSTYPE" == msys* || "$OSTYPE" == cygwin* ]]; then
    __tty7_report_cwd() {
      local d
      d="$(builtin pwd -W 2>/dev/null)" || return 0
      [[ "$d" == ?:* ]] || return 0
      builtin printf '\e]7;file://%s/%s\a' "${HOSTNAME:-localhost}" "${d//\%/%25}"
    }
  else
    __tty7_report_cwd() { builtin printf '\e]7;file://%s%s\a' "${HOSTNAME:-localhost}" "${PWD//\%/%25}"; }
  fi

  # Own hook for D, prepended to precmd_functions (same rationale as the zsh
  # path): the app flips back to prompt-editing on D, so it must fire the
  # instant the command exits, not after the user's precmd functions.
  __tty7_precmd_d() {
    local ret=$?
    if [[ -n "$__tty7_cmd_active" ]]; then
      __tty7_osc "133;D;$ret"
      unset __tty7_cmd_active
    fi
    return $ret
  }

  __tty7_precmd() {
    local ret=$?
    __tty7_report_cwd
    __tty7_report_edit_mode
    __tty7_osc "133;A"
    # Prompt-end marker (B), wrapped in \[...\] so readline excludes it from the
    # prompt's on-screen width. Re-appended every precmd (like the zsh path)
    # since prompt frameworks that rebuild PS1 in their own precmd would
    # otherwise drop it; the case-check keeps a static PS1 from accumulating
    # duplicates.
    case "$PS1" in
      *'\[\033]133;B\a\]'*) ;;
      *) PS1="$PS1"'\[\033]133;B\a\]' ;;
    esac
    return $ret
  }

  # The C mark carries the submitted line ($1, from bash-preexec), truncated
  # and escaped the same way as the zsh path — the Windows agent-detection
  # input (git-bash; see core::cli_agent).
  __tty7_preexec() {
    __tty7_cmd_active=1
    local cmd=${1:0:512}
    cmd=${cmd//\%/%25}
    cmd=${cmd//;/%3B}
    cmd=${cmd//$'\e'/%1B}
    cmd=${cmd//$'\a'/%07}
    cmd=${cmd//$'\r'/%0D}
    cmd=${cmd//$'\n'/%0A}
    __tty7_osc "133;C;cmdline_url=$cmd"
  }

  if [[ -z "${bash_preexec_imported:-}" ]]; then
    # --- vendored from bash-preexec.sh (https://github.com/rcaloras/bash-preexec, MIT) ---
    bash_preexec_imported="defined"
    __bp_imported="$bash_preexec_imported"

    __bp_last_ret_value="$?"
    BP_PIPESTATUS=("${PIPESTATUS[@]}")
    __bp_last_argument_prev_command="$_"
    __bp_inside_precmd=0
    __bp_inside_preexec=0
    __bp_preexec_interactive_mode=""
    __bp_install_string=$'__bp_trap_string="$(trap -p DEBUG)"\ntrap - DEBUG\n__bp_install'

    declare -a precmd_functions
    declare -a preexec_functions

    __bp_require_not_readonly() {
      local var
      for var; do
        if ! ( unset "$var" 2> /dev/null ); then
          echo "bash-preexec requires write access to ${var}" >&2
          return 1
        fi
      done
    }

    __bp_trim_whitespace() {
      local var=${1:?} text=${2:-}
      text="${text#"${text%%[![:space:]]*}"}"
      text="${text%"${text##*[![:space:]]}"}"
      printf -v "$var" '%s' "$text"
    }

    __bp_sanitize_string() {
      local var=${1:?} text=${2:-} sanitized
      __bp_trim_whitespace sanitized "$text"
      sanitized=${sanitized%;}
      sanitized=${sanitized#;}
      __bp_trim_whitespace sanitized "$sanitized"
      printf -v "$var" '%s' "$sanitized"
    }

    __bp_interactive_mode() { __bp_preexec_interactive_mode="on"; }

    __bp_precmd_invoke_cmd() {
      __bp_last_ret_value="$?" BP_PIPESTATUS=("${PIPESTATUS[@]}")
      if (( __bp_inside_precmd > 0 )); then return; fi
      local __bp_inside_precmd=1
      local precmd_function
      for precmd_function in "${precmd_functions[@]}"; do
        if type -t "$precmd_function" 1>/dev/null; then
          __bp_set_ret_value "$__bp_last_ret_value" "$__bp_last_argument_prev_command"
          "$precmd_function"
        fi
      done
      __bp_set_ret_value "$__bp_last_ret_value"
    }

    __bp_set_ret_value() { return ${1:+"$1"}; }

    __bp_in_prompt_command() {
      local prompt_command_array IFS=$'\n;'
      read -rd '' -a prompt_command_array <<< "${PROMPT_COMMAND[*]:-}"
      local trimmed_arg
      __bp_trim_whitespace trimmed_arg "${1:-}"
      local command trimmed_command
      for command in "${prompt_command_array[@]:-}"; do
        __bp_trim_whitespace trimmed_command "$command"
        if [[ "$trimmed_command" == "$trimmed_arg" ]]; then return 0; fi
      done
      return 1
    }

    __bp_preexec_invoke_exec() {
      __bp_last_argument_prev_command="${1:-}"
      if (( __bp_inside_preexec > 0 )); then return; fi
      local __bp_inside_preexec=1
      if [[ ! -t 1 && -z "${__bp_delay_install:-}" ]]; then return; fi
      if [[ -n "${COMP_LINE:-}" ]]; then return; fi
      if [[ -n "${READLINE_LINE+x}" ]]; then return; fi
      if [[ -z "${__bp_preexec_interactive_mode:-}" ]]; then
        return
      else
        if [[ 0 -eq "${BASH_SUBSHELL:-}" ]]; then
          __bp_preexec_interactive_mode=""
        fi
      fi
      if __bp_in_prompt_command "${BASH_COMMAND:-}"; then
        __bp_preexec_interactive_mode=""
        return
      fi
      local this_command
      this_command=$(
        export LC_ALL=C
        HISTTIMEFORMAT='' builtin history 1 | sed '1 s/^ *[0-9][0-9]*[* ] //'
      )
      # Command lifecycle marks must still work when history is disabled.
      this_command=${this_command:-$BASH_COMMAND}
      local preexec_function
      local preexec_function_ret_value
      local preexec_ret_value=0
      for preexec_function in "${preexec_functions[@]:-}"; do
        if type -t "$preexec_function" 1>/dev/null; then
          __bp_set_ret_value "${__bp_last_ret_value:-}"
          "$preexec_function" "$this_command"
          preexec_function_ret_value="$?"
          if [[ "$preexec_function_ret_value" != 0 ]]; then
            preexec_ret_value="$preexec_function_ret_value"
          fi
        fi
      done
      __bp_set_ret_value "$preexec_ret_value" "$__bp_last_argument_prev_command"
    }

    __bp_install() {
      if [[ "${PROMPT_COMMAND[*]:-}" == *"__bp_precmd_invoke_cmd"* ]]; then return 1; fi
      trap '__bp_preexec_invoke_exec "$_"' DEBUG
      local prior_trap
      prior_trap=$(sed "s/[^']*'\(.*\)'[^']*/\1/" <<<"${__bp_trap_string:-}")
      unset __bp_trap_string
      if [[ -n "$prior_trap" ]]; then
        eval '__bp_original_debug_trap() {
          '"$prior_trap"'
        }'
        preexec_functions+=(__bp_original_debug_trap)
      fi
      if [[ -n "${__bp_enable_subshells:-}" ]]; then
        set -o functrace > /dev/null 2>&1
        shopt -s extdebug > /dev/null 2>&1
      fi;
      local existing_prompt_command
      printf -v existing_prompt_command '%s\n' "${PROMPT_COMMAND[@]:-}"
      existing_prompt_command="${existing_prompt_command//$__bp_install_string/:}"
      existing_prompt_command="${existing_prompt_command//$'\n':$'\n'/$'\n'}"
      existing_prompt_command="${existing_prompt_command//$'\n':;/$'\n'}"
      __bp_sanitize_string existing_prompt_command "$existing_prompt_command"
      if [[ "${existing_prompt_command:-:}" == ":" ]]; then
        existing_prompt_command=
      fi
      # Scalar assignment to an array only replaces [0]; discard the old elements.
      unset PROMPT_COMMAND
      PROMPT_COMMAND='__bp_precmd_invoke_cmd'
      PROMPT_COMMAND+=${existing_prompt_command:+$'\n'$existing_prompt_command}
      if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
        PROMPT_COMMAND+=('__bp_interactive_mode')
      else
        PROMPT_COMMAND+=$'\n__bp_interactive_mode'
      fi
      precmd_functions+=(precmd)
      preexec_functions+=(preexec)
      __bp_precmd_invoke_cmd
      __bp_interactive_mode
    }

    __bp_install_after_session_init() {
      __bp_require_not_readonly PROMPT_COMMAND HISTCONTROL HISTTIMEFORMAT || return
      local sanitized_prompt_command
      printf -v sanitized_prompt_command '%s\n' "${PROMPT_COMMAND[@]:-}"
      __bp_sanitize_string sanitized_prompt_command "$sanitized_prompt_command"
      unset PROMPT_COMMAND
      if [[ -n "$sanitized_prompt_command" ]]; then
        PROMPT_COMMAND=${sanitized_prompt_command}$'\n'
      fi;
      PROMPT_COMMAND+=${__bp_install_string}
    }
    # --- end vendored bash-preexec.sh ---

    __bp_install_after_session_init
  fi

  # D first (before any user precmds bash-preexec already knows about), the
  # prompt bookkeeping last — mirroring the zsh registration order.
  precmd_functions=(__tty7_precmd_d "${precmd_functions[@]}")
  precmd_functions+=(__tty7_precmd)
  preexec_functions+=(__tty7_preexec)
fi
# --- end tty7 shell integration ---
"#;

const POWERSHELL_INTEGRATION: &str = r#"
# --- tty7 shell integration (PowerShell) ---
if (-not $env:TTY7_SHELL_INTEGRATION) {
  $env:TTY7_SHELL_INTEGRATION = '1'

  $global:__Tty7Esc = [char]0x1b
  $global:__Tty7Bel = [char]0x07
  # Whatever prompt the user's profile settled on; we call through to it.
  $global:__Tty7OrigPrompt = $function:prompt
  # Gates the D marker so the first prompt (no command yet) emits no bogus exit.
  $global:__Tty7CmdActive = $false

  # OSC 7 needs the host name on every platform; COMPUTERNAME is Windows-only.
  $global:__Tty7Host = [Environment]::MachineName

  function global:prompt {
    # $? first: an assignment sets $? to true, so read it before anything else.
    $ok = $?
    $lastExit = $LASTEXITCODE

    if ($global:__Tty7CmdActive) {
      $global:__Tty7CmdActive = $false
      # $? is the reliable success signal; $LASTEXITCODE can be stale, so only
      # trust it when $? already says the command failed.
      $code = if ($ok) { 0 } elseif ($lastExit) { $lastExit } else { 1 }
      Write-Host -NoNewline "$($global:__Tty7Esc)]133;D;$code$($global:__Tty7Bel)"
    }

    # Report cwd for real filesystem locations only.
    if ($PWD.Provider.Name -eq 'FileSystem') {
      # OSC 7 cwd. Escape a literal % as %25 (the daemon percent-decodes the
      # payload) and use forward slashes. Force one leading slash so a Windows
      # drive path (`C:/…`) becomes `/C:/…` — the absolute-path shape the URI
      # expects — while a POSIX path keeps its single slash instead of doubling it.
      $p = $PWD.ProviderPath.Replace('%', '%25').Replace([IO.Path]::DirectorySeparatorChar, [char]'/')
      if (-not $p.StartsWith('/')) { $p = '/' + $p }
      Write-Host -NoNewline "$($global:__Tty7Esc)]7;file://$($global:__Tty7Host)$p$($global:__Tty7Bel)"
    }

    # Restore the captured status so the user's own prompt sees the real result,
    # then re-restore $LASTEXITCODE afterwards in case the prompt clobbered it.
    $global:LASTEXITCODE = $lastExit
    if (-not $ok) { Write-Error '' -ErrorAction Ignore }
    $base = & $global:__Tty7OrigPrompt
    if ($base -is [array]) { $base = $base -join [char]0x0a }
    $global:LASTEXITCODE = $lastExit

    "$($global:__Tty7Esc)]133;A$($global:__Tty7Bel)$base$($global:__Tty7Esc)]133;B$($global:__Tty7Bel)"
  }

  # C (command output begins): wrap PSReadLine's line reader. Force-load the
  # module first so the function exists even if the host hasn't imported it yet;
  # all best-effort (an empty Enter submits no command, so it arms nothing).
  Import-Module PSReadLine -ErrorAction SilentlyContinue
  if ((Test-Path Function:\PSConsoleHostReadLine) -and -not $global:__Tty7ReadLineWrapped) {
    $global:__Tty7ReadLineWrapped = $true
    $global:__Tty7OrigReadLine = $function:global:PSConsoleHostReadLine
    function global:PSConsoleHostReadLine {
      $line = & $global:__Tty7OrigReadLine
      if (-not [string]::IsNullOrWhiteSpace($line)) {
        $global:__Tty7CmdActive = $true
        # Carry the submitted line on the C mark (tty7 extension): the daemon
        # detects coding agents from it on Windows, where ConPTY exposes no
        # foreground process group to read an argv from. Truncated (detection
        # only reads the front) and percent-encoded so the payload can't carry
        # a raw `;`, ESC or BEL into the OSC framing. The cut can split a
        # surrogate pair, and a lone high surrogate makes EscapeDataString
        # throw on .NET Framework (PS 5.1) — inside this wrapper that would
        # swallow the submitted line, so drop it and keep the whole mark
        # best-effort: a plain `C` still flips the prompt state.
        $cmd = if ($line.Length -gt 512) { $line.Substring(0, 512) } else { $line }
        if ([char]::IsHighSurrogate($cmd[$cmd.Length - 1])) {
          $cmd = $cmd.Substring(0, $cmd.Length - 1)
        }
        try {
          $cmd = [Uri]::EscapeDataString($cmd)
          Write-Host -NoNewline "$($global:__Tty7Esc)]133;C;cmdline_url=$cmd$($global:__Tty7Bel)"
        } catch {
          Write-Host -NoNewline "$($global:__Tty7Esc)]133;C$($global:__Tty7Bel)"
        }
      }
      $line
    }
  }
}
# --- end tty7 shell integration ---
"#;

const NUSHELL_INTEGRATION: &str = r#"
# --- tty7 shell integration (nushell) ---
# Guard on emptiness (`== ""`), not mere definedness, exactly like the other
# shells: setup() resets the sentinel to an empty-but-exported value at each
# spawn boundary, and a nested `nu` inherits the set `1` without re-installing.
if (($env.TTY7_SHELL_INTEGRATION? | default "") == "") {
  $env.TTY7_SHELL_INTEGRATION = "1"

  # tty7 restores the user's own config.nu at this placeholder — `source` is
  # evaluated at parse time, so the wrapper can only name a file that provably
  # exists; the Rust side resolves the path (the same resolution
  # `$nu.default-config-dir` performs) and substitutes a literal, or a no-op
  # line when there is no config.nu. The order is load-bearing: a config.nu
  # conventionally ends with a wholesale `$env.config = {...}` that would
  # clobber every hook added below, so the hooks must come after it.
  __TTY7_SOURCE_USER_CONFIG__

  # Hooks live in `$env.config.hooks` as lists. Ensure the skeleton exists
  # before appending to it — a minimal config, or none at all, leaves it
  # missing, and a bare assignment would error instead of creating it.
  if (($env.config.hooks? | default {}) | is-empty) {
    $env.config = ($env.config | upsert hooks { pre_prompt: [], pre_execution: [], env_change: {} })
  }

  $env.config.hooks.pre_prompt = ($env.config.hooks.pre_prompt | default [] | append {||
    # OSC 133 prompt-start (A) and the previous command's exit (D). D is gated
    # on a flag the pre_execution hook arms, so the very first prompt emits no
    # bogus exit status — the same rule every other integration follows.
    let __tty7_osc = {|__tty7_payload| print -n $"(ansi osc)($__tty7_payload)(char bel)" }
    if ($env.__tty7_cmd_active? | default false) {
      hide-env __tty7_cmd_active
      do $__tty7_osc $"133;D;($env.LAST_EXIT_CODE? | default 0)"
    }
    # OSC 7 cwd, so the daemon tracks the pane's directory across `cd`. The
    # payload is percent-decoded on the daemon side, so a literal `%` must be
    # escaped as %25, and a Windows drive path needs the leading slash that
    # makes `C:/…` an absolute URI path (`/C:/…`). Backslashes are separators
    # only on Windows — a Unix path may legally contain one, so that
    # translation is gated on the platform the way nu's own OSC 7 gates it.
    let __tty7_path = if (($nu.os-info.name? | default '') == 'windows') {
      ($env.PWD | str replace -a '\' '/' | str replace -a '%' '%25')
    } else {
      ($env.PWD | str replace -a '%' '%25')
    }
    let __tty7_path = if ($__tty7_path | str starts-with '/') { $__tty7_path } else { '/' + $__tty7_path }
    do $__tty7_osc $"7;file://($env.COMPUTERNAME? | default 'localhost')($__tty7_path)"
    do $__tty7_osc "133;A"
  })

  # OSC 133 command-output-begins (C) plus the flag that gates the D report.
  # Nushell's pre_execution hook receives no command text, so C carries no
  # payload — the daemon still flips to "command running" on the bare mark.
  $env.config.hooks.pre_execution = ($env.config.hooks.pre_execution | default [] | append {||
    $env.__tty7_cmd_active = true
    print -n $"(ansi osc)133;C(char bel)"
  })

  # OSC 133 prompt-end (B) must land after the very last prompt character, and
  # the only hook-shaped place Nushell runs at that point is prompt_indicator —
  # so wrap it, but only when the config defines one. A missing indicator is
  # the built-in default prompt's to render (recent Nushells draw it and their
  # own B mark themselves), and replacing it here would erase the glyph.
  if ((($env.config.prompt_indicator? | default null) | describe) != 'nothing') {
    let __tty7_orig_indicator = $env.config.prompt_indicator
    $env.config.prompt_indicator = {||
      let __tty7_ind = match ($__tty7_orig_indicator | describe) {
        'closure' => (do $__tty7_orig_indicator)
        _ => $__tty7_orig_indicator
      }
      $"($__tty7_ind)(ansi osc)133;B(char bel)"
    }
  }
}
# --- end tty7 shell integration ---
"#;

fn zsh_redirectors() -> [(&'static str, String); 4] {
    let redirect = |name: &str, tail: &str| {
        format!(
            "__tty7_ztmp=$ZDOTDIR\n\
             if [[ -n \"$TTY7_USER_ZDOTDIR\" ]]; then ZDOTDIR=$TTY7_USER_ZDOTDIR; else unset ZDOTDIR; fi\n\
             [[ -f \"${{ZDOTDIR:-$HOME}}/{name}\" ]] && source \"${{ZDOTDIR:-$HOME}}/{name}\"\n\
             {tail}ZDOTDIR=$__tty7_ztmp\n\
             unset __tty7_ztmp\n"
        )
    };
    [
        (
            ".zshenv",
            redirect(".zshenv", "export TTY7_USER_ZDOTDIR=${ZDOTDIR:-$HOME}\n"),
        ),
        (".zprofile", redirect(".zprofile", "")),
        (
            ".zshrc",
            format!("{}{ZSH_INTEGRATION}", redirect(".zshrc", "")),
        ),
        (".zlogin", redirect(".zlogin", "")),
    ]
}

pub struct Injection {
    pub env: HashMap<String, String>,
    pub args: Vec<String>,
    pub replaces_argv: bool,
    pub dir: Option<PathBuf>,
}

const ZDOTDIR_PREFIX: &str = "tty7-zdotdir-";

pub(crate) fn is_our_zdotdir(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(ZDOTDIR_PREFIX))
}

fn real_user_zdotdir() -> Option<String> {
    if let Ok(z) = std::env::var("TTY7_USER_ZDOTDIR") {
        if !z.is_empty() {
            return Some(z);
        }
    }
    std::env::var("ZDOTDIR")
        .ok()
        .filter(|z| !z.is_empty() && !is_our_zdotdir(z))
}

enum ShellKind {
    Zsh,
    Bash,
    Fish,
    PowerShell,
    Nushell,
}

fn shell_kind(program: Option<&str>) -> Option<ShellKind> {
    let owned = match program {
        Some(p) => p.to_string(),
        None => crate::shells::login_shell(),
    };
    let base = Path::new(&owned)
        .file_name()?
        .to_str()?
        .to_ascii_lowercase();
    match base.strip_suffix(".exe").unwrap_or(&base) {
        "zsh" => Some(ShellKind::Zsh),
        "bash" => Some(ShellKind::Bash),
        "fish" => Some(ShellKind::Fish),
        "powershell" | "pwsh" => Some(ShellKind::PowerShell),
        "nu" => Some(ShellKind::Nushell),
        _ => None,
    }
}

fn throwaway_dir(prefix: &str) -> Option<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut dir = tty7_common::paths::temp_dir();
    dir.push(format!("{prefix}{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn setup_zsh() -> Option<Injection> {
    let dir = throwaway_dir(ZDOTDIR_PREFIX)?;
    for (name, contents) in zsh_redirectors() {
        std::fs::write(dir.join(name), contents).ok()?;
    }

    let mut env = HashMap::new();
    if let Some(user_zdotdir) = real_user_zdotdir() {
        env.insert("TTY7_USER_ZDOTDIR".to_string(), user_zdotdir);
    }
    env.insert("ZDOTDIR".to_string(), dir.to_string_lossy().into_owned());

    Some(Injection {
        env,
        args: Vec::new(),
        replaces_argv: false,
        dir: Some(dir),
    })
}

fn setup_fish() -> Option<Injection> {
    Some(Injection {
        env: HashMap::new(),
        args: vec!["-C".to_string(), FISH_INTEGRATION.to_string()],
        replaces_argv: false,
        dir: None,
    })
}

fn setup_powershell() -> Option<Injection> {
    Some(Injection {
        env: HashMap::new(),
        args: vec![
            "-NoLogo".to_string(),
            "-NoExit".to_string(),
            "-EncodedCommand".to_string(),
            powershell_encoded_command(POWERSHELL_INTEGRATION),
        ],
        replaces_argv: false,
        dir: None,
    })
}

/// Nushell has no environment variable that redirects its config file the way
/// ZDOTDIR does for zsh, so the injection rides `--config` instead: a
/// throwaway config.nu that sources the user's real one and then appends the
/// OSC hooks. The `dir` is what makes the file disappear when the pane closes.
///
/// Trade-off, inherent to `--config`: `$nu.config-path` points at the wrapper,
/// so `config nu` inside the pane edits a file that vanishes with it. The zsh
/// path dodges the analogue by restoring ZDOTDIR after startup; Nushell's
/// `$nu.*` paths are immutable, so this is accepted rather than fought.
fn setup_nushell() -> Option<Injection> {
    let user_config = nushell_user_config_path();
    let dir = throwaway_dir("tty7-nu-")?;
    let config = dir.join("config.nu");
    std::fs::write(&config, nushell_config_script_with(user_config.as_deref())).ok()?;

    Some(Injection {
        env: HashMap::new(),
        args: vec![
            "--config".to_string(),
            config.to_string_lossy().into_owned(),
        ],
        replaces_argv: false,
        dir: Some(dir),
    })
}

/// The wrapper config.nu: the user's real config.nu sourced back in when it
/// exists, then the OSC hooks. `source` is a parse-time construct in Nushell —
/// it cannot be guarded at runtime or name a missing file — so the path is
/// resolved and substituted here, and a machine without a config.nu gets a
/// no-op line instead.
fn nushell_config_script_with(user_config: Option<&Path>) -> String {
    let source = match user_config {
        Some(path) => format!("source {}", nu_string_literal(&path.to_string_lossy())),
        None => "# no user config.nu to restore".to_string(),
    };
    NUSHELL_INTEGRATION.replace("__TTY7_SOURCE_USER_CONFIG__", &source)
}

/// Where nu would load its config.nu from. Only a file that exists comes
/// back — the wrapper's `source` cannot name one that is not there.
fn nushell_user_config_path() -> Option<PathBuf> {
    let config = nushell_config_dir()?.join("config.nu");
    config.is_file().then_some(config)
}

/// nu's own config directory, resolved the way nu resolves it. Getting this
/// wrong is silent and total: the wrapper reports "no config.nu to restore"
/// for a user who has one, and `nu --config` then replaces their config with
/// one that never sources it.
///
/// nu-path's `configurable_dir_path` consults `$XDG_CONFIG_HOME` on *every*
/// platform, Windows included, and only when it is non-empty **and** absolute;
/// anything else falls through to `dirs::config_dir()`.
fn nushell_config_dir() -> Option<PathBuf> {
    nushell_config_dir_from(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        platform_config_dir(),
    )
}

fn nushell_config_dir_from(
    xdg_config_home: Option<&std::ffi::OsStr>,
    platform_default: Option<PathBuf>,
) -> Option<PathBuf> {
    let base = match xdg_config_home {
        Some(xdg) if !xdg.is_empty() && Path::new(xdg).is_absolute() => PathBuf::from(xdg),
        _ => platform_default?,
    };
    Some(base.join("nushell"))
}

/// `dirs::config_dir()` — what nu falls back to. Note this is **not** where
/// tty7 keeps its own config (`~/.tty7`); nu follows the platform convention.
#[cfg(windows)]
fn platform_config_dir() -> Option<PathBuf> {
    // `dirs` asks Windows for FOLDERID_RoamingAppData; `%APPDATA%` is the
    // same directory in every environment tty7 can spawn a pane in.
    std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn platform_config_dir() -> Option<PathBuf> {
    Some(std::env::home_dir()?.join("Library/Application Support"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_config_dir() -> Option<PathBuf> {
    Some(std::env::home_dir()?.join(".config"))
}

/// A Nushell string literal for `path`. Single quotes are fully literal in
/// Nushell, so they are the default; a path that contains an apostrophe (legal
/// on Windows) falls back to double quotes with backslash escaping.
fn nu_string_literal(path: &str) -> String {
    if !path.contains('\'') {
        return format!("'{path}'");
    }
    let escaped = path
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$");
    format!("\"{escaped}\"")
}

fn powershell_encoded_command(script: &str) -> String {
    let utf16le: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(&utf16le)
}

fn bash_rcfile() -> String {
    format!(
        r#"
# Replays what a real *login* shell would have sourced, in the same order —
# necessary because tty7 spawns bash non-login (see shell_integration.rs) so
# that --rcfile is honored at all; bash silently ignores it for login shells.
#
# ~/.bashrc needs both halves of a rule that cannot be written as a static
# order, because the two shapes in the wild want opposite things:
#
#   * a ~/.bash_profile that forwards to ~/.bashrc (the common case, and what
#     every "put this in your .bash_profile" guide produces). Sourcing ~/.bashrc
#     again afterwards runs the user's whole file twice: banners print twice,
#     completions get sourced twice, anything appending to PROMPT_COMMAND stacks.
#   * a ~/.bash_profile that does *not* forward — written by someone whose
#     terminal spawns non-login shells, so ~/.bashrc always arrived on its own
#     and the profile only ever had to hold login-time settings. Dropping
#     ~/.bashrc from the chain would take that user's aliases, prompt and
#     completions away entirely.
#
# So watch instead of guess: wrap `source`/`.` for the length of the chain, note
# whether ~/.bashrc came through, and fill it in afterwards only if it did not.
# `~` is already expanded to $HOME by the time the wrapper sees $1, so matching
# on the trailing path component covers `. ~/.bashrc`, `source "$HOME/.bashrc"`
# and a spelled-out absolute path alike.
__tty7_bashrc=0
source() {{ case "${{1-}}" in */.bashrc|.bashrc) __tty7_bashrc=1;; esac; builtin source "$@"; }}
.() {{ case "${{1-}}" in */.bashrc|.bashrc) __tty7_bashrc=1;; esac; builtin . "$@"; }}
if [[ -f /etc/profile ]]; then source /etc/profile; fi
if [[ -f ~/.bash_profile ]]; then
  source ~/.bash_profile
elif [[ -f ~/.bash_login ]]; then
  source ~/.bash_login
elif [[ -f ~/.profile ]]; then
  source ~/.profile
fi
unset -f source .
if [[ $__tty7_bashrc == 0 && -f ~/.bashrc ]]; then source ~/.bashrc; fi
unset __tty7_bashrc
{BASH_INTEGRATION}"#
    )
}

fn bash_path(path: &Path) -> String {
    let s = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s
    }
}

fn setup_bash() -> Option<Injection> {
    let dir = throwaway_dir("tty7-bashrc-")?;
    let rcfile = dir.join("bashrc");
    std::fs::write(&rcfile, bash_rcfile()).ok()?;

    Some(Injection {
        env: HashMap::new(),
        args: vec!["--rcfile".to_string(), bash_path(&rcfile), "-i".to_string()],
        replaces_argv: true,
        dir: Some(dir),
    })
}

pub fn setup(program: Option<&str>, args: &[String]) -> Option<Injection> {
    let mut injection = match shell_kind(program)? {
        ShellKind::Zsh if args.is_empty() => setup_zsh(),
        ShellKind::Fish if args.is_empty() => setup_fish(),
        ShellKind::Bash
            if args
                .iter()
                .all(|arg| matches!(arg.as_str(), "-i" | "-l" | "-il" | "-li" | "--login")) =>
        {
            setup_bash()
        }
        ShellKind::PowerShell if args.is_empty() => setup_powershell(),
        ShellKind::Nushell if args.is_empty() => setup_nushell(),
        _ => None,
    }?;

    injection
        .env
        .insert("TTY7_SHELL_INTEGRATION".to_string(), String::new());

    Some(injection)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_mode_detection_survives_rebound_escape_and_inputrc() {
        assert!(
            ZSH_INTEGRATION.contains("bindkey -lL main"),
            "zsh edit-mode detection must key off the main keymap link"
        );
        assert!(ZSH_INTEGRATION.contains("viins"));
        assert!(
            BASH_INTEGRATION.contains("editing-mode vi"),
            "bash edit-mode detection must read readline's mode via bind -v"
        );
    }

    #[test]
    fn is_our_zdotdir_matches_only_our_prefix() {
        assert!(is_our_zdotdir("/tmp/tty7-zdotdir-1234-0"));
        assert!(is_our_zdotdir("tty7-zdotdir-x"));
        assert!(!is_our_zdotdir("/home/alice/.config/zsh"));
        assert!(!is_our_zdotdir("/tmp/other-zdotdir"));
        assert!(!is_our_zdotdir(""));
        assert!(!is_our_zdotdir("/tmp/not-tty7-zdotdir-1"));
    }

    fn parse_cwd(payload: &str) -> Option<PathBuf> {
        let size = tty7_proto::v1::TerminalSize {
            cols: Some(80),
            rows: Some(24),
            cell_w: 8,
            cell_h: 16,
        };
        let palette = tty7_ghostty::color_palette_default();
        let appearance = super::super::screen::Appearance {
            dark: true,
            foreground: palette[7],
            background: palette[0],
            cursor: palette[7],
            cursor_shape: tty7_ghostty::GHOSTTY_CURSOR_STYLE_BLOCK,
            cursor_blink: true,
            palette,
        };
        let mut screen = super::super::screen::Screen::new(&size, 100, appearance).unwrap();
        screen
            .terminal
            .write(format!("\x1b]{payload}\x07").as_bytes());
        screen.cwd(cfg!(windows)).unwrap().map(PathBuf::from)
    }

    #[test]
    fn shell_kind_maps_known_basenames() {
        assert!(matches!(shell_kind(Some("/bin/zsh")), Some(ShellKind::Zsh)));
        assert!(matches!(shell_kind(Some("zsh")), Some(ShellKind::Zsh)));
        assert!(matches!(
            shell_kind(Some("/bin/bash")),
            Some(ShellKind::Bash)
        ));
        assert!(matches!(
            shell_kind(Some("/usr/local/bin/fish")),
            Some(ShellKind::Fish)
        ));
        for prog in [
            "powershell.exe",
            "powershell",
            "pwsh",
            "pwsh.exe",
            "C:/Program Files/PowerShell/7/pwsh.exe",
            "PowerShell.EXE",
        ] {
            assert!(
                matches!(shell_kind(Some(prog)), Some(ShellKind::PowerShell)),
                "{prog} should map to PowerShell"
            );
        }
        for prog in ["nu", "nu.exe", "C:/Tools/nu.exe"] {
            assert!(
                matches!(shell_kind(Some(prog)), Some(ShellKind::Nushell)),
                "{prog} should map to Nushell"
            );
        }
        assert!(shell_kind(Some("/bin/sh")).is_none());
        assert!(shell_kind(Some("cmd.exe")).is_none());
    }

    #[test]
    fn shell_kind_strips_exe_for_non_powershell_shells() {
        for prog in [
            "C:/Program Files/Git/bin/bash.exe",
            "C:/msys64/usr/bin/bash.exe",
        ] {
            assert!(
                matches!(shell_kind(Some(prog)), Some(ShellKind::Bash)),
                "{prog} should map to Bash"
            );
        }
        for prog in ["bash.exe", "BASH.EXE", "bash"] {
            assert!(matches!(shell_kind(Some(prog)), Some(ShellKind::Bash)));
        }
    }

    #[test]
    fn bash_rcfile_path_uses_forward_slashes_on_windows() {
        let rendered = bash_path(Path::new(
            r"C:\Users\a\AppData\Local\Temp\tty7-bashrc-1-0\bashrc",
        ));
        if cfg!(windows) {
            assert_eq!(
                rendered,
                "C:/Users/a/AppData/Local/Temp/tty7-bashrc-1-0/bashrc"
            );
        }
        assert_eq!(
            bash_path(Path::new("/tmp/tty7-bashrc-1-0/bashrc")),
            "/tmp/tty7-bashrc-1-0/bashrc"
        );
    }

    #[test]
    fn zsh_redirectors_source_user_files_and_append_integration() {
        let files = zsh_redirectors();
        assert_eq!(files.len(), 4);
        let names: Vec<&str> = files.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, [".zshenv", ".zprofile", ".zshrc", ".zlogin"]);
        for (name, body) in &files {
            assert!(
                body.contains("$TTY7_USER_ZDOTDIR"),
                "{name} should reference the user's real ZDOTDIR"
            );
            assert!(body.contains(name), "{name} should source its own name");
            assert!(body.contains("source"), "{name} should source");
        }
        let zshrc = &files[2].1;
        assert!(zshrc.contains("__tty7_precmd"));
        assert!(zshrc.contains("133;A"));
        assert!(!files[0].1.contains("__tty7_precmd"));
    }

    #[test]
    fn zsh_redirectors_point_zdotdir_at_the_real_dir_only_while_sourcing() {
        for (name, body) in zsh_redirectors() {
            let save = body.find("__tty7_ztmp=$ZDOTDIR").expect("stashes our dir");
            let aim = body
                .find("ZDOTDIR=$TTY7_USER_ZDOTDIR")
                .expect("aims at the real dir");
            let source = body
                .find(&format!("source \"${{ZDOTDIR:-$HOME}}/{name}\""))
                .expect("sources the user's file");
            let restore = body
                .rfind("ZDOTDIR=$__tty7_ztmp")
                .expect("restores our dir");
            let unset = body
                .rfind("unset __tty7_ztmp")
                .expect("cleans up its scratch var");
            assert!(
                save < aim && aim < source && source < restore && restore < unset,
                "{name}: order must be stash → aim-at-real → source → restore-ours → unset"
            );
        }
    }

    #[test]
    fn zshenv_recaptures_a_user_relocated_zdotdir() {
        let files = zsh_redirectors();
        let zshenv = &files[0].1;
        let source = zshenv.find("source \"${ZDOTDIR:-$HOME}/.zshenv\"").unwrap();
        let recapture = zshenv
            .find("export TTY7_USER_ZDOTDIR=${ZDOTDIR:-$HOME}")
            .unwrap();
        let restore = zshenv.rfind("ZDOTDIR=$__tty7_ztmp").unwrap();
        assert!(
            source < recapture && recapture < restore,
            "recapture must run after sourcing the user's .zshenv, before we restore our dir"
        );
        for (name, body) in &files[1..] {
            assert!(
                !body.contains("export TTY7_USER_ZDOTDIR"),
                "{name} must not re-export TTY7_USER_ZDOTDIR"
            );
        }
    }

    #[test]
    fn zsh_integration_restores_real_zdotdir_after_startup() {
        assert!(ZSH_INTEGRATION.contains("__tty7_restore_zdotdir"));
        assert!(ZSH_INTEGRATION.contains("ZDOTDIR=${TTY7_USER_ZDOTDIR:-$HOME}"));
        assert!(
            ZSH_INTEGRATION.contains("add-zsh-hook -d precmd __tty7_restore_zdotdir"),
            "the restore hook must deregister itself so it runs exactly once"
        );
    }

    #[test]
    fn bash_rcfile_sources_user_config_then_appends_integration() {
        let rc = bash_rcfile();
        assert!(rc.contains("/etc/profile"));
        assert!(rc.contains("~/.bash_profile"));
        assert!(rc.contains("~/.bashrc"));
        assert!(rc.contains("__tty7"));
        assert!(rc.contains("133;"));
    }

    #[test]
    fn every_integration_guards_install_on_empty_sentinel() {
        for (shell, body) in [
            ("zsh", ZSH_INTEGRATION),
            ("bash", BASH_INTEGRATION),
            ("fish", FISH_INTEGRATION),
        ] {
            assert!(
                body.contains(r#"-z "$TTY7_SHELL_INTEGRATION""#),
                "{shell} integration must guard install on the sentinel being empty \
                 (matching setup()'s empty-string reset), not on its mere definedness",
            );
        }
        assert!(
            !FISH_INTEGRATION.contains("set -q TTY7_SHELL_INTEGRATION"),
            "fish must guard on emptiness (`test -z`), never `set -q`",
        );
    }

    #[test]
    fn d_emitter_is_prepended_ahead_of_user_precmd_hooks() {
        assert!(
            ZSH_INTEGRATION.contains("precmd_functions=(__tty7_precmd_d $precmd_functions)"),
            "zsh must prepend the D emitter (add-zsh-hook can only append)"
        );
        assert!(
            BASH_INTEGRATION
                .contains(r#"precmd_functions=(__tty7_precmd_d "${precmd_functions[@]}")"#),
            "bash must prepend the D emitter"
        );
        for (shell, body) in [
            ("zsh", ZSH_INTEGRATION),
            ("bash", BASH_INTEGRATION),
            ("fish", FISH_INTEGRATION),
        ] {
            assert_eq!(
                body.matches("133;D").count(),
                1,
                "{shell} must emit D from exactly one place"
            );
        }
    }

    #[test]
    fn every_cwd_report_escapes_literal_percent() {
        for (shell, body, escape) in [
            ("zsh", ZSH_INTEGRATION, r"${PWD//\%/%25}"),
            ("bash", BASH_INTEGRATION, r"${PWD//\%/%25}"),
            (
                "fish",
                FISH_INTEGRATION,
                "string replace --all '%' '%25' -- $PWD",
            ),
        ] {
            assert!(
                body.contains(escape),
                "{shell}'s OSC 7 reporter must %-escape the literal percent"
            );
            assert!(
                !body.contains(r#" "$PWD";"#),
                "{shell} must not emit the raw $PWD in its OSC 7 report"
            );
        }
        assert!(
            BASH_INTEGRATION.contains(r"${d//\%/%25}"),
            "bash's msys OSC 7 reporter must %-escape the literal percent too"
        );
    }

    #[test]
    fn bash_reports_a_windows_path_under_msys() {
        let s = BASH_INTEGRATION;
        assert!(
            s.contains(r#"if [[ "$OSTYPE" == msys* || "$OSTYPE" == cygwin* ]]"#),
            "bash must detect msys/cygwin to pick its cwd reporter"
        );
        assert!(
            s.contains("builtin pwd -W"),
            "bash's msys branch must translate the cwd with `pwd -W`"
        );
        assert!(
            s.contains(r#"file://%s/%s"#),
            "bash's msys branch must make the translated path URI-absolute"
        );
        assert!(
            s.contains(r#"[[ "$d" == ?:* ]] || return 0"#),
            "bash's msys branch must report nothing when `pwd -W` yields no drive"
        );
        assert!(
            !s.contains(r#"d="$PWD""#),
            "bash's msys branch must never fall back to the untranslated $PWD"
        );
    }

    #[test]
    fn msys_payload_round_trips_through_parse_osc7() {
        let parse =
            |payload: &str| parse_cwd(payload).unwrap_or_else(|| panic!("{payload} should parse"));
        for (translated, want) in [
            ("C:/Users/thoma/repo", "C:/Users/thoma/repo"),
            ("C:/", "C:/"),
            ("D:/work/a b", "D:/work/a b"),
            ("C:/tmp/a%25c", "C:/tmp/a%c"),
        ] {
            let got = parse(&format!("7;file://localhost/{translated}"));
            let want = if cfg!(windows) {
                PathBuf::from(want)
            } else {
                PathBuf::from(format!("/{want}"))
            };
            assert_eq!(got, want, "payload for {translated}");
        }

        if cfg!(windows) {
            let got = parse("7;file://localhost/c/Users/thoma");
            assert_ne!(got, PathBuf::from("C:/Users/thoma"));
            assert!(
                !got.is_absolute(),
                "{got:?} is drive-relative — Windows resolves it against the \
                 current drive, which is why it must never be emitted"
            );
        }
    }

    #[test]
    fn setup_fish_injects_startup_command_without_files() {
        let inj = setup_fish().expect("fish injection is infallible");
        assert_eq!(inj.args[0], "-C");
        assert!(inj.args[1].contains("__tty7"));
        assert!(inj.args[1].contains("133;"));
        assert!(inj.env.is_empty());
        assert!(!inj.replaces_argv);
        assert!(inj.dir.is_none());
    }

    #[test]
    fn setup_zsh_writes_redirectors_and_points_zdotdir_at_them() {
        let inj = setup_zsh().expect("zsh setup should succeed");
        let dir = inj.dir.clone().expect("zsh needs a throwaway dir");
        assert_eq!(
            inj.env.get("ZDOTDIR").map(String::as_str),
            Some(dir.to_string_lossy().as_ref())
        );
        assert!(!inj.replaces_argv);
        assert!(inj.args.is_empty());
        for (name, body) in zsh_redirectors() {
            let written = std::fs::read_to_string(dir.join(name)).expect("redirector written");
            assert_eq!(written, body);
        }
        assert!(is_our_zdotdir(&dir.to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_bash_writes_rcfile_and_forces_non_login() {
        let inj = setup_bash().expect("bash setup should succeed");
        let dir = inj.dir.clone().expect("bash needs a throwaway dir");
        assert_eq!(inj.args[0], "--rcfile");
        assert_eq!(inj.args[2], "-i");
        assert!(inj.replaces_argv);
        let rc = std::fs::read_to_string(&inj.args[1]).expect("rcfile written");
        assert_eq!(rc, bash_rcfile());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_dispatches_by_shell_and_sets_sentinel() {
        let inj = setup(Some("zsh"), &[]).expect("zsh setup");
        assert_eq!(
            inj.env.get("TTY7_SHELL_INTEGRATION").map(String::as_str),
            Some("")
        );
        if let Some(d) = inj.dir {
            let _ = std::fs::remove_dir_all(d);
        }

        let command = ["-c".to_owned(), "echo ok".to_owned()];
        assert!(setup(Some("zsh"), &command).is_none());

        let inj = setup(Some("fish"), &[]).expect("fish setup");
        assert!(inj.env.contains_key("TTY7_SHELL_INTEGRATION"));

        assert!(setup(Some("fish"), &command).is_none());

        let bash = if cfg!(windows) {
            "C:/Program Files/Git/bin/bash.exe"
        } else {
            "bash"
        };
        let inj = setup(Some(bash), &["-i".into(), "-l".into()]).expect("interactive bash setup");
        assert!(inj.replaces_argv);
        assert!(inj.env.contains_key("TTY7_SHELL_INTEGRATION"));
        if let Some(d) = inj.dir {
            let _ = std::fs::remove_dir_all(d);
        }

        assert!(setup(Some(bash), &command).is_none());

        let inj = setup(Some("powershell.exe"), &[]).expect("powershell setup");
        assert!(inj.env.contains_key("TTY7_SHELL_INTEGRATION"));
        assert!(inj.dir.is_none());
        assert!(!inj.replaces_argv);

        assert!(setup(Some("pwsh"), &["-File".into(), "script.ps1".into()]).is_none());

        let inj = setup(Some("nu.exe"), &[]).expect("nushell setup");
        assert!(inj.env.contains_key("TTY7_SHELL_INTEGRATION"));
        assert_eq!(inj.args[0], "--config");
        assert!(!inj.replaces_argv);
        if let Some(d) = inj.dir {
            let _ = std::fs::remove_dir_all(d);
        }

        assert!(setup(Some("nu.exe"), &command).is_none());

        assert!(setup(Some("/bin/sh"), &[]).is_none());
    }

    #[test]
    fn setup_powershell_injects_encoded_command_without_files() {
        let inj = setup_powershell().expect("powershell injection is infallible");
        assert_eq!(inj.args[0], "-NoLogo");
        assert_eq!(inj.args[1], "-NoExit");
        assert_eq!(inj.args[2], "-EncodedCommand");
        assert_eq!(inj.args.len(), 4);
        let b64 = &inj.args[3];
        assert!(
            b64.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'='),
            "encoded command must be pure base64"
        );
        assert_eq!(decode_utf16le_base64(b64), POWERSHELL_INTEGRATION);
        assert!(inj.env.is_empty());
        assert!(inj.dir.is_none());
        assert!(!inj.replaces_argv);
    }

    #[test]
    fn powershell_encoded_command_round_trips_utf16le() {
        let script = "Write-Host 'héllo ✓'";
        assert_eq!(
            decode_utf16le_base64(&powershell_encoded_command(script)),
            script
        );
    }

    pub(super) fn decode_utf16le_base64(b64: &str) -> String {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("valid Base64");
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect();
        String::from_utf16(&units).expect("valid UTF-16LE")
    }

    #[test]
    fn throwaway_dir_is_unique_per_call() {
        let a = throwaway_dir("tty7-test-").expect("dir a");
        let b = throwaway_dir("tty7-test-").expect("dir b");
        assert_ne!(a, b);
        assert!(
            a.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("tty7-test-")
        );
        assert!(a.is_dir() && b.is_dir());
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn setup_nushell_writes_config_and_points_at_it() {
        let inj = setup_nushell().expect("nushell setup should succeed");
        let dir = inj.dir.clone().expect("nushell needs a throwaway dir");
        assert_eq!(inj.args[0], "--config");
        assert_eq!(inj.args.len(), 2);
        let written = std::fs::read_to_string(&inj.args[1]).expect("config written");
        assert_eq!(
            written,
            nushell_config_script_with(nushell_user_config_path().as_deref())
        );
        assert!(inj.env.is_empty());
        assert!(!inj.replaces_argv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nushell_integration_emits_every_osc_133_mark_and_cwd() {
        let s = NUSHELL_INTEGRATION;
        for mark in ["133;A", "133;B", "133;C", "133;D;"] {
            assert!(s.contains(mark), "Nushell must emit {mark:?}");
        }
        assert!(s.contains("7;file://"));
        assert!(
            s.contains(r#"($nu.os-info.name? | default '') == 'windows'"#),
            "the backslash translation must be gated on Windows — a Unix path \
             may legally contain a literal backslash"
        );
        assert!(
            s.contains(r#"str replace -a '%' '%25'"#),
            "must percent-escape"
        );
        assert!(s.contains("__tty7_cmd_active"));
        assert!(s.contains("hide-env __tty7_cmd_active"));
        assert!(s.contains("prompt_indicator?"));
        assert!(
            s.contains(r##"($env.TTY7_SHELL_INTEGRATION? | default "") == """##),
            "must guard install on the sentinel being empty, like the other shells"
        );
    }

    #[test]
    fn nushell_config_script_substitutes_a_literal_source_or_a_noop() {
        let with = nushell_config_script_with(Some(Path::new(
            r"C:\Users\ann\AppData\Roaming\nushell\config.nu",
        )));
        assert!(with.contains("source 'C:\\Users\\ann\\AppData\\Roaming\\nushell\\config.nu'"));
        let source_at = with.find("source ").expect("sources the user config");
        let hooks_at = with.find("hooks.pre_prompt").expect("appends hooks");
        assert!(
            source_at < hooks_at,
            "the user config must be sourced before the hooks are appended"
        );

        let without = nushell_config_script_with(None);
        assert!(
            !without.contains("source '") && !without.contains("source \""),
            "no config.nu means nothing to source"
        );
        assert!(without.contains("no user config.nu to restore"));
        assert!(without.contains("hooks.pre_prompt"));
    }

    #[test]
    fn nu_string_literal_quotes_paths_for_the_wrapper() {
        assert_eq!(
            nu_string_literal(r"C:\Users\ann\nushell\config.nu"),
            r"'C:\Users\ann\nushell\config.nu'"
        );
        assert_eq!(
            nu_string_literal("/home/ann/.config/nushell/config.nu"),
            "'/home/ann/.config/nushell/config.nu'"
        );
        // An apostrophe (legal on Windows) forces the double-quoted fallback.
        assert_eq!(
            nu_string_literal(r"C:\it's\config.nu"),
            r#""C:\\it's\\config.nu""#
        );
        // Single quotes are fully literal in Nushell, so `$` needs no escaping
        // there; only an apostrophe forces the double-quoted fallback.
        assert_eq!(
            nu_string_literal(r"C:\a$b\config.nu"),
            r"'C:\a$b\config.nu'"
        );
        assert_eq!(
            nu_string_literal(r"C:\it's\$x\config.nu"),
            r#""C:\\it's\\\$x\\config.nu""#
        );
    }

    /// nu-path resolves the config dir from `$XDG_CONFIG_HOME` on every
    /// platform, but only when it is non-empty *and* absolute. Both halves are
    /// load-bearing: the original Windows arm ignored the variable outright,
    /// and the original non-Windows arm accepted a relative value nu rejects.
    #[test]
    fn nushell_config_dir_follows_nu_s_own_resolution_rules() {
        use std::ffi::OsStr;
        // `/x` is not absolute on Windows (no prefix), so the fixtures have to
        // be shaped for the host or the rule under test is never exercised.
        let abs_xdg = if cfg!(windows) { r"C:\xdg" } else { "/xdg" };
        let platform = || {
            Some(PathBuf::from(if cfg!(windows) {
                r"C:\platform"
            } else {
                "/platform"
            }))
        };
        let want = |base: &str| Some(PathBuf::from(base).join("nushell"));

        // Unset, empty, or relative: nu ignores it and takes the platform dir.
        for ignored in [None, Some(OsStr::new("")), Some(OsStr::new("relative/dir"))] {
            assert_eq!(
                nushell_config_dir_from(ignored, platform()),
                want(&platform().unwrap().to_string_lossy()),
                "XDG_CONFIG_HOME {ignored:?} must not displace the platform dir"
            );
        }

        // Non-empty and absolute: it wins, even where there is no platform dir.
        assert_eq!(
            nushell_config_dir_from(Some(OsStr::new(abs_xdg)), platform()),
            want(abs_xdg)
        );
        assert_eq!(
            nushell_config_dir_from(Some(OsStr::new(abs_xdg)), None),
            want(abs_xdg)
        );
        assert_eq!(nushell_config_dir_from(None, None), None);
    }

    /// The macOS half of the same rule, stated as itself: nu follows the
    /// platform convention there, which is *not* where tty7 keeps its own
    /// config (`~/.tty7`). Reading `~/.config/nushell` on a Mac finds
    /// nothing, and the wrapper then replaces a config it thinks is absent.
    #[cfg(target_os = "macos")]
    #[test]
    fn nushell_config_dir_is_application_support_on_macos() {
        let home = std::env::home_dir().expect("home directory");
        assert_eq!(
            platform_config_dir(),
            Some(home.join("Library/Application Support"))
        );
    }
}
