# ADR 0005 — Fleet work units

Status: first slice implemented on `claude/fleet-units`, 2026-11-24; Python
binding added 2026-11-27; reference Zarr worker added 2026-11-30.
Unreleased. Base: tag `pre-fleet-2026-11-24`. Fleet evidence gate: NO-GO,
14 December 2026 (see "Fleet evidence gate result").

## Goal

Tile-Ripper becomes a downloader with four properties, in this order of
priority when they conflict:

1. Close to the fetch-only floor in requests and bytes.
2. Bounded memory per worker, independent of job size.
3. Scales by adding stateless workers; no shared state between them.
4. Embeds in other software as a library that yields arrays.

Decisions: fleet of workers; the engine yields chunks and does not write
output; Python is the first binding; sources are admitted structurally
(decodable codec, dtype and layout) instead of per-specimen; frozen modules are
deleted from the main line and remain recoverable from the tag.

## What a unit is

A driver prepares a request once and splits it. Each unit is one JSON object
that any worker can run with no state shared between workers.

```json
{
  "unit_version": 1,
  "job": "<sha256 of the driver's bound request>",
  "id": "<sha256 of this unit's body>",
  "request": { "source": {"kind": "assets", "assets": [
      {"id": "...", "locator": "https://...", "etag": "\"...\"",
       "format": "cog", "datetime": "2026-07-01T15:01:02Z"}]},
    "spatial": {}, "variables": [], "grid": {"kind": "native"},
    "sink": {"kind": "callback"}, "budget": {} },
  "sources": [
    {"asset_id": "...", "bytes": 104857600,
     "window": {"x": 0, "y": 4096, "width": 1024, "height": 1024},
     "pages": [{"offset": 0, "data": "<base64 of one 4 KiB header page>"}],
     "grid_convention": {"kind": "extended_northern_utm", "zone": 18},
     "access": "planetary_computer"}
  ],
  "estimate": {"payload_bytes": 5210344, "tiles": 4}
}
```

- `request` is the existing `Request` type, unchanged. A unit is not a replayed
  plan; the worker plans it through the normal lifecycle. ADR 0003 stands.
- `sources[].window` restricts each asset to a native pixel window. Windows of
  a split asset meet on source block rows, so no source tile is in two units.
  The worker fails if its own planning disagrees with this window.
- `sources[].bytes` and `pages` are the driver's observations: object size and
  the raw TIFF header pages the reader parsed. They are bound to the asset's
  locator, ETag and size.
- `sources[].grid_convention` is present only when the driver's product
  checks admitted a provider grid convention for that asset. The one kind today
  is `extended_northern_utm`: a southern MGRS tile stored in its northern UTM
  zone (EPSG:326xx) with negative northings, as Planetary Computer stores
  southern HLS and as some annual DIST-ANN tiles are stored. The public
  request cannot express this, so the unit carries it. The worker does not
  repeat the product-identity checks; it requires the zone to be 1 to 60 and
  the file's CRS to be `EPSG:326<zone>`, and fails otherwise. Absent means the
  standard UTM hemisphere rules apply.
- `id` is a hash of the body. Identical work has the same id; an edited unit is
  refused.
- Locators are canonical URLs. A unit with a query string or credentials in a
  locator is refused.
- `sources[].access` says how a worker reaches the asset. Absent means
  `anonymous` (plain requests, or a local file). `planetary_computer` means
  the worker signs the canonical blob URL itself before reading it. The unit
  never carries a signature.
- The driver reduces a Planetary Computer SAS locator to its canonical blob
  URL and tags the source `planetary_computer`, only when that URL is an
  object some product's Planetary Computer route admits (exact host and path
  prefix, HTTPS, no port) and the SAS query passes the same grant checks as
  ordinary preparation. Any other signed or credentialed locator is refused,
  and a job with authenticated (Earthdata) sources is refused. `job` and `id`
  are computed from canonical locators, so they are the same for every signing
  of the same sources.
- A worker refuses a unit that tags a source `planetary_computer` when its
  locator is not such an admitted object.

The first design sketch shipped a JSON layout. That cannot drive the TIFF
decoder, and the reader already kept version-bound header pages in memory for
reopening a file, so the unit carries those pages instead.

## How a worker avoids overhead requests

Ordinary preparation checks each remote object with HEAD before planning,
before execution and after it, and reads the TIFF header. A unit worker:

- takes identity (ETag, size) from the unit and issues no HEAD;
- parses the header from the unit's pages and issues no header read;
- sends `If-Match: <etag>` on every tile range request, as the reader already
  did. A changed object fails the request and the unit fails without
  delivering chunks.

For `planetary_computer` sources the worker first signs each canonical URL
with the public signing service (one unauthenticated GET). The signed URL must
keep the canonical scheme, host, port and path and carry a read-only grant
that has not expired, or the unit fails. Identity pinning, header pages,
planning and the window check all use the signed request, because the reader
binds them to the locator it reads. Error messages are scrubbed of URLs and
query values.

## Workers

`units::Worker` is created once per process and prepares many units. It owns
the signing client and a signature cache that persists across units:

- A container grant (`sr=c`) serves every object in that host/container; a
  blob grant (`sr=b`) serves only its own object. So N units over one
  container cost one signing request per worker, not one per unit.
- A cached grant is reused only while it passes the same checks as a fresh
  one (read-only, canonical scheme/host/port/path, start time not in the future)
  and stays valid for at least five minutes more
  (`routing::UNIT_GRANT_MARGIN_SECONDS`). Otherwise the worker discards it and
  signs the object again.
- Grants live only in the worker's memory and, when the driver hands one on,
  in a private grants file (below). Units never carry one.

### Grant handoff (amended 2 December 2026)

A live run on 2 December showed that Planetary Computer's signing service
gives out about four grants per 45 to 60 seconds to one client. Sixteen
workers that each sign for themselves needed 46 signing attempts, 30 of them
answered 429, and finished in 107 s instead of about 5. Signing once per
worker scales with the worker count against a limit that does not.

The driver already holds a valid container grant after preparation: the
prepared request's assets carry signed locators, which `units` strips. So:

- `tile-ripper units REQUEST.json --grants NEW_PRIVATE_FILE` also writes the
  container grants (`sr=c`) the driver holds to a new file, created with mode
  0600; an existing path is refused. Blob grants (`sr=b`) are not written.
  The file is JSON:
  `{"grants": [{"host": "...", "container": "...", "query": "..."}]}`.
- `tile-ripper run --grants PRIVATE_FILE UNIT.json|-` seeds the worker's
  signature cache from the file before the first unit. The file must exist and
  must not be readable or writable by group or others.
- A seeded grant is treated exactly like one the worker fetched: it is
  revalidated on every use and replaced by the worker's own signing when it
  fails validation or comes within `UNIT_GRANT_MARGIN_SECONDS` of expiry.
  A worker without `--grants` signs as before.
- The grants file is a bearer credential. Nothing prints, logs or traces its
  query; errors about it name the path and the field, never the value.
- Unit files, receipts and traces still never carry a grant, so H4 of
  `docs/fleet-evidence-gate.md` is unchanged.

The Python binding does not take a grants file yet; its `Worker` signs as
before.

`acquisition::prepare_unit(&unit)` is a one-shot worker: it signs for that
unit alone.

Remote tile reads of every unit share one process-wide anonymous connection
pool (`http_transport::cog_client`, a `OnceLock` client used by the native COG
reader), so a long-lived worker reuses connections across units. Ordinary
product preparation keeps its existing rule: a cached grant that fails
validation fails the preparation instead of being renewed.

Signing, in units and in ordinary preparation, retries a transport failure,
HTTP 429 or 5xx up to six attempts in total. The base waits are 1, 2, 4, 8 and
16 seconds; each call stretches every wait by one factor in [1, 2) drawn from
the process id and the clock, so a full schedule waits 31 to 62 seconds and
processes throttled together do not retry in lockstep. A 429 or 503 with a
seconds-form `Retry-After` waits that long instead, capped at 60 seconds.
Other HTTP errors and invalid answers fail at once.

Measured on the loopback test fixture (one 2 KiB COG, one coalesced tile
group): the ordinary path issues five requests (three HEAD, one header GET,
one tile GET); the unit issues one tile GET. The saving is a constant four
requests per asset, so it matters most when each asset contributes few tiles.
No live provider has been measured yet.

## Interfaces

Rust:

```rust
let prepared = acquisition::prepare(&request, &mut cache)?;   // driver
let units = prepared.units(units::DEFAULT_TARGET_BYTES)?;
// ... ship each unit as JSON ...
let mut worker = units::Worker::new();                        // worker, once
for unit in incoming {
    let report = worker.prepare(&unit)?.execute(|chunk| consume(chunk))?;
    let receipt = unit.receipt(&report);
}
```

CLI:

```sh
tile-ripper units request.json --target-mib 0.5 > units.jsonl  # MiB, fractions allowed
tile-ripper units product-request.json > units.jsonl
tile-ripper run unit.json                                      # one unit
tile-ripper run - < units.jsonl                                # many units
```

Python (`python/`, module `tile_ripper`):

```python
import tile_ripper

units = tile_ripper.units(request, target_mib=64.0)  # driver: list of JSON strings
worker = tile_ripper.Worker()                         # worker, once per process
for unit in incoming:
    stream = worker.stream(unit)                      # raises tile_ripper.Error
    for chunk in stream:
        consume(chunk.array, chunk.asset_id, chunk.window)
    record(stream.receipt)                            # dict; None until exhausted
```

- `units(request, target_mib=64.0)` takes a dict or a JSON string, a plain
  request or a product request (a `product` key selects `products::prepare`),
  and returns each unit as the same JSON string `tile-ripper units` prints for
  that input. Units are hash-bound; pass them on unchanged.
- `Worker()` wraps one `units::Worker`, so grants and connections are kept
  across its units. `worker.stream(unit)` prepares the unit and returns a
  `UnitStream` over `Prepared::into_stream` with the default capacity of one
  queued chunk, so the engine runs at most one chunk ahead of the consumer.
- Each `Chunk` has `array` (numpy, shape `(window height, window width)`, the
  engine's dtype) and the engine chunk's fields: `node_id`, `asset_id`,
  `datetime`, `variable`, `indices`, `window` (source pixels of the asset),
  `transform`, `crs`, `nodata`, `scale`, `offset`, `coordinates`. The array
  takes ownership of the decoded `Vec`; no pixel copy is made between the
  engine and numpy.
- Chunks are provisional until the iterator is exhausted. Exhaustion runs the
  stream's post-execution source checks; only then is `stream.receipt` set,
  with the same content `tile-ripper run` prints. Write the receipt last.
- Any failure (request, unit parsing, validation, signing, reads,
  revalidation) raises `tile_ripper.Error` with the message `run -` would
  print for that unit, scrubbed of URLs. A failed stream ends; the worker
  stays usable for the next unit.
- The GIL is released while a unit is prepared, while the engine fetches and
  decodes up to each chunk, and while `units` prepares and splits a request.
  It is held only to build each chunk's Python objects.
- The extension is built against the stable ABI for Python 3.10 and later
  (one `cp310-abi3` wheel), with the root crate's `native-cog` feature only.
  It is a workspace member, so it shares `Cargo.lock` and `target/`; cargo
  commands run at the repository root still select only the root package.

Build and test with uv from the repository root:

```sh
uv sync --project python                    # builds the extension with maturin
cargo build --locked --no-default-features --features native-cog  # CLI for the comparisons
uv run --project python pytest -q python/tests/test_units.py
uv build --wheel python                     # cp310-abi3 wheel
```

`units` accepts a plain request or a product request. A product request is
prepared on its credential-free route (`products::prepare`), which is
Planetary Computer for HLS and Landsat.

`run` decodes and counts pixels and prints the receipt. It writes nothing;
writing belongs to the library caller. `run FILE` runs the one unit in FILE and
exits non-zero if it fails. `run -` reads units as JSON lines from stdin until
EOF and runs them in order with one worker. For each unit it prints one JSON
line as the unit finishes: the receipt, or
`{"unit", "job", "status": "failed", "error", "line"}` with the error scrubbed
of URLs. A line that is not a unit is reported the same way with `unit` and
`job` null; blank lines are skipped. Later units still run after a failure,
and the exit status is non-zero if any unit failed.

`TILE_RIPPER_HTTP_TRACE=PATH` appends one start and one end event per HTTP
request. Tile and identity requests have `"client": "native"`. Each signing
attempt has `"client": "signing"` with the object's host, container and file
name, the status and the time; it never records the signing request's query
or the returned grant. Planetary Computer STAC searches have
`"client": "catalog"` with the catalog host and collection only.
`bench/units_scaling.py` counts signing requests from these events and runs
units either as one process per unit or as N long-lived `run -` workers.

Packing: units fill to the target compressed payload and never mix hosts. An
asset larger than the target is split into strips of whole block rows.

## Reference Zarr worker

`python/examples/zarr_worker.py` saves the chunks of units to a local Zarr
store. It is an example to copy, usable as a module or a script, and needs the
`zarr` package (a dev dependency of `python/`, Python 3.11 or later; the
tests use Zarr 3, which writes Zarr format v3).

```sh
python zarr_worker.py manifest STORE < units.jsonl   # driver, once
python zarr_worker.py run STORE < units.jsonl        # any number of workers
```

```
STORE/manifest.json                  job hash; units in order, each with its
                                     id and its sources' asset_id and window
STORE/units/<unit id>/receipt.json   the unit's receipt, written last
STORE/units/<unit id>/<array>/       one Zarr array per asset and variable
```

- Each array is one unit's strip of one asset: shape (strip height, strip
  width), Zarr chunks (`chunk_edge`, `chunk_edge`), the chunk dtype, fill
  value the chunk's nodata (0 if it has none). Attributes: `asset_id`,
  `variable`, `datetime`, `window` (the strip, in source pixels), `transform`,
  `crs`, `nodata`, `scale`, `offset`, `job`, `unit`. The array name is a hash
  of the asset id and variable, so any identifier is safe as a path.
- The engine's chunk grid starts at the strip's top-left corner, so each engine
  chunk is one whole Zarr chunk and every write replaces a whole chunk. The
  worker checks this for each chunk and fails the unit if it does not hold.
  Concurrent workers on different units write different arrays.
- A unit is written in `STORE/work/` and moved to `STORE/units/<unit id>` with
  one rename after its receipt is written, so a unit prefix with a receipt is
  complete. A rerun replaces the prefix: the old one is moved aside, then the
  new one is moved in. If two processes run the same unit at once, the first to
  publish stays and the other discards its copy; the contents are the same.
  A crashed run leaves only a directory in `work/`.
- `run` follows the contract of `tile-ripper run -`: one JSON line per unit
  (the receipt, or a failure record with the unit id and error), later units
  still run, and the exit status is non-zero if any unit failed.
- `read(STORE)` refuses with the ids of the units that have no receipt, or if a
  receipt names another unit or job than the manifest. Otherwise it returns,
  for each (asset, variable), the strips concatenated along y in manifest order
  and the combined window. It reads eagerly into numpy.

Limits: values are the engine's pixels only; there are no validity, AOI-mask or
quality arrays. A chunk the engine skipped because it lies wholly outside a
polygon AOI is not written and reads as the fill value, which is
indistinguishable from nodata pixels; a strip with no chunks at all has no
array and the reader fills it. The store is a local directory (the atomic
rename needs a POSIX file system, not an object store). Readers get one array
per job and variable, with strips joined in memory; the combined array is not
stored.

## Limits of this slice

- COG sources only, on the native backend, reached anonymously, from local
  disk, or through Planetary Computer signing. Earthdata sessions are not
  carried; the driver refuses such jobs.
- Signing requests scale with workers × containers, not with units, only
  when one worker runs many units (`run -` or one `units::Worker`).
  `run FILE` and `acquisition::prepare_unit` still sign once per container per
  unit. The signing service rate-limits; a unit fails after its sixth refused
  attempt.
- Workers do not coordinate: each process signs on its own, and the spread in
  the backoff is the only thing separating processes throttled together.
- Planetary Computer signing in units, the cache and the retry policy are
  tested offline with an injected signer and scripted outcomes; the
  end-to-end path is covered by one ignored live test
  (`planetary_computer_units_match_the_unsplit_job` in `tests/units.rs`). The
  effect of the cache on the rate-limit failures has not been measured.
- The driver plans the whole job in memory, and the existing catalog caps
  (items, assets, output pixels) still apply to it.
- Splitting is by horizontal strips only.
- Tests cover local files and a loopback HTTP store. `If-Match` on range
  requests against real hosts is unverified.
- The Python tests run offline on the committed 32×32 Int16 fixture and
  compare against the CLI. That the stream yields before the whole unit is
  fetched follows from the engine's bounded channel but is not tested through
  the binding. The binding has not been run against a remote or Planetary
  Computer unit.
- The only writer is the reference Zarr worker below, an example and not part
  of the engine or the wheel. A chunk's fields place it within its asset's
  source grid, but a unit carries only its own strip of each asset's
  selection, so each unit is stored as its own arrays and the reader joins
  them.
- Behaviour changes outside units: inspecting a second band of an asset now
  reuses the header pages read for the first; signing in ordinary product
  preparation uses the longer retry schedule above; trace end events carry the
  request's client, and signing and catalog end events report `bytes` as null.

## Fleet evidence gate result

The gate in `docs/fleet-evidence-gate.md` returned NO-GO on 14 December 2026.
The Ucayali HLS 30-day workload on Planetary Computer was run as `unsplit` and
as 1, 4 and 16 workers in two sessions.

- Passed in both sessions: request counts, bytes, signing, memory, scaling
  from 1 to 4 and from 4 to 16 workers, and Python binding results identical
  to the CLI workers.
- Failed in both sessions: T7. One worker took 3.2 and 4.2 times as long as
  `unsplit`, against a limit of 1.25.

A worker runs its units one after another and reads each asset's tiles one at
a time, so it has at most 2 requests in flight, while `unsplit` keeps 16. The
figures and the cause are in the gate's "Result" section.

## Next

1. Earthdata sessions in unit mode, and measuring the Ucayali HLS workload
   on Planetary Computer as 1, 4 and 16 workers.
2. Streaming driver: discovery pages in, units out, with per-unit budgets
   replacing the single-process catalog caps.
3. Persistent header-page cache keyed by `(locator, etag)` for repeat fetches
   on one machine.
4. Zarr and HDF5 sources.

## Measures of success

Reported per run on three fixed workloads (Ucayali HLS 30-day, a multi-year
Sentinel-2 reach stack, one ERA5 Zarr subset):

- requests ÷ (distinct selected tile groups)
- bytes received ÷ selected compressed payload
- peak RSS per worker
- wall time for 1, 4 and 16 workers on the same job

## Open questions

1. Unit target size: 64 MiB compressed is a guess. Fixed default, or always a
   driver argument?
2. Polygon AOIs: each unit repeats the polygon. Ship a rasterised mask per
   unit for complex AOIs?
3. Receipts: is one receipt per unit enough provenance, or should the driver
   merge them into a job manifest?
