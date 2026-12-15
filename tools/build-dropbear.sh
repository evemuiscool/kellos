#!/usr/bin/env bash
# Build Dropbear (SSH client, server, scp and key tools, one static binary) for Kellos:
#   tools/build-dropbear.sh   -> user/prebuilt/dropbearmulti (+ dropbear.LICENSE),
#                                embedded in the kernel as ssh, scp, dropbear, ... (build.rs)
# On Kellos it is built with the native GCC: static PIE on the Kellos libc, with the
# Kellos ABI note. On a Linux host it uses third_party/musl (tools/build-busybox.sh).
# Needs no make: the sources are compiled directly. docs/ssh.md describes the result.
set -euo pipefail
V=2026.95
# The same files as upstream's git tag DROPBEAR_2026.95 (c83774d6d827), compared when pinned.
SHA=931b8ed5e8f5493951af656bf0e52164e7cc49a073f8942fabb580472680ad36
root=$(cd "$(dirname "$0")/.." && pwd)
tp=$root/third_party
tarball=$tp/dl/dropbear-$V.tar.bz2
src=$tp/build-dropbear
fail() { echo "build-dropbear: $1; the end of $2:" >&2; tail -30 "$2" >&2; exit 1; }

if [ "$(uname -s)" = kellos ]; then
    cc=(gcc); cflags=(-fPIE); ldflags=(-static-pie)
else
    [ -x "$tp/musl/bin/musl-gcc" ] || "$root/tools/build-busybox.sh"
    cc=("$tp/musl/bin/musl-gcc" -isystem "$tp/kernel-headers")
    cflags=(); ldflags=(-static -Wl,-Ttext-segment=0x40400000)
fi
cflags+=(-O2 -fstack-protector-strong -fno-strict-overflow)
ldflags+=(-Wl,-z,noexecstack -Wl,-z,relro -Wl,-z,now)

mkdir -p "$tp/dl" "$root/user/prebuilt/"
if [ ! -f "$tarball" ]; then
    url=https://matt.ucc.asn.au/dropbear/releases/dropbear-$V.tar.bz2
    # BusyBox wget doesn't check certificates; the hash below is what is trusted.
    if command -v curl >/dev/null; then curl -fsSL -o "$tarball.part" "$url"; else wget -q -O "$tarball.part" "$url"; fi
    mv "$tarball.part" "$tarball"
fi
echo "$SHA  $tarball" | sha256sum -c >/dev/null || { echo "build-dropbear: $tarball has the wrong SHA-256" >&2; exit 1; }

rm -rf "$src" && mkdir -p "$src" && cd "$src"
tar xjf "$tarball" && mv "dropbear-$V"/* . && rm -rf "dropbear-$V"

cat > localoptions.h <<'OPT'
/* Kellos. Logging in to the server is by key only: there is no password code in it. */
#define DROPBEAR_SVR_PASSWORD_AUTH 0
#define MAX_AUTH_TRIES 6
#define DROPBEAR_PIDFILE "/run/dropbear.pid"
#define DO_MOTD 0                       /* /etc/profile prints it */
#define DROPBEAR_SFTPSERVER 0           /* no sftp-server: use scp -O */
#define DROPBEAR_USE_SSH_CONFIG 1       /* ~/.ssh/config */
#define DROPBEAR_PATH_SSH_PROGRAM "/bin/ssh"
#define DROPBEAR_SMALL_CODE 0
#define DEFAULT_RECV_WINDOW 262144
#define DEFAULT_PATH "/usr/local/bin:/bin:/usr/bin:/disk/bin"
#define DEFAULT_ROOT_PATH "/usr/local/sbin:/usr/local/bin:/bin:/usr/bin:/usr/sbin:/disk/bin"
OPT

CC="${cc[*]}" CFLAGS="${cflags[*]}" LDFLAGS="${ldflags[*]}" \
    bash ./configure --host=x86_64-linux-musl --build=x86_64-linux-gnu --enable-bundled-libtom \
        --disable-zlib --disable-pam --disable-lastlog --disable-utmp --disable-utmpx \
        --disable-wtmp --disable-wtmpx --disable-harden >configure.log 2>&1 || fail "configure failed" configure.log
sh src/ifndef_wrapper.sh < src/default_options.h > default_options_guard.h

defs=(-DLOCALOPTIONS_H_EXISTS -DDROPBEAR_SERVER -DDROPBEAR_CLIENT -DDROPBEAR_MULTI
      -DDBMULTI_dropbear -DDBMULTI_dbclient -DDBMULTI_dropbearkey -DDBMULTI_dropbearconvert
      -DDBMULTI_scp -DPROGRESS_METER)
# Every object the Makefile lists for these programs.
mapfile -t objs < <(awk '/^_[A-Z]+OBJS=/ { on = 1 } on { print } on && !/\\$/ { on = 0 }' Makefile.in \
    | grep -oE '[A-Za-z0-9_-]+\.o' | sort -u)
[ ${#objs[@]} -gt 60 ] || { echo "build-dropbear: can't read the object list in Makefile.in" >&2; exit 1; }

mkdir -p obj
: > make.log
compile() { # source object flags...
    local s=$1 o=$2; shift 2
    "${cc[@]}" "${cflags[@]}" "$@" -I. -Isrc -Ilibtomcrypt/src/headers -Ilibtommath -c "$s" -o "$o" 2>>make.log \
        || { echo "FAILED $s" >>make.log; return 1; }
}
jobs=$(nproc) running=0 bad=0
start() { # compile in the background, at most $jobs at a time
    if [ "$running" -ge "$jobs" ]; then wait -n || bad=1; running=$((running - 1)); fi
    compile "$@" & running=$((running + 1))
}
for o in "${objs[@]}" dbmulti.o; do start "src/${o%.o}.c" "obj/$o" "${defs[@]}"; done
for s in libtommath/*.c; do s1=${s##*/}; start "$s" "obj/ltm-${s1%.c}.o"; done
# The tables left out are #included by others.
while IFS= read -r s; do
    n=${s#libtomcrypt/src/}; n=${n//\//-}
    start "$s" "obj/ltc-${n%.c}.o" "${defs[@]}" -DLTC_SOURCE
done < <(find libtomcrypt/src -name '*.c' ! -name '*tab.c' | sort)
while [ "$running" -gt 0 ]; do wait -n || bad=1; running=$((running - 1)); done
[ $bad = 0 ] || fail "compiling failed" make.log

# Response files: Kellos allows a program at most 256 arguments.
printf '%s\n' obj/lt[cm]-*.o > libtom.rsp
printf 'obj/%s\n' "${objs[@]}" dbmulti.o > main.rsp
rm -f libtom.a && ar rcs libtom.a @libtom.rsp
"${cc[@]}" "${cflags[@]}" "${ldflags[@]}" -o dropbearmulti @main.rsp libtom.a >>make.log 2>&1 || fail "linking failed" make.log
cat LICENSE libtomcrypt/LICENSE libtommath/LICENSE > "$root/user/prebuilt/dropbear.LICENSE"
strip -o "$root/user/prebuilt/dropbearmulti" dropbearmulti
ls -l "$root/user/prebuilt/dropbearmulti"
