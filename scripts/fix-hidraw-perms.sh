#!/usr/bin/env bash
# Reinstalls the udev rules and re-applies them to plugged-in devices: the
# logged-in user gets a seat ACL (uaccess) on every supported node.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
packaged=/usr/lib/udev/rules.d/70-hako.rules
override=/etc/udev/rules.d/70-hako.rules
if [ -f "$packaged" ]; then
  # A copy in /etc would mask all future updates from the package manager.
  if [ -e "$override" ] || [ -L "$override" ]; then
    echo "$override masks $packaged. Review it and move it aside before retrying." >&2
    exit 1
  fi
else
  sudo install -m 644 "$ROOT/udev/70-hako.rules" "$override"
fi
sudo udevadm control --reload-rules
sudo udevadm trigger
sudo udevadm settle
echo "Done. Restart daemon:"
echo "  systemctl --user restart hakod"
