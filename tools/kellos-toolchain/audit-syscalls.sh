#!/usr/bin/env bash
# List raw `syscall` instructions in Kellos toolchain binaries, by function.
#
#   tools/kellos-toolchain/audit-syscalls.sh <dir> [objdump]
#
# Kellos programs must make system calls only through the Kellos C library
# (libc.so / libc.a, whose numbers come from src/abi/kellos.tbl): a `syscall`
# instruction anywhere else uses a number the Kellos table did not give it (Linux's,
# from rustix's linux_raw backend, linux-raw-sys, or hard-coded asm), which breaks as
# soon as the Kellos numbering diverges. This disassembles every ELF file under <dir>
# (an unpacked dist tarball) and prints each one's count of `syscall` instructions
# with the functions that hold them (symbol names from .symtab or .dynsym; stripped
# code shows as the nearest preceding symbol). Statically linked libc code is expected
# (the libc's own __syscall_cp_asm, __clone, ...): those functions are listed as `libc`.
set -euo pipefail
dir=$1
OBJDUMP=${2:-objdump}
# Functions of the Kellos libc (musl) that are allowed to hold `syscall`.
LIBC='^(__syscall_cp_asm|__clone|__restore_rt|__unmapself|__set_thread_area|vfork|__vfork|_dlstart|_dlstart_c|__dls2|__dls3|_start|_start_c|__cp_begin|__cp_end|__syscall.*|syscall|sigsetjmp|__sigsetjmp|__restore)$'
total=0
while IFS= read -r f; do
    case "${f##*/}" in
        # The Kellos libc itself (the target's self-contained libc.so, a dynamic linker).
        libc.so|libc.so.*|ld-kellos-*) echo "$f: the Kellos libc (allowed)"; continue ;;
    esac
    out=$("$OBJDUMP" -d --no-show-raw-insn "$f" 2>/dev/null | awk '
        /^[0-9a-f]+ <.*>:$/ { sym = substr($2, 2, length($2) - 3) }
        /\tsyscall *$/ { n[sym]++ }
        END { for (s in n) print n[s], s }' | sort -k2)
    [ -z "$out" ] && { echo "$f: 0"; continue; }
    cnt=$(awk '{s += $1} END {print s}' <<< "$out")
    other=$(awk '{print $2}' <<< "$out" | sed 's/@.*//' | grep -Ecv "$LIBC" || true)
    echo "$f: $cnt syscall instructions, $other outside libc"
    while read -r n s; do
        base=${s%%@*}
        if [[ $base =~ $LIBC ]]; then echo "    $n  $s  (libc)"; else echo "    $n  $s"; total=$((total + n)); fi
    done <<< "$out"
done < <(find "$dir" -type f \( -name '*.so' -o -name '*.so.*' -o -perm -u+x \) -exec file {} + | grep ': *ELF' | cut -d: -f1 | sort)
echo "TOTAL outside libc: $total"
