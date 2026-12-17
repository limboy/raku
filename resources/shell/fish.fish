begin
  if test "$RAKU_SHELL_INTEGRATION" = "0"
    return 0
  end

  set -g __raku_cmd_active 0

  function __raku_fish_preexec --on-event fish_preexec
    set -g __raku_cmd_active 1
    printf '\e]133;C\a'
  end

  function __raku_fish_postexec --on-event fish_postexec
    set -l ec $status
    if test "$__raku_cmd_active" = "1"
      set -g __raku_cmd_active 0
      printf '\e]133;D;%s\a' "$ec"
    end
  end

  function __raku_fish_prompt --on-event fish_prompt
    set -l host (hostname)
    printf '\e]7;file://%s%s\a' "$host" "$PWD"
    printf '\e]133;A\a\e]133;B\a'
  end
end 2>/dev/null; or true
