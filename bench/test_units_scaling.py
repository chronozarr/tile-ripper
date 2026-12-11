"""Tests for peak concurrent request counting in units_scaling.

Run from the bench directory: python3 -m unittest
"""

from __future__ import annotations

import json
import os
import random
import tempfile
import unittest
from pathlib import Path

import units_scaling


def start_event(request_id: int, time_s: float, client: str = "native") -> dict:
    return {
        "event": "start",
        "id": request_id,
        "client": client,
        "method": "GET",
        "source": "a.tif",
        "range": "bytes=100-199",
        "conditional": False,
        "time_unix_s": time_s,
        "pid": 1,
    }


def end_event(request_id: int, time_s: float, client: str = "native") -> dict:
    return {
        "event": "end",
        "id": request_id,
        "client": client,
        "status": 206,
        "bytes": 100,
        "time_unix_s": time_s,
        "pid": 1,
    }


def request(
    request_id: int, begin: float, finish: float, client: str = "native"
) -> list[dict]:
    return [
        start_event(request_id, begin, client),
        end_event(request_id, finish, client),
    ]


class TraceCase(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def trace(self, name: str, events: list[dict]) -> Path:
        path = Path(self.tmp.name) / name
        path.write_text("".join(json.dumps(e) + "\n" for e in events))
        return path


class PeakConcurrentRequestsTest(TraceCase):
    def test_empty_list(self) -> None:
        self.assertEqual(units_scaling.peak_concurrent_requests([]), 0)

    def test_missing_path(self) -> None:
        missing = Path(self.tmp.name) / "missing.trace"
        self.assertEqual(units_scaling.peak_concurrent_requests([missing]), 0)

    def test_sequential_requests(self) -> None:
        path = self.trace("a.trace", request(1, 10.0, 10.5) + request(2, 11.0, 11.5))
        self.assertEqual(units_scaling.peak_concurrent_requests([path]), 1)

    def test_three_requests_in_flight(self) -> None:
        events = [
            start_event(1, 10.0),
            start_event(2, 10.1),
            start_event(3, 10.2),
            end_event(1, 10.5),
            end_event(2, 10.6),
            end_event(3, 10.7),
        ]
        path = self.trace("a.trace", events)
        self.assertEqual(units_scaling.peak_concurrent_requests([path]), 3)

    def test_two_files_with_same_id(self) -> None:
        a = self.trace("a.trace", request(1, 10.0, 11.0))
        b = self.trace("b.trace", request(1, 10.5, 11.5))
        self.assertEqual(units_scaling.peak_concurrent_requests([a, b]), 2)

    def test_end_before_start_at_same_time(self) -> None:
        path = self.trace("a.trace", request(1, 10.0, 11.0) + request(2, 11.0, 12.0))
        self.assertEqual(units_scaling.peak_concurrent_requests([path]), 1)

    def test_start_without_end_stays_in_flight(self) -> None:
        events = [start_event(1, 10.0)] + request(2, 20.0, 21.0)
        path = self.trace("a.trace", events)
        self.assertEqual(units_scaling.peak_concurrent_requests([path]), 2)

    def test_signing_client_counts(self) -> None:
        events = request(1, 10.0, 11.0, "native") + request(2, 10.5, 11.5, "signing")
        path = self.trace("a.trace", events)
        self.assertEqual(units_scaling.peak_concurrent_requests([path]), 2)


class FinishRunTest(TraceCase):
    def record(self, label: str, name: str, events: list[dict]) -> dict:
        path = self.trace(name, events)
        return {
            "label": label,
            "trace": str(path),
            "max_rss_bytes": 1000,
            "user_s": 1.0,
            "system_s": 0.5,
            "start_unix_s": 0.0,
            "end_unix_s": 100.0,
            "http": units_scaling.summarize_trace(path, 0.0),
        }

    def test_driver_and_workers(self) -> None:
        driver = [
            start_event(1, 10.0),
            start_event(2, 10.1),
            start_event(3, 10.2),
            end_event(1, 10.5),
            end_event(2, 10.6),
            end_event(3, 10.7),
        ]
        records = [
            self.record("units", "driver.trace", driver),
            self.record("worker-00", "w0.trace", request(1, 20.0, 21.0)),
            self.record("worker-01", "w1.trace", request(1, 20.5, 21.5)),
        ]
        result = units_scaling.finish_run({"processes": records}, 1)
        self.assertEqual(result["peak_concurrent_requests"], 2)
        self.assertEqual(result["peak_concurrent_requests_driver"], 3)

    def test_unsplit_has_no_driver(self) -> None:
        events = request(1, 10.0, 11.0) + request(2, 10.5, 11.5)
        records = [self.record("stream", "stream.trace", events)]
        result = units_scaling.finish_run({"processes": records}, 1)
        self.assertEqual(result["peak_concurrent_requests"], 2)
        self.assertIsNone(result["peak_concurrent_requests_driver"])


def sample(count: int, checksum: str) -> dict:
    return {"count": count, "checksum": checksum}


class MergeSamplesTest(unittest.TestCase):
    def test_overlapping_and_distinct_assets(self) -> None:
        first = {"a": sample(2, "0000000000000010"), "b": sample(1, "000000000000000a")}
        second = {
            "a": sample(3, "0000000000000001"),
            "c": sample(5, "00000000000000ff"),
        }
        self.assertEqual(
            units_scaling.merge_samples([first, second]),
            {
                "a": sample(5, "0000000000000011"),
                "b": sample(1, "000000000000000a"),
                "c": sample(5, "00000000000000ff"),
            },
        )

    def test_checksum_wraps_modulo_2_64(self) -> None:
        merged = units_scaling.merge_samples(
            [
                {"a": sample(1, "ffffffffffffffff")},
                {"a": sample(1, "0000000000000002")},
            ]
        )
        self.assertEqual(merged, {"a": sample(2, "0000000000000001")})

    def test_any_none_gives_none(self) -> None:
        self.assertIsNone(
            units_scaling.merge_samples([{"a": sample(1, "0000000000000001")}, None])
        )


def attempt(
    request_id: int,
    begin: float,
    status: int,
    byte_range: str = "bytes=100-199",
    client: str = "native",
    method: str = "GET",
) -> list[dict]:
    """A start and an end event, one second apart."""
    start = start_event(request_id, begin, client)
    start["range"] = byte_range
    start["method"] = method
    end = end_event(request_id, begin + 1.0, client)
    end["status"] = status
    return [start, end]


class PayloadFinalErrorsTest(TraceCase):
    def test_missing_file_counts_nothing(self) -> None:
        missing = Path(self.tmp.name) / "missing.trace"
        self.assertEqual(units_scaling.payload_final_errors([missing]), 0)

    def test_retry_that_recovers_counts_zero(self) -> None:
        events = attempt(1, 10.0, 503) + attempt(2, 20.0, 206)
        path = self.trace("a.trace", events)
        self.assertEqual(units_scaling.payload_final_errors([path]), 0)

    def test_final_attempt_decides_regardless_of_file_order(self) -> None:
        events = attempt(2, 20.0, 206) + attempt(1, 10.0, 503)
        path = self.trace("a.trace", events)
        self.assertEqual(units_scaling.payload_final_errors([path]), 0)

    def test_429_twice_counts_once(self) -> None:
        events = attempt(1, 10.0, 429) + attempt(2, 20.0, 429)
        path = self.trace("a.trace", events)
        self.assertEqual(units_scaling.payload_final_errors([path]), 1)

    def test_two_ranges_ending_500_count_twice(self) -> None:
        events = attempt(1, 10.0, 500, "bytes=0-99") + attempt(
            2, 10.0, 500, "bytes=100-199"
        )
        path = self.trace("a.trace", events)
        self.assertEqual(units_scaling.payload_final_errors([path]), 2)

    def test_signing_request_is_not_payload(self) -> None:
        path = self.trace("a.trace", attempt(1, 10.0, 500, client="signing"))
        self.assertEqual(units_scaling.payload_final_errors([path]), 0)

    def test_ids_repeat_across_files_without_mixing(self) -> None:
        a = self.trace("a.trace", attempt(1, 10.0, 500))
        b = self.trace("b.trace", attempt(1, 20.0, 206))
        self.assertEqual(units_scaling.payload_final_errors([a, b]), 1)


class SecretHitsTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)

    def test_finds_secrets_in_scanned_files_only(self) -> None:
        (self.dir / "unit-000.json").write_text('{"href": "a.tif?sv=2024"}')
        (self.dir / "worker-00.trace").write_text('{"note": "sig=abc"}\n')
        (self.dir / "units.jsonl").write_text('{"sources": []}\n')
        (self.dir / "worker-00.stderr").write_text("sig=abc\n")
        self.assertEqual(
            units_scaling.secret_hits(self.dir),
            ["unit-000.json", "worker-00.trace"],
        )

    def test_query_url_without_known_key_is_a_hit(self) -> None:
        (self.dir / "share-00.jsonl").write_text('{"u": "https://h/x.tif?q=1"}\n')
        self.assertEqual(units_scaling.secret_hits(self.dir), ["share-00.jsonl"])

    def test_base64_padding_is_not_a_hit(self) -> None:
        (self.dir / "units.jsonl").write_text(
            '{"pages": [{"offset": 0, "data": "AAAAse=="}, {"data": "BBsv=="}]}\n'
        )
        self.assertEqual(units_scaling.secret_hits(self.dir), [])


class TrialOrderTest(unittest.TestCase):
    def test_same_seed_gives_same_order(self) -> None:
        names = ["a", "b", "c", "d", "e", "f"]
        first = units_scaling.trial_order(random.Random(7), names)
        second = units_scaling.trial_order(random.Random(7), names)
        self.assertEqual(first, second)
        self.assertEqual(sorted(first), names)
        self.assertEqual(names, ["a", "b", "c", "d", "e", "f"])


FAKE_BINARY = """#!/usr/bin/env python3
import json, os, sys

RECORD = {record!r}
FAIL_UNITS = {fail_units!r}
argv = sys.argv[1:]
with open(RECORD, "a") as f:
    f.write(json.dumps(argv) + "\\n")
grants = argv[argv.index("--grants") + 1] if "--grants" in argv else None
if argv[0] == "units":
    with open(grants, "w") as f:
        f.write('{{"grants": []}}')
    if FAIL_UNITS:
        sys.exit(1)
    for unit in ("u0", "u1"):
        print(json.dumps({{"id": unit, "sources": [{{}}],
                          "estimate": {{"payload_bytes": 1, "tiles": 1}}}}))
    sys.exit(0)
if grants is None or not os.path.exists(grants):
    sys.exit(3)
for line in sys.stdin:
    if line.strip():
        print(json.dumps({{"status": "complete", "unit": json.loads(line)["id"],
                          "chunks": 1, "decoded_bytes": 2,
                          "source_data_requests": 1, "source_data_bytes": 1,
                          "samples": {{}}}}), flush=True)
"""


class RunUnitsGrantsTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.record = self.dir / "argv.jsonl"
        self.config = units_scaling.Config("fake-stream", 1.0, 2, "stream")

    def fake(self, fail_units: bool) -> Path:
        binary = self.dir / "fake-tile-ripper"
        binary.write_text(
            FAKE_BINARY.format(record=str(self.record), fail_units=fail_units)
        )
        binary.chmod(0o755)
        return binary

    def call(self, binary: Path) -> dict:
        run_dir = self.dir / "run"
        run_dir.mkdir()
        request = self.dir / "request.json"
        request.write_text("{}")
        result = units_scaling.run_units(
            binary, request, self.config, run_dir, dict(os.environ)
        )
        self.run_dir = run_dir
        return result

    def invocations(self) -> list[list[str]]:
        return [json.loads(ln) for ln in self.record.read_text().splitlines()]

    def grants_path(self) -> Path:
        driver = next(a for a in self.invocations() if a[0] == "units")
        return Path(driver[driver.index("--grants") + 1])

    def test_workers_receive_grants_and_nothing_outlives_the_run(self) -> None:
        result = self.call(self.fake(fail_units=False))
        self.assertTrue(result["ok"])
        self.assertTrue(result["grants_handoff"])
        workers = [a for a in self.invocations() if a[0] == "run"]
        self.assertEqual(len(workers), 2)
        grants = self.grants_path()
        for argv in workers:
            self.assertEqual(argv, ["run", "--grants", str(grants), "-"])
        self.assertFalse(grants.exists())
        self.assertFalse(grants.parent.exists())
        self.assertNotIn(self.run_dir, grants.parents)

    def test_driver_failure_still_removes_grants(self) -> None:
        result = self.call(self.fake(fail_units=True))
        self.assertFalse(result["ok"])
        self.assertEqual(result["failed_stage"], "driver")
        self.assertFalse(result["grants_handoff"])
        self.assertEqual([a[0] for a in self.invocations()], ["units"])
        grants = self.grants_path()
        self.assertFalse(grants.exists())
        self.assertFalse(grants.parent.exists())


class ProcessEnvTest(unittest.TestCase):
    def test_sets_both_concurrency_variables(self) -> None:
        env = units_scaling.process_env({"PATH": "/bin"}, 7)
        self.assertEqual(env["TILE_RIPPER_WORKERS"], "7")
        self.assertEqual(env["TILE_RIPPER_PER_HOST"], "7")
        self.assertEqual(env["TILE_RIPPER_COG_BACKEND"], "native")
        self.assertEqual(env["PATH"], "/bin")


if __name__ == "__main__":
    unittest.main()
