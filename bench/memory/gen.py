#!/usr/bin/env python3
"""Writes LINES lines of coding-agent-style terminal output to stdout.

Every line fits in 205 columns, so one line becomes one terminal row. The output
depends only on SEED, so it is identical on every machine.

Usage: gen.py LINES SEED [mixed|blank|fullbg|plain]
"""

import random
import sys

COLS = 205
WORDS = (
    "the server pane scrollback memory row cell parser detection agent claude build "
    "test passes fails refactor function module struct allocation resize archive "
    "slab budget bytes lines terminal socket client fn let mut impl self return"
).split()


def words(rnd, lo, hi, width=180):
    out = []
    for _ in range(rnd.randint(lo, hi)):
        word = rnd.choice(WORDS)
        if sum(len(w) + 1 for w in out) + len(word) > width:
            break
        out.append(word)
    return " ".join(out)


def prose(rnd):
    ws = words(rnd, 8, 30).split(" ")
    if rnd.random() < 0.3:
        i = rnd.randrange(len(ws))
        ws[i] = f"\x1b[1m{ws[i]}\x1b[22m"
    if rnd.random() < 0.2:
        i = rnd.randrange(len(ws))
        ws[i] = f"\x1b[38;5;{rnd.randint(1, 230)}m{ws[i]}\x1b[39m"
    if rnd.random() < 0.03:
        ws.append("构建成功 ✅")
    prefix = rnd.choice(["", "", "  ", "⏺ ", "  ⎿  ", "  - "])
    return prefix + " ".join(ws)


def diff(rnd):
    # Shaped like `git log -p --color=always`.
    r = rnd.random()
    if r < 0.05:
        return f"\x1b[33mcommit {rnd.getrandbits(160):040x}\x1b[m"
    if r < 0.12:
        a, b = rnd.randint(1, 900), rnd.randint(1, 40)
        return f"\x1b[36m@@ -{a},{b} +{a},{b + 1} @@\x1b[m fn {rnd.choice(WORDS)}()"
    if r < 0.40:
        return f"\x1b[32m+\x1b[m\x1b[32m{' ' * rnd.choice([0, 4, 8, 12])}{words(rnd, 2, 12)}\x1b[m"
    if r < 0.60:
        return f"\x1b[31m-{' ' * rnd.choice([0, 4, 8])}{words(rnd, 2, 12)}\x1b[m"
    return f" {' ' * rnd.choice([0, 4, 8, 12])}{words(rnd, 2, 14)}"


def fullbg(rnd):
    # A diff line whose background color runs to the right edge.
    color = rnd.choice(["48;2;34;92;43", "48;2;122;41;54"])
    sign = "+" if "92" in color else "-"
    return f"\x1b[{color}m{rnd.randint(1, 999):>4} {sign}  {words(rnd, 3, 12)}\x1b[K\x1b[0m"


def listing(rnd):
    # Shaped like `ls -la --color=always`.
    name = rnd.choice(WORDS) + rnd.choice(["", ".rs", ".toml", ".md", "-cli"])
    color = rnd.choice(["01;34", "01;32", "0", "01;36"])
    size = rnd.randint(0, 9_999_999)
    return f"-rwxr-xr-x 1 root root {size:>8} Mar  3 12:00 \x1b[{color}m{name}\x1b[0m"


def box(rnd):
    left, right = rnd.choice([("╭", "╮"), ("╰", "╯")])
    return f"\x1b[38;5;244m{left}{'─' * (COLS - 2)}{right}\x1b[0m"


def mixed(rnd):
    r = rnd.random()
    if r < 0.38:
        return prose(rnd)
    if r < 0.58:
        return diff(rnd)
    if r < 0.66:
        return fullbg(rnd)
    if r < 0.80:
        return ""
    if r < 0.90:
        return listing(rnd)
    if r < 0.93:
        return box(rnd)
    return f"\x1b[32m   Compiling\x1b[0m {rnd.choice(WORDS)} v0.{rnd.randint(1, 30)}.0"


KINDS = {
    "mixed": mixed,
    "blank": lambda rnd: "",
    "fullbg": fullbg,
    "plain": lambda rnd: words(rnd, 5, 25),
}


def main():
    lines, seed = int(sys.argv[1]), int(sys.argv[2])
    kind = KINDS[sys.argv[3] if len(sys.argv) > 3 else "mixed"]
    rnd = random.Random(seed)
    out = sys.stdout
    for _ in range(lines):
        out.write(kind(rnd) + "\x1b[0m\r\n")


if __name__ == "__main__":
    main()
