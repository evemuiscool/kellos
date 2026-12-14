#!/usr/bin/env python3
"""Partition-table side of tools/install-disk.sh: read the table, plan the install,
write MBR entries, checksum the regions that must not change.

    disk-plan.py plan TARGET ESP_SECTORS DATA_SECTORS|rest
        Prints shell assignments (KEY='value'): the table's label and the install's
        state and plan, or ERROR='...' when the disk can't take an install.
    disk-plan.py write-mbr TARGET SECTOR0_SHA256 SLOT START SIZE TYPE [SLOT START SIZE TYPE]
        Fill empty MBR entries (SLOT 1..4) and nothing else: sector 0 is read, checked
        against SECTOR0_SHA256 (as planned), changed in those 16-byte entries only,
        written back and read again.
    disk-plan.py sums TARGET BYTE_OFFSET:LENGTH...
        sha256 of each region, one "region hash" line each.
    disk-plan.py same-table BEFORE_JSON AFTER_JSON [NEW_COUNT]
        `sfdisk -J` before and after: every partition before is still there unchanged,
        and exactly NEW_COUNT (default 2) were added.

TARGET is a disk image file or a whole-disk device (as root). Only write-mbr writes,
and only to sector 0.
"""
import hashlib
import json
import os
import re
import struct
import subprocess
import sys

SECTOR = 512
ALIGN = 2048                       # 1 MiB
MBR_DATA_TYPE = 0x7F               # block::MBR_KELLOS_DATA
MBR_ESP_TYPE = 0xEF
MBR_EXTENDED = (0x05, 0x0F, 0x85)
GPT_DATA_TYPE = "326B31F5-4C58-4EE9-806B-4EBBC6B98DDC"   # block::GUID_KELLOS_DATA
GPT_ESP_TYPE = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
DATA_LABEL = b"KELLOS-DATA"
ESP_LABEL = b"KELLOS     "         # FAT volume label, 11 bytes padded
GPT_ESP_NAME = "KELLOS-ESP"
GPT_DATA_NAME = "KELLOS-DATA"
MIN_ESP = 64 << 11                 # 64 MiB in sectors
MIN_DATA = 256 << 11               # 256 MiB
MBR_LIMIT = 1 << 32                # MBR entries hold 32-bit sector numbers
HEADTAIL = 2048                    # sectors checksummed at each end of a partition


def size_sectors(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        return os.lseek(fd, 0, os.SEEK_END) // SECTOR
    finally:
        os.close(fd)


def read_at(path, off, n):
    with open(path, "rb") as f:
        f.seek(off)
        return f.read(n)


def ext_label(path, start):
    """The ext2/3/4 volume label of the filesystem at sector START, or None."""
    sb = read_at(path, start * SECTOR + 1024, 1024)
    if len(sb) < 1024 or struct.unpack_from("<H", sb, 56)[0] != 0xEF53:
        return None
    return sb[120:136].rstrip(b"\0")


def fat_label(path, start):
    """The FAT32 volume label (boot sector) at sector START, or None."""
    bs = read_at(path, start * SECTOR, 512)
    if len(bs) < 512 or bs[510:512] != b"\x55\xaa" or bs[82:90] != b"FAT32   ":
        return None
    return bs[71:82]


def mbr_entries(s0):
    out = []
    for i in range(4):
        e = s0[446 + 16 * i: 462 + 16 * i]
        out.append({"slot": i + 1, "boot": e[0], "type": e[4],
                    "start": struct.unpack_from("<I", e, 8)[0], "size": struct.unpack_from("<I", e, 12)[0]})
    return out


def ebr_chain(path, ext_start, total):
    """EBR sectors and logical partitions of the extended partition at EXT_START."""
    ebrs, logicals, cur, seen = [], [], ext_start, set()
    while cur and cur < total and cur not in seen and len(seen) < 128:
        seen.add(cur)
        s = read_at(path, cur * SECTOR, SECTOR)
        if len(s) < SECTOR or s[510:512] != b"\x55\xaa":
            break
        ebrs.append(cur)
        e1, e2 = mbr_entries(s)[0], mbr_entries(s)[1]
        if e1["type"] and e1["size"]:
            logicals.append({"start": cur + e1["start"], "size": e1["size"], "type": e1["type"]})
        cur = ext_start + e2["start"] if e2["type"] in MBR_EXTENDED and e2["size"] else 0
    return ebrs, logicals


def gaps(occupied, lo, hi):
    """Free [start, end) ranges between LO and HI, aligned to 1 MiB."""
    out, pos = [], lo
    for s, e in sorted(occupied):
        if s > pos:
            out.append((pos, s))
        pos = max(pos, e)
    if hi > pos:
        out.append((pos, hi))
    res = []
    for s, e in out:
        s = -(-s // ALIGN) * ALIGN
        e = e // ALIGN * ALIGN
        if e > s:
            res.append((s, e))
    return res


def headtail(start, size):
    """Byte regions: the first and last 1 MiB (or all) of a partition."""
    if size <= 2 * HEADTAIL:
        return ["%d:%d" % (start * SECTOR, size * SECTOR)]
    return ["%d:%d" % (start * SECTOR, HEADTAIL * SECTOR),
            "%d:%d" % ((start + size - HEADTAIL) * SECTOR, HEADTAIL * SECTOR)]


def q(v):
    return "'" + str(v).replace("'", "'\\''") + "'"


def emit(d):
    for k, v in d.items():
        print("%s=%s" % (k, q(v)))


def plan(target, esp_want, data_want):
    total = size_sectors(target)
    s0 = read_at(target, 0, SECTOR)
    out = {"SECTORS": total, "SECTOR0_SHA": hashlib.sha256(s0).hexdigest()}
    if len(s0) < SECTOR or s0[510:512] != b"\x55\xaa":
        return dict(out, ERROR="no partition table on it (no MBR signature): the installer only adds to an existing MBR or GPT table")
    ents = mbr_entries(s0)
    if any(e["type"] == 0xEE for e in ents):
        return dict(out, **plan_gpt(target, total, esp_want, data_want))
    return dict(out, **plan_mbr(target, total, s0, ents, esp_want, data_want))


def choose(gap_list, esp_want, data_want):
    """(esp_start, esp_size, data_start, data_size) in the largest gap, or an error."""
    if not gap_list:
        return None, "no free space on the disk (shrink a partition first)"
    s, e = max(gap_list, key=lambda g: g[1] - g[0])
    have = e - s
    esp = esp_want // ALIGN * ALIGN
    if esp < MIN_ESP:
        return None, "--esp-size is under 64 MiB"
    if data_want == "rest":
        data = have - esp
    else:
        data = int(data_want) // ALIGN * ALIGN
    if data < MIN_DATA or esp + data > have:
        return None, ("the largest free space is %d MiB (sectors %d-%d): too small for a %d MiB EFI "
                      "partition and a %s data partition (at least 256 MiB)"
                      % (have >> 11, s, e - 1, esp >> 11,
                         "rest-of-the-space" if data_want == "rest" else "%d MiB" % (data >> 11)))
    return (s, esp, s + esp, data), None


def plan_mbr(target, total, s0, ents, esp_want, data_want):
    out = {"LABEL": "dos"}
    used = [e for e in ents if e["type"] and e["size"]]
    protect = ["0:446", "510:2"]
    occupied = [(0, ALIGN)]
    exts = []
    for e in used:
        protect.append("%d:16" % (446 + 16 * (e["slot"] - 1)))
        protect += headtail(e["start"], e["size"])
        occupied.append((e["start"], e["start"] + e["size"]))
        if e["type"] in MBR_EXTENDED:
            ebrs, logicals = ebr_chain(target, e["start"], total)
            exts.append(e)
            protect += ["%d:%d" % (b * SECTOR, SECTOR) for b in ebrs]
            for l in logicals:
                protect += headtail(l["start"], l["size"])
    data = [e for e in used if e["type"] == MBR_DATA_TYPE]
    esps = [e for e in used if e["type"] == MBR_ESP_TYPE]
    if len(data) > 1:
        return dict(out, ERROR="more than one type-0x7f partition: remove the extra one by hand")
    if data:
        d = data[0]
        ours = [e for e in esps if fat_label(target, e["start"]) in (ESP_LABEL, None)]
        if len(ours) != 1:
            return dict(out, ERROR="a Kellos data partition (type 0x7f) but no single Kellos EFI partition (type 0xef, label KELLOS or unformatted) next to it")
        esp = ours[0]
        installed = ext_label(target, d["start"]) == DATA_LABEL
        # Everything except the EFI partition (and, when resuming, the data partition).
        keep = [r for r in protect if r not in headtail(esp["start"], esp["size"])]
        if not installed:
            keep = [r for r in keep if r not in headtail(d["start"], d["size"])]
        return dict(out, STATE="installed" if installed else "resume",
                    ESP_NR=esp["slot"], ESP_START=esp["start"], ESP_SIZE=esp["size"],
                    DATA_NR=d["slot"], DATA_START=d["start"], DATA_SIZE=d["size"],
                    PROTECT=" ".join(keep))
    free = [e["slot"] for e in ents if not e["type"] and not e["size"] and not e["start"]]
    if len(free) < 2:
        return dict(out, ERROR="the MBR has %d free primary slot(s); the install needs 2 (an EFI and a data partition). "
                               "Free one (e.g. by deleting an unused primary partition) first" % len(free))
    lim = min(total, MBR_LIMIT)
    # Primaries only: the space inside an extended partition is for logical ones.
    g = gaps(occupied, ALIGN, lim)
    pick, err = choose(g, esp_want, data_want)
    if err:
        return dict(out, ERROR=err)
    es, en, ds, dn = pick
    return dict(out, STATE="fresh", ESP_NR=free[0], ESP_START=es, ESP_SIZE=en,
                DATA_NR=free[1], DATA_START=ds, DATA_SIZE=dn, PROTECT=" ".join(protect))


def sfdisk_json(target):
    r = subprocess.run(["sfdisk", "-J", target], capture_output=True, text=True)
    if r.returncode:
        raise SystemExit("disk-plan: sfdisk -J %s: %s" % (target, r.stderr.strip()))
    return json.loads(r.stdout)["partitiontable"]


def plan_gpt(target, total, esp_want, data_want):
    out = {"LABEL": "gpt"}
    t = sfdisk_json(target)
    if t.get("label") != "gpt":
        return dict(out, ERROR="a protective MBR but sfdisk reads no GPT")
    first, last = t["firstlba"], t["lastlba"]
    parts = t.get("partitions", [])
    # The partition table itself: the protective MBR's boot code, the primary header and
    # entries are rewritten by sfdisk, so those are checked by `same-table` instead.
    protect = ["0:446", "510:2"]
    occupied = [(0, first), (last + 1, total)]
    for p in parts:
        protect += headtail(p["start"], p["size"])
        occupied.append((p["start"], p["start"] + p["size"]))
    num = lambda p: int(re.search(r"(\d+)$", p["node"]).group(1))
    data = [p for p in parts if p["type"].upper() == GPT_DATA_TYPE and p.get("name") == GPT_DATA_NAME]
    esps = [p for p in parts if p["type"].upper() == GPT_ESP_TYPE and p.get("name") == GPT_ESP_NAME]
    if len(data) > 1 or len(esps) > 1:
        return dict(out, ERROR="more than one KELLOS-DATA or KELLOS-ESP partition: remove the extra one by hand")
    if data or esps:
        if not (data and esps):
            return dict(out, ERROR="only one of KELLOS-ESP and KELLOS-DATA is there: remove it or make the other by hand")
        d, esp = data[0], esps[0]
        installed = ext_label(target, d["start"]) == DATA_LABEL
        keep = [r for r in protect if r not in headtail(esp["start"], esp["size"])]
        if not installed:
            keep = [r for r in keep if r not in headtail(d["start"], d["size"])]
        return dict(out, STATE="installed" if installed else "resume",
                    ESP_NR=num(esp), ESP_START=esp["start"], ESP_SIZE=esp["size"],
                    DATA_NR=num(d), DATA_START=d["start"], DATA_SIZE=d["size"], PROTECT=" ".join(keep))
    g = gaps(occupied, max(first, ALIGN), last + 1)
    pick, err = choose(g, esp_want, data_want)
    if err:
        return dict(out, ERROR=err)
    es, en, ds, dn = pick
    return dict(out, STATE="fresh", ESP_NR="", ESP_START=es, ESP_SIZE=en,
                DATA_NR="", DATA_START=ds, DATA_SIZE=dn, PROTECT=" ".join(protect))


def write_mbr(target, sha, specs):
    with open(target, "r+b") as f:
        s0 = bytearray(f.read(SECTOR))
        if hashlib.sha256(s0).hexdigest() != sha:
            raise SystemExit("disk-plan: sector 0 of %s changed since the plan: nothing written" % target)
        before = bytes(s0)
        ents = mbr_entries(s0)
        for slot, start, size, typ in specs:
            e = ents[slot - 1]
            if e["type"] or e["size"] or e["start"]:
                raise SystemExit("disk-plan: MBR slot %d is not empty: nothing written" % slot)
            if start + size > MBR_LIMIT:
                raise SystemExit("disk-plan: partition past 2 TiB in an MBR: nothing written")
            # Boot flag 0; CHS fields "past the end" (LBA only), as Linux's tools do.
            s0[446 + 16 * (slot - 1): 462 + 16 * (slot - 1)] = (
                bytes([0, 0xFE, 0xFF, 0xFF, typ, 0xFE, 0xFF, 0xFF]) + struct.pack("<II", start, size))
        changed = [i for i in range(SECTOR) if s0[i] != before[i]]
        allowed = set()
        for slot, *_ in specs:
            allowed.update(range(446 + 16 * (slot - 1), 462 + 16 * (slot - 1)))
        if not set(changed) <= allowed:
            raise SystemExit("disk-plan: internal error: would change bytes outside the new entries: nothing written")
        f.seek(0)
        f.write(s0)
        f.flush()
        os.fsync(f.fileno())
    if read_at(target, 0, SECTOR) != bytes(s0):
        raise SystemExit("disk-plan: sector 0 reads back differently after writing")


def sums(target, regions):
    with open(target, "rb") as f:
        for r in regions:
            off, n = (int(x) for x in r.split(":"))
            f.seek(off)
            h = hashlib.sha256()
            left = n
            while left:
                b = f.read(min(left, 1 << 20))
                if not b:
                    break
                h.update(b)
                left -= len(b)
            print(r, h.hexdigest())


def same_table(before, after, new_count):
    key = lambda p: (p["start"], p["size"], p["type"].upper(), p.get("name"), p.get("uuid"), p.get("bootable"))
    b = [key(p) for p in json.load(open(before))["partitiontable"].get("partitions", [])]
    a = [key(p) for p in json.load(open(after))["partitiontable"].get("partitions", [])]
    missing = [p for p in b if p not in a]
    if missing:
        raise SystemExit("disk-plan: partitions changed or gone: %s" % missing)
    if len(a) - len(b) != new_count:
        raise SystemExit("disk-plan: %d partitions added, expected %d" % (len(a) - len(b), new_count))


def main(argv):
    if len(argv) < 3:
        raise SystemExit(__doc__)
    cmd, target = argv[1], argv[2]
    if cmd == "plan":
        emit(plan(target, int(argv[3]), argv[4]))
    elif cmd == "write-mbr":
        sha, rest = argv[3], argv[4:]
        if not rest or len(rest) % 4:
            raise SystemExit(__doc__)
        specs = [(int(rest[i]), int(rest[i + 1]), int(rest[i + 2]), int(rest[i + 3], 16)) for i in range(0, len(rest), 4)]
        write_mbr(target, sha, specs)
    elif cmd == "sums":
        sums(target, argv[3:])
    elif cmd == "same-table":
        same_table(target, argv[3], int(argv[4]) if len(argv) > 4 else 2)
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
