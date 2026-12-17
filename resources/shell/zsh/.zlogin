__raku_user_zdotdir="${RAKU_ORIG_ZDOTDIR:-$HOME}"
if [[ -n "${RAKU_ORIG_ZDOTDIR:-}" ]]; then
  export ZDOTDIR="$RAKU_ORIG_ZDOTDIR"
else
  unset ZDOTDIR
fi
unset RAKU_ORIG_ZDOTDIR
if [[ -n "$__raku_user_zdotdir" && -r "$__raku_user_zdotdir/.zlogin" ]]; then
  builtin source "$__raku_user_zdotdir/.zlogin"
fi
unset __raku_user_zdotdir
