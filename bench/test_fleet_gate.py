import copy
import datetime
import json
import tempfile
import unittest
from pathlib import Path

import fleet_gate as gate

MIB = 1024 * 1024
RESAMPLES = 200
SAMPLES = {"a": {"count": 1, "checksum": "0000000000000001"}}
DAY_ONE = datetime.datetime(2026, 12, 2, 12).timestamp()
SAME_DAY = datetime.datetime(2026, 12, 2, 13).timestamp()
DAY_TWO = datetime.datetime(2026, 12, 3, 12).timestamp()
# config -> (workers wall seconds, signing requests); all other values are constant
UNIT_SHAPE = {
    gate.W1: (10.0, 2),
    gate.W4: (5.0, 4),
    gate.W16: (4.0, 16),
}


def signing_trace(path: Path, containers: list[str]) -> None:
    events = [
        {
            "event": "start",
            "id": index,
            "time_unix_s": float(index),
            "client": "signing",
            "container": container,
        }
        for index, container in enumerate(containers)
    ]
    path.write_text("".join(json.dumps(e) + "\n" for e in events))


def make_run(name: str, trace: Path) -> dict:
    run = {
        "ok": True,
        "failed_units": [],
        "processes": [
            {
                "label": "stream" if name == gate.UNSPLIT else "worker-00",
                "trace": str(trace),
                "stderr_tail": "",
                "max_rss_bytes": 100 * MIB,
                "http": {},
            }
        ],
        "http": {"requests": 100, "kinds": {"tile_get": 50}},
        "http_workers": None,
        "units": None,
        "rss": {"max_per_process_bytes": 100 * MIB},
        "driver_wall_s": 0.0,
        "workers_wall_s": 10.0,
        "total_wall_s": 10.0,
        "samples": SAMPLES,
        "payload_final_errors": 0,
        "secret_hits": [],
        "peak_concurrent_requests": 4,
    }
    if name != gate.UNSPLIT:
        workers_wall, signing = UNIT_SHAPE[name]
        run["workers_wall_s"] = workers_wall
        run["http_workers"] = {
            "requests": 100,
            "kinds": {"tile_get": 50},
            "bytes_received": 1000,
            "signing_requests": signing,
        }
        run["units"] = {"estimate_payload_bytes": 1000}
    return run


def make_session(tmp: Path, started: float, overrides=None, containers=("c1", "c2")):
    """Three runs per gated config. `overrides` maps a config name to a dict
    applied to every run, or to a list of dicts applied to the runs in order."""
    overrides = overrides or {}
    trace = tmp / f"trace-{started}.jsonl"
    signing_trace(trace, list(containers))
    runs = {}
    for name in gate.GATED_CONFIGS:
        runs[name] = []
        for index in range(3):
            run = make_run(name, trace)
            override = overrides.get(name, {})
            if isinstance(override, list):
                override = override[index]
            run.update(copy.deepcopy(override))
            runs[name].append(run)
    return {"meta": {"started_unix_s": started}, "runs": runs}


def score(data, binding=None):
    return gate.score_session(data, binding, resamples=RESAMPLES)


class FleetGateTest(unittest.TestCase):
    def setUp(self):
        holder = tempfile.TemporaryDirectory()
        self.addCleanup(holder.cleanup)
        self.tmp = Path(holder.name)
        self.binding = {"pass": True}

    def session(self, started, overrides=None, containers=("c1", "c2"), binding=True):
        data = make_session(self.tmp, started, overrides, containers)
        return score(data, self.binding if binding else None)

    def test_constant_samples_give_a_degenerate_interval(self):
        point, low, high = gate.ratio_of_medians([2, 2, 2], [4, 4, 4], resamples=50)
        self.assertEqual((point, low, high), (0.5, 0.5, 0.5))

    def test_verdict_outcomes(self):
        self.assertEqual(gate.verdict(0.8, 0.9, 1.0), "pass")
        self.assertEqual(gate.verdict(0.8, 1.0, 1.0), "pass")
        self.assertEqual(gate.verdict(1.1, 1.3, 1.0), "fail")
        self.assertEqual(gate.verdict(0.9, 1.1, 1.0), "inconclusive")

    def test_412_makes_the_session_invalid(self):
        failed = {"ok": False, "failed_units": [{"error": "status 412 on asset"}]}
        data = make_session(self.tmp, DAY_ONE, {gate.W4: [failed, {}, {}]})
        self.assertEqual(score(data)["validity"], "invalid")

    def test_412_in_a_process_stderr_makes_the_session_invalid(self):
        data = make_session(self.tmp, DAY_ONE)
        data["runs"][gate.W1][0]["processes"][0]["stderr_tail"] = "HTTP 412"
        self.assertEqual(score(data)["validity"], "invalid")

    def test_config_without_a_successful_run_is_incomplete(self):
        data = make_session(self.tmp, DAY_ONE)
        del data["runs"][gate.W16]
        self.assertEqual(score(data)["validity"], "incomplete")

    def test_same_day_pair_is_incomplete(self):
        pair = [self.session(DAY_ONE), self.session(SAME_DAY)]
        decision = gate.decide(pair)
        self.assertEqual(decision["decision"], "INCOMPLETE")
        self.assertIn("same local day", decision["reason"])

    def test_single_session_is_scored_but_incomplete(self):
        session = self.session(DAY_ONE)
        self.assertEqual(session["thresholds"]["T7"]["status"], "pass")
        self.assertEqual(gate.decide([session])["decision"], "INCOMPLETE")

    def test_passing_pair_is_go(self):
        pair = [self.session(DAY_ONE), self.session(DAY_TWO)]
        for session in pair:
            self.assertTrue(all(session["gates"].values()))
            for tid in gate.RESOLVING:
                self.assertEqual(session["thresholds"][tid]["status"], "pass", tid)
        self.assertEqual(gate.decide(pair)["decision"], "GO")

    def test_t7_failing_in_one_session_is_no_go(self):
        slow = {"total_wall_s": 20.0}
        pair = [
            self.session(DAY_ONE),
            self.session(DAY_TWO, {gate.W1: slow}),
        ]
        self.assertEqual(pair[1]["thresholds"]["T7"]["status"], "fail")
        decision = gate.decide(pair)
        self.assertEqual(decision["decision"], "NO-GO")
        self.assertIn("session 2 T7", decision["reason"])

    def test_secret_hit_is_no_go_through_h4(self):
        leaked = {"secret_hits": ["worker-00.trace"]}
        pair = [
            self.session(DAY_ONE, {gate.W4: leaked}),
            self.session(DAY_TWO),
        ]
        self.assertFalse(pair[0]["gates"]["H4"])
        decision = gate.decide(pair)
        self.assertEqual(decision["decision"], "NO-GO")
        self.assertIn("session 1 H4", decision["reason"])

    def test_interval_straddling_the_threshold_is_inconclusive(self):
        # Median 1, but resamples reach a median of 100 against unsplit's 10.
        spread = [{"total_wall_s": v} for v in (1.0, 1.0, 100.0)]
        pair = [
            self.session(DAY_ONE, {gate.W1: spread}),
            self.session(DAY_TWO),
        ]
        entry = pair[0]["thresholds"]["T7"]
        self.assertLessEqual(entry["low"], 1.25)
        self.assertGreater(entry["high"], 1.25)
        self.assertEqual(entry["status"], "inconclusive")
        decision = gate.decide(pair)
        self.assertEqual(decision["decision"], "INCONCLUSIVE")
        self.assertIn("session 1 T7", decision["reason"])

    def test_missing_binding_check_leaves_t10_not_run(self):
        pair = [
            self.session(DAY_ONE, binding=False),
            self.session(DAY_TWO, binding=False),
        ]
        self.assertEqual(pair[0]["thresholds"]["T10"]["status"], "not run")
        decision = gate.decide(pair)
        self.assertNotEqual(decision["decision"], "GO")
        self.assertEqual(decision["decision"], "INCONCLUSIVE")
        self.assertIn("T10", decision["reason"])

    def test_t3_counts_distinct_containers_from_traces(self):
        # Six start events but two distinct containers: one worker may sign twice.
        events = ("c1", "c1", "c1", "c2", "c2", "c2")
        at_bound = {"http_workers": make_run(gate.W1, self.tmp)["http_workers"]}
        at_bound["http_workers"]["signing_requests"] = 2
        over = copy.deepcopy(at_bound)
        over["http_workers"]["signing_requests"] = 3

        ok = make_session(self.tmp, DAY_ONE, {gate.W1: at_bound}, events)
        self.assertEqual(score(ok)["thresholds"]["T3"]["status"], "pass")
        self.assertEqual(gate.signing_containers(ok["runs"][gate.W1][0]), 2)

        bad = make_session(self.tmp, DAY_TWO, {gate.W1: over}, events)
        entry = score(bad)["thresholds"]["T3"]
        self.assertEqual(entry["status"], "fail")
        self.assertEqual(entry["runs"][0]["containers"], 2)


if __name__ == "__main__":
    unittest.main()
