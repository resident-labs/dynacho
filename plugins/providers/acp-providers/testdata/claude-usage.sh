#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"req_init","response":{}}}\n'
      ;;
    *'"subtype":"get_usage"'*)
      if [ -f "$CLAUDE_CONFIG_DIR/no-usage-reply" ]; then
        continue
      fi
      if [ -z "$CLAUDE_CONFIG_DIR" ] || [ "$DISABLE_AUTOUPDATER" != "1" ] || [ "$DISABLE_TELEMETRY" != "1" ] || [ -n "${CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC:-}" ]; then
        printf '{"type":"control_response","response":{"subtype":"error","request_id":"req_usage","error":"bad env"}}\n'
      else
        printf '{"type":"control_response","response":{"subtype":"success","request_id":"req_usage","response":{"subscription_type":"max","rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":22,"resets_at":"2026-12-07T15:00:00Z"},"seven_day":{"utilization":40,"utilization_precise":40.5,"resets_at":"2026-12-07T21:59:59.814979+00:00"},"seven_day_opus":{"utilization":15,"resets_at":"2026-12-07T21:59:59Z"},"seven_day_sonnet":null,"extra_usage":{"is_enabled":true,"monthly_limit":10000,"used_credits":2500,"utilization":25}}}}}\n'
      fi
      ;;
  esac
done
# Exercise backpressure after EOF: the probe must read more than a pipe buffer.
dd if=/dev/zero bs=65536 count=64 2>/dev/null || exit 1
: > "$CLAUDE_CONFIG_DIR/probe-finished"
