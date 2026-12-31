#!/bin/sh
# Installs the file chooser for this user, after `cargo build --release -p aether-portal`.
set -e
here=$(dirname "$(readlink -f "$0")")
bin="$HOME/.local/bin"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
portals="$data/aether/portals"
mkdir -p "$bin" "$data/dbus-1/services" "$units/xdg-desktop-portal.service.d" "$portals"

install -m755 "$here/../target/release/aether-portal" "$bin/aether-portal.new"
mv "$bin/aether-portal.new" "$bin/aether-portal"
install -m644 "$here/aether-portal.service" "$units/aether-portal.service"
cat > "$data/dbus-1/services/org.freedesktop.impl.portal.desktop.aether.service" <<EOF
[D-BUS Service]
Name=org.freedesktop.impl.portal.desktop.aether
Exec=$bin/aether-portal
SystemdService=aether-portal.service
EOF

# Before 1.17, xdg-desktop-portal only looks for portals in one folder. This is one the user
# can write to, with the system's in it too.
for portal in /usr/share/xdg-desktop-portal/portals/*.portal; do
    ln -sf "$portal" "$portals/"
done
install -m644 "$here/aether.portal" "$portals/aether.portal"
cat > "$units/xdg-desktop-portal.service.d/aether.conf" <<EOF
[Service]
Environment=XDG_DESKTOP_PORTAL_DIR=$portals
EOF
systemctl --user daemon-reload
