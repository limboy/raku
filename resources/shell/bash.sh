if [ "${RAKU_BASH_LOGIN:-0}" = "1" ]; then
  [ -r /etc/profile ] && . /etc/profile
  if [ -r "$HOME/.bash_profile" ]; then
    . "$HOME/.bash_profile"
  elif [ -r "$HOME/.bash_login" ]; then
    . "$HOME/.bash_login"
  elif [ -r "$HOME/.profile" ]; then
    . "$HOME/.profile"
  fi
else
  [ -r /etc/bash.bashrc ] && . /etc/bash.bashrc
  [ -r "$HOME/.bashrc" ] && . "$HOME/.bashrc"
fi

{
  if [ "${RAKU_SHELL_INTEGRATION:-1}" != "0" ]; then
    __raku_cmd_active=0
    __raku_in_prompt_cmd=1

    __raku_prev_debug_trap=""
    __raku_raw_debug_trap="$(trap -p DEBUG 2>/dev/null || true)"
    if [ -n "$__raku_raw_debug_trap" ]; then
      trap - DEBUG
      __raku_extract_trap() {
        if [ "$1" = "--" ]; then
          __raku_prev_debug_trap="$2"
        else
          __raku_prev_debug_trap="$1"
        fi
      }
      eval "__raku_extract_trap ${__raku_raw_debug_trap#trap }"
      unset -f __raku_extract_trap
    fi
    unset __raku_raw_debug_trap
    case "$__raku_prev_debug_trap" in
      *__raku_debug_hook*) __raku_prev_debug_trap="" ;;
    esac

    __raku_set_rc() {
      return "$1"
    }

    __raku_urlencode_path() {
      local LC_ALL=C
      local raw="$1" out="" i ch hex=""
      for (( i = 0; i < ${#raw}; i++ )); do
        ch="${raw:i:1}"
        case "$ch" in
          [A-Za-z0-9._~/-]) out+="$ch" ;;
          *)
            printf -v hex '%%%02X' "'$ch"
            out+="$hex"
            ;;
        esac
      done
      printf '%s' "$out"
    }

    __raku_prompt_pre() {
      local ec=$?
      __raku_in_prompt_cmd=1
      if [ "${__raku_cmd_active:-0}" = "1" ]; then
        printf '\e]133;D;%s\a' "$ec"
        __raku_cmd_active=0
      fi
      local enc
      enc="$(__raku_urlencode_path "$PWD")"
      printf '\e]7;file://%s%s\a' "${HOSTNAME:-localhost}" "$enc"
      printf '\e]133;A\a\e]133;B\a'
      return "$ec"
    }

    __raku_prompt_post() {
      local ec=$?
      __raku_in_prompt_cmd=0
      return "$ec"
    }

    __raku_debug_hook() {
      local ec=$?
      case "${BASH_COMMAND:-}" in
        __raku_prompt_pre|__raku_prompt_pre\ *|__raku_prompt_post|__raku_prompt_post\ *)
          __raku_in_prompt_cmd=1
          return "$ec"
          ;;
      esac
      if [ "${__raku_in_prompt_cmd:-0}" = "0" ] && [ "${__raku_cmd_active:-0}" = "0" ]; then
        __raku_cmd_active=1
        printf '\e]133;C\a'
      fi
      if [ -n "${__raku_prev_debug_trap:-}" ]; then
        __raku_set_rc "$ec"
        eval "$__raku_prev_debug_trap"
      fi
      return "$ec"
    }

    if declare -p PROMPT_COMMAND >/dev/null 2>&1 && [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a "* ]]; then
      PROMPT_COMMAND=(__raku_prompt_pre "${PROMPT_COMMAND[@]}" __raku_prompt_post)
    elif [ -n "${PROMPT_COMMAND:-}" ]; then
      __raku_pc="${PROMPT_COMMAND}"
      while :; do
        case "$__raku_pc" in
          [[:space:]]*|";"*) __raku_pc="${__raku_pc#?}" ;;
          *) break ;;
        esac
      done
      while :; do
        case "$__raku_pc" in
          *[[:space:]]|*";") __raku_pc="${__raku_pc%?}" ;;
          *) break ;;
        esac
      done
      if [ -n "$__raku_pc" ]; then
        PROMPT_COMMAND=$'__raku_prompt_pre\n'"$__raku_pc"$'\n__raku_prompt_post'
      else
        PROMPT_COMMAND=$'__raku_prompt_pre\n__raku_prompt_post'
      fi
      unset __raku_pc
    else
      PROMPT_COMMAND=$'__raku_prompt_pre\n__raku_prompt_post'
    fi

    trap '__raku_debug_hook' DEBUG
  fi
} 2>/dev/null || true
