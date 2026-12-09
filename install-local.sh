#!/usr/bin/env bash
# Builds Oxicast and installs it for this user so it shows up in rofi (and
# every other app launcher). The command name comes from Cargo.toml's `name`.
set -euo pipefail

project_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$project_dir"
name="$(sed -n 's/^name *= *"\(.*\)"/\1/p' Cargo.toml | head -1)"
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --release
install -Dm755 "target/release/$name" "$HOME/.local/bin/$name"
install -Dm644 oxicast.png "$HOME/.local/share/icons/$name/$name.png"
mkdir -p "$HOME/.local/share/applications"
cat > "$HOME/.local/share/applications/$name.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Oxicast
GenericName=Chromecast player
Comment=Cast movies to your TV with catt and control playback
Exec=$HOME/.local/bin/$name
TryExec=$HOME/.local/bin/$name
Icon=$HOME/.local/share/icons/$name/$name.png
Terminal=false
Categories=AudioVideo;Video;Player;
Keywords=cast;chromecast;catt;tv;movie;video;player;
StartupNotify=true
StartupWMClass=$name
EOF

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$HOME/.local/share/applications"
fi

echo "Installed $name in $HOME/.local/bin (rofi lists it as \"Oxicast\")"
