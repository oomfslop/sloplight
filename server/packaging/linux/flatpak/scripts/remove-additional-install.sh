#!/bin/sh

# Remove rules
flatpak-spawn --host pkexec sh -c "rm /etc/modules-load.d/60-sunshine.conf"
flatpak-spawn --host pkexec sh -c "rm /etc/udev/rules.d/60-sunshine.rules"
echo "Input rules removed. Restart computer to take effect."

# User Service
echo "Removing Vibeshine User Service."
# Last, as stopping the service with `flatpak kill` also ends this script
flatpak-spawn --host sh -c '
  systemctl --user disable --now app-io.github.Nonary.vibeshine
  rm "$HOME/.config/systemd/user/app-io.github.Nonary.vibeshine.service"
  systemctl --user daemon-reload
'
