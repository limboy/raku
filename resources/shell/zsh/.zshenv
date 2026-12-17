__raku_self_zdotdir="$ZDOTDIR"
__raku_user_zdotdir="${RAKU_ORIG_ZDOTDIR:-$HOME}"
if [[ -n "$__raku_user_zdotdir" && -r "$__raku_user_zdotdir/.zshenv" ]]; then
  builtin source "$__raku_user_zdotdir/.zshenv"
fi
if [[ -n "${ZDOTDIR:-}" && "$ZDOTDIR" != "$__raku_self_zdotdir" ]]; then
  export RAKU_ORIG_ZDOTDIR="$ZDOTDIR"
fi
export ZDOTDIR="$__raku_self_zdotdir"
unset __raku_self_zdotdir __raku_user_zdotdir
