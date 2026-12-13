#!/usr/bin/env python3
"""Check that a WAV file (QEMU's wav audiodev, tests/sound.rs) holds the given tones.

    tools/wavcheck.py FILE HZ[:MIN_MS] ...

For each tone, counts the 20 ms windows where it is the dominant frequency (Goertzel,
against neighbouring frequencies and the window's energy) and fails unless they add up
to at least MIN_MS (default 300). Also prints the tone segments it found."""
import math, struct, sys, wave

def goertzel(xs, rate, hz):
    w = 2 * math.pi * hz / rate
    c = 2 * math.cos(w)
    s1 = s2 = 0.0
    for x in xs:
        s1, s2 = x + c * s1 - s2, s1
    return s1 * s1 + s2 * s2 - c * s1 * s2

def main():
    path, specs = sys.argv[1], sys.argv[2:]
    with wave.open(path) as w:
        rate, ch, width, n = w.getframerate(), w.getnchannels(), w.getsampwidth(), w.getnframes()
        data = w.readframes(n)
    if width != 2:
        sys.exit(f"wavcheck: {width}-byte samples unsupported")
    samples = struct.unpack(f"<{len(data) // 2}h", data)
    left = samples[::ch]
    print(f"wavcheck: {path}: {rate} Hz, {ch} ch, {n} frames ({n / rate:.2f} s), peak {max(map(abs, left), default=0)}")
    win = rate // 50
    tones = []
    for spec in specs:
        hz, _, ms = spec.partition(":")
        tones.append((float(hz), int(ms or 300)))
    found = {hz: 0 for hz, _ in tones}
    last = None
    for i in range(0, len(left) - win, win):
        xs = left[i:i + win]
        energy = sum(x * x for x in xs)
        if energy < win * 100 ** 2:  # quieter than ~ -50 dBFS: silence
            cur = None
        else:
            cur = None
            for hz, _ in tones:
                p = goertzel(xs, rate, hz)
                # A pure tone puts ~half of the window's energy * N / 2 into its bin.
                if p > 0.25 * energy * win / 2:
                    cur = hz
                    found[hz] += 20
        if cur != last:
            print(f"  {i / rate:7.3f} s: {cur or 'silence/other'}")
            last = cur
    ok = True
    for hz, need in tones:
        print(f"  {hz:g} Hz: {found[hz]} ms (need {need})")
        ok &= found[hz] >= need
    sys.exit(0 if ok else 1)

main()
