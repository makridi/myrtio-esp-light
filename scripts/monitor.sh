#!/usr/bin/env bash
set -euo pipefail

DEVICE_IP="${DEVICE_IP:-}"
MQTT_HOST="${MQTT_HOST:-}"
MQTT_PORT="${MQTT_PORT:-1883}"
MQTT_USER="${MQTT_USER:-}"
MQTT_PASS="${MQTT_PASS:-}"
MQTT_TOPIC="${MQTT_TOPIC:-myrtio/healthcheck}"
TIMEOUT_SECS="${TIMEOUT_SECS:-5}"
POLL_INTERVAL_SECS="${POLL_INTERVAL_SECS:-5}"
LOG_FILE="${LOG_FILE:-}"

usage() {
  cat <<'EOF'
Usage:
  DEVICE_IP=192.168.1.50 MQTT_HOST=192.168.1.2 ./scripts/monitor.sh

Optional env:
  MQTT_PORT=1883
  MQTT_USER=...
  MQTT_PASS=...
  MQTT_TOPIC=myrtio/healthcheck
  TIMEOUT_SECS=5
  POLL_INTERVAL_SECS=5
  LOG_FILE=./monitor.log
EOF
}

log() {
  local ts
  ts="$(date +"%Y-%m-%d %H:%M:%S")"
  if [[ -n "$LOG_FILE" ]]; then
    printf "%s %s\n" "$ts" "$*" | tee -a "$LOG_FILE"
  else
    printf "%s %s\n" "$ts" "$*"
  fi
}

if [[ -z "$DEVICE_IP" || -z "$MQTT_HOST" ]]; then
  usage
  exit 1
fi

run_check() {
  log "health: ping device ${DEVICE_IP}"
  ping_timeout_ms=$((TIMEOUT_SECS * 1000))
  if ping -c 1 -W "$ping_timeout_ms" "$DEVICE_IP" > /dev/null 2>&1; then
    log "health: wifi ok"
  else
    log "health: wifi fail"
    exit 2
  fi

  log "health: mqtt broker ${MQTT_HOST}:${MQTT_PORT}"
  payload="healthcheck-$(date +%s)"
  tmp_file="$(mktemp)"

  sub_cmd=(mqttx sub -h "$MQTT_HOST" -p "$MQTT_PORT" -t "$MQTT_TOPIC")
  pub_cmd=(mqttx pub -h "$MQTT_HOST" -p "$MQTT_PORT" -t "$MQTT_TOPIC" -m "$payload")
  if [[ -n "$MQTT_USER" ]]; then
    sub_cmd+=(-u "$MQTT_USER")
    pub_cmd+=(-u "$MQTT_USER")
  fi
  if [[ -n "$MQTT_PASS" ]]; then
    sub_cmd+=(-P "$MQTT_PASS")
    pub_cmd+=(-P "$MQTT_PASS")
  fi

  ("${sub_cmd[@]}" > "$tmp_file" 2>/dev/null) &
  sub_pid=$!
  sleep 0.2

  if ! "${pub_cmd[@]}" > /dev/null 2>&1; then
    kill "$sub_pid" 2>/dev/null || true
    rm -f "$tmp_file"
    log "health: mqtt publish failed"
    exit 3
  fi

  deadline=$((SECONDS + TIMEOUT_SECS))
  found=0
  while (( SECONDS < deadline )); do
    if grep -q "$payload" "$tmp_file"; then
      found=1
      break
    fi
    sleep 0.2
  done

  kill "$sub_pid" 2>/dev/null || true
  wait "$sub_pid" 2>/dev/null || true
  rm -f "$tmp_file"

  if [[ "$found" -eq 1 ]]; then
    log "health: mqtt ok"
  else
    log "health: mqtt subscribe timeout"
    exit 4
  fi
}

while true; do
  run_check
  sleep "$POLL_INTERVAL_SECS"
done
