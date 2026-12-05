#!/bin/sh
set -eu
root=${0%/*}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$root/acp-wire.jsonl"
    id=${line#*\"id\":}
    id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*) result='{"protocolVersion":1}' ;;
        *'"method":"session/new"'*)
            if test -f "$root/first-handle"; then
                result='{"sessionId":"forced-cancel-fresh"}'
            else
                : > "$root/first-handle"
                result='{"sessionId":"forced-cancel-owner"}'
            fi ;;
        *'"method":"session/resume"'*|*'"method":"session/set_config_option"'*) result='{}' ;;
        *'"method":"session/cancel"'*) continue ;;
        *'"method":"session/prompt"'*)
            : > "$root/seen-prompt"
            case "$line" in
                *'Unconfirmed-Stop-93."}'*) continue ;;
            esac
            sid=${line#*\"sessionId\":\"}
            sid=${sid%%\"*}
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Fixture accepted the prompt."}}}}\n' "$sid"
            case "$line" in
                *'Force-Cancel-94."}'*) continue ;;
            esac
            result='{"stopReason":"end_turn"}' ;;
        *) exit 1 ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
