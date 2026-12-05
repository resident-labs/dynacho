#!/bin/sh
set -eu
root=${0%/*}
sid=fixture-native-$$
while IFS= read -r line; do
    printf '{"fixture_native":"%s",%s\n' "$sid" "${line#\{}" >> "$root/acp-wire.jsonl"
    id=${line#*\"id\":}
    id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*) result='{"protocolVersion":1}' ;;
        *'"method":"session/new"'*) result=$(printf '{"sessionId":"%s"}' "$sid") ;;
        *'"method":"session/set_config_option"'*) result='{}' ;;
        *'"method":"session/prompt"'*)
            case "${HOME##*/}:$line" in
                acp-codemode-fixture:*ACP-Quota-41*)
                    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":429,"message":"Fixture quota reached. Resets in 8h."}}\n' "$id"
                    continue ;;
            esac
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Fixture answered."}}}}\n' "$sid"
            result='{"stopReason":"end_turn"}' ;;
        *)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Unexpected fixture method"}}\n' "$id"
            continue ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
