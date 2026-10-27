# ADR 0004 — Same-grid time stacking and the chronozarr sink

Status: Phase 1 implemented, 2026-10-27 (`src/stack.rs`, `tile-ripper stack`).
Builds on the PR #3–#6 chain (the `manifest.json` `outputs` records changed in #3).

## Problem

Scientific output writes one group per selected (asset, band):
`observations/{i:06}/values` with shape `[1, y, x]`
([scientific_output.rs](../src/scientific_output.rs) `outputs()`). A year of
Sentinel-2 over one AOI is hundreds of groups. The user stitches them in
xarray, which is the job odc-stac and stackstac already do, so for the common
case Tile-Ripper is the weaker tool. chronozarr, the viewer's format, needs a
`[time, band, y, x]` array, so nothing Tile-Ripper writes can reach the viewer.

Observations of one product on one native grid can be stacked along time
**without resampling, mosaicking or compositing**. This record defines that
stack and the path from it to a chronozarr store.

## Non-goals

- No resampling, reprojection, mosaicking or temporal compositing. Different
  grids stay in different stacks, even when their pixel lattices align.
- No cross-product stacks (HLS L30 and S30 share a grid but stay separate).
- No new chronozarr encoder in Rust. The sink reuses `chronozarr convert`.
- No change to the per-observation writer or its qualification evidence.

## Data model

### Stack key

Each `outputs` record joins the stack whose key it matches exactly:

| Component | Source in the `outputs` record | Why it's in the key |
| --- | --- | --- |
| collection | `sources[].collection` via `asset_id` | no cross-product stacks |
| CRS | `native_grid.crs` (exact string) | one CRS per store |
| transform | `native_grid.transform` (bit-equal f64) | same lattice *and* same origin |
| shape | `dimensions.shape[1..]` | same window |
| dtype | `dtype` | one data dtype per store |
| nodata | `nodata` | chronozarr allows one nodata per store |
| scale, offset, units | the observation's `values` attrs `scale_factor`, `add_offset`, `units` | one CF scale per variable; one physical quantity per stack |
| quality policies | `derived_masks[].dataset`, sorted | every slot has the same quality arrays |

Scale and offset come from the written `values` attributes, not from the
manifest record. The record keeps only TIFF layout calibration and is null
where the writer applied the STAC fallback.

The transform is `layout.transform` shifted by an integer window offset
(`spatial::window_transform`), so equal grids give bit-equal floats. No
tolerance is used. The same MGRS tile with the same AOI gives the same window,
because `spatial::window` clips the AOI envelope to the COG's full-tile extent,
not to the scene footprint.

The band axis is the set of distinct band names (`variable`) inside one key,
in request order.

Putting scale, offset and units in the key means a stack never has per-band
scaling. Bands with different scaling go to separate stacks. In the qualified
profiles, scale follows the band's role and unit (`products/profile.rs`
`band()`). Examples:

- Landsat SR at 2.75e-5/−0.2, all HLS reflectance at 1e-4, and S2 C1 reflectance all share one scale.
- Thermal, angle and other non-reflectance bands differ, and they are different physical quantities, so they belong in separate stacks anyway.

A calibration change over time splits the series instead. Two keys that differ
only in scale/offset on the same grid and bands are reported as a
**calibration break** with the boundary dates, rather than being refused.

### Fail-closed rules

A stack is refused, with the offending asset IDs named, when:

1. two observations in a key fall in the same millisecond with the same band, or with different source items (chronozarr requires a strictly increasing time axis; never merge silently);
2. a timestep is missing a band that other timesteps in the key have;
3. the AOI mask differs between observations of one key (it should be time-invariant on one grid).

Refusal applies per stack. Valid stacks are still written, and the report
lists every refusal. A single observation is refused on its own when it is
undated, an annual summary with time bounds, or not one `[time, y, x]` raster
with `values`, `valid` and `aoi_mask`. If every stack is refused, nothing is
published.

### Layout (Zarr v3, written beside the input; input untouched)

```
stack.zarr/
  zarr.json                 group; attrs = {stack_version, summary: {input path + manifest bytes, stacks[], refusals[], calibration_breaks[]}}
  manifest.json             document_type stack_result; same no-replace publication as fetch
  stacks/{k}/               one group per stack key, k = 0.. in first-datetime order
    values     [time, band, y, x]  native dtype, fill = nodata (or 0), chunks [1, n_band, 512, 512], zstd L5
    valid      [time, band, y, x]  uint8 0/1, verbatim from each observation
    valid_all  [time, y, x]        uint8 = AND of valid over band   (derived; becomes the chronozarr mask)
    aoi_mask   [y, x]              uint8, time-invariant
    quality_<policy> [time, band, y, x]  uint8, verbatim per band, when the product profile defines one
    time [time] int64 epoch ms (CF units), band [band] str, y/x [..] float64 centres,
    spatial_ref (x, y and spatial_ref copied byte for byte from the first observation)
    values attrs: CF scale_factor, add_offset, units (one per stack, by the key)
    attrs: bands, collection, observations[] =
           {t, band, asset_id, item_id, href, object_version, datetime, source_group}
    zarr.json carries consolidated metadata for this group (HTTP readers cannot list)
```

`valid` stays per band, so nothing the per-observation output recorded is
lost. `valid_all` is the one documented derivation. The 512 chunk edge and the
zstd level match chronozarr's defaults, so the conversion re-chunks nothing.

`values` carries CF `scale_factor`/`add_offset` the same way the
per-observation writer does (`scientific_output.rs` ~l.879). The key makes
them uniform across the band axis, so a generic `xr.open_zarr` decodes
correctly. chronozarr's convert opens with `mask_and_scale=False`, reads them
as the band scale, and moves them to `chronozarr.bands` (its §4.4 forbids CF
scaling only on chronozarr's own data arrays).

## Where it plugs in

**Decision: a post-pass over the completion manifest, `tile-ripper stack <in.zarr> <out.zarr>`.** The writer is not changed.

| | Post-pass (chosen) | Stacked layout inside `fetch_with_options` |
| --- | --- | --- |
| Qualified writer output | byte-identical; evidence stands | new layout; every profile needs re-qualification |
| Correctness check | each stacked slice must byte-equal its source group | needs an independent reference only |
| Writers covered | any writer whose manifest has these `outputs` fields | COG writer only; `arrays.rs` and `swot.rs` each need their own change |
| Cost | second local write (~300 MB for the proof run; network-bound fetch dominates) | single write |
| Works on existing outputs | yes | no |

Code: a new `src/stack.rs` (library: `plan_stacks(manifest) -> StackPlan`,
`write(plan, in, out, cancelled)`) and one `stack` arm in `main.rs`. Output
publication reuses `output_transaction` (stage, sync, no-replace rename) and
the `manifest.json` completion convention. A `--plan` flag prints the stack
keys and refusals without writing. If stacking proves out, folding it into
`fetch` is a later, separately qualified step.

## chronozarr sink

```sh
tile-ripper stack s2.zarr s2-stack.zarr
chronozarr convert s2-stack.zarr/stacks/0 --variable values --mask-var valid_all out.chronozarr
chronozarr validate out.chronozarr

# with a product quality policy (needs chronozarr change 2):
chronozarr convert hls-stack.zarr/stacks/0 --variable values \
  --mask-var valid_all --mask-var quality_hls_fmask_clear out.chronozarr
```

**Mask policy (decided 2026-10-27): choose it at convert time.** The stack
stores validity and every quality policy separately and never combines them.
`valid_all` holds AOI and physical/product validity only. Cloud or QA
screening is chosen per chronozarr store. So one stack can feed both a
"physically valid" store and a "clear-sky" store.

| chronozarr requirement | Satisfied by |
| --- | --- |
| `[time, band, y, x]`, uint8/uint16/int16/float32 | `values`; other dtypes (Int8 GOES DQF, Float64 GFS) are refused by convert |
| one north-up CRS | stack key; `crs_wkt`/`crs` attrs are what `_crs_from_attrs` reads |
| strictly increasing time | rule 1 |
| one 0/1 mask per timestep | `valid_all`, optionally ANDed with `quality_<policy>` (both 1 = keep) |
| band scale/offset | one CF `scale_factor`/`add_offset` per stack (key); convert reads it unchanged |
| no NaN nodata (SHOULD) | Float32 NaN-fill products (RTC, SWOT) carry validity in `valid_all`; NaN stays in storage, as the source has it |
| overviews (§5) | chronozarr's encoder; categorical products (DSWx classes, QA bits) use `--levels 1` because block means corrupt class codes |

### Verified against chronozarr `6fb85ac` (2026-10-27)

A synthetic stack-shaped store was used: Zarr v3, `stacks/0`, uint16
`[3, 2, 64, 48]`, EPSG:32718, `valid_all` with a masked block.

- **Subgroup path works.** `convert stack.zarr/stacks/0 --variable values --mask-var valid_all` wrote a store that passes `chronozarr validate` (0.3.0). The mask and every valid level-0 value equal the stack's. Pointing at the root fails ("variable 'values' is not in ...: []"), because there is no `--group` option, so the subgroup path is the interface. Over HTTP, the subgroup needs its own consolidated metadata (see the layout).
- **The xarray adapter takes one scale per variable** (`_convert_xarray.py` ~l.689). An array-valued `scale_factor` fails loudly ("scale_factor must be one number (CF attributes are per variable)"). The stack key keeps every stack within that limit, so no chronozarr change is needed.
- **`--mask-var` takes one variable** (`cli.py` ~l.1023), so convert-time quality screening needs change 1.

### chronozarr changes (phase 2)

1. **Repeatable `--mask-var`, combined with AND.** Each variable keeps the existing (time, y, x) and nonzero-is-valid checks. Record the combined variable names in provenance notes.
2. **Provenance carry-over.** Read the stack's `observations[]` into `chronozarr.provenance` (`sources` = hrefs, `composite: "none: one observation per timestep"`, `gap_fill: "none"`, `notes` = input manifest path and byte length, object versions and the mask variables).

The input is identified by path and manifest byte length, plus every
observation's pinned `object_version`. A sha256 would need a hashing crate
that the default build doesn't have, and the source pins already carry the
identity that matters.

## First product: Sentinel-2 L2A Collection 1 (Earth Search)

Why this one:
- **Grade A, anonymous, no signer.** The proof tests stacking, not the Planetary Computer 504s or Earthdata authentication.
- **Simplest writer path.** The COG writer, UInt16, nodata 0, and one scale/offset for every reflectance band (1e-4 / -0.1 in C1, a uniform reprocessing, so rule 3 should hold).
- **Dense revisit.** About 5 days, so a real time axis.
- **Known baseline.** The viewer already shows S2 reflectance, and the Ucayali demo AOI exists.

Known limit: Tile-Ripper has no SCL quality policy, so `valid_all` is physical
validity only and clouds are visible in the viewer. That's accurate, not a bug.
Cloud masking via quality is proved on product 2 (below).

**Proof request:** a ~10 × 10 km window (about 1000 × 1000 px at 10 m) inside
one MGRS tile at the Ucayali demo site; 2024-01-01 to 2024-12-31; B02, B03,
B04, B08 (all 10 m, one key). `plan` must show a single stack key before
fetching. The 20 m bands would form a second key; leave them out.

**Acceptance:**
1. Every `(t, band)` slice of `values` and `valid` byte-equals its source `observations/*` group. A synthetic manifest with a mid-series offset change yields two stacks and a reported calibration break.
2. `xr.open_zarr` gives `[time, band, y, x]`, and it equals an independent odc-stac load on the same native CRS and resolution with `resampling="nearest"` and an aligned grid, at all valid pixels.
3. `chronozarr validate` passes. Level-0 values equal `values` (chronozarr §1.1).
4. The store scrubs in the viewer. Record cold open and timestep switch times.
5. Tests for each fail-closed rule (synthetic manifests): equal datetimes, a missing band, a scale change, AOI variation.

**Product 2:** HLS S30 v2 with `hls_fmask_clear`. It tests the quality → mask
choice and Int16. Run it after the Planetary Computer retry fix.

## Phases

1. **Done.** `src/stack.rs` + `stack` CLI + rule tests (synthetic manifests; no network).
   Twelve unit tests cover each refusal rule, the calibration-break split,
   bit-exact grid keys, byte-exact copying across partial tiles, consolidated
   metadata and input immutability. Each rule was mutation-checked: disabling
   it fails its test. Smoke run (not the phase 2 proof): Earth Search S2 C1,
   the docs' Chapel Hill polygon, July 2025, B04/B08.
   - 18 observations → one `[9, 2, 113, 91]` stack in 0.3 s.
   - Slices byte-equal their sources (checked independently with zarr-python).
   - `chronozarr convert …/stacks/0 --mask-var valid_all` passes `validate` (0.3.0). Level-0 values and the mask equal the stack.
   - Red median about 0.09 on clear dates, 0.66–0.81 on the three cloudy ones.

   zarrs writes a configuration-less codec as a bare string, which zarr-python
   rejects, so the band coordinate's `vlen-utf8` is written with an explicit
   (empty) configuration.
2. S2 proof run, acceptance 1–4, provenance carry-over in chronozarr.
3. HLS S30 (quality mask). Then check the `arrays.rs`/`swot.rs` manifests for the stack-key fields.
   First check where `quality_hls_fmask_clear` lands. If it lands only on the
   Fmask observation, it falls in a different stack (UInt8) from the Int16
   reflectance. Convert-time masking then needs that mask carried into the
   reflectance stack as a `[time, y, x]` plane with the same grid and time,
   and that needs its own rule.

## Decisions

1. Mask policy: chosen at convert time (see the chronozarr sink section).
2. The input is kept. `stack` writes a new store and never deletes or edits
   the per-observation input. The input is the qualified, completion-manifested
   artifact. It is also the only copy of observations in refused stacks. The
   stack records the input manifest's sha256 for traceability. A
   `--remove-input` option waits until disk use is a measured problem. It would
   then require zero refusals and a successful stack publication.
3. Per-band scale: avoided by construction. Scale, offset and units are part
   of the stack key, so each stack has one CF scale. Per-band band coordinates
   would be needed only if a product had same-unit bands with different scales
   on one grid, and none of the qualified profiles do.
4. Subgroup path: verified. One stack store per key is not needed.
