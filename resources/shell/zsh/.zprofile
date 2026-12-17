__raku_user_zdotdir="${RAKU_ORIG_ZDOTDIR:-$HOME}"
if [[ -n "$__raku_user_zdotdir" && -r "$__raku_user_zdotdir/.zprofile" ]]; then
  builtin source "$__raku_user_zdotdir/.zprofile"
fi
unset __raku_user_zdotdir
