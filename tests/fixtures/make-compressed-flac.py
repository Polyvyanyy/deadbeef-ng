#!/usr/bin/env python3
"""Encode the two small 32-bit predictor reference streams using flac."""

import argparse
from pathlib import Path
import struct
import subprocess
import tempfile


def encode(output, name, raw, flags):
    subprocess.run([
        "flac", *flags, "--verify", "--silent", "--force-raw-format",
        "--endian=little", "--sign=signed", "--channels=2", "--bps=32",
        "--sample-rate=44100", "--blocksize=1024", "--no-padding",
        "--no-seektable", "-o", str(output / f"{name}.flac"), str(raw),
    ], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    args.destination.mkdir()
    with tempfile.TemporaryDirectory(prefix="ddb-flac-") as tmp:
        raw = Path(tmp)
        with (raw / "fixed.raw").open("wb") as fixed, (raw / "lpc.raw").open("wb") as lpc:
            y1, y2 = 100_000_001, 100_100_000
            for i in range(2304):
                fixed.write(struct.pack(
                    "<ii",
                    0x40000000 + 271 * i + (i * i % 23),
                    -0x40000000 + 381 * i - (i * i % 11),
                ))
                sample = ((2 * 4096 - 51) * y1) // 4096 - y2 + (i * 11 % 7) - 3
                y1, y2 = sample, y1
                lpc.write(struct.pack("<ii", sample, sample - 48 - (i % 17)))
        encode(args.destination, "fixed", raw / "fixed.raw", ["--no-mid-side", "--max-lpc-order=0"])
        encode(args.destination, "lpc", raw / "lpc.raw", ["-8", "-e", "-p", "--mid-side"])


if __name__ == "__main__":
    main()
