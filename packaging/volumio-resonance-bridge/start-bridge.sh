#!/bin/sh
set -e

set -- \
  --bind "${RESONANCE_BRIDGE_BIND:-0.0.0.0}" \
  --port "${RESONANCE_BRIDGE_PORT:-8766}" \
  --rasp-port "${RESONANCE_BRIDGE_RASP_PORT:-8768}"

if [ -n "${RESONANCE_BRIDGE_NAME:-}" ]; then
  set -- "$@" --name "$RESONANCE_BRIDGE_NAME"
fi

if [ -n "${RESONANCE_BRIDGE_DEVICE:-}" ]; then
  set -- "$@" --device "$RESONANCE_BRIDGE_DEVICE"
fi

if [ "${RESONANCE_BRIDGE_NO_MDNS:-0}" = "1" ]; then
  set -- "$@" --no-mdns
fi

if [ -n "${RESONANCE_BRIDGE_TOKEN_FILE:-}" ] && [ -f "$RESONANCE_BRIDGE_TOKEN_FILE" ]; then
  set -- "$@" --token-file "$RESONANCE_BRIDGE_TOKEN_FILE"
fi

exec /usr/local/bin/resonance-bridge "$@"
