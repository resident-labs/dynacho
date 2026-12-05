#!/bin/sh
set -eu
native=vibe-fixture-$$
log=${0%/*}/vibe-probe.jsonl

rpc() {
    printf 'Authorization: %s\n' "$auth" | curl -q --silent --show-error \
        --noproxy '*' --proto '=http' --max-time 5 -H @- \
        -H 'Content-Type: application/json' --data-binary "$1" \
        --write-out '\n{"status":%{http_code}}\n' "$url" |
        jq -sc '.[0] + .[1]'
}

list_tools() {
    rpc '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' |
        jq -c '{status, names: [.result.tools[]?.name] | sort}'
}

while IFS= read -r frame; do
    method=$(printf '%s' "$frame" | jq -er '.method')
    id=$(printf '%s' "$frame" | jq -ec '.id')
    case "$method" in
        initialize) result='{"protocolVersion":1}' ;;
        session/new|session/resume)
            server=$(printf '%s' "$frame" | jq -ec '.params.mcpServers | select(length == 1) | .[0]')
            url=$(printf '%s' "$server" | jq -er '.url')
            case "${url%%\?*}" in
                http://127.0.0.1:*/mcp/*/sandbox) ;;
                *) exit 1 ;;
            esac
            port=${url#http://127.0.0.1:}
            case "${port%%/*}" in
                ''|*[!0-9]*) exit 1 ;;
            esac
            auth=$(printf '%s' "$server" |
                jq -er '[.headers[] | select(.name | ascii_downcase == "authorization") | .value] | select(length == 1) | .[0] | select(startswith("Bearer "))')
            if command -v sha256sum >/dev/null 2>&1; then
                digest=$(printf '%s' "$auth" | sha256sum)
            else
                digest=$(printf '%s' "$auth" | shasum -a 256)
            fi
            printf '%s' "$server" | jq -c \
                --arg method "$method" --arg native "$native" --arg account "${VIBE_HOME##*/}" \
                --arg fingerprint "${digest%% *}" --argjson catalog "$(list_tools)" \
                '{method:$method, native:$native, account:$account, fingerprint:$fingerprint, catalog:$catalog, endpoint:.url, transport:.type, server:.name}' >> "$log"
            result=$(jq -cn --arg native "$native" '{sessionId:$native}') ;;
        session/set_config_option)
            printf '%s' "$frame" | jq -c --arg native "$native" '
                select(.params.configId == "agent") | {method, native:$native, agent:.params.value}
            ' >> "$log"
            result='{}' ;;
        session/prompt)
            seen=$(rpc '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"session","arguments":{"action":"list"}}}' |
                jq -c '{status, is_error:.result.isError, denied:(.error.message // "" | contains("not declared"))}')
            printf '%s' "$frame" | jq -c --arg native "$native" --argjson catalog "$(list_tools)" --argjson direct "$seen" '
                ([.params.prompt[] | .text // ""] | join("\n")) as $text |
                {method, native:$native, session_id:.params.sessionId, catalog:$catalog, direct_call:$direct,
                 reason:($text | contains("The CLI tool selection changed.")),
                 ordinary_current:($text | split("\n\nUser message:\n")[-1] | [scan("Vibe-Toggle-Off-19[.]")] | length)}
            ' >> "$log"
            sid=$(printf '%s' "$frame" | jq -er '.params.sessionId')
            jq -cn --arg sid "$sid" '{jsonrpc:"2.0", method:"session/update", params:{sessionId:$sid, update:{sessionUpdate:"agent_message_chunk",content:{type:"text",text:"Fixture answered."}}}}'
            result='{"stopReason":"end_turn"}' ;;
        *) exit 1 ;;
    esac
    jq -cn --argjson id "$id" --argjson result "$result" '{jsonrpc:"2.0", id:$id, result:$result}'
done
