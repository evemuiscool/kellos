#!/usr/bin/env bash
# Cross-build a static CPython (musl) for rust-os and stage it under third_party/python-root:
#   bin/python3              the interpreter (static ELF linked at 0x4040_0000)
#   lib/python313.zip        the pure-Python standard library (compiled .pyc, zlib-compressed)
#   lib/python3.13/lib-dynload/   (empty: every C extension module is linked in)
# tools/install-python.sh then copies that onto disk.img under /disk.
# Needs a host python3 of the same version (3.13) and network access on first run.
set -euo pipefail
PYV=3.13.5
ZLIB=zlib-1.3.1
NCURSES=ncurses-6.5
SQLITE=sqlite-autoconf-3500400
root=$(cd "$(dirname "$0")/.." && pwd)
tp=$root/third_party
[ -x "$tp/musl/bin/musl-gcc" ] || "$root/tools/build-busybox.sh"   # provides musl-gcc + kernel headers
kh=$tp/kernel-headers
CC="$tp/musl/bin/musl-gcc -isystem $kh"
mkdir -p "$tp/dl" && cd "$tp/dl"
[ -f Python-$PYV.tar.xz ] || curl -fsSLO https://www.python.org/ftp/python/$PYV/Python-$PYV.tar.xz
[ -f $ZLIB.tar.gz ] || curl -fsSLO https://zlib.net/fossils/$ZLIB.tar.gz
[ -f $NCURSES.tar.gz ] || curl -fsSLO https://ftp.gnu.org/gnu/ncurses/$NCURSES.tar.gz
[ -f $SQLITE.tar.gz ] || curl -fsSLO https://www.sqlite.org/2025/$SQLITE.tar.gz

# zlib (zipimport of a compressed stdlib, plus the zlib/gzip modules)
if [ ! -f "$tp/zlib/lib/libz.a" ]; then
    rm -rf "$tp/build-zlib" && mkdir -p "$tp/build-zlib" && cd "$tp/build-zlib"
    tar xf "$tp/dl/$ZLIB.tar.gz" --strip-components=1
    CC="$CC" ./configure --static --prefix="$tp/zlib" >/dev/null
    make -j"$(nproc)" >/dev/null && make install >/dev/null
fi

# ncurses (wide-char) for the curses module and Python 3.13's REPL. There is no terminfo
# database on rust-os: the entries we need are compiled in as fallbacks.
if [ ! -f "$tp/ncurses/lib/libncursesw.a" ]; then
    rm -rf "$tp/build-ncurses" && mkdir -p "$tp/build-ncurses" && cd "$tp/build-ncurses"
    tar xf "$tp/dl/$NCURSES.tar.gz" --strip-components=1
    CC="$CC" ./configure --host=x86_64-pc-linux-musl --prefix="$tp/ncurses" \
        --without-shared --without-cxx --without-cxx-binding --without-ada --without-tests \
        --without-progs --without-manpages --enable-widec --disable-database \
        --with-fallbacks=linux,vt100,xterm,xterm-256color,ansi,screen >/dev/null
    make -j"$(nproc)" >/dev/null && make install >/dev/null
fi

# SQLite (amalgamation) for the sqlite3 module.
if [ ! -f "$tp/sqlite/lib/libsqlite3.a" ]; then
    rm -rf "$tp/build-sqlite" && mkdir -p "$tp/build-sqlite" && cd "$tp/build-sqlite"
    tar xf "$tp/dl/$SQLITE.tar.gz" --strip-components=1
    mkdir -p "$tp/sqlite/lib" "$tp/sqlite/include"
    $CC -O2 -DSQLITE_THREADSAFE=0 -DSQLITE_OMIT_LOAD_EXTENSION -c sqlite3.c -o sqlite3.o
    ar rcs "$tp/sqlite/lib/libsqlite3.a" sqlite3.o
    cp sqlite3.h sqlite3ext.h "$tp/sqlite/include/"
fi

src=$tp/build-python
if [ ! -f "$src/Makefile" ]; then
    rm -rf "$src" && mkdir -p "$src" && cd "$src"
    tar xf "$tp/dl/Python-$PYV.tar.xz" --strip-components=1
    # musl-gcc wraps the host gcc, which reports the glibc multiarch (x86_64-linux-gnu).
    sed -i 's/MULTIARCH=$($CC --print-multiarch 2>\/dev\/null)/MULTIARCH=/' configure
    # Cross-compiling can't probe these by running programs.
    cat > config.site <<'SITE'
ac_cv_file__dev_ptmx=yes
ac_cv_file__dev_ptc=no
ac_cv_buggy_getaddrinfo=no
# no libffi for musl here (and no dlopen): ctypes is out
py_cv_module__ctypes=n/a
SITE
    CONFIG_SITE=$src/config.site CC="$CC" \
    CURSES_CFLAGS="-I$tp/ncurses/include/ncursesw -I$tp/ncurses/include" CURSES_LIBS="-lncursesw" \
    PANEL_CFLAGS="-I$tp/ncurses/include/ncursesw" PANEL_LIBS="-lpanelw" \
    LIBSQLITE3_CFLAGS="-I$tp/sqlite/include" LIBSQLITE3_LIBS="-lsqlite3" \
    CPPFLAGS="-I$tp/zlib/include" \
    LDFLAGS="-static -L$tp/zlib/lib -L$tp/ncurses/lib -L$tp/sqlite/lib -Wl,-Ttext-segment=0x40400000 -Wl,-z,noexecstack" \
    ./configure --host=x86_64-pc-linux-musl --build=x86_64-pc-linux-gnu \
        --with-build-python="$(command -v python3.13 || command -v python3)" \
        --prefix=/disk --disable-shared --disable-test-modules --without-ensurepip \
        --without-doc-strings --with-pymalloc >configure.log 2>&1 || { tail -30 configure.log; exit 1; }
    # No dynamic loading on rust-os: link every extension module into the interpreter.
    sed -i 's/^\*shared\*/*static*/' Modules/Setup.stdlib
fi
cd "$src"
make -j"$(nproc)" python >make.log 2>&1 || { grep -E "error:|\*\*\*|undefined reference" make.log | head -30 || true; exit 1; }

# Stage: interpreter + zipped stdlib.
out=$tp/python-root
rm -rf "$out" && mkdir -p "$out/bin" "$out/lib/python3.13/lib-dynload"
strip -o "$out/bin/python3" python
host_py=$(command -v python3.13 || command -v python3)
"$host_py" - "$src/Lib" "$out/lib/python313.zip" <<'PYEOF'
import sys, os, zipfile, py_compile, importlib.util, tempfile
lib, dst = sys.argv[1], sys.argv[2]
skip_dirs = {"test", "idlelib", "tkinter", "turtledemo", "ensurepip", "lib2to3", "venv",
             "__pycache__", "site-packages", "pydoc_data"}
n = 0
with zipfile.ZipFile(dst, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for dirpath, dirs, files in os.walk(lib):
        dirs[:] = sorted(d for d in dirs if d not in skip_dirs and not d.startswith("idle_test"))
        for f in sorted(files):
            if not f.endswith(".py"): continue
            full = os.path.join(dirpath, f)
            rel = os.path.relpath(full, lib)
            # ship .pyc (no compiling on every start) plus the source for tracebacks
            with tempfile.NamedTemporaryFile(suffix=".pyc") as t:
                py_compile.compile(full, cfile=t.name, dfile=rel, doraise=True, optimize=0)
                z.write(t.name, rel[:-3] + ".pyc")
            z.write(full, rel)
            n += 1
print(f"{n} modules -> {dst} ({os.path.getsize(dst)//1024} KiB)")
PYEOF
ls -l "$out/bin/python3"
