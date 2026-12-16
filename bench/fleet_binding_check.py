#!/usr/bin/env python3
"""T10: compare the Python binding's decoded arrays with the CLI workers' receipts.

Usage: python3 bench/fleet_binding_check.py RUN_DIR --out FILE
"""

import argparse
import json
import os
import sys
from pathlib import Path

import numpy as np

UNSIGNED = {
    np.dtype("uint8"): np.uint8,
    np.dtype("int8"): np.uint8,
    np.dtype("uint16"): np.uint16,
    np.dtype("int16"): np.uint16,
    np.dtype("uint32"): np.uint32,
    np.dtype("int32"): np.uint32,
    np.dtype("float32"): np.uint32,
    np.dtype("uint64"): np.uint64,
    np.dtype("int64"): np.uint64,
    np.dtype("float64"): np.uint64,
}


def splitmix64(z):
    z = z + np.uint64(0x9E3779B97F4A7C15)
    z = (z ^ (z >> np.uint64(30))) * np.uint64(0xBF58476D1CE4E5B9)
    z = (z ^ (z >> np.uint64(27))) * np.uint64(0x94D049BB133111EB)
    return z ^ (z >> np.uint64(31))


def array_fingerprint(array, x, y):
    array = np.ascontiguousarray(array)
    bits = array.view(UNSIGNED[array.dtype]).astype(np.uint64)
    height, width = array.shape
    with np.errstate(over="ignore"):
        rows = (np.arange(y, y + height, dtype=np.uint64) << np.uint64(32))[:, None]
        columns = np.arange(x, x + width, dtype=np.uint64)[None, :]
        hashes = splitmix64((rows | columns) ^ splitmix64(bits))
        checksum = int(hashes.sum(dtype=np.uint64))
    return array.size, checksum


def add(samples, asset_id, count, checksum):
    entry = samples.setdefault(asset_id, {"count": 0, "checksum": 0})
    entry["count"] += count
    entry["checksum"] = (entry["checksum"] + checksum) % 2**64


def to_hex(samples):
    return {
        asset_id: {"count": entry["count"], "checksum": f"{entry['checksum']:016x}"}
        for asset_id, entry in samples.items()
    }


def add_receipt(samples, receipt_samples):
    for asset_id, entry in receipt_samples.items():
        add(samples, asset_id, entry["count"], int(entry["checksum"], 16))


def cli_receipts(run_dir):
    for path in sorted(run_dir.glob("worker-*.stdout")):
        for line in path.read_text().splitlines():
            try:
                receipt = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(receipt, dict) and receipt.get("status") == "complete":
                yield receipt


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("run_dir", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if args.out.exists():
        sys.exit(f"refusing to overwrite {args.out}")

    os.environ["TILE_RIPPER_COG_BACKEND"] = "native"
    import tile_ripper

    worker = tile_ripper.Worker()
    total = {}
    units = 0
    chunks = 0
    mismatches = []
    for line in (args.run_dir / "units.jsonl").read_text().splitlines():
        if not line.strip():
            continue
        units += 1
        unit_samples = {}
        stream = worker.stream(line)
        for chunk in stream:
            chunks += 1
            window = chunk.window
            count, checksum = array_fingerprint(chunk.array, window["x"], window["y"])
            add(unit_samples, chunk.asset_id, count, checksum)
        receipt = stream.receipt
        if receipt is None:
            mismatches.append(f"unit {units}: no receipt")
        else:
            expected = {}
            add_receipt(expected, receipt.get("samples", {}))
            if to_hex(unit_samples) != to_hex(expected):
                mismatches.append(f"unit {units}: samples differ from receipt")
        for asset_id, entry in unit_samples.items():
            add(total, asset_id, entry["count"], entry["checksum"])

    cli = {}
    for receipt in cli_receipts(args.run_dir):
        add_receipt(cli, receipt.get("samples", {}))
    if to_hex(total) != to_hex(cli):
        mismatches.append("merged samples differ from CLI worker receipts")

    result = {
        "pass": not mismatches,
        "units": units,
        "chunks": chunks,
        "samples": to_hex(total),
        "cli_samples": to_hex(cli),
        "mismatches": mismatches,
    }
    args.out.write_text(json.dumps(result, indent=2) + "\n")
    sys.exit(0 if result["pass"] else 1)


if __name__ == "__main__":
    main()
