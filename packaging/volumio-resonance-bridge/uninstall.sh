#!/bin/sh
set -e

echo "Uninstalling Resonance Bridge (RASP) plugin for Volumio 4..."

if sudo systemctl is-active --quiet resonance-bridge.service; then
  sudo systemctl stop resonance-bridge.service
fi
sudo rm -f /etc/systemd/system/resonance-bridge.service
sudo rm -f /usr/local/bin/resonance-bridge
sudo rm -f /usr/local/bin/resonance-bridge-launch
sudo rm -f /data/configuration/audio_interface/resonance_bridge/bridge.env
sudo rm -f /data/configuration/audio_interface/resonance_bridge/bridge.token
sudo systemctl daemon-reload

echo "Resonance Bridge uninstalled."
echo "pluginuninstallend"
