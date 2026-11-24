//! Work units: self-contained, version-pinned slices of one prepared acquisition.
//!
//! A driver prepares a request once and splits it with [`Prepared::units`].
//! Each unit is plain JSON that any worker can run with
//! [`crate::acquisition::prepare_unit`], with no state shared between workers.
//! A unit is an ordinary bound [`Request`], not a saved plan: the worker plans
//! it again. What the unit adds is the driver's observations (object sizes and
//! TIFF header pages) so the worker issues only conditional tile reads.
use crate::{acquisition::Prepared, cog, fail, model::*, ExecutionReport, Result};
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
        unit_sources.push(UnitSource {
            asset_id: piece.asset.id.clone(),
            window: piece.window.clone(),
            bytes,
            pages,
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
