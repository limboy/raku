#!/bin/sh
case "$1" in
    --help)
        printf '%s\n' '--safe-mode --forward-subagent-text'
        exit 0
        ;;
esac
printf '%s\n' "$@" > arguments.txt
while IFS= read -r line; do
    printf '%s\n' "$line" >> requests.jsonl
    case "$line" in
        *'"subtype":"initialize"'*)
            printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"raku-initialize","response":{"claude_code_version":"2.1.340","commands":[{"name":"review","description":"Review code","argumentHint":"[path]"}],"capabilities":["rewind_replaces_restart_v1"]}}}'
            ;;
        *'"request_id":"raku-flag-settings-probe"'*)
            printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"raku-flag-settings-probe","response":{}}}'
            printf '%s\n' '{"type":"system","subtype":"commands_changed","commands":[{"name":"ready","description":"Bridge ready","builtin":true}]}'
            ;;
        *'"type":"user"'*)
            printf '%s\n' '{"type":"result","is_error":false}'
            ;;
    esac
done
