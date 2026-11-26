# ADR 0005 — Fleet work units

Status: first slice implemented on `claude/fleet-units`, 2026-11-24.
Unreleased. Base: tag `pre-fleet-2026-11-24`.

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
with the public signing service (one unauthenticated GET per container per
unit; a container grant is reused for other objects in that container within
the unit). The signed URL must keep the canonical scheme, host, port and path
and carry a read-only grant that has not expired, or the unit fails. Identity
pinning, header pages, planning and the window check all use the signed
request, because the reader binds them to the locator it reads. Error messages
are scrubbed of URLs and query values.

Signing, in units and in ordinary preparation, retries a transport failure,
HTTP 429 or 5xx up to four attempts in total, waiting 1, 2 and 4 seconds.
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
let worker = acquisition::prepare_unit(&unit)?;               // worker
let report = worker.execute(|chunk| consume(chunk))?;
let receipt = unit.receipt(&report);
```

CLI:

```sh
tile-ripper units request.json --target-mib 64 > units.jsonl
tile-ripper units product-request.json > units.jsonl
head -n 1 units.jsonl | tile-ripper run -
```

`units` accepts a plain request or a product request. A product request is
prepared on its credential-free route (`products::prepare`), which is
Planetary Computer for HLS and Landsat.

`run` decodes and counts pixels and prints the receipt. It writes nothing;
writing belongs to the library caller.

Packing: units fill to the target compressed payload and never mix hosts. An
asset larger than the target is split into strips of whole block rows.

## Limits of this slice

- COG sources only, on the native backend, reached anonymously, from local
  disk, or through Planetary Computer signing. Earthdata sessions are not
  carried; the driver refuses such jobs.
- Each unit signs its Planetary Computer sources again. Many small units mean
  many signing requests; the signing service rate-limits, and the retry waits
  at most 7 seconds in total before the unit fails.
- Planetary Computer signing in units is tested offline with an injected
  signer; the end-to-end path is covered by one ignored live test
  (`planetary_computer_units_match_the_unsplit_job` in `tests/units.rs`).
- The driver plans the whole job in memory, and the existing catalog caps
  (items, assets, output pixels) still apply to it.
- Splitting is by horizontal strips only.
- Tests cover local files and a loopback HTTP store. `If-Match` on range
  requests against real hosts is unverified.
- One behaviour change outside units: inspecting a second band of an asset now
  reuses the header pages read for the first.

## Next

1. Python binding: `units(request)` and `stream(unit)` yielding numpy arrays,
   plus the reference worker that writes chunks to a Zarr array and the
   receipt last.
2. Earthdata sessions in unit mode, and measuring the Ucayali HLS workload
   on Planetary Computer as 1, 4 and 16 workers.
3. Streaming driver: discovery pages in, units out, with per-unit budgets
   replacing the single-process catalog caps.
4. Persistent header-page cache keyed by `(locator, etag)` for repeat fetches
   on one machine.
5. Zarr and HDF5 sources.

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
