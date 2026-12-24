__raku_self_zdotdir="$ZDOTDIR"
__raku_user_zdotdir="${RAKU_ORIG_ZDOTDIR:-$HOME}"
if [[ -n "${RAKU_ORIG_ZDOTDIR:-}" ]]; then
  export ZDOTDIR="$RAKU_ORIG_ZDOTDIR"
else
  unset ZDOTDIR
fi
unset RAKU_ORIG_ZDOTDIR
if [[ -n "$__raku_self_zdotdir" && "${HISTFILE:-}" == "$__raku_self_zdotdir/.zsh_history" ]]; then
  HISTFILE="${__raku_user_zdotdir}/.zsh_history"
fi
if [[ -n "$__raku_user_zdotdir" && -r "$__raku_user_zdotdir/.zshrc" ]]; then
  builtin source "$__raku_user_zdotdir/.zshrc"
fi
unset __raku_self_zdotdir __raku_user_zdotdir

{
  if [[ "${RAKU_SHELL_INTEGRATION:-1}" != "0" ]]; then
    __raku_cmd_active=0

    __raku_urlencode_path() {
      emulate -L zsh
      local LC_ALL=C
      local i ch hex="" out=""
      local raw="$1"
      for (( i = 1; i <= ${#raw}; i++ )); do
        ch="${raw[i]}"
        case "$ch" in
          [A-Za-z0-9._~/-]) out+="$ch" ;;
          *)
            builtin printf -v hex '%%%02X' "'$ch"
            out+="$hex"
            ;;
        esac
      done
      REPLY="$out"
    }

    __raku_precmd_end() {
      local __raku_exit=$?
      if (( __raku_cmd_active )); then
        builtin printf '\e]133;D;%s\a' "$__raku_exit"
        __raku_cmd_active=0
      fi
      return "$__raku_exit"
    }

    __raku_precmd_prompt() {
      local __raku_exit=$?
      local REPLY=""
      __raku_urlencode_path "$PWD"
      builtin printf '\e]7;file://%s%s\a' "${HOST:-localhost}" "$REPLY"
      builtin printf '\e]133;A\a\e]133;B\a'
      return "$__raku_exit"
    }

    __raku_preexec() {
      __raku_cmd_active=1
      builtin printf '\e]133;C\a'
    }

    builtin autoload -Uz add-zsh-hook
    precmd_functions=(__raku_precmd_end ${precmd_functions:#__raku_precmd_end})
    add-zsh-hook precmd __raku_precmd_prompt
    add-zsh-hook preexec __raku_preexec
  fi
} 2>/dev/null || true
