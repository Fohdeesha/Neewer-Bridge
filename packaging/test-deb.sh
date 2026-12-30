#!/bin/sh
# Install-test the neewer-bridge Debian package on a machine running systemd.
#
#   sudo packaging/test-deb.sh <package.deb> [<newer-package.deb>]
#
# Installs the package and checks the whole life cycle against the real
# systemd and dpkg: the config created from the example, ControllerMode = le
# added to bluetoothd's config (and taken out again, and an admin's own
# setting, or their deletion of it, left alone), the settings file for Realtek
# adapters (the same rules), the service enabled and
# started, the web page and its changes to the config, the journal format, a
# clean stop on SIGTERM, a configuration error that fails once instead of
# restarting for ever, a crash that is restarted, an upgrade (to the second
# package when given, else a reinstall, and from older versions) that keeps the
# admin's edited config and respects a disabled unit, then remove and purge. Run
# by the release workflow before anything is published.
#
# It purges the package at the end, so it refuses to run where neewer-bridge
# is already installed. It needs no Bluetooth adapter: without one the service
# waits for one, which is a state it checks for too.
set -eu

DEB=${1:?usage: test-deb.sh <package.deb> [<newer-package.deb>]}
UPGRADE=${2:-$1}
UNIT=neewer-bridge
CONF=/etc/neewer-bridge/config.toml
EXAMPLE=/etc/neewer-bridge/config.example.toml
BT_CONF=/etc/bluetooth/main.conf
# The line postinst adds above ControllerMode = le (it and postrm match it).
BT_MARK="# Added by neewer-bridge: classic Bluetooth off (Neewer lights are LE only). Removing the package takes this out."
# The settings file for Realtek adapters, and what is in it.
RTL_CONF=/lib/firmware/updates/rtl_bt/rtl8761bu_config.bin
RTL_SUM=$(printf '\125\253\043\207\004\000\051\001\001\002' | md5sum)
export DEBIAN_FRONTEND=noninteractive

fail() {
    echo "FAIL: $*" >&2
    echo "--- systemctl status:" >&2
    systemctl status "$UNIT" --no-pager -l >&2 || true
    echo "--- journal (last 40 lines):" >&2
    journalctl -u "$UNIT" --no-pager -n 40 >&2 || true
    exit 1
}
ok() { echo "ok - $*"; }
prop() { systemctl show -p "$1" --value "$UNIT"; }
apt_install() { apt-get install -y -q -o Dpkg::Options::=--force-confold "$@" >/dev/null; }
# Wait up to $1 seconds for `systemctl is-active` to say $2.
wait_state() {
    i=0
    while [ "$(systemctl is-active "$UNIT" || true)" != "$2" ]; do
        i=$((i + 1))
        [ "$i" -le "$1" ] || return 1
        sleep 1
    done
}
# This run's journal: the bridge's own lines only (systemd's "Started …" lines
# carry UNIT=, not _SYSTEMD_UNIT=).
journal() { journalctl "_SYSTEMD_UNIT=$UNIT.service" --since "@$T0" --no-pager -o cat "$@"; }
# bluetoothd's config holds ControllerMode = le under the marker, once, in
# [General], and no other active ControllerMode.
bt_le_only() {
    [ "$(grep -cxF "$BT_MARK" "$BT_CONF")" = 1 ] || return 1
    [ "$(grep -A1 -xF "$BT_MARK" "$BT_CONF" | tail -n 1)" = "ControllerMode = le" ] || return 1
    [ "$(awk -v m="$BT_MARK" '/^[ \t]*\[/ { s = $0 } $0 == m { print s; exit }' "$BT_CONF")" = "[General]" ] || return 1
    [ "$(grep -c '^[[:space:]]*ControllerMode[[:space:]]*=' "$BT_CONF")" = 1 ]
}
# The checksum of bluetoothd's config without this package's two lines.
bt_sum_without_ours() { grep -vxF "$BT_MARK" "$BT_CONF" | grep -vx "ControllerMode = le" | md5sum; }
bt_is_stock() { [ "$(md5sum < "$BT_CONF")" = "$BT_STOCK" ]; }
rtl_is_ours() { [ "$(stat -c %a "$RTL_CONF" 2>/dev/null)" = 644 ] && [ "$(md5sum < "$RTL_CONF")" = "$RTL_SUM" ]; }
# Nothing left of it, nor of the directories made for it.
rtl_is_gone() { [ ! -e "$RTL_CONF" ] && { [ -n "$RTL_DIR_WAS" ] || [ ! -e /lib/firmware/updates ]; }; }
# What an admin does who wants classic Bluetooth back.
bt_delete_ours() {
    sed -i "/^$BT_MARK\$/,+1d" "$BT_CONF"
    bt_is_stock || fail "test setup: could not take the package's lines out of $BT_CONF"
}
# Purge, back to where a first install starts from.
start_over() {
    apt-get purge -y -q "$UNIT" >/dev/null || fail "purge"
    [ -e /var/lib/neewer-bridge ] && fail "/var/lib/neewer-bridge left after a purge"
    bt_is_stock || fail "a purge did not put $BT_CONF back as it was"
    rtl_is_gone || fail "a purge left $RTL_CONF"
}
# Install the package as if it were the older version $1. None of those kept
# a record of having set ControllerMode, or had the file for Realtek adapters.
install_as() {
    TREE=$(mktemp -d)
    chmod 755 "$TREE" # apt reads the package as its own user
    dpkg-deb -R "$DEB" "$TREE/neewer-bridge" || fail "unpacking $DEB"
    sed -i "s/^Version: .*/Version: $1/" "$TREE/neewer-bridge/DEBIAN/control"
    dpkg-deb -Znone -b "$TREE/neewer-bridge" "$TREE" >/dev/null || fail "repacking $DEB as $1"
    apt_install "$TREE/neewer-bridge_$1_"*.deb || fail "installing $DEB as $1"
    rm -rf "$TREE" /var/lib/neewer-bridge "$RTL_CONF"
}

[ "$(id -u)" = 0 ] || fail "run as root"
[ -d /run/systemd/system ] || fail "needs systemd as the init system"
for f in "$DEB" "$UPGRADE"; do [ -f "$f" ] || fail "no such package: $f"; done
if dpkg-query -W -f '${Status}' "$UNIT" 2>/dev/null | grep -q installed; then
    fail "neewer-bridge is already installed here; this test purges it at the end"
fi
DEB=$(readlink -f "$DEB")
UPGRADE=$(readlink -f "$UPGRADE")
T0=$(date +%s)
[ -e "$RTL_CONF" ] && fail "$RTL_CONF is already there"
RTL_DIR_WAS=$(ls -d /lib/firmware/updates 2>/dev/null || true)

# --- install ------------------------------------------------------------------
apt_install "$DEB" || fail "installing $DEB"
dpkg-query -W -f '${Status}' "$UNIT" | grep -q "install ok installed" || fail "not installed"
[ -x /usr/bin/neewer-bridge ] || fail "no /usr/bin/neewer-bridge"
/usr/bin/neewer-bridge --version | grep -q '^neewer-bridge [0-9]' || fail "--version"
ok "installed $(dpkg-query -W -f '${Version}' "$UNIT")"

[ -f "$CONF" ] || fail "postinst did not create $CONF"
cmp -s "$CONF" "$EXAMPLE" || fail "$CONF is not a copy of the example"
[ "$(stat -c %a "$CONF")" = 644 ] || fail "$CONF mode is $(stat -c %a "$CONF")"
dpkg-query -L "$UNIT" | grep -qx "$CONF" && fail "$CONF must not be a packaged file"
grep -qx "$EXAMPLE" /var/lib/dpkg/info/neewer-bridge.conffiles || fail "the example is not a conffile"
ok "config created from the example, owned by the admin"

# Without --config, the packaged binary reads the service's config — even
# from a directory holding a config.toml of its own.
WORK=$(mktemp -d)
printf '[ble]\nflush_hz = 1\n' > "$WORK/config.toml"
(cd "$WORK" && /usr/bin/neewer-bridge lights 2>&1) | grep -q "config=$CONF" \
    || fail "the packaged binary did not resolve to $CONF"
rm -rf "$WORK"
ok "the packaged binary uses $CONF"

# Classic Bluetooth off: bluez came in as a dependency with its stock
# main.conf, and postinst added exactly its two lines to it.
[ -f "$BT_CONF" ] || fail "no $BT_CONF (bluez is a dependency)"
bt_le_only || fail "ControllerMode = le is not set once, marked, in [General] of $BT_CONF"
BT_STOCK=$(bt_sum_without_ours)
[ "$(stat -c %a "$BT_CONF")" = 644 ] || fail "$BT_CONF mode is $(stat -c %a "$BT_CONF")"
[ -e "$BT_CONF.neewer-bridge-tmp" ] && fail "a temporary file was left beside $BT_CONF"
ok "ControllerMode = le set in $BT_CONF, in [General], marked"
rtl_is_ours || fail "$RTL_CONF is not there as it should be"
[ "$(ls /lib/firmware/updates/rtl_bt)" = rtl8761bu_config.bin ] || fail "something else was left beside $RTL_CONF"
ok "the settings file for Realtek adapters is in place"

systemctl is-enabled --quiet "$UNIT" || fail "unit not enabled"
wait_state 30 active || fail "service did not become active"
[ "$(prop Type)" = notify ] || fail "Type is $(prop Type)"
# The status line follows READY by a moment.
i=0
while :; do
    STATUS=$(prop StatusText)
    case "$STATUS" in
        *"waiting for a Bluetooth adapter"* | *"no lights configured"*) break ;;
    esac
    i=$((i + 1))
    [ "$i" -le 10 ] || fail "unexpected status line: '$STATUS'"
    sleep 1
done
ok "enabled, active, status: $STATUS"

# --- the web page -----------------------------------------------------------------
# It answers, and can change the config from inside the unit's sandbox, which
# makes everything else read-only. What the admin wrote stays as it was.
command -v curl >/dev/null || apt_install curl
PAGE=http://127.0.0.1:8092
LIGHT='{"mac":"D0:00:00:00:00:01","name":"Test light","universe":0,"address":1,"profile":"rgb"}'
ask() { curl -sS -m 20 -o /dev/null -w '%{http_code}' -H 'X-Neewer-Bridge: 1' -d "$2" "$PAGE/api/$1"; }
curl -fsS -m 20 "$PAGE/" | grep -q neewer || fail "no web page on $PAGE"
[ "$(curl -s -m 20 -o /dev/null -w '%{http_code}' -d "$LIGHT" "$PAGE/api/add")" = 403 ] || fail "the page takes orders from other sites"
CODE=$(ask add "$LIGHT")
[ "$CODE" = 200 ] || fail "adding a light on the page: $CODE"
grep -q '^mac *= *"D0:00:00:00:00:01"' "$CONF" || fail "the light is not in $CONF"
[ -z "$(diff "$EXAMPLE" "$CONF" | grep '^<')" ] || fail "the page changed more of $CONF than it added"
[ "$(stat -c '%a %U' "$CONF")" = "644 root" ] || fail "$CONF is now $(stat -c '%a %U' "$CONF")"
CODE=$(ask remove '{"mac":"D0:00:00:00:00:01"}')
[ "$CODE" = 200 ] || fail "removing a light on the page: $CODE"
grep -q 'D0:00:00:00:00:01' "$CONF" && fail "the light is still in $CONF"
[ "$(ls -A /etc/neewer-bridge | wc -l)" = 2 ] || fail "left behind in /etc/neewer-bridge: $(ls -A /etc/neewer-bridge)"
systemctl is-active --quiet "$UNIT" || fail "the service did not survive a change from the page"
[ "$(prop NRestarts)" = 0 ] || fail "the service was restarted by a change from the page"
cat "$EXAMPLE" > "$CONF"
ok "web page: answers, adds and removes a light"

# --- the journal ----------------------------------------------------------------
# Everything arrives (the version banner)...
journal | grep -q "neewer-bridge v.* starting" || fail "no startup banner in the journal"
# ...with no colour escapes and no second timestamp (journald stamps lines)...
ESC=$(printf '\033')
journal | grep -q "$ESC" && fail "colour escapes in the journal"
journal | grep -Eq '^[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}' && fail "lines carry their own timestamp"
# ...and at its real priority: the warning (no adapter, or no lights) is
# there at -p warning, the info banner is not.
journal -p warning | grep -Eq "no usable Bluetooth adapter yet|no \[\[lights\]\] configured" \
    || fail "no warning at priority warning"
journal -p warning | grep -q "starting" && fail "info lines logged as warnings"
ok "journal: plain text, journald timestamps, real priorities"

# --- stop: SIGTERM, promptly and cleanly -----------------------------------------
START=$(date +%s)
systemctl stop "$UNIT"
[ $(($(date +%s) - START)) -le 5 ] || fail "stop took $(($(date +%s) - START)) s"
[ "$(prop ExecMainStatus)" = 0 ] || fail "exit status after stop: $(prop ExecMainStatus)"
journal | grep -q "SIGTERM received" || fail "SIGTERM not handled"
ok "systemctl stop: SIGTERM handled, exit 0"

# --- a configuration error fails once, without a restart loop ----------------------
SAVED=$(mktemp) # outside /etc, so a failed run leaves nothing there
cp "$CONF" "$SAVED"
echo 'this is = not [valid toml' >> "$CONF"
systemctl start "$UNIT" 2>/dev/null && fail "start succeeded with a broken config"
sleep 8 # longer than RestartSec
systemctl is-failed --quiet "$UNIT" || fail "not failed after a config error ($(systemctl is-active "$UNIT"))"
[ "$(prop ExecMainStatus)" = 78 ] || fail "exit status $(prop ExecMainStatus), expected 78"
[ "$(prop NRestarts)" = 0 ] || fail "restarted $(prop NRestarts) times on a config error"
# The parser's pointer at the bad line is part of the error, so it must be
# there at the error's priority too, not just the error's first line.
journal -p err | grep -q "not \[valid toml" || fail "the error's detail lines are not at priority err"
cat "$SAVED" > "$CONF" && rm -f "$SAVED"
systemctl reset-failed "$UNIT"
ok "a broken config: exit 78, unit failed, no restart loop"

# --- a crash is restarted --------------------------------------------------------
systemctl start "$UNIT"
wait_state 30 active || fail "did not start again"
PID=$(prop MainPID)
kill -KILL "$PID"
i=0
while [ "$(prop NRestarts)" = 0 ] || [ "$(systemctl is-active "$UNIT" || true)" != active ]; do
    i=$((i + 1))
    [ "$i" -le 30 ] || fail "not restarted after being killed"
    sleep 1
done
[ "$(prop MainPID)" != "$PID" ] || fail "same PID after a restart"
ok "killed: restarted by systemd ($(prop NRestarts) restart)"

# --- upgrade: the admin's config survives, a disabled unit stays disabled ---------
echo "# edited by the admin" >> "$CONF"
SUM=$(md5sum "$CONF")
PID=$(prop MainPID)
apt_install --reinstall "$UPGRADE" || fail "upgrading to $UPGRADE"
[ "$(md5sum "$CONF")" = "$SUM" ] || fail "the upgrade changed $CONF"
wait_state 30 active || fail "not active after the upgrade"
[ "$(prop MainPID)" != "$PID" ] || fail "not restarted onto the new binary"
bt_le_only || fail "the upgrade added ControllerMode = le a second time, or lost it"
rtl_is_ours || fail "the upgrade changed $RTL_CONF"
ok "upgraded to $(dpkg-query -W -f '${Version}' "$UNIT"): config kept, service restarted"

systemctl disable --now "$UNIT" 2>/dev/null
apt_install --reinstall "$UPGRADE" || fail "reinstalling"
systemctl is-enabled --quiet "$UNIT" && fail "the upgrade re-enabled a disabled unit"
systemctl is-active --quiet "$UNIT" && fail "the upgrade started a disabled unit"
systemctl enable "$UNIT" 2>/dev/null
ok "a disabled unit stays disabled and stopped through an upgrade"

# --- remove keeps the config, purge takes everything -------------------------------
systemctl start "$UNIT"
wait_state 30 active || fail "did not start before the removal"
apt-get remove -y -q "$UNIT" >/dev/null || fail "remove"
systemctl is-active --quiet "$UNIT" && fail "still running after remove"
[ -e /usr/bin/neewer-bridge ] && fail "binary still there after remove"
[ -f "$CONF" ] || fail "remove deleted the config"
grep -qxF "$BT_MARK" "$BT_CONF" && fail "remove left the ControllerMode marker in $BT_CONF"
grep -q '^[[:space:]]*ControllerMode[[:space:]]*=' "$BT_CONF" && fail "remove left an active ControllerMode in $BT_CONF"
[ "$(md5sum < "$BT_CONF")" = "$BT_STOCK" ] || fail "remove did not put $BT_CONF back as it was"
rtl_is_gone || fail "remove left $RTL_CONF"
ok "removed: stopped, binary gone, config kept, $BT_CONF back as it was"

# Installing again over a removed (not purged) package: the unit was masked by
# the removal and must come back enabled and running, on the kept config.
SUM=$(md5sum "$CONF")
apt_install "$UPGRADE" || fail "reinstalling after remove"
[ "$(md5sum "$CONF")" = "$SUM" ] || fail "reinstalling changed the kept config"
systemctl is-enabled --quiet "$UNIT" || fail "not enabled after reinstalling"
wait_state 30 active || fail "not active after reinstalling"
bt_le_only || fail "reinstalling did not set ControllerMode = le again"
rtl_is_ours || fail "reinstalling did not bring $RTL_CONF back"
ok "reinstalled after remove: enabled, active, config kept, ControllerMode = le again"

apt-get purge -y -q "$UNIT" >/dev/null || fail "purge"
[ -e /etc/neewer-bridge ] && fail "/etc/neewer-bridge left after purge"
[ -e /var/log/neewer-bridge ] && fail "/var/log/neewer-bridge left after purge"
[ -e /var/lib/neewer-bridge ] && fail "/var/lib/neewer-bridge left after purge"
[ -n "$(find /etc/systemd/system -name "$UNIT.service*" 2>/dev/null)" ] && fail "unit links left after purge"
dpkg-query -W -f '${Status}' "$UNIT" 2>/dev/null | grep -q installed && fail "still known to dpkg"
[ "$(md5sum < "$BT_CONF")" = "$BT_STOCK" ] || fail "purge did not put $BT_CONF back as it was"
rtl_is_gone || fail "purge left $RTL_CONF"
ok "purged: nothing left, $BT_CONF back as it was"

# An admin's own ControllerMode is theirs: the install leaves it, and so does
# the purge. The same for their own file for a Realtek adapter.
mkdir -p /lib/firmware/updates/rtl_bt
printf 'theirs' > "$RTL_CONF"
sed -i '0,/^\[General\]$/s//&\nControllerMode = dual/' "$BT_CONF"
grep -qx "ControllerMode = dual" "$BT_CONF" || fail "test setup: could not set ControllerMode = dual"
ADMIN=$(md5sum < "$BT_CONF")
apt_install "$DEB" || fail "installing over an admin's ControllerMode"
[ "$(md5sum < "$BT_CONF")" = "$ADMIN" ] || fail "the install changed an admin's ControllerMode"
apt-get purge -y -q "$UNIT" >/dev/null || fail "purge after the admin's ControllerMode"
[ "$(md5sum < "$BT_CONF")" = "$ADMIN" ] || fail "the purge changed an admin's ControllerMode"
[ "$(cat "$RTL_CONF")" = theirs ] || fail "an admin's own $RTL_CONF was changed"
rm -f "$RTL_CONF"
rmdir /lib/firmware/updates/rtl_bt
[ -n "$RTL_DIR_WAS" ] || rmdir /lib/firmware/updates
sed -i '/^ControllerMode = dual$/d' "$BT_CONF"
[ "$(md5sum < "$BT_CONF")" = "$BT_STOCK" ] || fail "test teardown: $BT_CONF not back to stock"
ok "an admin's own ControllerMode and adapter settings are left alone by install and purge"

# An admin who deletes the package's two lines has opted out: no upgrade puts
# them back, and neither does removing the package and installing it again. A
# purge forgets it.
apt_install "$DEB" || fail "installing before the opt-out"
bt_delete_ours
rm "$RTL_CONF"
for n in first second; do
    apt_install --reinstall "$UPGRADE" || fail "the $n upgrade after the opt-out"
    bt_is_stock || fail "the $n upgrade put back the ControllerMode = le an admin had deleted"
    [ ! -e "$RTL_CONF" ] || fail "the $n upgrade put back the $RTL_CONF an admin had deleted"
done
apt-get remove -y -q "$UNIT" >/dev/null || fail "remove after the opt-out"
apt_install "$UPGRADE" || fail "reinstalling after the opt-out"
bt_is_stock || fail "a reinstall put back the ControllerMode = le an admin had deleted"
[ ! -e "$RTL_CONF" ] || fail "a reinstall put back the $RTL_CONF an admin had deleted"
rmdir /lib/firmware/updates/rtl_bt /lib/firmware/updates 2>/dev/null || true
start_over
# (Purged by a version up to 1.11.2, the record stays behind. A first install
# starts afresh all the same.)
mkdir /var/lib/neewer-bridge
touch /var/lib/neewer-bridge/controller-mode-done
apt_install "$DEB" || fail "installing after the opt-out was purged"
bt_le_only || fail "a purge did not forget that an admin had deleted ControllerMode = le"
rtl_is_ours || fail "a purge did not forget that an admin had deleted $RTL_CONF"
start_over
ok "an admin's deletion of ControllerMode = le and of the adapter's settings sticks, until a purge"

# The same goes for commenting the setting out, or changing it in place. A
# removal then takes out the package's comment and leaves the admin's line.
for LINE in "#ControllerMode = le" "ControllerMode = dual"; do
    apt_install "$DEB" || fail "installing before the change to '$LINE'"
    sed -i "/^$BT_MARK\$/{n;s/.*/$LINE/}" "$BT_CONF"
    ADMIN=$(md5sum < "$BT_CONF")
    apt_install --reinstall "$UPGRADE" || fail "upgrading over '$LINE'"
    [ "$(md5sum < "$BT_CONF")" = "$ADMIN" ] || fail "an upgrade changed an admin's '$LINE'"
    apt-get remove -y -q "$UNIT" >/dev/null || fail "remove over '$LINE'"
    grep -qxF "$BT_MARK" "$BT_CONF" && fail "remove left the package's comment above '$LINE'"
    apt_install "$UPGRADE" || fail "reinstalling over '$LINE'"
    grep -qxF "$BT_MARK" "$BT_CONF" && fail "a reinstall overruled an admin's '$LINE'"
    grep -qxF "$LINE" "$BT_CONF" || fail "an admin's '$LINE' is gone"
    sed -i "/^$LINE\$/d" "$BT_CONF"
    start_over
done
ok "an admin's change of ControllerMode = le in place sticks too"

# Nor does an upgrade step in when an admin deletes a setting of their own.
sed -i '0,/^\[General\]$/s//&\nControllerMode = dual/' "$BT_CONF"
apt_install "$DEB" || fail "installing over the ControllerMode an admin will delete"
sed -i '/^ControllerMode = dual$/d' "$BT_CONF"
apt_install --reinstall "$UPGRADE" || fail "upgrading after an admin deleted their own ControllerMode"
bt_is_stock || fail "an upgrade set ControllerMode = le where an admin had deleted their own"
start_over
ok "nothing replaces a ControllerMode of their own that an admin deletes"

# Upgrades from older versions: the ones before 1.11.0 never touched
# bluetoothd's config...
install_as 1.10.4-1
bt_delete_ours
apt_install --reinstall "$UPGRADE" || fail "upgrading from 1.10.4"
bt_le_only || fail "upgrading from 1.10.4 did not set ControllerMode = le"
rtl_is_ours || fail "upgrading from 1.10.4 did not bring $RTL_CONF"
start_over
# ...and 1.11.0 to 1.11.2 did. Their lines can still be there...
install_as 1.11.0-1
apt_install --reinstall "$UPGRADE" || fail "upgrading from 1.11.0"
bt_le_only || fail "upgrading from 1.11.0 set ControllerMode = le a second time, or lost it"
bt_delete_ours
apt_install --reinstall "$UPGRADE" || fail "the second upgrade after 1.11.0"
bt_is_stock || fail "the second upgrade after 1.11.0 put back the ControllerMode = le an admin had deleted"
start_over
# ...or deleted by the admin...
install_as 1.11.2-1
bt_delete_ours
for n in first second; do
    apt_install --reinstall "$UPGRADE" || fail "the $n upgrade after 1.11.2"
    bt_is_stock || fail "the $n upgrade after 1.11.2 put back the ControllerMode = le an admin had deleted"
done
start_over
# ...or taken out again by removing the package.
install_as 1.11.2-1
apt-get remove -y -q "$UNIT" >/dev/null || fail "removing 1.11.2"
apt_install --reinstall "$UPGRADE" || fail "installing over a removed 1.11.2"
bt_le_only || fail "installing over a removed 1.11.2 did not set ControllerMode = le"
start_over
ok "upgrades from 1.10.4 and 1.11.0 to 1.11.2 set ControllerMode = le unless an admin deleted it"

# A bluez upgrade can replace bluetoothd's config, and the package's lines go
# with it (dpkg does it the way it is done here). That is not an admin deleting
# them, so the next upgrade adds them to the new file. Deleted from there, they
# stay out.
apt_install "$DEB" || fail "installing before the bluez upgrade"
grep -vxF "$BT_MARK" "$BT_CONF" | grep -vx "ControllerMode = le" > "$BT_CONF.dpkg-new"
ln "$BT_CONF" "$BT_CONF.dpkg-old"
mv "$BT_CONF.dpkg-new" "$BT_CONF"
bt_is_stock || fail "test setup: $BT_CONF is not back to stock"
apt_install --reinstall "$UPGRADE" || fail "upgrading after the bluez upgrade"
bt_le_only || fail "ControllerMode = le was not set in the $BT_CONF of a bluez upgrade"
bt_delete_ours
apt_install --reinstall "$UPGRADE" || fail "upgrading after the bluez upgrade and the opt-out"
bt_is_stock || fail "an old .dpkg-old put back the ControllerMode = le an admin had deleted"
rm -f "$BT_CONF.dpkg-old"
start_over
ok "ControllerMode = le is set again after a bluez upgrade replaced $BT_CONF"

# Without a main.conf, or with a symlink in its place, nothing is edited, and
# the first upgrade to find a plain file there sets it. A removal does not
# replace a symlink either; it says what to do by hand.
mv "$BT_CONF" "$BT_CONF.moved"
apt_install "$DEB" || fail "installing without a $BT_CONF"
[ -e "$BT_CONF" ] && fail "the install created a $BT_CONF"
ln -s "$BT_CONF.moved" "$BT_CONF"
apt_install --reinstall "$UPGRADE" || fail "upgrading over a symlinked $BT_CONF"
[ -L "$BT_CONF" ] || fail "the upgrade replaced a symlinked $BT_CONF"
bt_is_stock || fail "the upgrade edited a symlinked $BT_CONF"
mv "$BT_CONF.moved" "$BT_CONF"
apt_install --reinstall "$UPGRADE" || fail "upgrading with $BT_CONF back in place"
bt_le_only || fail "ControllerMode = le was not set once $BT_CONF was a plain file"
mv "$BT_CONF" "$BT_CONF.moved"
ln -s "$BT_CONF.moved" "$BT_CONF"
SAID=$(apt-get remove -y -q "$UNIT" 2>&1) || fail "remove over a symlinked $BT_CONF"
[ -L "$BT_CONF" ] || fail "remove replaced a symlinked $BT_CONF"
echo "$SAID" | grep -q "by hand" || fail "remove said nothing about a symlinked $BT_CONF"
mv "$BT_CONF.moved" "$BT_CONF"
start_over
ok "a missing or symlinked $BT_CONF is left as it is"

# A config put in place BEFORE the first install (moving an existing setup
# over) is adopted as it is, never replaced by the example. It also turns on
# the file log, with the relative path the example suggests: it must land in
# the log directory, writable through the unit's sandbox.
mkdir -p /etc/neewer-bridge
printf '# moved over from another machine\n[ble]\nflush_hz = 12\n[logging]\nfile = "neewer-bridge.log"\n' > "$CONF"
SUM=$(md5sum "$CONF")
apt_install "$DEB" || fail "installing over a pre-placed config"
[ "$(md5sum "$CONF")" = "$SUM" ] || fail "the install replaced a pre-placed config"
wait_state 30 active || fail "not active on a pre-placed config"
i=0
until grep -q "starting" /var/log/neewer-bridge/neewer-bridge.log 2>/dev/null; do
    i=$((i + 1))
    [ "$i" -le 10 ] || fail "no file log in /var/log/neewer-bridge"
    sleep 1
done
apt-get purge -y -q "$UNIT" >/dev/null || fail "final purge"
[ -e /etc/neewer-bridge ] && fail "/etc/neewer-bridge left after the final purge"
[ -e /var/log/neewer-bridge ] && fail "/var/log/neewer-bridge left after the final purge"
[ -e /var/lib/neewer-bridge ] && fail "/var/lib/neewer-bridge left after the final purge"
[ "$(md5sum < "$BT_CONF")" = "$BT_STOCK" ] || fail "the final purge did not put $BT_CONF back as it was"
ok "a pre-placed config is adopted, not replaced; its file log is in /var/log/neewer-bridge"

echo "ALL PASSED"
