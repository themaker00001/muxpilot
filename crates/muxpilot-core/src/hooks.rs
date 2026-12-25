//! Non-invasive OSC 133 shell integration snippets for bash, zsh, and fish.
//!
//! Emits standard FinalTerm / OSC 133 markers (`A` prompt, `B` input,
//! `C` command start, `D;<code>` command finished) so the pane shows *only*
//! the bare command while `muxpilot` captures exact exit codes and timing.

/// Shell snippet that enables OSC 133 hooks inside an interactive `bash` pane.
#[must_use]
pub fn bash_osc133_init() -> &'static str {
    concat!(
        "export PAGER=cat GIT_PAGER=cat; ",
        "set +H; ",
        "__mp_boot=0; ",
        "__mp_in_cmd=0; ",
        "__mp_precmd() { ",
        "local ec=$?; ",
        "if [ \"$__mp_boot\" = \"1\" ]; then printf '\\033]133;D;%s\\007' \"$ec\"; else __mp_boot=1; fi; ",
        "__mp_in_cmd=0; ",
        "printf '\\033]133;A\\007'; ",
        "}; ",
        "__mp_preexec() { ",
        "if [ \"${BASH_SUBSHELL:-0}\" = \"0\" ] && [ \"$__mp_in_cmd\" = \"0\" ] && [ \"$BASH_COMMAND\" != \"__mp_precmd\" ]; then ",
        "__mp_in_cmd=1; printf '\\033]133;C\\007'; fi; ",
        "}; ",
        "PROMPT_COMMAND='__mp_precmd'; ",
        "trap '__mp_preexec' DEBUG; ",
        "PS1='\\w $ \\[\\033]133;B\\007\\]'"
    )
}

/// Shell snippet that enables OSC 133 hooks inside an interactive `zsh` pane.
#[must_use]
pub fn zsh_osc133_init() -> &'static str {
    concat!(
        "export PAGER=cat GIT_PAGER=cat; ",
        "unsetopt CORRECT CORRECT_ALL BANG_HIST 2>/dev/null; ",
        "PROMPT_EOL_MARK=''; ",
        "__mp_in_cmd=0; ",
        "__mp_precmd() { local ec=$?; if [[ $__mp_in_cmd -eq 1 ]]; then printf '\\033]133;D;%d\\007' $ec; __mp_in_cmd=0; fi; printf '\\033]133;A\\007'; }; ",
        "__mp_preexec() { __mp_in_cmd=1; printf '\\033]133;C\\007'; }; ",
        "autoload -Uz add-zsh-hook; add-zsh-hook precmd __mp_precmd; add-zsh-hook preexec __mp_preexec; ",
        "PROMPT='%~ %% %{\\033]133;B\\007%}'"
    )
}

/// Shell snippet that enables OSC 133 hooks inside an interactive `fish` pane.
#[must_use]
pub fn fish_osc133_init() -> &'static str {
    concat!(
        "set -gx PAGER cat; set -gx GIT_PAGER cat; ",
        "function __mp_prompt --on-event fish_prompt; ",
        "set -l ec $status; ",
        "if test \"$__mp_in_cmd\" = \"1\"; printf '\\033]133;D;%d\\007' $ec; set -g __mp_in_cmd 0; end; ",
        "printf '\\033]133;A\\007'; ",
        "end; ",
        "function __mp_preexec --on-event fish_preexec; ",
        "set -g __mp_in_cmd 1; printf '\\033]133;C\\007'; ",
        "end"
    )
}

/// Return the appropriate OSC 133 setup command for a shell executable name.
#[must_use]
pub fn osc133_setup_for_shell(shell: &str) -> Option<&'static str> {
    let base = shell.rsplit('/').next().unwrap_or(shell).trim_start_matches('-');
    match base {
        "bash" => Some(bash_osc133_init()),
        "zsh" => Some(zsh_osc133_init()),
        "fish" => Some(fish_osc133_init()),
        _ => None,
    }
}
