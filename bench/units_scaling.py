"""Per-unit overhead and scaling of fleet work units, against the unsplit job.

Runs the Ucayali HLS 30-day job (8 dates x B03/B04/B8A/Fmask = 32 assets, pinned
observations from the earlier river benchmark) on Planetary Computer:

  A. unsplit: one process, `tile-ripper stream product.json`
  B. units:   `tile-ripper units product.json --target-mib T` (driver), then
              either one `tile-ripper run unit-N.json` process per unit, N at a
              time (mode "process"), or N long-lived `tile-ripper run -`
              workers, each fed its round-robin share of the units on stdin
              (mode "stream", config names ending in -stream).

Every process has its own HTTP trace file. Peak RSS and CPU times come from
wait4 rusage. Peak concurrent requests are counted from the start and end
events of the per-process HTTP traces. Trials are interleaved across
configurations.

What the HTTP trace (TILE_RIPPER_HTTP_TRACE) covers is stated in
`TRACE_COVERAGE` and written into the results file. Planetary Computer signing
requests and STAC catalog searches are traced (client "signing" / "catalog",
host and container or collection only) and counted from the trace. Catalog
searches are 0 here because the request pins its observations.

Standard library only.

    python3 bench/units_scaling.py --binary target/release/tile-ripper --out DIR
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import json
import os
import platform
import random
import re
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, replace
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_REQUEST = ROOT / "prototype-output/hls-river-30day-20261028/request.json"
MIB = 1024 * 1024
POLL_SECONDS = 0.01
SECRET = re.compile(r"(sig|se|sp|sr|sv|st|skoid|sktid)=[^&\s\"']+")
# A SAS key counts only where a query parameter or a quoted value starts, so
# base64 header pages ending in "se==" are not reported.
SAS_PARAMETER = re.compile(
    r"(?:^|[?&\s\"'])(?:sig|se|sp|sr|sv|st|skoid|sktid)=[^&\s\"']+"
)
QUERY_URL = re.compile(r"https?://[^\s\"']*\?")
CHECKSUM_MODULUS = 2**64
SECRET_SCAN_GLOBS = (
    "units.jsonl",
    "unit-*.json",
    "share-*.jsonl",
    "worker-*.stdout",
    "*.trace",
)

TRACE_COVERAGE = {
    "identity_head_unconditional": "traced (src/stac_workflow.rs Trace::head)",
    "identity_head_conditional": "traced (src/cog_range.rs via Transport::send)",
    "header_get": "traced (range GET from offset 0 via Transport::send)",
    "tile_get": "traced (range GET from offset > 0 via Transport::send)",
    "planetary_computer_signing": "traced, one event per attempt "
    "(src/products.rs planetary_signature, client signing)",
    "stac_catalog": "traced (src/products.rs discover_planetary, client catalog); "
    "0 by construction here",
}


@dataclass(frozen=True)
class Config:
    name: str
    target_mib: float | None  # None: unsplit
    workers: int
    mode: str = "process"  # "process": one process per unit; "stream": run -
    grants: Path | None = None  # handed to every worker; set per run


def build_configs() -> dict[str, Config]:
    configs = {"unsplit": Config("unsplit", None, 1)}
    # Targets chosen from probe plans of this request: 64 MiB -> 1 unit,
    # 4 -> 4, 1.0 -> 20, 0.55 -> 35 (0.6 -> 27, 0.5 -> 41). One unit per asset
    # is not reachable: assets above the target split into strips. Unit counts
    # are measured every run.
    for label, target in (("g1", 64.0), ("g4", 4.0), ("g20", 1.0), ("g35", 0.55)):
        for workers in (1, 4, 16):
            name = f"units-{label}-w{workers}"
            configs[name] = Config(name, target, workers)
            configs[f"{name}-stream"] = Config(
                f"{name}-stream", target, workers, "stream"
            )
    return configs


CONFIGS = build_configs()
DEFAULT_CONFIGS = [
    "unsplit",
    "units-g1-w1",
    "units-g4-w4",
    "units-g20-w4",
    "units-g35-w4",
    "units-g35-w4-stream",
    "units-g35-w16",
    "units-g35-w16-stream",
]


def fail(message: str) -> None:
    sys.exit(f"units_scaling: {message}")


def scrub(text: str) -> str:
    return SECRET.sub(r"\1=REDACTED", text)


def trial_order(rng: random.Random, names: list[str]) -> list[str]:
    """A shuffled copy of `names`; the caller's list is left in place."""
    order = list(names)
    rng.shuffle(order)
    return order


def merge_samples(maps: list[dict | None]) -> dict | None:
    """Per asset, add counts and add checksums modulo 2**64. None if any map is."""
    if any(m is None for m in maps):
        return None
    counts: dict[str, int] = {}
    sums: dict[str, int] = {}
    for sample_map in maps:
        for asset, sample in sample_map.items():
            counts[asset] = counts.get(asset, 0) + sample["count"]
            sums[asset] = (sums.get(asset, 0) + int(sample["checksum"], 16)) % (
                CHECKSUM_MODULUS
            )
    return {
        asset: {"count": counts[asset], "checksum": f"{sums[asset]:016x}"}
        for asset in counts
    }


# ---------------------------------------------------------------- processes


@dataclass
class Proc:
    label: str
    command: list[str]
    trace: Path
    stdout: Path
    stderr: Path
    stdin: Path | None = None
    popen: subprocess.Popen | None = None
    start_unix: float = 0.0
    start_mono: float = 0.0
    end_unix: float = 0.0
    wall_s: float = 0.0
    exit_code: int | None = None
    max_rss_bytes: int = 0
    user_s: float = 0.0
    system_s: float = 0.0


def start(proc: Proc, env: dict[str, str]) -> None:
    env = {**env, "TILE_RIPPER_HTTP_TRACE": str(proc.trace)}
    out, err = proc.stdout.open("wb"), proc.stderr.open("wb")
    stdin = proc.stdin.open("rb") if proc.stdin else subprocess.DEVNULL
    proc.start_unix, proc.start_mono = time.time(), time.perf_counter()
    proc.popen = subprocess.Popen(
        proc.command, stdout=out, stderr=err, stdin=stdin, env=env
    )
    out.close()
    err.close()
    if proc.stdin:
        stdin.close()


def reap(proc: Proc) -> bool:
    """Non-blocking wait4. Returns True once the process has exited."""
    assert proc.popen is not None
    pid, status, usage = os.wait4(proc.popen.pid, os.WNOHANG)
    if pid == 0:
        return False
    proc.wall_s = time.perf_counter() - proc.start_mono
    proc.end_unix = time.time()
    proc.exit_code = os.waitstatus_to_exitcode(status)
    proc.popen.returncode = proc.exit_code
    # macOS reports ru_maxrss in bytes; Linux in KiB.
    scale = 1 if sys.platform == "darwin" else 1024
    proc.max_rss_bytes = usage.ru_maxrss * scale
    proc.user_s, proc.system_s = usage.ru_utime, usage.ru_stime
    return True


def run_pool(procs: list[Proc], workers: int, env: dict[str, str]) -> None:
    pending = collections.deque(procs)
    active: list[Proc] = []
    while pending or active:
        while pending and len(active) < workers:
            proc = pending.popleft()
            start(proc, env)
            active.append(proc)
        time.sleep(POLL_SECONDS)
        active = [p for p in active if not reap(p)]


def proc_record(proc: Proc) -> dict:
    stderr = scrub(proc.stderr.read_text(errors="replace"))
    proc.stderr.write_text(stderr)
    return {
        "label": proc.label,
        "command": [Path(proc.command[0]).name, *proc.command[1:]],
        "exit_code": proc.exit_code,
        "start_unix_s": proc.start_unix,
        "end_unix_s": proc.end_unix,
        "wall_s": proc.wall_s,
        "max_rss_bytes": proc.max_rss_bytes,
        "user_s": proc.user_s,
        "system_s": proc.system_s,
        "trace": str(proc.trace),
        "stderr_tail": stderr[-400:],
        "http": summarize_trace(proc.trace, proc.start_unix),
    }


# -------------------------------------------------------------------- trace


def summarize_trace(path: Path, start_unix: float) -> dict:
    """Classify traced requests. A missing trace file means zero requests."""
    kinds: collections.Counter[str] = collections.Counter()
    statuses: collections.Counter[str] = collections.Counter()
    signing_statuses: collections.Counter[str] = collections.Counter()
    starts: dict[int, dict] = {}
    ended: set[int] = set()
    bytes_received = 0
    seen: collections.Counter[tuple] = collections.Counter()
    first = None
    last = None
    if path.exists():
        for line in path.read_text().splitlines():
            event = json.loads(line)
            first = event["time_unix_s"] if first is None else first
            last = event["time_unix_s"]
            if event["event"] == "start":
                starts[event["id"]] = event
                kinds[classify(event)] += 1
                if (
                    event.get("client", "native") == "native"
                    and event["method"] == "GET"
                ):
                    seen[(event["source"], event["range"])] += 1
            else:
                ended.add(event["id"])
                bytes_received += event["bytes"] or 0
                statuses[str(event["status"])] += 1
                if event.get("client") == "signing":
                    signing_statuses[str(event["status"])] += 1
    non_2xx = sum(n for s, n in statuses.items() if not s.startswith("2"))
    return {
        "requests": sum(kinds.values()),
        "kinds": dict(kinds),
        "bytes_received": bytes_received,
        "status_counts": dict(statuses),
        "non_2xx": non_2xx,
        "status_429": statuses.get("429", 0),
        "signing_requests": kinds.get("signing", 0),
        "signing_status_counts": dict(signing_statuses),
        "signing_429": signing_statuses.get("429", 0),
        "unfinished": len(set(starts) - ended),
        "repeated_gets": sum(n - 1 for n in seen.values() if n > 1),
        "start_to_first_request_s": None if first is None else first - start_unix,
        "first_to_last_request_s": None if first is None else last - first,
    }


def classify(event: dict) -> str:
    client = event.get("client", "native")
    if client == "signing":
        return "signing"
    if client == "catalog":
        return "stac_catalog"
    if event["method"] == "HEAD":
        if event["conditional"]:
            return "identity_head_conditional"
        return "identity_head_unconditional"
    if event["method"] != "GET":
        return "other_" + event["method"]
    if event["range"] is None:
        return "get_without_range"
    start = int(event["range"].removeprefix("bytes=").split("-")[0])
    return "header_get" if start == 0 else "tile_get"


def merge_http(records: list[dict]) -> dict:
    kinds: collections.Counter[str] = collections.Counter()
    statuses: collections.Counter[str] = collections.Counter()
    signing_statuses: collections.Counter[str] = collections.Counter()
    total = {
        "requests": 0,
        "bytes_received": 0,
        "non_2xx": 0,
        "status_429": 0,
        "signing_requests": 0,
        "signing_429": 0,
    }
    unfinished = repeated = 0
    for record in records:
        http = record["http"]
        kinds.update(http["kinds"])
        statuses.update(http["status_counts"])
        signing_statuses.update(http["signing_status_counts"])
        for key in total:
            total[key] += http[key]
        unfinished += http["unfinished"]
        repeated += http["repeated_gets"]
    return {
        **total,
        "kinds": dict(kinds),
        "status_counts": dict(statuses),
        "signing_status_counts": dict(signing_statuses),
        "unfinished": unfinished,
        "repeated_gets": repeated,
    }


# --------------------------------------------------------------- concurrency


def rss_concurrency(records: list[dict]) -> dict:
    """Max single RSS and an upper bound on the concurrent sum.

    ru_maxrss is each process's own peak, so the sum over processes alive at the
    same moment is an upper bound on their combined resident size.
    """
    if not records:
        return {"max_per_process_bytes": 0, "sum_concurrent_upper_bound_bytes": 0}
    edges = []
    for r in records:
        edges.append((r["start_unix_s"], 1, r["max_rss_bytes"]))
        edges.append((r["end_unix_s"], 0, -r["max_rss_bytes"]))
    edges.sort()
    running = peak = alive = peak_alive = 0
    for _, is_start, delta in edges:
        running += delta
        alive += 1 if is_start else -1
        peak = max(peak, running)
        peak_alive = max(peak_alive, alive)
    return {
        "max_per_process_bytes": max(r["max_rss_bytes"] for r in records),
        "sum_concurrent_upper_bound_bytes": peak,
        "max_concurrent_processes": peak_alive,
    }


def peak_concurrent_requests(traces: list[Path]) -> int:
    """Largest number of requests in flight at one instant across all traces.

    A request is in flight from its start event to its end event. At equal
    times the end is applied first. A start with no end stays in flight.
    Request ids are unique within one trace file only.
    """
    edges: list[tuple[float, int]] = []
    for path in traces:
        if not path.exists():
            continue
        ends: dict[int, float] = {}
        starts: dict[int, float] = {}
        for line in path.read_text().splitlines():
            event = json.loads(line)
            if event["event"] == "start":
                starts[event["id"]] = event["time_unix_s"]
            else:
                ends[event["id"]] = event["time_unix_s"]
        for request_id, time_s in starts.items():
            edges.append((time_s, 1))
            if request_id in ends:
                edges.append((ends[request_id], 0))
    edges.sort()
    alive = peak = 0
    for _, is_start in edges:
        alive += 1 if is_start else -1
        peak = max(peak, alive)
    return peak


def payload_final_errors(traces: list[Path]) -> int:
    """Native GET payload requests whose final attempt ended 429 or >= 500.

    Attempts of one request share `(source, range)`; the attempt with the latest
    start time is final. Ids are paired within one trace file only.
    """
    errors = 0
    for path in traces:
        if not path.exists():
            continue
        starts: dict[int, dict] = {}
        statuses: dict[int, int | None] = {}
        for line in path.read_text().splitlines():
            event = json.loads(line)
            if event["event"] == "start":
                starts[event["id"]] = event
            else:
                statuses[event["id"]] = event["status"]
        final: dict[tuple, tuple[float, int]] = {}
        for request_id, event in starts.items():
            if event.get("client", "native") != "native" or event["method"] != "GET":
                continue
            key = (event["source"], event["range"])
            latest = (event["time_unix_s"], request_id)
            if key not in final or latest > final[key]:
                final[key] = latest
        for _, request_id in final.values():
            status = statuses.get(request_id)
            if status is not None and (status == 429 or status >= 500):
                errors += 1
    return errors


def secret_hits(run_dir: Path) -> list[str]:
    """Sorted names of persisted run files that contain a secret or a URL query."""
    hits = set()
    for pattern in SECRET_SCAN_GLOBS:
        for path in run_dir.glob(pattern):
            text = path.read_text(errors="replace")
            if SAS_PARAMETER.search(text) or QUERY_URL.search(text):
                hits.add(path.name)
    return sorted(hits)


# ---------------------------------------------------------------- one trial


def last_json_line(path: Path) -> dict | None:
    lines = [ln for ln in path.read_text(errors="replace").splitlines() if ln.strip()]
    if not lines:
        return None
    try:
        return json.loads(lines[-1])
    except json.JSONDecodeError:
        return None


def run_unsplit(binary: Path, request: Path, run_dir: Path, env: dict) -> dict:
    proc = Proc(
        "stream",
        [str(binary), "stream", str(request)],
        run_dir / "stream.trace",
        run_dir / "stream.stdout",
        run_dir / "stream.stderr",
    )
    run_pool([proc], 1, env)
    record = proc_record(proc)
    chunks = chunk_lines = 0
    complete = None
    for line in proc.stdout.read_text().splitlines():
        value = json.loads(line)
        if value.get("event") == "chunk":
            chunk_lines += 1
        elif value.get("event") == "complete":
            complete = value["observed"]
    ok = record["exit_code"] == 0 and complete is not None
    if complete is not None:
        chunks = complete["chunks"]
        ok = ok and chunks == chunk_lines
    return {
        "ok": ok,
        "failed_stage": None if ok else "stream",
        "processes": [record],
        "driver_wall_s": 0.0,
        "workers_wall_s": record["wall_s"],
        "total_wall_s": record["wall_s"],
        "units": None,
        "chunks": chunks,
        "chunk_lines": chunk_lines,
        "decoded_bytes": (complete or {}).get("decoded_bytes"),
        "engine_source_data_requests": (complete or {}).get("source_data_requests"),
        "engine_source_data_bytes": (complete or {}).get("source_data_bytes"),
        "failed_units": [],
        "samples": (complete or {}).get("samples") if ok else None,
        "grants_handoff": False,
    }


def run_units(
    binary: Path,
    request: Path,
    config: Config,
    run_dir: Path,
    env: dict,
) -> dict:
    """Driver, then workers. The driver hands its container grants to the
    workers in a private file outside `run_dir`, removed on every path out."""
    grants_dir = Path(tempfile.mkdtemp(prefix="tile-ripper-grants-"))
    grants = grants_dir / "grants.json"
    try:
        return run_units_with_grants(binary, request, config, run_dir, env, grants)
    finally:
        grants.unlink(missing_ok=True)
        grants_dir.rmdir()


def run_units_with_grants(
    binary: Path,
    request: Path,
    config: Config,
    run_dir: Path,
    env: dict,
    grants: Path,
) -> dict:
    assert config.target_mib is not None
    driver = Proc(
        "units",
        [
            str(binary),
            "units",
            str(request),
            "--target-mib",
            str(config.target_mib),
            "--grants",
            str(grants),
        ],
        run_dir / "driver.trace",
        run_dir / "units.jsonl",
        run_dir / "driver.stderr",
    )
    run_pool([driver], 1, env)
    driver_record = proc_record(driver)
    result = {
        "ok": False,
        "failed_stage": "driver",
        "processes": [driver_record],
        "driver_wall_s": driver_record["wall_s"],
        "workers_wall_s": 0.0,
        "total_wall_s": driver_record["wall_s"],
        "units": None,
        "failed_units": [],
        "samples": None,
        "grants_handoff": False,
    }
    if driver_record["exit_code"] != 0:
        return result
    handed_off = grants if grants.exists() else None
    result["grants_handoff"] = handed_off is not None
    units = [
        json.loads(ln) for ln in driver.stdout.read_text().splitlines() if ln.strip()
    ]
    if not units:
        result["failed_stage"] = "driver produced no units"
        return result
    began = time.perf_counter()
    worker_config = replace(config, grants=handed_off)
    if config.mode == "stream":
        records, receipts, failed = run_stream_workers(
            binary, units, worker_config, run_dir, env
        )
    else:
        records, receipts, failed = run_unit_processes(
            binary, units, worker_config, run_dir, env
        )
    workers_wall = time.perf_counter() - began
    result.update(
        ok=not failed,
        failed_stage=None if not failed else "workers",
        processes=[driver_record, *records],
        workers_wall_s=workers_wall,
        total_wall_s=driver_record["wall_s"] + workers_wall,
        units={
            "count": len(units),
            "sources_per_unit": [len(u["sources"]) for u in units],
            "estimate_payload_bytes": sum(
                u["estimate"]["payload_bytes"] for u in units
            ),
            "estimate_tiles": sum(u["estimate"]["tiles"] for u in units),
        },
        chunks=sum(r["chunks"] for r in receipts),
        decoded_bytes=sum(r["decoded_bytes"] for r in receipts),
        engine_source_data_requests=sum(r["source_data_requests"] for r in receipts),
        engine_source_data_bytes=sum(r["source_data_bytes"] for r in receipts),
        failed_units=failed,
        samples=None if failed else merge_samples([r.get("samples") for r in receipts]),
    )
    return result


def grants_args(grants: Path | None) -> list[str]:
    return [] if grants is None else ["--grants", str(grants)]


def run_unit_processes(
    binary: Path, units: list[dict], config: Config, run_dir: Path, env: dict
) -> tuple[list[dict], list[dict], list[dict]]:
    """One `run unit-N.json` process per unit, `config.workers` at a time."""
    procs = []
    for index, unit in enumerate(units):
        unit_path = run_dir / f"unit-{index:03d}.json"
        unit_path.write_text(json.dumps(unit))
        procs.append(
            Proc(
                f"run-{index:03d}",
                [str(binary), "run", *grants_args(config.grants), str(unit_path)],
                run_dir / f"worker-{index:03d}.trace",
                run_dir / f"worker-{index:03d}.stdout",
                run_dir / f"worker-{index:03d}.stderr",
            )
        )
    run_pool(procs, config.workers, env)
    records, receipts, failed = [], [], []
    for proc in procs:
        record = proc_record(proc)
        records.append(record)
        receipt = last_json_line(proc.stdout)
        if record["exit_code"] == 0 and receipt and receipt.get("status") == "complete":
            receipts.append(receipt)
        else:
            failed.append(
                {
                    "label": record["label"],
                    "exit_code": record["exit_code"],
                    "stderr_tail": record["stderr_tail"],
                }
            )
    return records, receipts, failed


def run_stream_workers(
    binary: Path, units: list[dict], config: Config, run_dir: Path, env: dict
) -> tuple[list[dict], list[dict], list[dict]]:
    """`config.workers` long-lived `run -` processes, each fed its round-robin
    share of the units on stdin. Each prints one JSON line per unit."""
    shares = [units[k :: config.workers] for k in range(config.workers)]
    procs = []
    for k, share in enumerate(shares):
        if not share:
            continue
        feed = run_dir / f"share-{k:02d}.jsonl"
        feed.write_text("".join(json.dumps(unit) + "\n" for unit in share))
        procs.append(
            Proc(
                f"worker-{k:02d}",
                [str(binary), "run", *grants_args(config.grants), "-"],
                run_dir / f"worker-{k:02d}.trace",
                run_dir / f"worker-{k:02d}.stdout",
                run_dir / f"worker-{k:02d}.stderr",
                stdin=feed,
            )
        )
    run_pool(procs, len(procs), env)
    records, receipts, failed = [], [], []
    for proc, share in zip(procs, (s for s in shares if s)):
        record = proc_record(proc)
        lines = parse_stream_output(proc.stdout)
        records.append(record)
        for index, unit in enumerate(share):
            line = lines[index] if index < len(lines) else None
            if line is not None and line.get("status") == "complete":
                receipts.append(line)
                continue
            failed.append(
                {
                    "label": record["label"],
                    "unit": unit["id"],
                    "exit_code": record["exit_code"],
                    "error": scrub(line["error"])
                    if line and "error" in line
                    else "no output line (worker exited early)",
                }
            )
    return records, receipts, failed


def parse_stream_output(path: Path) -> list[dict | None]:
    """One record per stdout line of `run -`, in input order; None for a line
    that is not JSON."""
    out: list[dict | None] = []
    for line in path.read_text(errors="replace").splitlines():
        if not line.strip():
            continue
        try:
            out.append(json.loads(line))
        except json.JSONDecodeError:
            out.append(None)
    return out


def finish_run(result: dict, assets: int) -> dict:
    http = merge_http([{"http": p["http"]} for p in result["processes"]])
    result["http"] = http
    result["requests_per_asset_traced"] = http["requests"] / assets
    driver = [p for p in result["processes"] if p["label"] == "units"]
    workers = [p for p in result["processes"] if p["label"] != "units"]
    result["http_driver"] = merge_http(driver) if driver else None
    result["http_workers"] = merge_http(workers) if workers else None
    result["rss"] = rss_concurrency(workers or result["processes"])
    result["peak_concurrent_requests"] = peak_concurrent_requests(
        [Path(p["trace"]) for p in workers or result["processes"]]
    )
    result["peak_concurrent_requests_driver"] = (
        peak_concurrent_requests([Path(driver[0]["trace"])]) if driver else None
    )
    result["payload_final_errors"] = payload_final_errors(
        [Path(p["trace"]) for p in result["processes"]]
    )
    result["rss_driver_bytes"] = driver[0]["max_rss_bytes"] if driver else None
    result["rss_all_max_bytes"] = max(p["max_rss_bytes"] for p in result["processes"])
    result["cpu_s"] = sum(p["user_s"] + p["system_s"] for p in result["processes"])
    return result


def execute(
    binary: Path, request: Path, config: Config, run_dir: Path, assets: int, env: dict
) -> dict:
    run_dir.mkdir(parents=True, exist_ok=False)
    if config.target_mib is None:
        result = run_unsplit(binary, request, run_dir, env)
    else:
        result = run_units(binary, request, config, run_dir, env)
    finish_run(result, assets)
    result["secret_hits"] = secret_hits(run_dir)
    return result


def run_with_retries(
    binary: Path,
    request: Path,
    config: Config,
    base_dir: Path,
    assets: int,
    env: dict,
    max_planning_retries: int,
) -> dict:
    """Retry only a run that failed before any payload work (driver or stream
    preparation) up to `max_planning_retries` times. Failed attempts are kept."""
    attempts = []
    for attempt in range(max_planning_retries + 1):
        run_dir = base_dir / f"attempt-{attempt}"
        result = execute(binary, request, config, run_dir, assets, env)
        result["attempt"] = attempt
        attempts.append(result)
        if result["ok"] or result["failed_stage"] not in ("driver", "stream"):
            break
        retryable = (
            result["http"]["unfinished"] == 0
            and result["http"]["kinds"].get("tile_get", 0) == 0
        )
        if not retryable:
            break
        print(
            f"    {config.name}: failed in {result['failed_stage']}, retrying",
            flush=True,
        )
    final = attempts[-1]
    final["earlier_failed_attempts"] = len(attempts) - 1
    final["all_attempts"] = [
        {
            "attempt": a["attempt"],
            "ok": a["ok"],
            "failed_stage": a["failed_stage"],
            "total_wall_s": a["total_wall_s"],
            "stderr_tail": [p["stderr_tail"] for p in a["processes"] if p["exit_code"]],
        }
        for a in attempts
    ]
    return final


# ----------------------------------------------------------------- reporting


def med(values: list[float]) -> float | None:
    return statistics.median(values) if values else None


def summarize(results: dict[str, list[dict]], reference: dict | None) -> list[dict]:
    rows = []
    for name, runs in results.items():
        good = [r for r in runs if r["ok"]]
        row = {
            "config": name,
            "trials": len(runs),
            "ok_trials": len(good),
            "failed_trials": len(runs) - len(good),
            "units": [r["units"]["count"] if r["units"] else 1 for r in runs],
        }
        for key in ("driver_wall_s", "workers_wall_s", "total_wall_s"):
            vals = [r[key] for r in good]
            row[key] = {"median": med(vals), "raw": vals}
        row["requests"] = {
            "median": med([r["http"]["requests"] for r in good]),
            "raw": [r["http"]["requests"] for r in good],
        }
        row["peak_concurrent_requests"] = {
            "median": med([r["peak_concurrent_requests"] for r in good]),
            "raw": [r["peak_concurrent_requests"] for r in good],
        }
        row["peak_concurrent_requests_driver"] = [
            r["peak_concurrent_requests_driver"] for r in runs
        ]
        kinds = sorted({k for r in good for k in r["http"]["kinds"]})
        row["kinds_median"] = {
            k: med([r["http"]["kinds"].get(k, 0) for r in good]) for k in kinds
        }
        row["bytes_received"] = {
            "median": med([r["http"]["bytes_received"] for r in good]),
            "raw": [r["http"]["bytes_received"] for r in good],
        }
        row["rss_max_per_process_bytes"] = {
            "median": med([r["rss"]["max_per_process_bytes"] for r in good]),
            "raw": [r["rss"]["max_per_process_bytes"] for r in good],
        }
        row["rss_sum_concurrent_upper_bound_bytes"] = {
            "median": med([r["rss"]["sum_concurrent_upper_bound_bytes"] for r in good]),
            "raw": [r["rss"]["sum_concurrent_upper_bound_bytes"] for r in good],
        }
        row["cpu_s"] = {"median": med([r["cpu_s"] for r in good])}
        row["non_2xx"] = [r["http"]["non_2xx"] for r in runs]
        row["status_429"] = [r["http"]["status_429"] for r in runs]
        row["signing_requests"] = [r["http"]["signing_requests"] for r in runs]
        row["signing_429"] = [r["http"]["signing_429"] for r in runs]
        row["repeated_gets"] = [r["http"]["repeated_gets"] for r in runs]
        row["payload_final_errors"] = [r["payload_final_errors"] for r in runs]
        row["secret_hits"] = [len(r["secret_hits"]) for r in runs]
        row["failed_units"] = [len(r["failed_units"]) for r in runs]
        row["grants_handoff"] = [r["grants_handoff"] for r in runs]
        row["planning_retries"] = [r["earlier_failed_attempts"] for r in runs]
        if reference is not None and good:
            row["matches_unsplit_totals"] = [
                (r["chunks"], r["decoded_bytes"])
                == (reference["chunks"], reference["decoded_bytes"])
                for r in good
            ]
            row["matches_unsplit_samples"] = [
                r.get("samples") is not None
                and r["samples"] == reference.get("samples")
                for r in good
            ]
        rows.append(row)
    return rows


def table(rows: list[dict]) -> str:
    head = (
        "config | units | driver s | workers s | total s | requests | peak conc | head u/c | "
        "hdr GET | tile GET | MiB recv | rss max MiB | rss sum MiB (ub) | "
        "signing (429) | non-2xx | failed units | match | match smp"
    )
    lines = [head, "-" * len(head)]

    def f(value, digits=1):
        return "-" if value is None else f"{value:.{digits}f}"

    for r in rows:
        k = r["kinds_median"]
        lines.append(
            " | ".join(
                [
                    r["config"],
                    "/".join(str(u) for u in r["units"]),
                    f(r["driver_wall_s"]["median"]),
                    f(r["workers_wall_s"]["median"]),
                    f(r["total_wall_s"]["median"]),
                    f(r["requests"]["median"], 0),
                    f(r["peak_concurrent_requests"]["median"], 0),
                    f"{k.get('identity_head_unconditional', 0):.0f}/"
                    f"{k.get('identity_head_conditional', 0):.0f}",
                    f(k.get("header_get", 0), 0),
                    f(k.get("tile_get", 0), 0),
                    f((r["bytes_received"]["median"] or 0) / MIB, 2),
                    f((r["rss_max_per_process_bytes"]["median"] or 0) / MIB, 0),
                    f(
                        (r["rss_sum_concurrent_upper_bound_bytes"]["median"] or 0)
                        / MIB,
                        0,
                    ),
                    "/".join(
                        f"{n} ({m})"
                        for n, m in zip(r["signing_requests"], r["signing_429"])
                    ),
                    "/".join(str(n) for n in r["non_2xx"]),
                    "/".join(str(n) for n in r["failed_units"]),
                    str(r.get("matches_unsplit_totals", "-")),
                    str(r.get("matches_unsplit_samples", "-")),
                ]
            )
        )
    return "\n".join(lines)


def per_run_table(results: dict[str, list[dict]]) -> str:
    """Every run, failed ones included. Medians in `table` use successes only."""
    head = (
        "config | trial | ok | units | driver s | workers s | total s | requests | "
        "peak conc | tile GET | signing | MiB recv | failed units (signing 429) | retries | "
        "worker wall s median | start->first request s median (workers)"
    )
    lines = [head, "-" * len(head)]
    for name, runs in results.items():
        for r in runs:
            workers = [p for p in r["processes"] if p["label"] != "units"]
            if r["units"] is None:
                workers = r["processes"]
            first = [
                p["http"]["start_to_first_request_s"]
                for p in workers
                if p["http"]["start_to_first_request_s"] is not None
            ]
            signing_429 = sum(
                "status 429" in (u.get("stderr_tail") or u.get("error") or "")
                for u in r["failed_units"]
            )
            lines.append(
                " | ".join(
                    [
                        name,
                        str(r["trial"]),
                        str(r["ok"]),
                        str((r["units"] or {}).get("count", 1)),
                        f"{r['driver_wall_s']:.1f}",
                        f"{r['workers_wall_s']:.1f}",
                        f"{r['total_wall_s']:.1f}",
                        str(r["http"]["requests"]),
                        str(r["peak_concurrent_requests"]),
                        str(r["http"]["kinds"].get("tile_get", 0)),
                        str(r["http"]["signing_requests"]),
                        f"{r['http']['bytes_received'] / MIB:.2f}",
                        f"{len(r['failed_units'])} ({signing_429})",
                        str(r["earlier_failed_attempts"]),
                        f"{med([p['wall_s'] for p in workers]):.1f}",
                        f"{med(first):.1f}" if first else "-",
                    ]
                )
            )
    return "\n".join(lines)


# ---------------------------------------------------------------------- main


def count_assets(request: Path) -> int:
    value = json.loads(request.read_text())
    observations = value.get("observations")
    if not observations:
        fail(f"{request}: this benchmark needs pinned observations (found none)")
    return sum(len(o["assets"]) for o in observations)


def process_env(base: dict[str, str], http_workers: int) -> dict[str, str]:
    """The environment every process gets: native COG reads and the HTTP
    concurrency setting, the same for every configuration."""
    return {
        **base,
        "TILE_RIPPER_COG_BACKEND": "native",
        "TILE_RIPPER_WORKERS": str(http_workers),
        "TILE_RIPPER_PER_HOST": str(http_workers),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument(
        "--tables-from",
        type=Path,
        help="print the tables for an existing results.json and exit",
    )
    parser.add_argument("--request", type=Path, default=DEFAULT_REQUEST)
    parser.add_argument("--trials", type=int, default=2)
    parser.add_argument(
        "--configs",
        default=",".join(DEFAULT_CONFIGS),
        help="comma-separated names; known: " + ", ".join(CONFIGS),
    )
    parser.add_argument(
        "--max-executions",
        type=int,
        default=15,
        help="refuse to start if configs x trials would exceed this many full "
        "job executions of public data",
    )
    parser.add_argument("--planning-retries", type=int, default=2)
    parser.add_argument(
        "--http-workers",
        type=int,
        default=16,
        help="TILE_RIPPER_WORKERS and TILE_RIPPER_PER_HOST for every process",
    )
    parser.add_argument(
        "--seed",
        type=int,
        default=int(time.time()),
        help="seed for the per-trial shuffle of configuration order",
    )
    args = parser.parse_args()

    if args.tables_from:
        saved = json.loads(args.tables_from.read_text())
        text = table(saved["summary"]) + "\n\n" + per_run_table(saved["runs"])
        (args.out / "tables.txt").write_text(text + "\n")
        print(text)
        return
    if args.binary is None:
        fail("--binary is required to run the benchmark")
    binary = args.binary.resolve()
    if not binary.is_file():
        fail(f"binary not found: {binary} (build with --features native-cog)")
    request = args.request.resolve()
    if not request.is_file():
        fail(f"request not found: {request}")
    names = [n for n in args.configs.split(",") if n]
    unknown = [n for n in names if n not in CONFIGS]
    if unknown:
        fail(f"unknown configs {unknown}; known: {sorted(CONFIGS)}")
    if args.trials < 1:
        fail("--trials must be at least 1")
    planned = len(names) * args.trials
    if planned > args.max_executions:
        fail(
            f"{len(names)} configs x {args.trials} trials = {planned} full job "
            f"executions, over --max-executions {args.max_executions}"
        )
    assets = count_assets(request)
    args.out.mkdir(parents=True, exist_ok=True)
    env = process_env(dict(os.environ), args.http_workers)

    meta = {
        "started_unix_s": time.time(),
        "binary": str(binary),
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "git_head": subprocess.run(
            ["git", "-C", str(ROOT), "rev-parse", "HEAD"],
            capture_output=True,
            text=True,
            check=False,
        ).stdout.strip(),
        "request": str(request),
        "request_sha256": hashlib.sha256(request.read_bytes()).hexdigest(),
        "assets": assets,
        "http_workers": args.http_workers,
        "platform": platform.platform(),
        "cpu_count": os.cpu_count(),
        "python": sys.version.split()[0],
        "rss_unit": "bytes (macOS ru_maxrss); Linux KiB converted to bytes",
        "trace_coverage": TRACE_COVERAGE,
        "catalog_requests": "traced; 0 expected: the request pins observations",
        "planned_executions": planned,
        "configs": {n: CONFIGS[n].__dict__ for n in names},
        "trials": args.trials,
        "seed": args.seed,
        "trial_orders": [],
    }
    rng = random.Random(args.seed)
    results: dict[str, list[dict]] = {n: [] for n in names}
    for trial in range(args.trials):
        order = trial_order(rng, names)
        meta["trial_orders"].append(order)
        for name in order:
            print(f"trial {trial + 1}/{args.trials} {name}", flush=True)
            run = run_with_retries(
                binary,
                request,
                CONFIGS[name],
                args.out / f"trial{trial}" / name,
                assets,
                env,
                args.planning_retries,
            )
            run["trial"] = trial
            results[name].append(run)
            print(
                f"    ok={run['ok']} total={run['total_wall_s']:.1f}s "
                f"requests={run['http']['requests']} "
                f"failed_units={len(run['failed_units'])}",
                flush=True,
            )
            (args.out / "results.json").write_text(
                json.dumps({"meta": meta, "runs": results}, indent=1)
            )

    reference = None
    for run in results.get("unsplit", []):
        if run["ok"]:
            reference = {
                "chunks": run["chunks"],
                "decoded_bytes": run["decoded_bytes"],
                "samples": run["samples"],
            }
            break
    rows = summarize(results, reference)
    meta["finished_unix_s"] = time.time()
    (args.out / "results.json").write_text(
        json.dumps(
            {
                "meta": meta,
                "reference_unsplit": reference,
                "summary": rows,
                "runs": results,
            },
            indent=1,
        )
    )
    text = table(rows) + "\n\n" + per_run_table(results)
    (args.out / "summary.txt").write_text(text + "\n")
    print(text)


if __name__ == "__main__":
    main()
