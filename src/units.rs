//! Work units: self-contained, version-pinned slices of one prepared acquisition.
//!
//! A driver prepares a request once and splits it with [`Prepared::units`].
//! Each unit is plain JSON that any worker can run with
//! [`crate::acquisition::prepare_unit`], with no state shared between workers.
//! A unit is an ordinary bound [`Request`], not a saved plan: the worker plans
//! it again. What the unit adds is the driver's observations (object sizes and
//! TIFF header pages) so the worker issues only conditional tile reads, and any
//! provider grid convention the driver's product checks admitted.
use crate::{
    acquisition::Prepared, cog, fail, model::*, spatial::NativeSelection, ExecutionReport, Result,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const UNIT_VERSION: u32 = 1;
/// Default compressed payload per unit.
pub const DEFAULT_TARGET_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    pub unit_version: u32,
    /// Digest of the driver's bound request; shared by every unit of one job.
    pub job: String,
    /// Digest of this unit's body. Identical work always has the same id, so a
    /// retry can overwrite the output keys derived from it.
    pub id: String,
    pub request: Request,
    pub sources: Vec<UnitSource>,
    pub estimate: UnitEstimate,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitSource {
    pub asset_id: String,
    /// Native pixel window this unit reads. Split windows meet on source block
    /// rows, so no source tile belongs to two units of one job.
    pub window: Window,
    /// Object size observed by the driver. Required for remote assets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// TIFF header pages observed by the driver, bound to the asset's ETag.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pages: Vec<MetadataPage>,
    /// Provider grid convention the driver proved for this asset. Absent means
    /// the standard UTM hemisphere rules apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_convention: Option<GridConvention>,
}
/// Product-specific native grid conventions a unit can carry. The driver
/// admits one only after its product-identity checks pass; the worker checks
/// only that it fits the file's declared CRS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GridConvention {
    /// A southern MGRS tile stored in its northern UTM zone (EPSG:326xx) with
    /// negative northings.
    ExtendedNorthernUtm { zone: u32 },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetadataPage {
    pub offset: u64,
    /// Standard base64 of one 4 KiB page (the object's final page may be shorter).
    pub data: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitEstimate {
    /// Compressed bytes of the selected source tiles; headers excluded.
    pub payload_bytes: u64,
    pub tiles: usize,
}

struct Piece<'a> {
    asset: &'a Asset,
    window: Window,
    payload: u64,
    tiles: usize,
}

fn digest(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
fn host(asset: &Asset) -> Result<String> {
    if cog::remote(&asset.locator) {
        Ok(reqwest::Url::parse(&asset.locator)?
            .origin()
            .ascii_serialization())
    } else {
        Ok("local".into())
    }
}
fn payload(layout: &Layout, window: &Window) -> (u64, usize) {
    let tiles = cog::tiles(layout, window);
    (
        tiles.iter().map(|tile| tile.bytes.unwrap_or(0)).sum(),
        tiles.len(),
    )
}
/// Split a window into horizontal strips of whole source block rows, each at
/// most `target` compressed bytes where one block row allows it.
fn strips(layout: &Layout, window: &Window, target: u64) -> Vec<Window> {
    let strip = |y: usize, end: usize| Window {
        x: window.x,
        y,
        width: window.width,
        height: end - y,
    };
    let end = window.y + window.height;
    let mut out = Vec::new();
    let (mut start, mut row, mut held) = (window.y, window.y, 0u64);
    while row < end {
        let next = ((row / layout.block[1] + 1) * layout.block[1]).min(end);
        let bytes = payload(layout, &strip(row, next)).0;
        if held > 0 && held.saturating_add(bytes) > target {
            out.push(strip(start, row));
            start = row;
            held = 0;
        }
        held = held.saturating_add(bytes);
        row = next;
    }
    out.push(strip(start, end));
    out
}

impl Prepared {
    /// Split this prepared acquisition into independent work units of about
    /// `target_bytes` compressed payload each. Units never mix hosts.
    ///
    /// Supported today: native-backend COG sources reached anonymously or on
    /// local disk. The whole job is planned in memory first.
    pub fn units(&self, target_bytes: u64) -> Result<Vec<Unit>> {
        if target_bytes == 0 {
            return fail("work unit target size must be positive");
        }
        let (request, plan, sources) = self.bound()?;
        let Source::Assets { assets } = &request.source else {
            return fail("work units require bound assets");
        };
        let mut base = request.clone();
        base.sink = Sink::Callback;
        let job = digest(&serde_json::to_vec(&base)?);
        let mut pieces = Vec::new();
        for asset in assets {
            let mut selected = plan.selected.iter().filter(|s| s.asset_id == asset.id);
            let Some(first) = selected.next() else {
                continue;
            };
            if asset.format != Format::Cog {
                return fail("work units currently cover COG sources only");
            }
            if cog::remote(&asset.locator) {
                let url = reqwest::Url::parse(&asset.locator)?;
                if url.query().is_some() || !url.username().is_empty() || url.password().is_some() {
                    return Err(format!(
                        "asset {} has a signed or credentialed locator; work units do not yet support signed or authenticated sources, fetch this request in one process",
                        asset.id
                    )
                    .into());
                }
            }
            if selected.any(|other| other.window != first.window) {
                return fail("work units require one native window per asset");
            }
            let layout = first
                .layout
                .as_ref()
                .ok_or("work unit source lacks an inspected layout")?;
            for window in strips(layout, &first.window, target_bytes) {
                let (payload, tiles) = payload(layout, &window);
                pieces.push(Piece {
                    asset,
                    window,
                    payload,
                    tiles,
                });
            }
        }
        let mut units = Vec::new();
        let mut current: Vec<Piece> = Vec::new();
        let mut held = 0u64;
        for piece in pieces {
            let fits = match current.first() {
                None => true,
                Some(first) => {
                    host(first.asset)? == host(piece.asset)?
                        && held.saturating_add(piece.payload) <= target_bytes
                        && current.iter().all(|p| p.asset.id != piece.asset.id)
                }
            };
            if !fits {
                units.push(build(&base, &job, sources, &current)?);
                current.clear();
                held = 0;
            }
            held = held.saturating_add(piece.payload);
            current.push(piece);
        }
        if !current.is_empty() {
            units.push(build(&base, &job, sources, &current)?);
        }
        Ok(units)
    }
}

fn build(
    base: &Request,
    job: &str,
    sources: &crate::storage::Sources,
    pieces: &[Piece],
) -> Result<Unit> {
    let mut request = base.clone();
    request.source = Source::Assets {
        assets: pieces.iter().map(|piece| piece.asset.clone()).collect(),
    };
    let mut unit_sources = Vec::new();
    for piece in pieces {
        let exported = sources.native.export(piece.asset);
        let bytes = if cog::remote(&piece.asset.locator) {
            Some(
                sources
                    .cog_identity_bytes(&piece.asset.id)
                    .or(exported.as_ref().map(|(size, _)| *size))
                    .ok_or("work unit remote asset has no observed object size")?,
            )
        } else {
            None
        };
        // Local files are re-read where the worker runs; only remote headers travel.
        let pages = match (bytes, exported) {
            (Some(_), Some((_, pages))) => pages
                .into_iter()
                .map(|(offset, page)| MetadataPage {
                    offset,
                    data: base64::engine::general_purpose::STANDARD.encode(page),
                })
                .collect(),
            _ => Vec::new(),
        };
        let grid_convention = match sources.native.selection(&piece.asset.id) {
            Some(NativeSelection::Standard) => None,
            Some(NativeSelection::ProviderExtendedNorthernUtm { zone }) => {
                Some(GridConvention::ExtendedNorthernUtm { zone })
            }
            None => {
                return Err(format!(
                    "asset {} has no recorded native grid selection; work units require the native COG planner",
                    piece.asset.id
                )
                .into())
            }
        };
        unit_sources.push(UnitSource {
            asset_id: piece.asset.id.clone(),
            window: piece.window.clone(),
            bytes,
            pages,
            grid_convention,
        });
    }
    let mut unit = Unit {
        unit_version: UNIT_VERSION,
        job: job.into(),
        id: String::new(),
        request,
        sources: unit_sources,
        estimate: UnitEstimate {
            payload_bytes: pieces.iter().map(|piece| piece.payload).sum(),
            tiles: pieces.iter().map(|piece| piece.tiles).sum(),
        },
    };
    unit.id = unit.body_digest()?;
    Ok(unit)
}

impl Unit {
    fn body_digest(&self) -> Result<String> {
        let mut body = self.clone();
        body.id.clear();
        Ok(digest(&serde_json::to_vec(&body)?))
    }
    /// Structural checks that need no network. `prepare_unit` runs them first.
    pub fn validate(&self) -> Result<()> {
        if self.unit_version != UNIT_VERSION {
            return Err(format!(
                "work unit version {} is not supported by this build (expects {UNIT_VERSION}); plan the unit again",
                self.unit_version
            )
            .into());
        }
        if !matches!(self.request.sink, Sink::Callback) {
            return fail("work units yield chunks to the caller; their sink must be callback");
        }
        let Source::Assets { assets } = &self.request.source else {
            return fail("work units require bound assets");
        };
        if assets.is_empty() || assets.len() != self.sources.len() {
            return fail("work unit needs exactly one source record per asset");
        }
        for asset in assets {
            if asset.format != Format::Cog {
                return fail("work units currently cover COG sources only");
            }
            let mut records = self.sources.iter().filter(|s| s.asset_id == asset.id);
            let (Some(source), None) = (records.next(), records.next()) else {
                return fail("work unit needs exactly one source record per asset");
            };
            if source.window.width == 0 || source.window.height == 0 {
                return fail("work unit window is empty");
            }
            if let Some(GridConvention::ExtendedNorthernUtm { zone }) = source.grid_convention {
                if !(1..=60).contains(&zone) {
                    return Err(format!(
                        "work unit grid convention for asset {} has UTM zone {zone}; zones run 1 to 60, plan the unit again",
                        asset.id
                    )
                    .into());
                }
            }
            if cog::remote(&asset.locator) {
                // Signatures and credentials belong to the worker's environment.
                let url = reqwest::Url::parse(&asset.locator)
                    .map_err(|_| "work unit locator is not a valid URL")?;
                if url.query().is_some() || !url.username().is_empty() || url.password().is_some() {
                    return fail("work unit locators must be canonical URLs without query strings or credentials");
                }
                if asset.etag.is_none() || source.bytes.is_none() {
                    return fail("work unit remote asset lacks a pinned ETag or object size");
                }
            } else if source.bytes.is_some() || !source.pages.is_empty() {
                return fail("work unit local asset must not carry remote metadata");
            }
        }
        if self.id != self.body_digest()? {
            return fail(
                "work unit id does not match its contents; the unit was edited or truncated",
            );
        }
        Ok(())
    }
    pub(crate) fn sizes(&self) -> BTreeMap<String, u64> {
        self.sources
            .iter()
            .filter_map(|source| Some((source.asset_id.clone(), source.bytes?)))
            .collect()
    }
    pub(crate) fn clips(&self) -> BTreeMap<String, Window> {
        self.sources
            .iter()
            .map(|source| (source.asset_id.clone(), source.window.clone()))
            .collect()
    }
    /// Native selection each asset must use, for assets carrying a convention.
    pub(crate) fn selections(&self) -> BTreeMap<String, NativeSelection> {
        self.sources
            .iter()
            .filter_map(|source| {
                let selection = match source.grid_convention? {
                    GridConvention::ExtendedNorthernUtm { zone } => {
                        NativeSelection::ProviderExtendedNorthernUtm { zone }
                    }
                };
                Some((source.asset_id.clone(), selection))
            })
            .collect()
    }
    pub(crate) fn window(&self, asset_id: &str) -> Option<&Window> {
        self.sources
            .iter()
            .find(|source| source.asset_id == asset_id)
            .map(|source| &source.window)
    }
    /// Decoded header pages for each asset that carries any.
    pub(crate) fn metadata_pages<'a>(
        &self,
        assets: &'a [Asset],
    ) -> Result<Vec<(&'a Asset, u64, crate::native_cog::MetadataPages)>> {
        let mut out = Vec::new();
        for source in self.sources.iter().filter(|s| !s.pages.is_empty()) {
            let asset = assets
                .iter()
                .find(|asset| asset.id == source.asset_id)
                .ok_or("work unit source has no asset")?;
            let size = source.bytes.ok_or("work unit metadata lacks object size")?;
            let mut pages = Vec::with_capacity(source.pages.len());
            for page in &source.pages {
                let data = base64::engine::general_purpose::STANDARD
                    .decode(&page.data)
                    .map_err(|e| {
                        format!(
                            "work unit metadata page {} for asset {} is not valid base64 ({e})",
                            page.offset, asset.id
                        )
                    })?;
                pages.push((page.offset, data));
            }
            out.push((asset, size, pages));
        }
        Ok(out)
    }
    /// Completion record for a unit whose execution returned success.
    pub fn receipt(&self, report: &ExecutionReport) -> serde_json::Value {
        let Source::Assets { assets } = &self.request.source else {
            unreachable!("receipts follow a validated, executed unit")
        };
        serde_json::json!({
            "unit": self.id,
            "job": self.job,
            "status": "complete",
            "chunks": report.chunks,
            "decoded_bytes": report.decoded_bytes,
            "source_data_requests": report.source_data_requests,
            "source_data_bytes": report.source_data_bytes,
            "etags": assets.iter().map(|a| (a.id.clone(), a.etag.clone())).collect::<BTreeMap<_, _>>(),
        })
    }
}

/// Grid conventions come from product-private admission, which no public API
/// can reach, so these tests live in the crate. The driver here is given the
/// convention through the same per-asset policy the worker uses.
#[cfg(all(test, not(feature = "gdal")))]
mod tests {
    use super::*;
    use crate::{acquisition, cog::LayoutCache, planner::NativeSelectionPolicy};
    use std::path::Path;

    const EXTENDED: &str = "extended_north";
    const SOUTH: &str = "conventional_south";

    fn asset(id: &str) -> Asset {
        Asset {
            id: id.into(),
            locator: Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/data/dist_ann_southern")
                .join(format!("{id}.tif"))
                .to_string_lossy()
                .into(),
            format: Format::Cog,
            datetime: None,
            etag: None,
        }
    }
    /// A southern-hemisphere AOI over two copies of one tile: one stored in
    /// northern zone 20 with negative northings, one in southern zone 20.
    fn request() -> Request {
        let reference: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/data/dist_ann_southern/reference.json"
        ))
        .unwrap();
        // Stretched south and east of the reference box so the selection
        // crosses a source block row and the split yields several strips.
        let [xmin, ymin, xmax, ymax]: [f64; 4] =
            serde_json::from_value(reference["geographic_bbox"].clone()).unwrap();
        Request {
            source: Source::Assets {
                assets: vec![asset(EXTENDED), asset(SOUTH)],
            },
            spatial: Spatial::Bounds {
                crs: "EPSG:4326".into(),
                bbox: [xmin, ymin - 0.004, xmax + 0.004, ymax],
            },
            time: None,
            variables: vec![Variable::Band { index: 1 }],
            quality: vec![],
            grid: Grid::Native,
            operations: vec![],
            sink: Sink::Callback,
            budget: Budget {
                buffer_bytes: 16 * 1024 * 1024,
                max_nodes: 4096,
                chunk_edge: 16,
            },
        }
    }
    fn driver() -> Prepared {
        let policy = NativeSelectionPolicy::for_unit(
            BTreeMap::new(),
            BTreeMap::from([(
                EXTENDED.to_string(),
                NativeSelection::ProviderExtendedNorthernUtm { zone: 20 },
            )]),
        );
        acquisition::prepare_with_native_selection(&request(), &mut LayoutCache::default(), &policy)
            .unwrap()
    }
    /// Delivered pixels keyed by asset and absolute source pixel.
    fn collect(
        prepared: &Prepared,
        pixels: &mut BTreeMap<(String, usize, usize), u8>,
    ) -> Result<()> {
        prepared.execute(|chunk| {
            let values = chunk.pixels.as_u8().ok_or("expected Byte")?;
            for row in 0..chunk.window.height {
                for column in 0..chunk.window.width {
                    let key = (
                        chunk.asset_id.clone(),
                        chunk.window.x + column,
                        chunk.window.y + row,
                    );
                    let value = values[row * chunk.window.width + column];
                    assert!(pixels.insert(key, value).is_none(), "pixel delivered twice");
                }
            }
            Ok(())
        })?;
        Ok(())
    }
    fn through_json(unit: &Unit) -> Unit {
        serde_json::from_str(&serde_json::to_string(unit).unwrap()).unwrap()
    }
    fn reseal(unit: &mut Unit) {
        unit.id = unit.body_digest().unwrap();
    }

    #[test]
    fn units_carry_the_extended_northern_convention_and_deliver_the_unsplit_pixels() {
        let prepared = driver();
        let mut whole = BTreeMap::new();
        collect(&prepared, &mut whole).unwrap();
        for id in [EXTENDED, SOUTH] {
            assert!(
                whole.keys().any(|(asset, ..)| asset == id),
                "{id} selected nothing"
            );
        }

        let units = prepared.units(1).unwrap();
        // One byte per unit splits each asset at its 16-pixel block row.
        let split: Vec<_> = units
            .iter()
            .map(|u| (u.sources[0].asset_id.as_str(), u.sources[0].window.y))
            .collect();
        assert_eq!(
            split,
            [(EXTENDED, 4), (EXTENDED, 16), (SOUTH, 4), (SOUTH, 16)]
        );
        for unit in &units {
            let source = &unit.sources[0];
            let expected = (source.asset_id == EXTENDED)
                .then_some(GridConvention::ExtendedNorthernUtm { zone: 20 });
            assert_eq!(source.grid_convention, expected, "{}", source.asset_id);
        }
        let standard = units
            .iter()
            .find(|u| u.sources[0].asset_id == SOUTH)
            .unwrap();
        let text = serde_json::to_string(standard).unwrap();
        assert!(!text.contains("grid_convention"), "{text}");

        let mut pieces = BTreeMap::new();
        for unit in &units {
            let unit = through_json(unit);
            collect(&acquisition::prepare_unit(&unit).unwrap(), &mut pieces).unwrap();
        }
        assert_eq!(whole, pieces);
    }

    #[test]
    fn a_convention_that_does_not_fit_the_file_is_refused() {
        let units = driver().units(1).unwrap();
        let unit_for = |id: &str| {
            units
                .iter()
                .find(|unit| unit.sources[0].asset_id == id)
                .unwrap()
                .clone()
        };
        let mut wrong_zone = unit_for(EXTENDED);
        wrong_zone.sources[0].grid_convention =
            Some(GridConvention::ExtendedNorthernUtm { zone: 21 });
        reseal(&mut wrong_zone);
        let error = acquisition::prepare_unit(&wrong_zone)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("zone 21 does not fit"), "{error}");

        let mut southern_file = unit_for(SOUTH);
        southern_file.sources[0].grid_convention =
            Some(GridConvention::ExtendedNorthernUtm { zone: 20 });
        reseal(&mut southern_file);
        let error = acquisition::prepare_unit(&southern_file)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("EPSG:32720"), "{error}");
        assert!(error.contains("plan the unit again"), "{error}");

        for zone in [0, 61] {
            let mut out_of_range = unit_for(EXTENDED);
            out_of_range.sources[0].grid_convention =
                Some(GridConvention::ExtendedNorthernUtm { zone });
            reseal(&mut out_of_range);
            let error = out_of_range.validate().err().unwrap().to_string();
            assert!(error.contains("zones run 1 to 60"), "{error}");
        }
    }
}
