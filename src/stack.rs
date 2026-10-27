//! Same-grid time stacking of a completed per-observation output (ADR 0004).
//!
//! Observations of one collection on one exact native grid, dtype, nodata and
//! calibration become `[time, band, y, x]` arrays. Nothing is resampled,
//! mosaicked or merged; ambiguous inputs refuse their stack and say why.
use crate::{output_transaction::Transaction, Result};
use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use zarrs::{
    array::{Array, ArrayBytes, ArrayMetadataOptions, ArraySubset},
    group::Group,
    storage::{StoreKey, WritableStorageTraits},
};
use zarrs_filesystem::FilesystemStore;

/// Default spatial chunk edge; matches the chronozarr default so conversion re-chunks nothing.
pub const DEFAULT_CHUNK_EDGE: u64 = 512;

/// One per-observation group of the input, as the stacker needs it.
#[derive(Clone, Debug)]
pub(crate) struct Observation {
    group: String,
    asset_id: String,
    item_id: Option<String>,
    href: Option<String>,
    object_version: Option<String>,
    collection: Option<String>,
    band: String,
    datetime: String,
    time_ms: i64,
    crs: String,
    transform: [f64; 6],
    height: u64,
    width: u64,
    dtype: String,
    nodata: Option<f64>,
    scale: Option<f64>,
    offset: Option<f64>,
    units: Option<String>,
    quality: Vec<String>,
}

/// Exact grouping identity. Floats compare by bit pattern: equal grids give
/// bit-equal transforms because windows are integer offsets of one layout.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    collection: Option<String>,
    crs: String,
    transform: [u64; 6],
    height: u64,
    width: u64,
    dtype: String,
    nodata: Option<u64>,
    scale: Option<u64>,
    offset: Option<u64>,
    units: Option<String>,
    quality: Vec<String>,
}

impl Key {
    fn of(o: &Observation) -> Self {
        Self {
            collection: o.collection.clone(),
            crs: o.crs.clone(),
            transform: o.transform.map(f64::to_bits),
            height: o.height,
            width: o.width,
            dtype: o.dtype.clone(),
            nodata: o.nodata.map(f64::to_bits),
            scale: o.scale.map(f64::to_bits),
            offset: o.offset.map(f64::to_bits),
            units: o.units.clone(),
            quality: o.quality.clone(),
        }
    }
    /// Equal apart from scale/offset: a calibration break, not a different grid.
    fn same_but_calibration(&self, other: &Self) -> bool {
        let strip = |k: &Self| Self {
            scale: None,
            offset: None,
            ..k.clone()
        };
        self != other && strip(self) == strip(other)
    }
}

#[derive(Debug)]
pub(crate) struct Stack {
    key: Key,
    bands: Vec<String>,
    /// `slots[t][b]` indexes `Plan::observations`.
    slots: Vec<Vec<usize>>,
}

#[derive(Debug)]
pub(crate) struct Plan {
    observations: Vec<Observation>,
    stacks: Vec<Stack>,
    refusals: Vec<Value>,
}

fn refusal(assets: Vec<&str>, reason: String) -> Value {
    json!({"assets":assets,"reason":reason})
}

/// Group observations into stacks; every ambiguity refuses its whole stack.
pub(crate) fn plan_observations(observations: Vec<Observation>, mut refusals: Vec<Value>) -> Plan {
    let mut groups: BTreeMap<Key, Vec<usize>> = BTreeMap::new();
    for (i, o) in observations.iter().enumerate() {
        groups.entry(Key::of(o)).or_default().push(i);
    }
    let mut stacks = Vec::new();
    'group: for (key, members) in groups {
        let mut bands: Vec<String> = Vec::new();
        for &i in &members {
            if !bands.contains(&observations[i].band) {
                bands.push(observations[i].band.clone());
            }
        }
        let mut times: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
        for &i in &members {
            times.entry(observations[i].time_ms).or_default().push(i);
        }
        let assets = |ids: &[usize]| {
            ids.iter()
                .map(|&i| observations[i].asset_id.as_str())
                .collect()
        };
        let mut slots = Vec::with_capacity(times.len());
        for (time, ids) in &times {
            let items: Vec<_> = ids.iter().map(|&i| &observations[i].item_id).collect();
            let mut slot = vec![None; bands.len()];
            for &i in ids {
                let b = bands
                    .iter()
                    .position(|b| *b == observations[i].band)
                    .unwrap();
                if slot[b].is_some() || items.iter().any(|item| *item != items[0]) {
                    refusals.push(refusal(assets(ids), format!(
                        "equal datetime {} (millisecond resolution) for distinct observations; chronozarr needs a strictly increasing time axis and observations are never merged",
                        observations[i].datetime)));
                    continue 'group;
                }
                slot[b] = Some(i);
            }
            if slot.iter().any(Option::is_none) {
                let missing: Vec<_> = bands
                    .iter()
                    .zip(&slot)
                    .filter(|(_, s)| s.is_none())
                    .map(|(b, _)| b.as_str())
                    .collect();
                refusals.push(refusal(assets(ids), format!(
                    "timestep {time} ms lacks band(s) {missing:?} that other timesteps of this grid have; every timestep needs the full band set")));
                continue 'group;
            }
            slots.push(slot.into_iter().map(Option::unwrap).collect());
        }
        stacks.push(Stack { key, bands, slots });
    }
    stacks.sort_by_key(|s| observations[s.slots[0][0]].time_ms);
    Plan {
        observations,
        stacks,
        refusals,
    }
}

impl Plan {
    fn first(&self, s: &Stack) -> &Observation {
        &self.observations[s.slots[0][0]]
    }
    fn last(&self, s: &Stack) -> &Observation {
        &self.observations[s.slots[s.slots.len() - 1][0]]
    }
    pub(crate) fn calibration_breaks(&self) -> Vec<Value> {
        let mut breaks = Vec::new();
        for (i, a) in self.stacks.iter().enumerate() {
            for (j, b) in self.stacks.iter().enumerate().skip(i + 1) {
                if a.key.same_but_calibration(&b.key) && a.bands == b.bands {
                    let (ea, eb) = (self.first(a), self.first(b));
                    breaks.push(json!({"stacks":[i,j],"bands":a.bands,
                        "before":{"scale":ea.scale,"offset":ea.offset,"last":self.last(a).datetime},
                        "after":{"scale":eb.scale,"offset":eb.offset,"first":eb.datetime},
                        "meaning":"same grid and bands with different calibration; the series is split, not refused"}));
                }
            }
        }
        breaks
    }
    pub(crate) fn summary(&self) -> Value {
        json!({
            "stacks": self.stacks.iter().enumerate().map(|(k, s)| {
                let o = self.first(s);
                json!({"group":format!("stacks/{k}"),"collection":o.collection,"crs":o.crs,
                    "transform":o.transform,"shape":[s.slots.len(),s.bands.len(),o.height,o.width],
                    "dtype":o.dtype,"nodata":o.nodata,"scale":o.scale,"offset":o.offset,"units":o.units,
                    "bands":s.bands,"quality":o.quality,"first":o.datetime,"last":self.last(s).datetime})
            }).collect::<Vec<_>>(),
            "refusals": self.refusals,
            "calibration_breaks": self.calibration_breaks(),
        })
    }
}

fn input_store(input: &Path) -> Result<Arc<FilesystemStore>> {
    Ok(Arc::new(FilesystemStore::new(input).map_err(|e| {
        format!("cannot open stack input {}: {e}", input.display())
    })?))
}

/// Reads the completion manifest and every observation's metadata. Refuses
/// observations that cannot be stacked rather than guessing.
fn read_input(input: &Path) -> Result<(Value, u64, Plan)> {
    let path = input.join("manifest.json");
    let bytes = fs::read(&path).map_err(|e| {
        format!(
            "{} is not a completed tile-ripper output ({}: {e}); stack only reads published fetch results",
            input.display(),
            path.display()
        )
    })?;
    let manifest: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid {}: {e}", path.display()))?;
    if manifest["document_type"] != "acquisition_result" || manifest["status"] != "complete" {
        return Err(format!(
            "{} is not a complete acquisition_result (document_type {}, status {})",
            path.display(),
            manifest["document_type"],
            manifest["status"]
        )
        .into());
    }
    let records = manifest["outputs"]
        .as_array()
        .ok_or_else(|| format!("{} has no outputs list", path.display()))?;
    let store = input_store(input)?;
    let mut observations = Vec::new();
    let mut refusals = Vec::new();
    for record in records {
        let asset = record["asset_id"].as_str().unwrap_or("?").to_owned();
        match observation(&store, record) {
            Ok(o) => observations.push(o),
            Err(e) => refusals.push(refusal(vec![&asset], e.to_string())),
        }
    }
    Ok((
        manifest,
        bytes.len() as u64,
        plan_observations(observations, refusals),
    ))
}

fn observation(store: &Arc<FilesystemStore>, record: &Value) -> Result<Observation> {
    let group = record["group"]
        .as_str()
        .ok_or("output record has no group")?
        .to_owned();
    if record.get("time_coordinate_role").is_some() {
        return Err(
            "annual-summary observations carry time bounds; this stack version does not stack them"
                .into(),
        );
    }
    let datetime = record["datetime"]
        .as_str()
        .ok_or("undated observation; a time axis needs a datetime")?
        .to_owned();
    let time_ms = chrono::DateTime::parse_from_rfc3339(&datetime)
        .map_err(|e| format!("datetime {datetime}: {e}"))?
        .timestamp_millis();
    let shape = &record["dimensions"]["shape"];
    let (height, width) = match (shape[0].as_u64(), shape[1].as_u64(), shape[2].as_u64()) {
        (Some(1), Some(h), Some(w))
            if record["dimensions"]["names"] == json!(["time", "y", "x"]) =>
        {
            (h, w)
        }
        _ => {
            return Err(format!(
                "{group}: expected one [time, y, x] raster observation, found dimensions {}",
                record["dimensions"]
            )
            .into())
        }
    };
    let grid = &record["native_grid"];
    let crs = grid["crs"]
        .as_str()
        .ok_or_else(|| format!("{group}: no native CRS"))?
        .to_owned();
    let t: Vec<f64> = serde_json::from_value(grid["transform"].clone())
        .map_err(|e| format!("{group}: native transform: {e}"))?;
    let transform: [f64; 6] = t
        .try_into()
        .map_err(|_| format!("{group}: native transform needs six terms"))?;
    let attrs = Group::open(store.clone(), &format!("/{group}"))?
        .attributes()
        .clone();
    let source = &attrs["source"];
    let band = source["requested_band"]
        .as_str()
        .ok_or_else(|| format!("{group}: source has no requested_band name"))?
        .to_owned();
    let values = Array::open(store.clone(), &format!("/{group}/values"))?;
    for name in ["valid", "aoi_mask"] {
        Array::open(store.clone(), &format!("/{group}/{name}"))
            .map_err(|e| format!("{group}/{name}: {e}"))?;
    }
    let v = values.attributes();
    let mut quality: Vec<String> = record["derived_masks"]
        .as_array()
        .map(|masks| {
            masks
                .iter()
                .filter_map(|m| m["dataset"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    quality.sort();
    Ok(Observation {
        group,
        asset_id: record["asset_id"].as_str().unwrap_or_default().to_owned(),
        item_id: source["item_id"].as_str().map(str::to_owned),
        href: source["href"].as_str().map(str::to_owned),
        object_version: source["object_version"].as_str().map(str::to_owned),
        collection: source["collection"].as_str().map(str::to_owned),
        band,
        datetime,
        time_ms,
        crs,
        transform,
        height,
        width,
        dtype: record["dtype"]
            .as_str()
            .ok_or("output record has no dtype")?
            .to_owned(),
        nodata: record["nodata"].as_f64(),
        scale: v.get("scale_factor").and_then(Value::as_f64),
        offset: v.get("add_offset").and_then(Value::as_f64),
        units: v.get("units").and_then(Value::as_str).map(str::to_owned),
        quality,
    })
}

/// Metadata-only plan: stack keys, refusals and calibration breaks. The
/// time-invariant AOI check reads masks and runs only in [`write`].
pub fn plan(input: &Path) -> Result<Value> {
    let (_, manifest_bytes, plan) = read_input(input)?;
    let mut summary = plan.summary();
    summary["input"] = json!({"path":input,"manifest_bytes":manifest_bytes});
    summary["aoi_check"] = json!("not run; write checks aoi_mask identity per stack");
    Ok(summary)
}

fn numeric_codecs() -> Value {
    json!([{"name":"bytes","configuration":{"endian":"little"}},{"name":"zstd","configuration":{"level":5,"checksum":false}}])
}

#[allow(clippy::too_many_arguments)]
fn create(
    store: &Arc<FilesystemStore>,
    path: &str,
    shape: &[u64],
    chunks: &[u64],
    data_type: &str,
    fill: Value,
    dimensions: &[&str],
    mut attrs: Value,
) -> Result<Array<FilesystemStore>> {
    attrs["_ARRAY_DIMENSIONS"] = json!(dimensions);
    let codecs = if data_type == "string" {
        // An explicit empty configuration: zarr-python rejects the bare-name codec form.
        json!([{"name":"vlen-utf8","configuration":{}},{"name":"zstd","configuration":{"level":5,"checksum":false}}])
    } else {
        numeric_codecs()
    };
    let metadata = json!({"zarr_format":3,"node_type":"array","shape":shape,"data_type":data_type,
        "chunk_grid":{"name":"regular","configuration":{"chunk_shape":chunks}},
        "chunk_key_encoding":{"name":"default","configuration":{"separator":"/"}},
        "fill_value":fill,"codecs":codecs,"dimension_names":dimensions,"attributes":attrs});
    let array = Array::new_with_metadata(store.clone(), path, serde_json::from_value(metadata)?)?;
    array
        .store_metadata_opt(&ArrayMetadataOptions::default().with_include_zarrs_metadata(false))?;
    Ok(array)
}

fn fill(dtype: &str, nodata: Option<f64>) -> Value {
    match (dtype, nodata) {
        ("float32" | "float64", Some(n)) if n.is_finite() => json!(n),
        ("float32" | "float64", _) => json!(0.0),
        (_, Some(n)) => json!(n as i64),
        (_, None) => json!(0),
    }
}

fn bytes_of(array: &Array<FilesystemStore>, subset: &ArraySubset) -> Result<Vec<u8>> {
    Ok(array
        .retrieve_array_subset::<ArrayBytes<'static>>(subset)?
        .into_fixed()?
        .to_vec())
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err("stack cancelled; nothing was published".into());
    }
    Ok(())
}

fn tiles(height: u64, width: u64, edge: u64) -> impl Iterator<Item = (u64, u64, u64, u64)> {
    (0..height.div_ceil(edge)).flat_map(move |r| {
        (0..width.div_ceil(edge)).map(move |c| {
            let (y, x) = (r * edge, c * edge);
            (y, x, edge.min(height - y), edge.min(width - x))
        })
    })
}

fn plane(y: u64, x: u64, h: u64, w: u64) -> Result<ArraySubset> {
    Ok(ArraySubset::new_with_start_shape(
        vec![0, y, x],
        vec![1, h, w],
    )?)
}

/// The AOI mask is a property of the request on one grid; differing masks mean
/// the observations are not one series.
fn aoi_identical(
    store: &Arc<FilesystemStore>,
    plan: &Plan,
    s: &Stack,
    edge: u64,
) -> Result<Option<String>> {
    let first = plan.first(s);
    let reference = Array::open(store.clone(), &format!("/{}/aoi_mask", first.group))?;
    let others = s
        .slots
        .iter()
        .flatten()
        .skip(1)
        .map(|&i| {
            Array::open(
                store.clone(),
                &format!("/{}/aoi_mask", plan.observations[i].group),
            )
            .map(|a| (i, a))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (y, x, h, w) in tiles(first.height, first.width, edge) {
        let subset = plane(y, x, h, w)?;
        let want = bytes_of(&reference, &subset)?;
        for (i, array) in &others {
            if bytes_of(array, &subset)? != want {
                return Ok(Some(format!(
                    "aoi_mask of {} differs from {} on the same grid; the AOI must be time-invariant within a stack",
                    plan.observations[*i].group, first.group
                )));
            }
        }
    }
    Ok(None)
}

/// Rewrite a group's zarr.json with inline consolidated metadata for its
/// children, so HTTP readers that cannot list can open the stack group.
fn consolidate(stage: &Path, group: &str) -> Result<()> {
    let dir = stage.join(group);
    let mut children = Map::new();
    let mut names: Vec<_> = fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("zarr.json").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let path = dir.join(&name).join("zarr.json");
        let child: Value = serde_json::from_slice(&fs::read(&path)?)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        children.insert(name, child);
    }
    let path = dir.join("zarr.json");
    let mut metadata: Value = serde_json::from_slice(&fs::read(&path)?)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    metadata["consolidated_metadata"] =
        json!({"kind":"inline","must_understand":false,"metadata":children});
    fs::write(&path, serde_json::to_vec_pretty(&metadata)?)?;
    Ok(())
}

fn copy_coordinate(
    input: &Arc<FilesystemStore>,
    output: &Arc<FilesystemStore>,
    from: &str,
    to: &str,
    dimension: &str,
) -> Result<()> {
    let source = Array::open(input.clone(), from)?;
    let shape = source.shape().to_vec();
    let mut attrs = Value::Object(source.attributes().clone());
    let data_type = if shape.is_empty() { "int32" } else { "float64" };
    let dimensions: Vec<&str> = if shape.is_empty() {
        vec![]
    } else {
        vec![dimension]
    };
    attrs.as_object_mut().unwrap().remove("_ARRAY_DIMENSIONS");
    let array = create(
        output,
        to,
        &shape,
        &shape,
        data_type,
        json!(0),
        &dimensions,
        attrs,
    )?;
    let bytes = bytes_of(&source, &source.subset_all())?;
    array.store_array_subset(&array.subset_all(), ArrayBytes::new_flen(bytes))?;
    Ok(())
}

fn write_stack(
    input: &Arc<FilesystemStore>,
    output: &Arc<FilesystemStore>,
    plan: &Plan,
    s: &Stack,
    base: &str,
    edge: u64,
    cancelled: &AtomicBool,
) -> Result<()> {
    let first = plan.first(s);
    let (n_time, n_band, height, width) = (
        s.slots.len() as u64,
        s.bands.len() as u64,
        first.height,
        first.width,
    );
    let observations: Vec<Value> = s
        .slots
        .iter()
        .enumerate()
        .flat_map(|(t, slot)| {
            slot.iter().map(move |&i| {
                let o = &plan.observations[i];
                json!({"t":t,"band":o.band,"asset_id":o.asset_id,"item_id":o.item_id,"href":o.href,
                "object_version":o.object_version,"datetime":o.datetime,"source_group":o.group})
            })
        })
        .collect();
    let mut group = Group::new_with_metadata(
        output.clone(),
        base,
        serde_json::from_value(json!({"zarr_format":3,"node_type":"group"}))?,
    )?;
    *group.attributes_mut() = serde_json::from_value(json!({
        "bands":s.bands,"collection":first.collection,"observations":observations,
        "layout":"one observation per (time, band) slot; exact native grid; no resampling, mosaic or composite"}))?;
    group.store_metadata()?;
    copy_coordinate(
        input,
        output,
        &format!("/{}/x", first.group),
        &format!("{base}/x"),
        "x",
    )?;
    copy_coordinate(
        input,
        output,
        &format!("/{}/y", first.group),
        &format!("{base}/y"),
        "y",
    )?;
    copy_coordinate(
        input,
        output,
        &format!("/{}/spatial_ref", first.group),
        &format!("{base}/spatial_ref"),
        "",
    )?;
    let time = create(
        output,
        &format!("{base}/time"),
        &[n_time],
        &[n_time],
        "int64",
        json!(0),
        &["time"],
        json!({"standard_name":"time","units":"milliseconds since 1970-01-01 00:00:00","calendar":"proleptic_gregorian"}),
    )?;
    let times: Vec<i64> = s
        .slots
        .iter()
        .map(|slot| plan.observations[slot[0]].time_ms)
        .collect();
    time.store_array_subset(&time.subset_all(), &times)?;
    let band = create(
        output,
        &format!("{base}/band"),
        &[n_band],
        &[n_band],
        "string",
        json!(""),
        &["band"],
        json!({}),
    )?;
    band.store_array_subset(&band.subset_all(), &s.bands)?;
    let ancillary = ["valid", "valid_all", "aoi_mask"]
        .iter()
        .map(|s| (*s).to_owned())
        .chain(first.quality.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    let mut value_attrs = json!({"grid_mapping":"spatial_ref","ancillary_variables":ancillary,
        "long_name":"native stored values","source_nodata":first.nodata});
    for (key, value) in [
        ("scale_factor", first.scale.map(Value::from)),
        ("add_offset", first.offset.map(Value::from)),
        ("units", first.units.clone().map(Value::from)),
    ] {
        if let Some(value) = value {
            value_attrs[key] = value;
        }
    }
    let cube = [n_time, n_band, height, width];
    let cube_chunks = [1, n_band, edge.min(height), edge.min(width)];
    let flag = |name: &str| json!({"grid_mapping":"spatial_ref","long_name":name,"flag_values":[0,1],"flag_meanings":"excluded included"});
    let values = create(
        output,
        &format!("{base}/values"),
        &cube,
        &cube_chunks,
        &first.dtype,
        fill(&first.dtype, first.nodata),
        &["time", "band", "y", "x"],
        value_attrs,
    )?;
    let valid = create(
        output,
        &format!("{base}/valid"),
        &cube,
        &cube_chunks,
        "uint8",
        json!(0),
        &["time", "band", "y", "x"],
        flag("per band, verbatim from each observation's valid"),
    )?;
    let valid_all = create(
        output,
        &format!("{base}/valid_all"),
        &[n_time, height, width],
        &[1, edge.min(height), edge.min(width)],
        "uint8",
        json!(0),
        &["time", "y", "x"],
        flag("valid in every band: AND of valid over band"),
    )?;
    let aoi = create(
        output,
        &format!("{base}/aoi_mask"),
        &[height, width],
        &[edge.min(height), edge.min(width)],
        "uint8",
        json!(0),
        &["y", "x"],
        flag("AOI pixel centre inclusion; identical for every observation of this stack"),
    )?;
    let quality = first.quality.iter().map(|name| {
        create(output, &format!("{base}/{name}"), &cube, &cube_chunks, "uint8", json!(0), &["time", "band", "y", "x"],
            json!({"grid_mapping":"spatial_ref","flag_values":[0,1],"flag_meanings":"rejected accepted",
                "long_name":format!("{name} per band, verbatim from each observation")}))
    }).collect::<Result<Vec<_>>>()?;
    let reference_aoi = Array::open(input.clone(), &format!("/{}/aoi_mask", first.group))?;
    for (y, x, h, w) in tiles(height, width, edge) {
        let subset = plane(y, x, h, w)?;
        aoi.store_array_subset(
            &ArraySubset::new_with_start_shape(vec![y, x], vec![h, w])?,
            ArrayBytes::new_flen(bytes_of(&reference_aoi, &subset)?),
        )?;
    }
    for (t, slot) in s.slots.iter().enumerate() {
        let open = |name: &str| {
            slot.iter()
                .map(|&i| {
                    Array::open(
                        input.clone(),
                        &format!("/{}/{name}", plan.observations[i].group),
                    )
                })
                .collect::<std::result::Result<Vec<_>, _>>()
        };
        let (source_values, source_valid) = (open("values")?, open("valid")?);
        let source_quality = first
            .quality
            .iter()
            .map(|name| open(name))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let t = t as u64;
        for (y, x, h, w) in tiles(height, width, edge) {
            check_cancelled(cancelled)?;
            let subset = plane(y, x, h, w)?;
            let cube_subset =
                ArraySubset::new_with_start_shape(vec![t, 0, y, x], vec![1, n_band, h, w])?;
            let mut buffer = Vec::new();
            for array in &source_values {
                buffer.extend(bytes_of(array, &subset)?);
            }
            values.store_array_subset(&cube_subset, ArrayBytes::new_flen(buffer))?;
            let mut masks = Vec::new();
            let mut all = vec![1u8; (h * w) as usize];
            for array in &source_valid {
                let mask = bytes_of(array, &subset)?;
                for (a, m) in all.iter_mut().zip(&mask) {
                    *a &= u8::from(*m != 0);
                }
                masks.extend(mask);
            }
            valid.store_array_subset(&cube_subset, ArrayBytes::new_flen(masks))?;
            valid_all.store_array_subset(
                &ArraySubset::new_with_start_shape(vec![t, y, x], vec![1, h, w])?,
                ArrayBytes::new_flen(all),
            )?;
            for (output, sources) in quality.iter().zip(&source_quality) {
                let mut buffer = Vec::new();
                for array in sources {
                    buffer.extend(bytes_of(array, &subset)?);
                }
                output.store_array_subset(&cube_subset, ArrayBytes::new_flen(buffer))?;
            }
        }
    }
    Ok(())
}

/// Stack a completed per-observation output into a new store. The input is
/// read only; the output is published by atomic no-replace rename.
pub fn write(
    input: &Path,
    output: &Path,
    chunk_edge: u64,
    cancelled: Arc<AtomicBool>,
) -> Result<Value> {
    if chunk_edge == 0 {
        return Err("stack chunk edge must be positive".into());
    }
    let (_, manifest_bytes, mut plan) = read_input(input)?;
    let source = input_store(input)?;
    let mut kept = Vec::new();
    for s in std::mem::take(&mut plan.stacks) {
        check_cancelled(&cancelled)?;
        match aoi_identical(&source, &plan, &s, chunk_edge)? {
            None => kept.push(s),
            Some(reason) => {
                let assets = s
                    .slots
                    .iter()
                    .flatten()
                    .map(|&i| plan.observations[i].asset_id.as_str())
                    .collect();
                plan.refusals.push(refusal(assets, reason));
            }
        }
    }
    plan.stacks = kept;
    if plan.stacks.is_empty() {
        return Err(format!(
            "no stackable observations in {}: {}",
            input.display(),
            json!(plan.refusals)
        )
        .into());
    }
    let transaction = Transaction::new(output)?;
    let target = Arc::new(FilesystemStore::new(transaction.stage())?);
    let mut summary = plan.summary();
    summary["input"] = json!({"path":input,"manifest_bytes":manifest_bytes});
    let mut root = Group::new_with_metadata(
        target.clone(),
        "/",
        serde_json::from_value(json!({"zarr_format":3,"node_type":"group"}))?,
    )?;
    *root.attributes_mut() = serde_json::from_value(json!({"title":"Same-grid time stacks",
        "status":"incomplete","stack_version":1,"summary":summary,
        "processing":"native stored values copied byte for byte; observations on one exact grid, dtype, nodata and calibration share a time axis; no resampling, mosaic or composite",
        "software":{"name":"tile-ripper","version":env!("CARGO_PKG_VERSION")}}))?;
    root.store_metadata()?;
    Group::new_with_metadata(
        target.clone(),
        "/stacks",
        serde_json::from_value(json!({"zarr_format":3,"node_type":"group"}))?,
    )?
    .store_metadata()?;
    for (k, s) in plan.stacks.iter().enumerate() {
        let base = format!("/stacks/{k}");
        write_stack(&source, &target, &plan, s, &base, chunk_edge, &cancelled)?;
        consolidate(transaction.stage(), &format!("stacks/{k}"))?;
    }
    let manifest = json!({"schema_version":1,"document_type":"stack_result","status":"complete",
        "format":"zarr_v3","chunk_edge":chunk_edge,"summary":summary,
        "completion":{"publication":"atomic no-replace sibling rename","input":"read only; never modified"}});
    target.set(
        &StoreKey::new("manifest.json")?,
        serde_json::to_vec_pretty(&manifest)?.into(),
    )?;
    drop(target);
    transaction.publish(&cancelled)?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::PathBuf, sync::atomic::AtomicU64};

    fn root() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tile-ripper-stack-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn obs(asset: &str, item: &str, band: &str, datetime: &str) -> Observation {
        Observation {
            group: format!("observations/{asset}"),
            asset_id: asset.into(),
            item_id: Some(item.into()),
            href: None,
            object_version: None,
            collection: Some("sentinel-2-c1-l2a".into()),
            band: band.into(),
            datetime: datetime.into(),
            time_ms: chrono::DateTime::parse_from_rfc3339(datetime)
                .unwrap()
                .timestamp_millis(),
            crs: "EPSG:32718".into(),
            transform: [500000., 10., 0., 9100000., 0., -10.],
            height: 4,
            width: 3,
            dtype: "uint16".into(),
            nodata: Some(0.),
            scale: Some(1e-4),
            offset: Some(-0.1),
            units: None,
            quality: vec![],
        }
    }

    fn series() -> Vec<Observation> {
        let mut out = Vec::new();
        for (d, day) in ["2024-01-03", "2024-01-08", "2024-01-13"]
            .iter()
            .enumerate()
        {
            for band in ["B04", "B08"] {
                out.push(obs(
                    &format!("{d}{band}"),
                    &format!("item{d}"),
                    band,
                    &format!("{day}T15:10:00Z"),
                ));
            }
        }
        out
    }

    #[test]
    fn one_grid_becomes_one_stack_in_time_order() {
        let mut input = series();
        input.reverse();
        let plan = plan_observations(input, vec![]);
        assert!(plan.refusals.is_empty());
        assert_eq!(plan.stacks.len(), 1);
        let s = &plan.stacks[0];
        assert_eq!(s.bands, ["B08", "B04"]);
        let times: Vec<_> = s
            .slots
            .iter()
            .map(|slot| &plan.observations[slot[0]].datetime)
            .collect();
        assert_eq!(
            times,
            [
                "2024-01-03T15:10:00Z",
                "2024-01-08T15:10:00Z",
                "2024-01-13T15:10:00Z"
            ]
        );
        for slot in &s.slots {
            assert_eq!(plan.observations[slot[0]].band, "B08");
            assert_eq!(plan.observations[slot[1]].band, "B04");
        }
    }

    #[test]
    fn equal_datetime_refuses_the_stack() {
        let mut input = series();
        // A second item at the same millisecond (sub-millisecond difference only).
        input.push(obs("dup", "other-item", "B04", "2024-01-08T15:10:00.0004Z"));
        let plan = plan_observations(input, vec![]);
        assert!(plan.stacks.is_empty());
        assert_eq!(plan.refusals.len(), 1);
        assert!(plan.refusals[0]["reason"]
            .as_str()
            .unwrap()
            .contains("equal datetime"));
    }

    #[test]
    fn distinct_items_are_never_merged_into_one_timestep() {
        // B04 from one item and B08 from another at the same instant would
        // otherwise fill one slot each and pass as a single observation.
        let mut input = series();
        for o in input.iter_mut().filter(|o| o.asset_id == "1B08") {
            o.item_id = Some("other-item".into());
        }
        let plan = plan_observations(input, vec![]);
        assert!(plan.stacks.is_empty());
        assert!(plan.refusals[0]["reason"]
            .as_str()
            .unwrap()
            .contains("equal datetime"));
    }

    #[test]
    fn same_item_bands_at_one_time_are_not_a_tie() {
        let plan = plan_observations(series(), vec![]);
        assert_eq!(plan.stacks[0].slots.len(), 3);
    }

    #[test]
    fn missing_band_refuses_the_stack() {
        let mut input = series();
        input.retain(|o| o.asset_id != "1B08");
        let plan = plan_observations(input, vec![]);
        assert!(plan.stacks.is_empty());
        let reason = plan.refusals[0]["reason"].as_str().unwrap();
        assert!(reason.contains("B08"), "{reason}");
    }

    #[test]
    fn offset_change_splits_and_reports_a_calibration_break() {
        let mut input = series();
        for o in input
            .iter_mut()
            .filter(|o| o.datetime.starts_with("2024-01-13"))
        {
            o.offset = Some(0.);
        }
        let plan = plan_observations(input, vec![]);
        assert!(plan.refusals.is_empty());
        assert_eq!(plan.stacks.len(), 2);
        assert_eq!(plan.stacks[0].slots.len(), 2);
        assert_eq!(plan.stacks[1].slots.len(), 1);
        let breaks = plan.calibration_breaks();
        assert_eq!(breaks.len(), 1);
        assert_eq!(breaks[0]["before"]["last"], "2024-01-08T15:10:00Z");
        assert_eq!(breaks[0]["after"]["first"], "2024-01-13T15:10:00Z");
        assert_eq!(breaks[0]["after"]["offset"], 0.0);
    }

    #[test]
    fn different_grids_split_without_a_calibration_break() {
        let mut input = series();
        for o in input
            .iter_mut()
            .filter(|o| o.datetime.starts_with("2024-01-13"))
        {
            o.transform[0] += 10.;
        }
        let plan = plan_observations(input, vec![]);
        assert_eq!(plan.stacks.len(), 2);
        assert!(plan.calibration_breaks().is_empty());
    }

    #[test]
    fn grids_differ_by_any_bit_of_the_transform() {
        let mut input = series();
        input[0].transform[1] = f64::from_bits(10f64.to_bits() + 1);
        input[1].transform[1] = input[0].transform[1];
        let plan = plan_observations(input, vec![]);
        assert_eq!(plan.stacks.len(), 2);
    }

    // On-disk fixtures in the per-observation layout the scientific writer publishes (Zarr v2).
    struct Fixture<'a> {
        band: &'a str,
        item: &'a str,
        datetime: &'a str,
        values: Vec<u16>,
        valid: Vec<u8>,
        aoi: Vec<u8>,
    }

    fn v2(
        store: &Arc<FilesystemStore>,
        path: &str,
        shape: &[u64],
        dtype: &str,
        attrs: Value,
    ) -> Array<FilesystemStore> {
        let metadata = json!({"zarr_format":2,"shape":shape,"chunks":shape,"dtype":dtype,"order":"C",
            "filters":null,"compressor":null,"fill_value":0});
        let mut array = Array::new_with_metadata(
            store.clone(),
            path,
            serde_json::from_value(metadata).unwrap(),
        )
        .unwrap();
        *array.attributes_mut() = serde_json::from_value(attrs).unwrap();
        array.store_metadata().unwrap();
        array
    }

    fn write_fixture(dir: &Path, fixtures: &[Fixture], status: &str) {
        let (h, w) = (4u64, 3u64);
        let store = Arc::new(FilesystemStore::new(dir).unwrap());
        let group = |path: &str, attrs: Value| {
            let mut g = Group::new_with_metadata(
                store.clone(),
                path,
                serde_json::from_value(json!({"zarr_format":2})).unwrap(),
            )
            .unwrap();
            *g.attributes_mut() = serde_json::from_value(attrs).unwrap();
            g.store_metadata().unwrap();
        };
        group("/", json!({}));
        group("/observations", json!({}));
        let mut records = Vec::new();
        for (i, f) in fixtures.iter().enumerate() {
            let base = format!("/observations/{i:06}");
            group(
                &base,
                json!({"source":{"requested_band":f.band,"item_id":f.item,"collection":"sentinel-2-c1-l2a","href":format!("https://example.test/{}/{}.tif",f.item,f.band),"object_version":format!("\"etag-{i}\"")}}),
            );
            let values = v2(
                &store,
                &format!("{base}/values"),
                &[1, h, w],
                "<u2",
                json!({"_ARRAY_DIMENSIONS":["time","y","x"],"scale_factor":1e-4,"add_offset":-0.1}),
            );
            values
                .store_array_subset(&values.subset_all(), &f.values)
                .unwrap();
            for (name, data) in [("valid", &f.valid), ("aoi_mask", &f.aoi)] {
                let a = v2(
                    &store,
                    &format!("{base}/{name}"),
                    &[1, h, w],
                    "|u1",
                    json!({"_ARRAY_DIMENSIONS":["time","y","x"]}),
                );
                a.store_array_subset(&a.subset_all(), data).unwrap();
            }
            for (axis, len, origin, step) in [("x", w, 500000., 10.), ("y", h, 9100000., -10.)] {
                let a = v2(
                    &store,
                    &format!("{base}/{axis}"),
                    &[len],
                    "<f8",
                    json!({"_ARRAY_DIMENSIONS":[axis],"units":"m"}),
                );
                let centres: Vec<f64> =
                    (0..len).map(|j| origin + (j as f64 + 0.5) * step).collect();
                a.store_array_subset(&a.subset_all(), &centres).unwrap();
            }
            let crs = v2(
                &store,
                &format!("{base}/spatial_ref"),
                &[],
                "<i4",
                json!({"crs_wkt":"EPSG:32718"}),
            );
            crs.store_array_subset(&crs.subset_all(), &[0i32]).unwrap();
            records.push(json!({"group":&base[1..],"asset_id":format!("{}-{}",f.item,f.band),"datetime":f.datetime,
                "dtype":"uint16","nodata":0.0,"native_grid":{"crs":"EPSG:32718","transform":[500000.0,10.0,0.0,9100000.0,0.0,-10.0]},
                "dimensions":{"names":["time","y","x"],"shape":[1,h,w]}}));
        }
        let manifest =
            json!({"document_type":"acquisition_result","status":status,"outputs":records});
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    fn fixtures() -> Vec<Fixture<'static>> {
        let mut out = Vec::new();
        for (d, (item, datetime)) in [("a", "2024-01-03T15:10:00Z"), ("b", "2024-01-08T15:10:00Z")]
            .into_iter()
            .enumerate()
        {
            for (b, band) in ["B04", "B08"].into_iter().enumerate() {
                let base = (100 * d + 10 * b) as u16;
                let mut valid = vec![1u8; 12];
                valid[b] = 0; // B04 invalid at pixel 0, B08 at pixel 1
                out.push(Fixture {
                    band,
                    item,
                    datetime,
                    values: (0..12).map(|p| base + p + 1).collect(),
                    valid,
                    aoi: vec![1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0],
                });
            }
        }
        out
    }

    fn read<T: zarrs::array::ElementOwned>(dir: &Path, path: &str) -> Vec<T> {
        let store = Arc::new(FilesystemStore::new(dir).unwrap());
        let a = Array::open(store, path).unwrap();
        a.retrieve_array_subset::<Vec<T>>(&a.subset_all()).unwrap()
    }

    #[test]
    fn written_stack_copies_values_and_masks_exactly() {
        let dir = root();
        let input = dir.join("in.zarr");
        fs::create_dir_all(&input).unwrap();
        let f = fixtures();
        write_fixture(&input, &f, "complete");
        let output = dir.join("out.zarr");
        // Chunk edge 2 forces several tiles, including partial edge tiles.
        let manifest = write(&input, &output, 2, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(manifest["status"], "complete");
        let values: Vec<u16> = read(&output, "/stacks/0/values");
        let expected: Vec<u16> = f.iter().flat_map(|f| f.values.clone()).collect();
        assert_eq!(
            values, expected,
            "time, band order equals the per-observation sources"
        );
        let valid: Vec<u8> = read(&output, "/stacks/0/valid");
        assert_eq!(
            valid,
            f.iter().flat_map(|f| f.valid.clone()).collect::<Vec<_>>()
        );
        let all: Vec<u8> = read(&output, "/stacks/0/valid_all");
        assert_eq!(&all[..3], &[0, 0, 1]);
        assert_eq!(&all[12..15], &[0, 0, 1]);
        let aoi: Vec<u8> = read(&output, "/stacks/0/aoi_mask");
        assert_eq!(aoi, f[0].aoi);
        let time: Vec<i64> = read(&output, "/stacks/0/time");
        assert_eq!(time, [1704294600000, 1704726600000]);
        let band: Vec<String> = read(&output, "/stacks/0/band");
        assert_eq!(band, ["B04", "B08"]);
        let x: Vec<f64> = read(&output, "/stacks/0/x");
        assert_eq!(x, [500005., 500015., 500025.]);
        let group: Value =
            serde_json::from_slice(&fs::read(output.join("stacks/0/zarr.json")).unwrap()).unwrap();
        let children = group["consolidated_metadata"]["metadata"]
            .as_object()
            .unwrap();
        for name in [
            "values",
            "valid",
            "valid_all",
            "aoi_mask",
            "time",
            "band",
            "x",
            "y",
            "spatial_ref",
        ] {
            assert!(
                children.contains_key(name),
                "consolidated metadata lacks {name}"
            );
        }
        let values_meta = &children["values"];
        assert_eq!(values_meta["attributes"]["scale_factor"], 1e-4);
        assert_eq!(
            values_meta["dimension_names"],
            json!(["time", "band", "y", "x"])
        );
        assert_eq!(
            group["attributes"]["observations"][3]["object_version"],
            "\"etag-3\""
        );
        assert!(
            fs::metadata(input.join("manifest.json")).is_ok(),
            "input is untouched"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn differing_aoi_refuses_at_write() {
        let dir = root();
        let input = dir.join("in.zarr");
        fs::create_dir_all(&input).unwrap();
        let mut f = fixtures();
        f[3].aoi[0] = 0;
        write_fixture(&input, &f, "complete");
        let output = dir.join("out.zarr");
        let error = write(&input, &output, 2, Arc::new(AtomicBool::new(false)))
            .unwrap_err()
            .to_string();
        assert!(error.contains("aoi_mask"), "{error}");
        assert!(
            !output.exists(),
            "nothing is published when every stack is refused"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn incomplete_input_is_rejected() {
        let dir = root();
        let input = dir.join("in.zarr");
        fs::create_dir_all(&input).unwrap();
        write_fixture(&input, &fixtures(), "incomplete");
        let error = plan(&input).unwrap_err().to_string();
        assert!(
            error.contains("not a complete acquisition_result"),
            "{error}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn undated_observation_is_refused_alone() {
        let dir = root();
        let input = dir.join("in.zarr");
        fs::create_dir_all(&input).unwrap();
        write_fixture(&input, &fixtures(), "complete");
        let path = input.join("manifest.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut extra = manifest["outputs"][0].clone();
        extra["datetime"] = Value::Null;
        extra["asset_id"] = json!("undated");
        manifest["outputs"].as_array_mut().unwrap().push(extra);
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let summary = plan(&input).unwrap();
        assert_eq!(summary["stacks"].as_array().unwrap().len(), 1);
        assert_eq!(summary["refusals"][0]["assets"], json!(["undated"]));
        fs::remove_dir_all(dir).unwrap();
    }
}
