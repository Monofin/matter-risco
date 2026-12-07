#!/usr/bin/env python3
"""Print the 11-digit Matter manual pairing code for a passcode and discriminator.

Type the code into Home Assistant, Apple Home or Google Home when adding a Matter device.
Usage: matter_pairing_code.py PASSCODE DISCRIMINATOR   (or a --matter-card JSON file)"""
import json
import sys

_D = [[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], [1, 2, 3, 4, 0, 6, 7, 8, 9, 5],
      [2, 3, 4, 0, 1, 7, 8, 9, 5, 6], [3, 4, 0, 1, 2, 8, 9, 5, 6, 7],
      [4, 0, 1, 2, 3, 9, 5, 6, 7, 8], [5, 9, 8, 7, 6, 0, 4, 3, 2, 1],
      [6, 5, 9, 8, 7, 1, 0, 4, 3, 2], [7, 6, 5, 9, 8, 2, 1, 0, 4, 3],
      [8, 7, 6, 5, 9, 3, 2, 1, 0, 4], [9, 8, 7, 6, 5, 4, 3, 2, 1, 0]]
_P = [[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], [1, 5, 7, 6, 2, 8, 3, 0, 9, 4],
      [5, 8, 0, 3, 7, 9, 6, 1, 4, 2], [8, 9, 1, 6, 0, 4, 3, 5, 2, 7],
      [9, 4, 5, 3, 1, 2, 6, 8, 7, 0], [4, 2, 8, 6, 5, 7, 3, 9, 0, 1],
      [2, 7, 9, 3, 8, 0, 6, 4, 1, 5], [7, 0, 4, 6, 9, 1, 3, 2, 5, 8]]
_INV = [0, 4, 3, 2, 1, 5, 6, 7, 8, 9]


def _verhoeff(digits):
    c = 0
    for i, d in enumerate(reversed(digits)):
        c = _D[c][_P[(i + 1) % 8][int(d)]]
    return str(_INV[c])


def manual_code(passcode, discriminator):
    """Matter Core Specification 5.1.4: the short form without vendor and product IDs."""
    if not (0 < passcode < 2**27 and 0 <= discriminator < 2**12):
        raise ValueError("passcode or discriminator out of range")
    short = discriminator >> 8
    digits = f"{short >> 2:01d}{((short & 3) << 14) | (passcode & 0x3FFF):05d}{passcode >> 14:04d}"
    return digits + _verhoeff(digits)


def pretty(code):
    return f"{code[:4]}-{code[4:7]}-{code[7:]}"


if __name__ == "__main__":
    if len(sys.argv) == 2:
        setup = json.load(open(sys.argv[1]))
        passcode, discriminator = setup["passcode"], setup["discriminator"]
    elif len(sys.argv) == 3:
        passcode, discriminator = int(sys.argv[1]), int(sys.argv[2])
    else:
        sys.exit(__doc__)
    print(pretty(manual_code(passcode, discriminator)))
