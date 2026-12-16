"""Offline tests for the work-unit binding.

They use the committed 32x32 Int16 COG with 16x16 blocks that tests/units.rs
uses, and compare against the CLI built from the same checkout. Set
TILE_RIPPER_BIN to the CLI, or build it with
`cargo build --locked --no-default-features --features native-cog`.
"""

import json
import os
import subprocess
from pathlib import Path

import numpy as np
import pytest

import tile_ripper

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests" / "data" / "native_cog" / "hls_int16.tif"
EDGE = 32
# One byte per unit splits the fixture at its 16-pixel block row.
ONE_BYTE_MIB = 0.000001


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
            "bbox": [500000.0, 3999040.0, 500960.0, 4000000.0],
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
def cli() -> Path:
    binary = Path(
        os.environ.get("TILE_RIPPER_BIN", ROOT / "target" / "debug" / "tile-ripper")
    )
    if not binary.is_file():
        pytest.fail(
            f"CLI not found at {binary}; build it with "
            "`cargo build --locked --no-default-features --features native-cog` "
            "or set TILE_RIPPER_BIN"
        )
    return binary


def run_cli(binary: Path, *args: str) -> str:
    env = {**os.environ, "TILE_RIPPER_COG_BACKEND": "native"}
    env.pop("TILE_RIPPER_HTTP_TRACE", None)
    done = subprocess.run(
        [str(binary), *args], capture_output=True, text=True, env=env, check=False
    )
    assert done.returncode == 0, done.stderr
    return done.stdout


def place(stream, grid: np.ndarray, seen: np.ndarray) -> list:
    """Write each chunk at its absolute source window; return the chunks."""
    chunks = []
    for chunk in stream:
        window = chunk.window
        rows = slice(window["y"], window["y"] + window["height"])
        columns = slice(window["x"], window["x"] + window["width"])
        assert chunk.array.dtype == np.int16
        assert chunk.array.shape == (window["height"], window["width"])
        assert not seen[rows, columns].any(), "pixel delivered twice"
        grid[rows, columns] = chunk.array
        seen[rows, columns] = True
        chunks.append(chunk)
    return chunks


def test_units_equal_the_cli_output(cli, tmp_path):
    path = tmp_path / "request.json"
    path.write_text(json.dumps(request()))
    for target in (ONE_BYTE_MIB, 64.0):
        expected = run_cli(
            cli, "units", str(path), "--target-mib", str(target)
        ).splitlines()
        assert tile_ripper.units(request(), target_mib=target) == expected
        assert tile_ripper.units(json.dumps(request()), target_mib=target) == expected
    assert len(tile_ripper.units(request(), target_mib=ONE_BYTE_MIB)) == 2
    assert tile_ripper.units(request()) == run_cli(cli, "units", str(path)).splitlines()


def test_split_units_stream_the_unsplit_jobs_pixels():
    worker = tile_ripper.Worker()
    [whole_unit] = tile_ripper.units(request())
    whole = np.zeros((EDGE, EDGE), np.int16)
    covered = np.zeros((EDGE, EDGE), bool)
    place(worker.stream(whole_unit), whole, covered)
    assert covered.all()
    assert whole.any()

    pieces = np.zeros((EDGE, EDGE), np.int16)
    seen = np.zeros((EDGE, EDGE), bool)
    for unit in tile_ripper.units(request(), target_mib=ONE_BYTE_MIB):
        chunks = place(worker.stream(unit), pieces, seen)
        assert len(chunks) == 2
        for chunk in chunks:
            assert chunk.asset_id == "scene"
            assert chunk.variable == {"kind": "band", "index": 1}
            assert chunk.crs == "EPSG:32617"
            assert len(chunk.transform) == 6
    assert seen.all()
    np.testing.assert_array_equal(whole, pieces)


def test_receipts_equal_the_cli_receipts(cli, tmp_path):
    worker = tile_ripper.Worker()
    for index, unit in enumerate(tile_ripper.units(request(), target_mib=ONE_BYTE_MIB)):
        path = tmp_path / f"unit-{index}.json"
        path.write_text(unit)
        expected = json.loads(run_cli(cli, "run", str(path)))
        stream = worker.stream(unit)
        first = next(stream)
        assert first.array.size > 0
        assert stream.receipt is None, "receipt before the stream finished"
        for _ in stream:
            pass
        receipt = stream.receipt
        assert receipt == expected
        assert receipt is not None and receipt["status"] == "complete"
        assert receipt["unit"] == json.loads(unit)["id"]


def test_an_edited_unit_raises_and_the_worker_keeps_working():
    worker = tile_ripper.Worker()
    unit = tile_ripper.units(request(), target_mib=ONE_BYTE_MIB)[0]
    edited = json.loads(unit)
    edited["sources"][0]["window"]["y"] = 16
    with pytest.raises(tile_ripper.Error, match="does not match its contents"):
        worker.stream(json.dumps(edited))
    with pytest.raises(tile_ripper.Error, match="not a work unit"):
        worker.stream('{"not": "a unit"}')
    stream = worker.stream(unit)
    assert sum(chunk.array.size for chunk in stream) == 16 * EDGE
    receipt = stream.receipt
    assert receipt is not None and receipt["status"] == "complete"


def test_one_worker_runs_many_streams():
    worker = tile_ripper.Worker()
    units = tile_ripper.units(request(), target_mib=ONE_BYTE_MIB)
    receipts = []
    for unit in units + units:
        stream = worker.stream(unit)
        for _ in stream:
            pass
        receipts.append(stream.receipt)
    assert [r["unit"] for r in receipts] == [json.loads(u)["id"] for u in units + units]
    assert receipts[:2] == receipts[2:]


def test_invalid_requests_raise():
    with pytest.raises(tile_ripper.Error, match="positive number of MiB"):
        tile_ripper.units(request(), target_mib=0)
    with pytest.raises(tile_ripper.Error, match="not a Tile-Ripper request"):
        tile_ripper.units({"source": "nowhere"})
