"""Offline tests for the reference Zarr worker in examples/zarr_worker.py.

The selection starts at pixel (3, 3) of the 32x32 fixture, which has 16-pixel
blocks, so neither the whole job's chunk grid nor the strips' grids line up with
the file's blocks or with each other. No independent raster reader (rasterio,
GDAL, tifffile, Pillow) is in the dev environment, so the reference is the
unsplit job streamed through the binding.
"""

import json
import subprocess
import sys
from pathlib import Path
from typing import cast

import numpy as np
import pytest

import tile_ripper

zarr = pytest.importorskip("zarr", reason="zarr needs Python 3.11 or later")

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE = ROOT / "python" / "examples" / "zarr_worker.py"
sys.path.insert(0, str(EXAMPLE.parent))
import zarr_worker  # noqa: E402

FIXTURE = ROOT / "tests" / "data" / "native_cog" / "hls_int16.tif"
# One byte per unit splits the selection at the fixture's 16-pixel block row.
ONE_BYTE_MIB = 0.000001
KEY = ("scene", json.dumps({"index": 1, "kind": "band"}, sort_keys=True))


def request() -> dict:
    return {
        "source": {
            "kind": "assets",
            "assets": [
                {
                    "id": "scene",
                    "locator": str(FIXTURE),
                    "format": "cog",
                    "datetime": None,
                }
            ],
        },
        "spatial": {
            "kind": "bounds",
            "crs": "EPSG:32617",
            "bbox": [500090.0, 3999190.0, 500840.0, 3999910.0],
        },
        "time": None,
        "variables": [{"kind": "band", "index": 1}],
        "grid": {"kind": "native"},
        "sink": {"kind": "callback"},
        "budget": {
            "buffer_bytes": 16 * 1024 * 1024,
            "max_nodes": 4096,
            "chunk_edge": 16,
        },
    }


@pytest.fixture(scope="module")
def units() -> list[str]:
    split = tile_ripper.units(request(), target_mib=ONE_BYTE_MIB)
    windows = [json.loads(unit)["sources"][0]["window"] for unit in split]
    assert len(split) >= 2
    assert windows[0]["y"] % 16 != 0 and windows[0]["x"] % 16 != 0
    return split


@pytest.fixture(scope="module")
def expected() -> tuple[np.ndarray, dict]:
    """The unsplit job's pixels and selection window, from the binding."""
    [whole] = tile_ripper.units(request())
    strip = json.loads(whole)["sources"][0]["window"]
    grid = np.full((strip["height"], strip["width"]), -1, np.int32)
    for chunk in tile_ripper.Worker().stream(whole):
        w = chunk.window
        y, x = w["y"] - strip["y"], w["x"] - strip["x"]
        grid[y : y + w["height"], x : x + w["width"]] = chunk.array
    assert (grid != -1).all()
    assert (grid != -9999).any()
    return grid.astype(np.int16), strip


def lines(units: list[str]) -> str:
    return "".join(unit + "\n" for unit in units)


def start(store: Path, units: list[str]) -> subprocess.Popen:
    process = subprocess.Popen(
        [sys.executable, str(EXAMPLE), "run", str(store)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    assert process.stdin is not None
    process.stdin.write(lines(units))
    process.stdin.close()
    return process


def finish(process: subprocess.Popen) -> list[dict]:
    output, _ = process.communicate()
    assert process.returncode == 0
    return [json.loads(line) for line in output.splitlines()]


def prepare(tmp_path: Path, units: list[str]) -> Path:
    store = tmp_path / "store"
    zarr_worker.write_manifest(store, units)
    return store


def assert_reads_as(store: Path, expected: tuple[np.ndarray, dict]) -> None:
    pixels, window = expected
    result = zarr_worker.read(store)
    assert list(result) == [KEY]
    array, combined = result[KEY]
    assert combined == window
    assert array.dtype == np.int16
    np.testing.assert_array_equal(array, pixels)


def test_split_units_read_back_as_the_unsplit_job(tmp_path, units, expected):
    store = prepare(tmp_path, units)
    records = finish(start(store, units))
    assert [r["unit"] for r in records] == [json.loads(u)["id"] for u in units]
    assert all(r["status"] == "complete" for r in records)
    assert_reads_as(store, expected)

    # One Zarr array per unit, chunked on the unit's own grid, attributes set.
    for unit in units:
        parsed = json.loads(unit)
        [array] = [
            zarr.open_array(child, mode="r")
            for child in (store / "units" / parsed["id"]).iterdir()
            if child.is_dir()
        ]
        strip = parsed["sources"][0]["window"]
        assert array.shape == (strip["height"], strip["width"])
        assert array.chunks == (16, 16)
        assert array.attrs["asset_id"] == "scene"
        assert array.attrs["window"] == strip
        assert array.attrs["job"] == parsed["job"]
        assert array.attrs["nodata"] == -9999.0
        assert array.fill_value == -9999


def test_two_concurrent_workers_over_disjoint_units(tmp_path, units, expected):
    store = prepare(tmp_path, units)
    halves = [units[::2], units[1::2]]
    for records in map(finish, [start(store, half) for half in halves]):
        assert all(r["status"] == "complete" for r in records)
    assert_reads_as(store, expected)


def test_rerunning_a_unit_leaves_the_result_unchanged(tmp_path, units, expected):
    store = prepare(tmp_path, units)
    finish(start(store, units))
    finish(start(store, units[:1]))
    assert_reads_as(store, expected)
    assert not list((store / "work").iterdir())


def test_the_same_unit_in_two_processes_at_once(tmp_path, units, expected):
    store = prepare(tmp_path, units)
    repeated = units * 4
    processes = [start(store, repeated), start(store, repeated)]
    for records in map(finish, processes):
        assert all(r["status"] == "complete" for r in records)
    assert_reads_as(store, expected)


def test_a_missing_receipt_is_refused_and_named(tmp_path, units):
    store = prepare(tmp_path, units)
    finish(start(store, units))
    (store / "units" / json.loads(units[1])["id"] / "receipt.json").unlink()
    with pytest.raises(ValueError, match=json.loads(units[1])["id"]):
        zarr_worker.read(store)
    unstarted = prepare(tmp_path / "other", units)
    finish(start(unstarted, units[:1]))
    with pytest.raises(ValueError) as error:
        zarr_worker.read(unstarted)
    assert json.loads(units[1])["id"] in str(error.value)
    assert json.loads(units[0])["id"] not in str(error.value)


def test_a_receipt_for_another_job_is_refused(tmp_path, units):
    store = prepare(tmp_path, units)
    finish(start(store, units))
    path = store / "units" / json.loads(units[0])["id"] / "receipt.json"
    receipt = json.loads(path.read_text())
    path.write_text(json.dumps({**receipt, "job": "0" * 64}))
    with pytest.raises(ValueError, match="not job"):
        zarr_worker.read(store)


def test_a_bad_line_is_reported_and_later_units_still_run(tmp_path, units, expected):
    store = prepare(tmp_path, units)
    process = start(store, [units[0], "not json", '{"not": "a unit"}', *units[1:]])
    output, _ = process.communicate()
    assert process.returncode != 0
    records = [json.loads(line) for line in output.splitlines()]
    assert [r["status"] for r in records] == ["complete", "failed", "failed"] + [
        "complete"
    ] * (len(units) - 1)
    assert records[1]["line"] == 2 and records[1]["unit"] is None
    assert records[2]["line"] == 3
    assert_reads_as(store, expected)


def test_an_unaligned_chunk_fails_the_unit():
    strip = {"x": 3, "y": 3, "width": 25, "height": 13}
    good = {"x": 19, "y": 3, "width": 9, "height": 13}
    zarr_worker.check_aligned(good, strip, 16)
    for bad in (
        {"x": 16, "y": 3, "width": 16, "height": 13},
        {"x": 3, "y": 3, "width": 8, "height": 13},
        {"x": 3, "y": 3, "width": 16, "height": 16},
    ):
        with pytest.raises(ValueError, match="not one 16-pixel chunk"):
            zarr_worker.check_aligned(bad, strip, 16)


class FailsAfterOneChunk:
    """A worker whose stream yields one real chunk and then raises."""

    def __init__(self) -> None:
        self.inner = tile_ripper.Worker()

    def stream(self, unit: str):
        stream = self.inner.stream(unit)
        yield next(stream)
        raise tile_ripper.Error("connection lost")


def test_a_unit_that_fails_midway_never_looks_complete(tmp_path, units):
    store = prepare(tmp_path, units)
    with pytest.raises(tile_ripper.Error, match="connection lost"):
        zarr_worker.run_unit(
            cast(tile_ripper.Worker, FailsAfterOneChunk()), units[0], store
        )
    with pytest.raises(ValueError, match=json.loads(units[0])["id"]):
        zarr_worker.read(store)
    assert not (store / "units" / json.loads(units[0])["id"]).exists()
    assert not list((store / "work").iterdir())
