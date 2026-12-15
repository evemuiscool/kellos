#!/usr/bin/env bash
# Put the host's Firefox ESR on a kellos disk image (default disk.img), with the GTK
# files it needs at their Debian paths, and /disk/bin/firefox to start it. kellos's
# /usr/share, /usr/lib/firefox-esr and /usr/lib/x86_64-linux-gnu are links into /disk.
#
#   /usr/lib/firefox-esr/                    Firefox itself
#   /lib/x86_64-linux-gnu/*.so*              every library it and GTK load (as install-glibc.sh)
#   /usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0 GTK's image loaders
#   /usr/share/fonts/truetype/{dejavu,liberation}, /etc/fonts (FONTCONFIG_FILE)
#   /usr/share/icons/{Adwaita,hicolor}, /usr/share/glib-2.0/schemas, /usr/share/X11/xkb
#   /usr/share/alsa                          alsa-lib's config (sound: Firefox's cubeb
#                                            dlopens libasound and plays to "default")
#   /bin/firefox                             sets the environment and runs it
#
# Firefox shows through wlbridge (kellos-gui), which sets WAYLAND_DISPLAY:
#   /disk/gui/wlbridge --exec /disk/bin/firefox [URL]
#
# The image is rebuilt rather than patched (~400 MB, thousands of files): its files are
# dumped with debugfs, these added, and a new ext2 (4 KiB blocks) made from it with
# mkfs.ext2 -d, keeping the label. Needs glibc on the image (install-glibc.sh) first.
#
#   tools/install-firefox.sh [image]
#
# Or onto an installed Kellos's data partition (docs/persistence.md), where it lasts
# across boots and updates and doesn't take RAM or room on the EFI partition:
# everything under /opt/firefox, started by /opt/firefox/bin/firefox (on PATH; it runs
# itself under wlbridge when it's not already under one). The GUI's taskbar entry is
# /disk/gui/firefox (tools/mkusb.sh). tools/install-disk.sh does this by default.
#
#   sudo tools/install-firefox.sh --data /dev/sdXN              (not mounted)
#   tools/install-firefox.sh --data IMG --offset BYTES           (image; tests)
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
ff=/usr/lib/firefox-esr
libdir=/lib/x86_64-linux-gnu
pixbuf=/usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0
[ -x "$ff/firefox-esr" ] || { echo "install-firefox: no $ff (apt install firefox-esr)" >&2; exit 1; }
if [ "${1:-}" = --data ]; then
    data=${2:-}; offset=0
    [ -n "$data" ] || { echo "install-firefox: --data needs a partition or image" >&2; exit 1; }
    [ "${3:-}" = --offset ] && offset=${4:?--offset needs a number}
    exec bash "$root/tools/lib/firefox-data.sh" "$data" "$offset"
fi
img=${1:-$root/disk.img}
[ -f "$img" ] || { echo "install-firefox: no $img" >&2; exit 1; }
debugfs -R "stat lib64/ld-linux-x86-64.so.2" "$img" 2>/dev/null | grep -q "^Inode:" ||
    { echo "install-firefox: $img has no glibc: run tools/install-glibc.sh first" >&2; exit 1; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
stage=$tmp/root
mkdir -p "$stage"
echo "install-firefox: unpacking $img"
debugfs -R "rdump / $stage" "$img" >/dev/null 2>&1
# rdump of / may land in a subdirectory named after it.
[ -d "$stage/lost+found" ] || { sub=$(find "$stage" -mindepth 1 -maxdepth 1 -type d | head -1); [ -n "$sub" ] && stage=$sub; }
[ -d "$stage/lib64" ] || { echo "install-firefox: unpacking $img failed" >&2; exit 1; }
rm -rf "$stage/lost+found"

echo "install-firefox: adding Firefox and GTK"
mkdir -p "$stage/usr/lib" "$stage/lib/x86_64-linux-gnu" "$stage/usr/share" "$stage/etc" "$stage/bin" "$stage/usr/lib/x86_64-linux-gnu"
rm -rf "$stage/usr/lib/firefox-esr"
cp -a "$ff" "$stage/usr/lib/firefox-esr"
# Libraries: what every ELF in Firefox and the pixbuf loaders needs.
declare -A libs=()
while IFS= read -r -d '' f; do
    file -b "$f" | grep -q "^ELF" || continue
    while read -r p; do libs["$p"]=1; done < <(ldd "$f" 2>/dev/null | awk '/=> \// { print $3 }')
done < <(find "$ff" "$pixbuf" -type f -print0)
for l in "${!libs[@]}"; do
    case "$l" in "$ff"/*) continue ;; esac
    cp -L "$l" "$stage/lib/x86_64-linux-gnu/$(basename "$l")"
done
# Loaded with dlopen, so ldd doesn't list it: sound goes through alsa-lib.
cp -L "$libdir/libasound.so.2" "$stage/lib/x86_64-linux-gnu/libasound.so.2"
rm -rf "$stage$pixbuf"
mkdir -p "$(dirname "$stage$pixbuf")"
cp -a "$pixbuf" "$stage$pixbuf"
mkdir -p "$stage/usr/share/fonts/truetype" "$stage/usr/share/icons" "$stage/usr/share/glib-2.0"
for d in dejavu liberation; do
    [ -d /usr/share/fonts/truetype/$d ] && { rm -rf "$stage/usr/share/fonts/truetype/$d"; cp -aL /usr/share/fonts/truetype/$d "$stage/usr/share/fonts/truetype/"; }
done
for d in Adwaita hicolor; do
    [ -d /usr/share/icons/$d ] && { rm -rf "$stage/usr/share/icons/$d"; cp -aL /usr/share/icons/$d "$stage/usr/share/icons/"; }
done
# libxkbcommon won't make a context without its data (GTK then crashes on the NULL).
mkdir -p "$stage/usr/share/X11"
rm -rf "$stage/usr/share/X11/xkb"
cp -aL /usr/share/X11/xkb "$stage/usr/share/X11/"
# alsa-lib's own config only: not alsa.conf.d, whose drop-ins point "default" at
# PipeWire/PulseAudio plugins kellos doesn't have (cubeb then fails to open).
rm -rf "$stage/usr/share/alsa"
mkdir -p "$stage/usr/share/alsa"
cp -aL /usr/share/alsa/alsa.conf /usr/share/alsa/cards /usr/share/alsa/pcm /usr/share/alsa/ctl "$stage/usr/share/alsa/"
rm -rf "$stage/usr/share/glib-2.0/schemas"
cp -aL /usr/share/glib-2.0/schemas "$stage/usr/share/glib-2.0/"
rm -rf "$stage/etc/fonts"
cp -aL /etc/fonts "$stage/etc/fonts"
# kellos's /etc is built into the kernel: point fontconfig at this copy
# (FONTCONFIG_FILE, and FONTCONFIG_PATH for its relative include of conf.d).
mkdir -p "$stage/usr/share/firefox-kellos"
cat > "$stage/usr/share/firefox-kellos/user.js" <<'JS'
// kellos: software rendering, no telemetry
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
// Console logging off (a debugging session may have turned it on: user.js values stay
// in prefs.js). Chrome console messages on stdout slow startup down a lot.
user_pref("devtools.console.stdout.chrome", false);
user_pref("browser.dom.window.dump.enabled", false);
user_pref("browser.urlbar.loglevel", "Warn");
JS
# Default prefs (apply to existing profiles too, unlike user.js): sound through ALSA.
cat > "$stage/usr/lib/firefox-esr/defaults/pref/kellos.js" <<'JS'
// kellos (tools/install-firefox.sh): no PulseAudio or PipeWire, so cubeb plays to ALSA.
pref("media.cubeb.backend", "alsa");
JS
cat > "$stage/bin/firefox" <<'SH'
#!/bin/sh
# Firefox on kellos (tools/install-firefox.sh). Run it under wlbridge:
#   /disk/gui/wlbridge --exec /disk/bin/firefox [URL]
export HOME=${HOME:-/root}
[ -d "$HOME" ] || HOME=/tmp
prof=$HOME/.firefox-kellos
mkdir -p "$prof"
# Always the current user.js: its prefs are re-applied at every start.
cp -f /usr/share/firefox-kellos/user.js "$prof/user.js"
# Output to a log, not the terminal or console (console writes are slow: serial port).
# Run with stdout redirected to keep it.
if [ -t 1 ]; then echo "firefox: output in /tmp/firefox.log"; exec >>/tmp/firefox.log 2>&1; fi
export MOZ_ENABLE_WAYLAND=1
export FONTCONFIG_FILE=/disk/etc/fonts/fonts.conf FONTCONFIG_PATH=/disk/etc/fonts
export GSETTINGS_BACKEND=memory
export GDK_BACKEND=wayland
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
export MOZ_SANDBOX_LOGGING=1
exec /usr/lib/firefox-esr/firefox-esr --no-remote --profile "$prof" "${1:-about:blank}"
SH
chmod 755 "$stage/bin/firefox"

label=$(dumpe2fs -h "$img" 2>/dev/null | awk -F': *' '/^Filesystem volume name/ { print $2 }')
[ "$label" = "<none>" ] && label=""
kb=$(du -sk "$stage" | cut -f1)
files=$(find "$stage" | wc -l)
size=$(( (kb * 5 / 4 + 256 * 1024) / 1024 ))  # +25% and 256 MiB free
echo "install-firefox: making a ${size} MiB ext2 ($files files)"
new=$tmp/new.img
truncate -s ${size}M "$new"
mkfs.ext2 -q -F -b 4096 -I 128 -O ^dir_index -N $((files * 2 + 16384)) ${label:+-L "$label"} -d "$stage" "$new"
e2fsck -fn "$new" >/dev/null 2>&1 || { echo "install-firefox: the new image fails fsck" >&2; exit 1; }
mv "$new" "$img"
echo "install-firefox: Firefox $("$ff/firefox-esr" --version 2>/dev/null | awk '{ print $NF }'), ${#libs[@]} libraries on $img; run /disk/gui/wlbridge --exec /disk/bin/firefox"
