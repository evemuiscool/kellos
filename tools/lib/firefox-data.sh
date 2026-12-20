#!/usr/bin/env bash
# tools/install-firefox.sh --data: the host's Firefox ESR onto a Kellos data partition
# as /opt/firefox (replacing one already there; nothing else on the partition changes).
#
#   firefox-data.sh DEV-OR-IMAGE OFFSET
#
#   FIREFOX_STAGE_TO=DIR firefox-data.sh - -
#                      only lay the tree out under DIR (DIR/opt/firefox), for the
#                      firefox package (pkg/recipes/firefox.sh)
#
# Layout (Kellos sees the partition's opt/ as /opt):
#   /opt/firefox/bin/firefox             the launcher: environment, then Firefox; under
#                                        wlbridge if it isn't already
#   /opt/firefox/lib/firefox-esr/        Firefox itself (/usr/lib/firefox-esr)
#   /opt/firefox/lib/*.so*               every library Firefox and GTK need, but glibc's
#                                        own (those are in the ramdisk, matching its
#                                        ld.so): found through LD_LIBRARY_PATH
#   /opt/firefox/lib/gdk-pixbuf-2.0/     GTK's image loaders, loaders.cache pointing here
#   /opt/firefox/share/{fonts,icons,glib-2.0/schemas,X11/xkb,alsa}
#                                        found through XDG_DATA_DIRS, XKB_CONFIG_ROOT,
#                                        ALSA_CONFIG_DIR
#   /opt/firefox/etc/fonts/              fontconfig's config (FONTCONFIG_FILE)
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/../.." && pwd)
data=$1 offset=$2
ff=/usr/lib/firefox-esr
libdir=/lib/x86_64-linux-gnu
pixbuf=/usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0
P=/opt/firefox
die() { echo "install-firefox: $*" >&2; exit 1; }

tmp=$(mktemp -d)
mnt=""
cleanup() { [ -n "$mnt" ] && mountpoint -q "$mnt" && umount "$mnt"; rm -rf "$tmp"; }
trap cleanup EXIT
st=$tmp/stage
o=$st$P
mkdir -p "$o/bin" "$o/lib" "$o/share/fonts/truetype" "$o/share/icons" "$o/share/glib-2.0" "$o/share/X11" "$o/etc"

cp -a "$ff" "$o/lib/firefox-esr"
# Debian's link to /usr/share/firefox-esr/distribution: nothing there on Kellos.
rm -f "$o/lib/firefox-esr/distribution"
cat > "$o/lib/firefox-esr/defaults/pref/kellos.js" <<'JS'
// Kellos (tools/install-firefox.sh): no PulseAudio or PipeWire, so cubeb plays to ALSA.
pref("media.cubeb.backend", "alsa");
JS

# glibc's own libraries come with the ramdisk's glibc (tools/install-glibc.sh).
is_glibc() { case "$1" in libc.so.*|libm.so.*|libresolv.so.*|libpthread.so.*|libdl.so.*|librt.so.*|libutil.so.*|libanl.so.*|ld-linux*|libmvec.so.*|libBrokenLocale.so.*|libnss_*|libthread_db.so.*|libcrypt.so.*) return 0 ;; esac; return 1; }
declare -A libs=()
while IFS= read -r -d '' f; do
    head -c4 "$f" | grep -q ELF || continue
    while read -r name path; do libs["$name"]=$path; done < <(ldd "$f" 2>/dev/null | awk '/=> \// { print $1, $3 }')
done < <(find "$ff" "$pixbuf" -type f -print0)
# Loaded with dlopen, so ldd doesn't list it: sound goes through alsa-lib.
libs[libasound.so.2]=$libdir/libasound.so.2
for name in "${!libs[@]}"; do
    case "${libs[$name]}" in "$ff"/*) continue ;; esac
    is_glibc "$name" && continue
    install -m 644 "$(readlink -f "${libs[$name]}")" "$o/lib/$name"
done
cp -a "$pixbuf" "$o/lib/gdk-pixbuf-2.0"
sed -i "s|$pixbuf|$P/lib/gdk-pixbuf-2.0|g" "$o"/lib/gdk-pixbuf-2.0/*/loaders.cache

for d in dejavu liberation; do
    [ -d /usr/share/fonts/truetype/$d ] && cp -aL /usr/share/fonts/truetype/$d "$o/share/fonts/truetype/"
done
for d in Adwaita hicolor; do
    [ -d /usr/share/icons/$d ] && cp -aL /usr/share/icons/$d "$o/share/icons/"
done
cp -aL /usr/share/glib-2.0/schemas "$o/share/glib-2.0/"
# libxkbcommon won't make a context without its data (GTK then crashes on the NULL).
cp -aL /usr/share/X11/xkb "$o/share/X11/"
# alsa-lib's own config only: not alsa.conf.d, whose drop-ins point "default" at
# PipeWire/PulseAudio plugins Kellos doesn't have (cubeb then fails to open).
mkdir -p "$o/share/alsa"
cp -aL /usr/share/alsa/alsa.conf /usr/share/alsa/cards /usr/share/alsa/pcm /usr/share/alsa/ctl "$o/share/alsa/"
cp -aL /etc/fonts "$o/etc/fonts"
sed -i "s|</fontconfig>|\t<dir>$P/share/fonts</dir>\n</fontconfig>|" "$o/etc/fonts/fonts.conf"
grep -q "<dir>$P/share/fonts</dir>" "$o/etc/fonts/fonts.conf" || die "can't add the font directory to fonts.conf"

mkdir -p "$o/share/firefox-kellos"
cat > "$o/share/firefox-kellos/user.js" <<'JS'
// Kellos: software rendering, no telemetry
// or first-run pages, the system title bar (the compositor draws it).
user_pref("gfx.webrender.software", true);
user_pref("layers.acceleration.disabled", true);
user_pref("media.hardware-video-decoding.enabled", false);
user_pref("browser.tabs.inTitlebar", 0);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.enabled", false);
user_pref("app.update.enabled", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("trailhead.firstrun.didSeeAboutWelcome", true);
// Console logging off: chrome console messages on stdout slow startup down a lot.
user_pref("devtools.console.stdout.chrome", false);
user_pref("browser.dom.window.dump.enabled", false);
user_pref("browser.urlbar.loglevel", "Warn");
JS
cat > "$o/bin/firefox" <<'SH'
#!/bin/sh
# Firefox ESR on Kellos, from the data partition (tools/install-firefox.sh --data).
#   firefox [URL]      in the GUI (a terminal, or the taskbar's Firefox entry)
P=/opt/firefox
# Firefox talks Wayland: run under the GUI's Wayland bridge unless already under one.
if [ -z "${WAYLAND_DISPLAY:-}" ]; then
    [ -x /disk/gui/wlbridge ] || { echo "firefox: no /disk/gui/wlbridge (Kellos without the GUI?)" >&2; exit 1; }
    exec /disk/gui/wlbridge --exec $P/bin/firefox "$@"
fi
export HOME=${HOME:-/root}
[ -d "$HOME" ] || HOME=/tmp
prof=$HOME/.firefox-kellos
mkdir -p "$prof"
# Always the current user.js: its prefs are re-applied at every start.
cp -f $P/share/firefox-kellos/user.js "$prof/user.js"
# Output to a log, not the terminal or console (console writes are slow: serial port).
if [ -t 1 ]; then echo "firefox: output in /tmp/firefox.log"; exec >>/tmp/firefox.log 2>&1; fi
export LD_LIBRARY_PATH=$P/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
export XDG_DATA_DIRS=$P/share${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}
export GDK_PIXBUF_MODULE_FILE=$(ls $P/lib/gdk-pixbuf-2.0/*/loaders.cache | head -1)
export XKB_CONFIG_ROOT=$P/share/X11/xkb
export ALSA_CONFIG_DIR=$P/share/alsa ALSA_CONFIG_PATH=$P/share/alsa/alsa.conf
export FONTCONFIG_FILE=$P/etc/fonts/fonts.conf FONTCONFIG_PATH=$P/etc/fonts
export MOZ_ENABLE_WAYLAND=1 GDK_BACKEND=wayland
export GSETTINGS_BACKEND=memory
export NO_AT_BRIDGE=1
export MOZ_CRASHREPORTER_DISABLE=1
# Firefox's sandbox is made of seccomp filters: off on a kernel without them (no
# "Seccomp:" line).
if grep -q '^Seccomp:' /proc/self/status; then
    # Older versions of this script turned it off in the profile.
    [ ! -f "$prof/prefs.js" ] || sed -i '/"security.sandbox.content.level", 0)/d' "$prof/prefs.js"
else
    echo 'user_pref("security.sandbox.content.level", 0);' >> "$prof/user.js"
    export MOZ_DISABLE_CONTENT_SANDBOX=1 MOZ_DISABLE_GMP_SANDBOX=1 MOZ_DISABLE_RDD_SANDBOX=1
    export MOZ_DISABLE_SOCKET_PROCESS_SANDBOX=1 MOZ_DISABLE_UTILITY_SANDBOX=1 MOZ_DISABLE_GPU_SANDBOX=1
fi
[ $# -gt 0 ] || set -- about:blank
exec $P/lib/firefox-esr/firefox-esr --no-remote --profile "$prof" "$@"
SH
chmod 755 "$o/bin/firefox"
version=$("$ff/firefox-esr" --version 2>/dev/null | awk '{ print $NF }')
size=$(du -sb "$st" | cut -f1)
if [ -n "${FIREFOX_STAGE_TO:-}" ]; then
    cp -a "$st/." "$FIREFOX_STAGE_TO/"
    echo "staged Firefox $version ($((size >> 20)) MiB, ${#libs[@]} libraries) in $FIREFOX_STAGE_TO$P"
    exit 0
fi

if [ -b "$data" ]; then
    [ "$(id -u)" = 0 ] || die "--data $data needs root (sudo)"
    fstype=$(blkid -s TYPE -o value "$data")
    { [ "$fstype" = ext3 ] || [ "$fstype" = ext2 ]; } && [ "$(blkid -s LABEL -o value "$data")" = KELLOS-DATA ] \
        || die "$data is not an ext3 KELLOS-DATA partition"
    [ -z "$(lsblk -nro MOUNTPOINTS "$data" | grep .)" ] || die "$data is mounted: unmount it first"
    mnt=$tmp/mnt; mkdir "$mnt"
    mount -t "$fstype" "$data" "$mnt"
    avail=$(( $(df -k --output=avail "$mnt" | tail -1) * 1024 ))
    old=$(du -sb "$mnt$P" 2>/dev/null | cut -f1 || echo 0)
    [ "$avail" -gt $(( size - ${old:-0} + (64 << 20) )) ] || die "$data has $((avail >> 20)) MiB free, Firefox needs $((size >> 20)) MiB"
    # root/ must exist before Kellos's first boot lays the partition out (src/persist.rs).
    [ -d "$mnt/root" ] || install -d -m 700 "$mnt/root"
    install -d -m 755 "$mnt/opt"
    rm -rf "$mnt$P.new"
    cp -a "$o" "$mnt$P.new"
    chown -R 0:0 "$mnt$P.new"
    rm -rf "$mnt$P"; mv "$mnt$P.new" "$mnt$P"
    sync; umount "$mnt"; mnt=""
else
    [ -f "$data" ] || die "$data is neither a partition nor an image file"
    fs="$data?offset=$offset"
    label=$(debugfs -R stats "$fs" 2>/dev/null | sed -n 's/^Filesystem volume name: *//p')
    [ "$label" = KELLOS-DATA ] || die "$data (offset $offset) is not KELLOS-DATA ('$label')"
    debugfs -R "stat $P" "$fs" 2>/dev/null | grep -q '^Inode:' && die "$data already has $P (image mode is for fresh test images)"
    debugfs -R "stat /root" "$fs" 2>/dev/null | grep -q '^Inode:' || debugfs -w -f - "$fs" >/dev/null 2>&1 <<CMDS
mkdir /root
sif /root mode 040700
CMDS
    python3 -I "$root/tools/e2push.py" "$fs" "$st" >/dev/null
    e2fsck -fn "$fs" >/dev/null 2>&1 || die "$data fails e2fsck after writing"
fi
echo "installed Firefox $version ($((size >> 20)) MiB, ${#libs[@]} libraries) onto $data as $P"
