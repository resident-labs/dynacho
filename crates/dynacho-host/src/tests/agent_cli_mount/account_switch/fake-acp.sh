#!/bin/sh
set -eu
root=${0%/*}
account=${HOME##*/}
case "$account" in
    switch-account-a|switch-account-b) ;;
    *) exit 64 ;;
esac
printf '%s\n' "$account" >> "$root/acp-launches"
sid=native-$account
while IFS= read -r line; do
    printf '{"account":"%s",%s\n' "$account" "${line#\{}" >> "$root/acp-wire.jsonl"
    id=${line#*\"id\":}
    id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*)
            result='{"protocolVersion":1}' ;;
        *'"method":"session/new"'*)
            if [ -f "$root/$account.session-created" ]; then
                sid="native-$account-$$"
            fi
            : > "$root/$account.session-created"
            result=$(printf '{"sessionId":"%s"}' "$sid") ;;
        *'"method":"session/set_config_option"'*)
            result='{}' ;;
        *'"method":"session/prompt"'*)
            case "$sid:$line" in
                native-switch-account-a:*Quota-73*)
                    IFS= read -r refusal < "$root/acp-refusal.json"
                    printf '{"jsonrpc":"2.0","id":%s,"error":%s}\n' "$id" "$refusal"
                    continue ;;
                native-switch-account-a:*Quota-Warning-74*)
                    text='⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 131h52m30s.' ;;
                *) text="Answered on $account." ;;
            esac
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$sid" "$text"
            result='{"stopReason":"end_turn"}' ;;
        *)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Unexpected fixture method"}}\n' "$id"
            continue ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
