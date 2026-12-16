"""Reference worker: save work-unit chunks to a local Zarr store.

Store layout (see docs/0005-fleet-work-units.md):

    STORE/manifest.json                    job hash and the ordered units
    STORE/units/<unit id>/<array>/         one Zarr array per asset and variable
    STORE/units/<unit id>/receipt.json     written last; no receipt, not done

Each array holds one unit's strip of one asset, shaped (strip height, strip
width) and chunked by the unit's `chunk_edge`. The engine's chunk grid starts at
the strip's top-left corner, so every engine chunk is exactly one Zarr chunk and
workers never read or merge partial chunks. Values are the engine's pixels
only: no validity, AOI-mask or quality arrays. A chunk the engine skipped
reads as the array's fill value.

Driver:  python zarr_worker.py manifest STORE < units.jsonl
Worker:  python zarr_worker.py run STORE < units.jsonl
Reader:  read(STORE)
"""

import hashlib
import json
import os
import shutil
import sys
import uuid
from pathlib import Path
from typing import Any

import numpy as np
import zarr

import tile_ripper


def variable_key(variable: dict[str, Any]) -> str:
    return json.dumps(variable, sort_keys=True)


def array_name(asset_id: str, variable: dict[str, Any]) -> str:
    """A path-safe array name; the real identifiers are array attributes."""
    key = json.dumps([asset_id, variable_key(variable)])
    return hashlib.sha256(key.encode()).hexdigest()[:32]


def write_json(path: Path, value: Any) -> None:
    temporary = path.with_name(f"{path.name}.{uuid.uuid4().hex}")
    temporary.write_text(json.dumps(value))
    os.replace(temporary, path)


def write_manifest(store: Path, units: list[str]) -> None:
    """Driver side: record the job and its units before any worker runs."""
    parsed = [json.loads(unit) for unit in units]
    jobs = {unit["job"] for unit in parsed}
    if len(jobs) != 1:
        raise ValueError(f"units must share one job; found {len(jobs)}")
    store.mkdir(parents=True, exist_ok=True)
    write_json(
        store / "manifest.json",
        {
            "job": jobs.pop(),
            "units": [
                {
                    "id": unit["id"],
                    "sources": [
                        {"asset_id": s["asset_id"], "window": s["window"]}
                        for s in unit["sources"]
                    ],
                }
                for unit in parsed
            ],
        },
    )


def check_aligned(window: dict[str, int], strip: dict[str, int], edge: int) -> None:
    """Fail unless `window` is exactly one chunk of the grid anchored at `strip`."""
    for axis, size in (("x", "width"), ("y", "height")):
        offset = window[axis] - strip[axis]
        end = window[axis] + window[size]
        at_edge = end == strip[axis] + strip[size]
        aligned = (
            offset >= 0 and offset % edge == 0 and end <= strip[axis] + strip[size]
        )
        if not aligned or not (window[size] == edge or at_edge) or window[size] > edge:
            raise ValueError(
                f"chunk window {window} is not one {edge}-pixel chunk of strip {strip}"
            )


def write_unit(worker: tile_ripper.Worker, unit_json: str, directory: Path) -> dict:
    """Stream one unit into `directory`; the receipt is written last."""
    unit = json.loads(unit_json)
    edge = unit["request"]["budget"]["chunk_edge"]
    strips = {s["asset_id"]: s["window"] for s in unit["sources"]}
    group = zarr.open_group(directory, mode="w")
    arrays: dict[str, Any] = {}
    stream = worker.stream(unit_json)
    for chunk in stream:
        strip = strips[chunk.asset_id]
        window = chunk.window
        check_aligned(window, strip, edge)
        name = array_name(chunk.asset_id, chunk.variable)
        if name not in arrays:
            arrays[name] = group.create_array(
                name,
                shape=(strip["height"], strip["width"]),
                chunks=(edge, edge),
                dtype=chunk.array.dtype,
                fill_value=chunk.nodata if chunk.nodata is not None else 0,
                attributes={
                    "asset_id": chunk.asset_id,
                    "variable": chunk.variable,
                    "datetime": chunk.datetime,
                    "window": strip,
                    "transform": list(chunk.transform),
                    "crs": chunk.crs,
                    "nodata": chunk.nodata,
                    "scale": chunk.scale,
                    "offset": chunk.offset,
                    "job": unit["job"],
                    "unit": unit["id"],
                },
            )
        array = arrays[name]
        if chunk.array.dtype != array.dtype:
            raise ValueError(
                f"chunk dtype {chunk.array.dtype} differs from {array.dtype}"
            )
        y, x = window["y"] - strip["y"], window["x"] - strip["x"]
        array[y : y + window["height"], x : x + window["width"]] = chunk.array
    receipt = stream.receipt
    if receipt is None:
        raise RuntimeError(f"unit {unit['id']} ended without a receipt")
    write_json(directory / "receipt.json", receipt)
    return receipt


def run_unit(worker: tile_ripper.Worker, unit_json: str, store: Path) -> dict:
    """Write a unit in a private directory, then publish it with one rename.

    A rerun replaces the old prefix. Because a prefix only appears complete
    (with its receipt) after the rename, a crashed or concurrent run never
    leaves a prefix that looks complete but is not.
    """
    unit_id = json.loads(unit_json)["id"]
    work = store / "work" / f"{unit_id}-{uuid.uuid4().hex}"
    final = store / "units" / unit_id
    final.parent.mkdir(parents=True, exist_ok=True)
    try:
        receipt = write_unit(worker, unit_json, work)
        old = store / "work" / f"old-{uuid.uuid4().hex}"
        try:
            os.rename(final, old)
        except FileNotFoundError:
            pass
        try:
            os.rename(work, final)
        except OSError:
            if not (final / "receipt.json").is_file():
                raise
            # Another run of this unit published first; its content is the same.
        return receipt
    finally:
        shutil.rmtree(work, ignore_errors=True)
        for leftover in (store / "work").glob("old-*"):
            shutil.rmtree(leftover, ignore_errors=True)


def run_worker(store: Path, lines) -> int:
    """One JSON line per unit: the receipt, or a failure record. Returns the
    exit status: non-zero if any unit failed."""
    worker = tile_ripper.Worker()
    failed = False
    for number, line in enumerate(lines, start=1):
        if not line.strip():
            continue
        unit = job = None
        try:
            parsed = json.loads(line)
            unit, job = parsed["id"], parsed["job"]
            record = run_unit(worker, line, store)
        except Exception as error:  # noqa: BLE001 - one bad unit must not stop the worker
            failed = True
            record = {
                "unit": unit,
                "job": job,
                "status": "failed",
                "error": f"{type(error).__name__}: {error}",
                "line": number,
            }
        print(json.dumps(record), flush=True)
    return 1 if failed else 0


def read(store: Path) -> dict[tuple[str, str], tuple[np.ndarray, dict[str, int]]]:
    """Strips of every unit, concatenated along y in manifest order.

    Returns {(asset_id, variable key): (array, combined window)}. Refuses to
    read unless every manifest unit has a receipt for this job. Reads eagerly
    into numpy. A strip whose chunks were all skipped reads as fill.
    """
    manifest = json.loads((store / "manifest.json").read_text())
    missing = []
    unit_arrays: dict[str, dict[str, Any]] = {}
    for unit in manifest["units"]:
        directory = store / "units" / unit["id"]
        if not (directory / "receipt.json").is_file():
            missing.append(unit["id"])
            continue
        receipt = json.loads((directory / "receipt.json").read_text())
        if receipt["unit"] != unit["id"] or receipt["job"] != manifest["job"]:
            raise ValueError(
                f"receipt for unit {unit['id']} names unit {receipt['unit']} "
                f"of job {receipt['job']}, not job {manifest['job']}"
            )
        unit_arrays[unit["id"]] = {
            child.name: zarr.open_array(child, mode="r")
            for child in directory.iterdir()
            if child.is_dir()
        }
    if missing:
        raise ValueError(f"units without a receipt: {', '.join(missing)}")

    names = {}
    for arrays in unit_arrays.values():
        for name, array in arrays.items():
            names[name] = (array.attrs["asset_id"], array.attrs["variable"])

    result = {}
    for name, (asset_id, variable) in names.items():
        holders = [
            (unit["id"], s["window"])
            for unit in manifest["units"]
            for s in unit["sources"]
            if s["asset_id"] == asset_id
        ]
        windows = [window for _, window in holders]
        for before, after in zip(windows, windows[1:]):
            same_columns = (before["x"], before["width"]) == (
                after["x"],
                after["width"],
            )
            if not same_columns or before["y"] + before["height"] != after["y"]:
                raise ValueError(
                    f"strips of {asset_id} are not contiguous: {before}, {after}"
                )
        template = next(a[name] for a in unit_arrays.values() if name in a)
        parts = []
        for unit_id, strip in holders:
            if name in unit_arrays[unit_id]:
                parts.append(unit_arrays[unit_id][name][:])
            else:
                shape = (strip["height"], strip["width"])
                parts.append(np.full(shape, template.fill_value, template.dtype))
        combined = {**windows[0], "height": sum(w["height"] for w in windows)}
        result[(asset_id, variable_key(variable))] = (np.concatenate(parts), combined)
    return result


def main(argv: list[str]) -> int:
    if len(argv) != 3 or argv[1] not in ("manifest", "run"):
        print(
            "usage: zarr_worker.py (manifest|run) STORE < units.jsonl", file=sys.stderr
        )
        return 2
    store = Path(argv[2])
    if argv[1] == "manifest":
        write_manifest(store, [line for line in sys.stdin if line.strip()])
        return 0
    return run_worker(store, sys.stdin)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
