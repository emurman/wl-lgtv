#!/bin/sh
# wl-lgtv installer. Run it from the repository as your desktop user:
#   ./install.sh               install, or update an existing install
#   ./install.sh --uninstall   remove it (keeps the config and pairing)
# It asks for sudo where it needs it. What it does is listed in the README.
set -eu

BIN=/usr/local/bin/wl-lgtv
SYSTEM_UNIT=/etc/systemd/system/wl-lgtv-power.service
USER_UNIT="$HOME/.config/systemd/user/wl-lgtv-session.service"
STATE=/var/lib/wl-lgtv

say() { printf '\n==> %s\n' "$*"; }

uninstall() {
    say "Removing the session service"
    systemctl --user disable --now wl-lgtv-session.service 2>/dev/null || true
    rm -f "$USER_UNIT"
    systemctl --user daemon-reload
    say "Removing the boot/shutdown service and the program (needs sudo; stopping it leaves the TV on)"
    sudo systemctl disable --now wl-lgtv-power.service 2>/dev/null || true
    sudo rm -f "$SYSTEM_UNIT" "$BIN"
    sudo systemctl daemon-reload
    say "Done. The config and pairing are kept in $STATE; to remove them: sudo rm -r $STATE"
}

configure() {
    say "Configuring (the TV must be on)"
    printf 'TV address [LGwebOSTV.local]: '
    read -r host
    host=${host:-LGwebOSTV.local}
    ip=$(getent ahostsv4 "$host" | awk 'NR == 1 { print $1 }')
    if [ -z "$ip" ]; then
        echo "Cannot find $host on the network. Is the TV on? You can also enter its IP address." >&2
        exit 1
    fi
    # Reach the TV once, so its MAC address is in the neighbour table.
    ping -c 1 -W 2 "$ip" > /dev/null 2>&1 || true
    mac=$(ip neigh show "$ip" | awk '{ for (i = 1; i < NF; i++) if ($i == "lladdr") print $(i + 1) }' | head -n 1)
    if [ -n "$mac" ]; then
        echo "Found the TV at $ip, MAC address $mac"
    else
        printf 'MAC address of the TV (Settings > General > About This TV): '
        read -r mac
    fi
    printf 'host = "%s"\nmac = "%s"\n' "$host" "$mac" > "$STATE/config.toml"
    echo "Wrote $STATE/config.toml (standby 10 min after the screen goes off; see the README to change it)"
}

if [ "$(id -u)" = 0 ]; then
    echo "Run this as your desktop user, not as root; it asks for sudo where needed." >&2
    exit 1
fi
cd "$(dirname "$0")"
case "${1:-}" in
    --uninstall) uninstall; exit 0 ;;
    "") ;;
    *) echo "usage: $0 [--uninstall]" >&2; exit 1 ;;
esac

say "Building"
cargo build --release --locked

say "Installing the program and the boot/shutdown service (needs sudo)"
sudo install -m 755 target/release/wl-lgtv "$BIN"
sed "s/@USER@/$USER/" systemd/wl-lgtv-power.service | sudo tee "$SYSTEM_UNIT" > /dev/null
sudo systemctl daemon-reload
# The first start creates $STATE, owned by you. Without a config yet it logs an error; that is
# expected and harmless.
sudo systemctl enable --now wl-lgtv-power.service

if [ ! -f "$STATE/config.toml" ]; then
    configure
fi

# Exit code 3 means not paired yet.
rc=0
"$BIN" status > /dev/null 2>&1 || rc=$?
if [ "$rc" = 3 ]; then
    say "Pairing: accept the prompt on the TV's screen"
    "$BIN" pair
fi

say "Installing the session service"
install -D -m 644 systemd/wl-lgtv-session.service "$USER_UNIT"
systemctl --user daemon-reload
systemctl --user enable wl-lgtv-session.service
# A restart picks up a new program or config on an update.
systemctl --user restart wl-lgtv-session.service

say "Done. Logs: journalctl --user -u wl-lgtv-session (screen) and journalctl -u wl-lgtv-power (boot, shutdown)"
