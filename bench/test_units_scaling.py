"""Tests for peak concurrent request counting in units_scaling.

Run from the bench directory: python3 -m unittest
"""

from __future__ import annotations

import json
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


if __name__ == "__main__":
    unittest.main()
