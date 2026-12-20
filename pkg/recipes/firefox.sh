# Debian's Firefox ESR (the host's), laid out as tools/install-firefox.sh --data does
# it (tools/lib/firefox-data.sh): /opt/firefox, with every library it and GTK need but
# glibc's own, its fonts, icons and settings, and /opt/firefox/bin/firefox, which runs
# it under the GUI's Wayland bridge.
pkg_name=firefox
pkg_version=$(dpkg-query -W -f='${Version}' firefox-esr | sed 's/^[0-9]*://')
pkg_summary="Firefox ESR web browser (Debian's)"
pkg_runtime=glibc
build() {
  [ -x /usr/lib/firefox-esr/firefox-esr ] || { echo "firefox.sh: no Firefox ESR here (apt install firefox-esr)" >&2; return 1; }
  FIREFOX_STAGE_TO="$PWD" bash "$ROOT/tools/lib/firefox-data.sh" - - >&2
  mkdir -p usr/local/bin
  ln -s /opt/firefox/bin/firefox usr/local/bin/firefox
}
