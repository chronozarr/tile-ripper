"""Score fleet-work-unit trial sessions against docs/fleet-evidence-gate.md.

Reads one or two `results.json` files written by `bench/units_scaling.py`,
computes the hard gates H1 to H4 and thresholds T1 to T10 per session, and
applies the decision rule across sessions. The thresholds, statistical protocol
and decision rule are frozen in the document; nothing here may change a number.

Standard library only.

    python3 bench/fleet_gate.py SESSION.json [SESSION.json] --out NEW_DIR \
        [--binding-check FILE ...]
"""

from __future__ import annotations

import argparse
import datetime
import json
import math
import random
import statistics
import sys
from pathlib import Path

MIB = 1024 * 1024
UNSPLIT = "unsplit"
UNIT_WORKERS = {
    "units-g20-w1-stream": 1,
    "units-g20-w4-stream": 4,
    "units-g20-w16-stream": 16,
}
UNIT_CONFIGS = list(UNIT_WORKERS)
W1, W4, W16 = UNIT_CONFIGS
GATED_CONFIGS = [UNSPLIT, *UNIT_CONFIGS]
WORKER_FREE_KINDS = (
    "identity_head_unconditional",
    "identity_head_conditional",
    "header_get",
)
RESOLVING = ("T1", "T2", "T3", "T4", "T5", "T6", "T7", "T8", "T10")
NO_GO_THRESHOLDS = ("T1", "T2", "T7")
RSS_LIMIT_BYTES = 256 * MIB


def fail(message: str) -> None:
    sys.exit(f"fleet_gate: {message}")


# --------------------------------------------------------------- statistics


def ratio(numerator: float, denominator: float) -> float:
    if denominator == 0:
        return math.inf if numerator > 0 else math.nan
    return numerator / denominator


def ratio_of_medians(
    a: list[float], b: list[float], seed: int = 0, resamples: int = 10000
) -> tuple[float, float, float]:
    """median(a) / median(b) and its bootstrap 95% interval (low, high)."""
    rng = random.Random(seed)
    point = ratio(statistics.median(a), statistics.median(b))
    ratios = []
    for _ in range(resamples):
        resampled_a = rng.choices(a, k=len(a))
        resampled_b = rng.choices(b, k=len(b))
        ratios.append(
            ratio(statistics.median(resampled_a), statistics.median(resampled_b))
        )
    ratios = sorted(r for r in ratios if not math.isnan(r))
    if not ratios:
        return point, math.nan, math.nan
    low = ratios[int(0.025 * len(ratios))]
    high = ratios[min(len(ratios) - 1, int(0.975 * len(ratios)))]
    return point, low, high


def verdict(low: float, high: float, threshold: float) -> str:
    if high <= threshold:
        return "pass"
    if low > threshold:
        return "fail"
    return "inconclusive"


def aggregate(statuses: list[str]) -> str:
    if "fail" in statuses:
        return "fail"
    if statuses and all(s == "pass" for s in statuses):
        return "pass"
    return "inconclusive"


def median_iqr(values: list[float]) -> dict | None:
    if not values:
        return None
    if len(values) < 2:
        return {"median": values[0], "q1": values[0], "q3": values[0]}
    q1, _, q3 = statistics.quantiles(values, n=4, method="inclusive")
    return {"median": statistics.median(values), "q1": q1, "q3": q3}


# ------------------------------------------------------------------ session


def dig(value, *keys, default=0):
    """Nested dict lookup; a missing key or a None along the way gives `default`."""
    for key in keys:
        if not isinstance(value, dict):
            return default
        value = value.get(key)
    return default if value is None else value


def runs_of(data: dict, name: str) -> list[dict]:
    return data["runs"].get(name, [])


def successful(data: dict, name: str) -> list[dict]:
    return [r for r in runs_of(data, name) if r["ok"]]


def failure_texts(run: dict) -> list[str]:
    texts = []
    for entry in run.get("failed_units") or []:
        texts.append(str(entry.get("error") or ""))
        texts.append(str(entry.get("stderr_tail") or ""))
    texts.extend(str(p.get("stderr_tail") or "") for p in run["processes"])
    return texts


def session_validity(data: dict) -> str:
    for runs in data["runs"].values():
        for run in runs:
            if any("412" in text for text in failure_texts(run)):
                return "invalid"
    if any(not successful(data, name) for name in GATED_CONFIGS):
        return "incomplete"
    return "valid"


def hard_gates(data: dict) -> dict[str, bool]:
    gated = [r for name in GATED_CONFIGS for r in runs_of(data, name)]
    unit_runs = [r for name in UNIT_CONFIGS for r in runs_of(data, name)]
    reference = next((r["samples"] for r in successful(data, UNSPLIT)), None)
    return {
        "H1": all(
            r["samples"] is not None and r["samples"] == reference
            for r in gated
            if r["ok"]
        ),
        "H2": all(
            r["ok"] and not r["failed_units"] and r["payload_final_errors"] == 0
            for r in gated
        ),
        "H3": all(
            dig(r, "http_workers", "kinds", kind) == 0
            for r in unit_runs
            for kind in WORKER_FREE_KINDS
        ),
        "H4": all(not r["secret_hits"] for r in gated),
    }


def signing_containers(run: dict) -> int:
    """Distinct containers in the signing start events of a run's worker traces."""
    containers = set()
    for process in run["processes"]:
        if process["label"] == "units":
            continue
        path = Path(process["trace"])
        if not path.exists():
            continue
        for line in path.read_text().splitlines():
            event = json.loads(line)
            if event["event"] == "start" and event.get("client") == "signing":
                containers.add(event["container"])
    return len(containers)


def check_signing(data: dict) -> dict:
    """T3: worker signing requests <= workers x containers, in every unit run."""
    runs = [(UNIT_WORKERS[n], r) for n in UNIT_CONFIGS for r in runs_of(data, n)]
    if not runs:
        return {"status": "inconclusive", "runs": []}
    checked = []
    for workers, run in runs:
        containers = signing_containers(run)
        signing = dig(run, "http_workers", "signing_requests")
        checked.append(
            {
                "signing_requests": signing,
                "workers": workers,
                "containers": containers,
                "ok": signing <= workers * containers,
            }
        )
    status = "pass" if all(c["ok"] for c in checked) else "fail"
    return {"status": status, "runs": checked}


def ratio_entry(
    a: list[float], b: list[float], limit: float, seed: int, resamples: int
) -> dict:
    if not a or not b:
        return {"status": "inconclusive", "point": None, "low": None, "high": None}
    point, low, high = ratio_of_medians(a, b, seed, resamples)
    return {
        "status": verdict(low, high, limit),
        "point": point,
        "low": low,
        "high": high,
    }


def thresholds(data: dict, binding: dict | None, seed: int, resamples: int) -> dict:
    good = {name: successful(data, name) for name in GATED_CONFIGS}
    result: dict[str, dict] = {}

    def pick(runs, *keys):
        return [dig(r, *keys) for r in runs]

    def per_unit_config(limit, numerator, denominator):
        configs = {
            name: ratio_entry(
                numerator(good[name]), denominator(name), limit, seed, resamples
            )
            for name in UNIT_CONFIGS
        }
        return {
            "limit": limit,
            "status": aggregate([c["status"] for c in configs.values()]),
            "configs": configs,
        }

    unsplit = good[UNSPLIT]
    result["T1"] = per_unit_config(
        1.15,
        lambda runs: pick(runs, "http_workers", "kinds", "tile_get"),
        lambda name: pick(unsplit, "http", "kinds", "tile_get"),
    )
    result["T2"] = per_unit_config(
        1.02,
        lambda runs: pick(runs, "http_workers", "bytes_received"),
        lambda name: pick(good[name], "units", "estimate_payload_bytes"),
    )
    result["T3"] = {"limit": "workers x containers", **check_signing(data)}
    result["T4"] = per_unit_config(
        1.10,
        lambda runs: pick(runs, "http", "requests"),
        lambda name: pick(unsplit, "http", "requests"),
    )

    unit_runs = [r for name in UNIT_CONFIGS for r in runs_of(data, name)]
    rss = [dig(r, "rss", "max_per_process_bytes") for r in unit_runs]
    result["T5"] = {
        "limit": RSS_LIMIT_BYTES,
        "status": "inconclusive"
        if not rss
        else ("pass" if max(rss) <= RSS_LIMIT_BYTES else "fail"),
        "max_bytes": max(rss) if rss else None,
    }

    def two_config(limit, num_name, den_name, *keys):
        return {
            "limit": limit,
            **ratio_entry(
                pick(good[num_name], *keys),
                pick(good[den_name], *keys),
                limit,
                seed,
                resamples,
            ),
        }

    result["T6"] = two_config(1.10, W16, W1, "rss", "max_per_process_bytes")
    result["T7"] = two_config(1.25, W1, UNSPLIT, "total_wall_s")
    result["T8"] = two_config(0.60, W4, W1, "workers_wall_s")
    result["T9"] = two_config(1.00, W16, W4, "workers_wall_s")
    if binding is None:
        result["T10"] = {"status": "not run"}
    else:
        result["T10"] = {"status": "pass" if binding.get("pass") is True else "fail"}
    return result


def score_session(
    data: dict,
    binding: dict | None = None,
    seed: int = 0,
    resamples: int = 10000,
) -> dict:
    started = data["meta"]["started_unix_s"]
    return {
        "started_unix_s": started,
        "started_local_date": datetime.datetime.fromtimestamp(started)
        .date()
        .isoformat(),
        "validity": session_validity(data),
        "gates": hard_gates(data),
        "thresholds": thresholds(data, binding, seed, resamples),
        "peak_concurrent_requests": {
            name: statistics.median(
                [r["peak_concurrent_requests"] for r in successful(data, name)]
            )
            if successful(data, name)
            else None
            for name in GATED_CONFIGS
        },
        "wall_s": {
            name: {
                key: median_iqr([r[key] for r in successful(data, name)])
                for key in ("total_wall_s", "workers_wall_s")
            }
            for name in GATED_CONFIGS
        },
        "trials": {
            name: {"runs": len(runs_of(data, name)), "ok": len(successful(data, name))}
            for name in GATED_CONFIGS
        },
    }


# ----------------------------------------------------------------- decision


def decide(sessions: list[dict]) -> dict:
    if len(sessions) != 2:
        return incomplete(f"exactly two sessions are required, got {len(sessions)}")
    for index, session in enumerate(sessions, 1):
        if session["validity"] != "valid":
            return incomplete(f"session {index} is {session['validity']}")
    if sessions[0]["started_local_date"] == sessions[1]["started_local_date"]:
        return incomplete(
            "both sessions started on the same local day "
            f"({sessions[0]['started_local_date']})"
        )
    failed = []
    for index, session in enumerate(sessions, 1):
        failed += [
            f"session {index} {g}" for g, ok in session["gates"].items() if not ok
        ]
        failed += [
            f"session {index} {t}"
            for t in NO_GO_THRESHOLDS
            if session["thresholds"][t]["status"] == "fail"
        ]
    if failed:
        return {"decision": "NO-GO", "reason": "failed: " + ", ".join(failed)}
    unresolved = [
        f"session {index} {t} ({session['thresholds'][t]['status']})"
        for index, session in enumerate(sessions, 1)
        for t in RESOLVING
        if session["thresholds"][t]["status"] != "pass"
    ]
    if unresolved:
        return {
            "decision": "INCONCLUSIVE",
            "reason": "did not resolve: " + ", ".join(unresolved),
        }
    return {"decision": "GO", "reason": "all hard gates hold; T1 to T8 and T10 pass"}


def incomplete(reason: str) -> dict:
    return {"decision": "INCOMPLETE", "reason": reason}


# ------------------------------------------------------------------- report


def number(value, digits: int = 3) -> str:
    return "-" if value is None else f"{value:.{digits}f}"


def threshold_line(tid: str, entry: dict, peaks: dict) -> str:
    text = f"{tid}: {entry['status']}"
    if "configs" in entry:
        parts = [
            f"{name} {number(c['point'])} [{number(c['low'])}, {number(c['high'])}]"
            f" {c['status']}"
            for name, c in entry["configs"].items()
        ]
        text += f" (limit {entry['limit']}): " + "; ".join(parts)
    elif "point" in entry:
        text += (
            f" (limit {entry['limit']}): {number(entry['point'])} "
            f"[{number(entry['low'])}, {number(entry['high'])}]"
        )
    elif tid == "T3":
        text += " (workers x containers): " + ", ".join(
            f"{c['signing_requests']} <= {c['workers']} x {c['containers']}"
            for c in entry["runs"]
        )
    elif tid == "T5":
        mib = None if entry["max_bytes"] is None else entry["max_bytes"] / MIB
        text += f" (limit 256 MiB): max {number(mib, 1)} MiB"
    if tid in ("T8", "T9"):
        text += "; median peak concurrent requests " + ", ".join(
            f"{name} {number(peaks[name], 1)}" for name in GATED_CONFIGS
        )
    return text


def render(sessions: list[dict], decision: dict) -> str:
    lines = [f"Decision: {decision['decision']}", f"Reason: {decision['reason']}", ""]
    for index, session in enumerate(sessions, 1):
        lines.append(
            f"Session {index}: started {session['started_local_date']} (local), "
            f"{session['validity']}"
        )
        for name, t in session["trials"].items():
            wall = session["wall_s"][name]
            parts = []
            for key in ("total_wall_s", "workers_wall_s"):
                s = wall[key]
                parts.append(
                    f"{key} -"
                    if s is None
                    else f"{key} {number(s['median'], 2)} "
                    f"(IQR {number(s['q1'], 2)} to {number(s['q3'], 2)})"
                )
            lines.append(f"  {name}: {t['ok']}/{t['runs']} ok; " + "; ".join(parts))
        lines.append(
            "  hard gates: "
            + ", ".join(
                f"{g} {'ok' if ok else 'FAIL'}" for g, ok in session["gates"].items()
            )
        )
        for tid, entry in session["thresholds"].items():
            lines.append(
                "  " + threshold_line(tid, entry, session["peak_concurrent_requests"])
            )
        lines.append("")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("sessions", type=Path, nargs="+", metavar="SESSION.json")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--binding-check", type=Path, nargs="+", default=[])
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--resamples", type=int, default=10000)
    args = parser.parse_args(argv)

    if args.binding_check and len(args.binding_check) != len(args.sessions):
        fail("give one --binding-check file per session, in the same order")
    try:
        args.out.mkdir(parents=True, exist_ok=False)
    except FileExistsError:
        fail(f"{args.out} already exists")
    bindings = [json.loads(p.read_text()) for p in args.binding_check]
    bindings += [None] * (len(args.sessions) - len(bindings))
    sessions = [
        score_session(json.loads(path.read_text()), binding, args.seed, args.resamples)
        for path, binding in zip(args.sessions, bindings)
    ]
    decision = decide(sessions)
    (args.out / "gate.json").write_text(
        json.dumps({**decision, "sessions": sessions}, indent=1) + "\n"
    )
    text = render(sessions, decision)
    (args.out / "gate.txt").write_text(text)
    print(text)


if __name__ == "__main__":
    main()
