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
    acquisition::Prepared, cog, fail, model::*, products::routing, spatial::NativeSelection,
    ExecutionReport, Result,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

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
    /// Access the worker must arrange for this asset's canonical locator.
    #[serde(default, skip_serializing_if = "Access::is_anonymous")]
    pub access: Access,
}
/// How a worker reaches a remote asset. Units carry no credentials: a source
/// that needs authorization names it here and the worker obtains it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Plain requests, or a local file.
    #[default]
    Anonymous,
    /// The worker signs the canonical Planetary Computer blob URL with the
    /// public signing service before reading it.
    PlanetaryComputer,
}
impl Access {
    fn is_anonymous(&self) -> bool {
        *self == Access::Anonymous
    }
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
    access: Access,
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
/// The canonical locator a unit carries for one bound asset, and the access a
/// worker needs to read it. A Planetary Computer SAS URL is reduced to its
/// canonical blob URL; any other query string or credential is refused.
fn canonical(asset: &Asset) -> Result<(String, Access)> {
    if !cog::remote(&asset.locator) {
        return Ok((asset.locator.clone(), Access::Anonymous));
    }
    let refused = || -> Result<(String, Access)> {
        Err(format!(
            "asset {} has a signed or credentialed locator; work units do not yet support signed or authenticated sources other than Planetary Computer signing, fetch this request in one process",
            asset.id
        )
        .into())
    };
    let mut url = reqwest::Url::parse(&asset.locator)
        .map_err(|_| format!("asset {} locator is not a valid URL", asset.id))?;
    if !url.username().is_empty() || url.password().is_some() {
        return refused();
    }
    if url.query().is_none() {
        return Ok((asset.locator.clone(), Access::Anonymous));
    }
    url.set_query(None);
    let stripped = url.to_string();
    if routing::validate_planetary_object(&stripped).is_ok()
        && routing::validate_signature(&stripped, &asset.locator).is_ok()
    {
        Ok((stripped, Access::PlanetaryComputer))
    } else {
        refused()
    }
}
/// The request every unit of a job is cut from: callback sink and canonical
/// locators, with the access each asset needs. The job digest and unit ids are
/// computed from it, so they do not change when the same sources are signed
/// again and contain nothing derived from a signature.
fn unit_base(request: &Request) -> Result<(Request, BTreeMap<String, Access>)> {
    let mut base = request.clone();
    base.sink = Sink::Callback;
    let Source::Assets { assets } = &mut base.source else {
        return fail("work units require bound assets");
    };
    let mut access = BTreeMap::new();
    for asset in assets.iter_mut() {
        let (locator, needs) = canonical(asset)?;
        asset.locator = locator;
        access.insert(asset.id.clone(), needs);
    }
    Ok((base, access))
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

/// A Planetary Computer container grant a driver hands to its workers. The
/// query is a bearer credential: it is never printed.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub host: String,
    pub container: String,
    pub query: String,
}
impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grant")
            .field("host", &self.host)
            .field("container", &self.container)
            .field("query", &"<redacted>")
            .finish()
    }
}
#[derive(Serialize)]
struct GrantsRef<'a> {
    grants: &'a [Grant],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantsFile {
    grants: Vec<Grant>,
}

fn is_container_grant(query: &str) -> bool {
    let mut url = reqwest::Url::parse("https://grants.invalid/").expect("constant URL");
    url.set_query(Some(query));
    let is_container = url
        .query_pairs()
        .any(|(key, value)| key == "sr" && value == "c");
    is_container
}

/// Write container grants to a new file readable only by its owner. An
/// existing path is refused.
#[cfg(unix)]
pub fn write_grants(path: &Path, grants: &[Grant]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| {
            format!(
                "{}: cannot create grants file ({e}); the path must not exist",
                path.display()
            )
        })?;
    let written = serde_json::to_vec(&GrantsRef { grants })
        .map_err(|e| e.to_string())
        .and_then(|bytes| file.write_all(&bytes).map_err(|e| e.to_string()));
    if let Err(e) = written {
        let _ = std::fs::remove_file(path);
        return Err(format!("{}: cannot write grants file ({e})", path.display()).into());
    }
    Ok(())
}
#[cfg(not(unix))]
pub fn write_grants(path: &Path, _grants: &[Grant]) -> Result<()> {
    fail(&format!(
        "{}: grants files need Unix file permissions",
        path.display()
    ))
}

/// Read container grants from a file that group and others cannot access.
#[cfg(unix)]
pub fn read_grants(path: &Path) -> Result<Vec<Grant>> {
    use std::os::unix::fs::PermissionsExt;
    let name = path.display();
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("{name}: cannot read grants file ({e})"))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "{name}: grants file mode {:03o} lets group or others access it; run chmod 600 on it",
            mode & 0o777
        )
        .into());
    }
    let bytes =
        std::fs::read(path).map_err(|e| format!("{name}: cannot read grants file ({e})"))?;
    // serde_json can quote a rejected value, so report only where it failed.
    let file: GrantsFile = serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "{name}: invalid grants file ({:?} at line {} column {})",
            e.classify(),
            e.line(),
            e.column()
        )
    })?;
    for (index, grant) in file.grants.iter().enumerate() {
        if !is_container_grant(&grant.query) {
            return Err(
                format!("{name}: grants[{index}].query is not a container grant (sr=c)").into(),
            );
        }
    }
    Ok(file.grants)
}
#[cfg(not(unix))]
pub fn read_grants(path: &Path) -> Result<Vec<Grant>> {
    fail(&format!(
        "{}: grants files need Unix file permissions",
        path.display()
    ))
}

impl Prepared {
    /// The Planetary Computer container grants (`sr=c`) this driver holds in
    /// its bound assets, one per `(host, container)`. Blob grants are skipped.
    pub fn unit_grants(&self) -> Result<Vec<Grant>> {
        let (request, _, _) = self.bound()?;
        let Source::Assets { assets } = &request.source else {
            return fail("work units require bound assets");
        };
        let mut found = BTreeMap::new();
        for asset in assets {
            if !cog::remote(&asset.locator) {
                continue;
            }
            let url = reqwest::Url::parse(&asset.locator)
                .map_err(|_| format!("asset {} locator is not a valid URL", asset.id))?;
            let Some(query) = url.query() else {
                continue;
            };
            if !matches!(canonical(asset), Ok((_, Access::PlanetaryComputer)))
                || !is_container_grant(query)
            {
                continue;
            }
            let (Some(host), Some(container)) = (
                url.host_str(),
                url.path_segments()
                    .and_then(|mut p| p.next())
                    .filter(|s| !s.is_empty()),
            ) else {
                continue;
            };
            found
                .entry((host.to_owned(), container.to_owned()))
                .or_insert_with(|| query.to_owned());
        }
        Ok(found
            .into_iter()
            .map(|((host, container), query)| Grant {
                host,
                container,
                query,
            })
            .collect())
    }

    /// Split this prepared acquisition into independent work units of about
    /// `target_bytes` compressed payload each. Units never mix hosts.
    ///
    /// Supported today: native-backend COG sources reached anonymously, on
    /// local disk, or through Planetary Computer signing. Units carry the
    /// canonical URL and each worker signs it again. The whole job is planned
    /// in memory first.
    pub fn units(&self, target_bytes: u64) -> Result<Vec<Unit>> {
        if target_bytes == 0 {
            return fail("work unit target size must be positive");
        }
        let (request, plan, sources) = self.bound()?;
        if sources.native.authenticated() {
            return fail("work units do not yet support authenticated (Earthdata) sources; fetch this request in one process");
        }
        let (base, access) = unit_base(request)?;
        let job = digest(&serde_json::to_vec(&base)?);
        let Source::Assets { assets } = &base.source else {
            unreachable!("unit_base requires bound assets")
        };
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
                    access: access[&asset.id],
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
            access: piece.access,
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
            if source.access == Access::PlanetaryComputer
                && (!cog::remote(&asset.locator)
                    || routing::validate_planetary_object(&asset.locator).is_err())
            {
                return Err(format!(
                    "work unit asset {} asks for Planetary Computer access but its locator is not an admitted Planetary Computer object; plan the unit again",
                    asset.id
                )
                .into());
            }
        }
        if self.id != self.body_digest()? {
            return fail(
                "work unit id does not match its contents; the unit was edited or truncated",
            );
        }
        Ok(())
    }
    /// The unit's request with each Planetary Computer source signed for
    /// this worker. `fetch` asks the signing service for one canonical URL;
    /// its answer must keep the exact admitted object or the unit fails.
    /// Grants are kept in `signatures`, which a worker carries across units.
    fn signed_request(
        &self,
        signatures: &mut routing::PlanetarySignatures,
        mut fetch: impl FnMut(&str) -> Result<String>,
    ) -> Result<Request> {
        let mut request = self.request.clone();
        let Source::Assets { assets } = &mut request.source else {
            return fail("work units require bound assets");
        };
        for asset in assets.iter_mut() {
            let access = self
                .sources
                .iter()
                .find(|source| source.asset_id == asset.id)
                .map(|source| source.access);
            if access != Some(Access::PlanetaryComputer) {
                continue;
            }
            let canonical = asset.locator.clone();
            asset.locator = signatures
                .sign_unit_object(&canonical, || fetch(&canonical))
                .map_err(|e| {
                    format!(
                        "work unit asset {} could not be signed on Planetary Computer: {e}; run the unit again later or plan it again",
                        asset.id
                    )
                })?;
        }
        Ok(request)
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
            "samples": report.samples,
            "etags": assets.iter().map(|a| (a.id.clone(), a.etag.clone())).collect::<BTreeMap<_, _>>(),
        })
    }
}

/// Asks the signing service for one canonical object URL.
type Signer = Box<dyn FnMut(&str) -> Result<String> + Send>;

/// Prepares many work units in one process. It keeps Planetary Computer
/// container grants between units and signs a container again only when its
/// grant would fail validation within
/// `routing::UNIT_GRANT_MARGIN_SECONDS` (five minutes) of now. Remote reads
/// of every unit share the process's anonymous COG connection pool. Units
/// themselves never carry a signature.
pub struct Worker {
    signer: Signer,
    signatures: routing::PlanetarySignatures,
}
impl Default for Worker {
    fn default() -> Self {
        Self::new()
    }
}
impl Worker {
    /// A worker that signs through the public Planetary Computer signing
    /// service. Its HTTP client is built on the first signing request.
    pub fn new() -> Self {
        let mut client = None;
        Self::with_signer(move |href| {
            if client.is_none() {
                client = Some(crate::products::client()?);
            }
            let Some(client) = &client else {
                unreachable!("client was just built")
            };
            crate::products::planetary_signature(client, href)
        })
    }
    pub(crate) fn with_signer(signer: impl FnMut(&str) -> Result<String> + Send + 'static) -> Self {
        Self {
            signer: Box::new(signer),
            signatures: routing::PlanetarySignatures::default(),
        }
    }
    /// Cache the driver's container grants. Each is revalidated on use and
    /// replaced by this worker's own signing when it fails or nears expiry.
    pub fn seed(&mut self, grants: &[Grant]) {
        for grant in grants {
            self.signatures
                .seed_container(&grant.host, &grant.container, &grant.query);
        }
    }
    /// The unit's request with its Planetary Computer sources signed.
    fn sign(&mut self, unit: &Unit) -> Result<Request> {
        let signer = &mut self.signer;
        unit.signed_request(&mut self.signatures, |href| signer(href))
    }
    /// Prepare one work unit. The unit's identities and metadata pages replace
    /// the HEAD and header reads of ordinary preparation; every range request
    /// still carries `If-Match`, so a changed source fails the unit. Errors
    /// are scrubbed of URLs and query values.
    pub fn prepare(&mut self, unit: &Unit) -> Result<Prepared> {
        let _quiet = crate::diagnostics::QuietNative::enter();
        unit.validate()?;
        if cog::backend_from_environment()? != cog::Backend::Native {
            return fail("work units require the native COG backend; set TILE_RIPPER_COG_BACKEND=native or build without the gdal feature");
        }
        let signed = if unit
            .sources
            .iter()
            .any(|source| source.access == Access::PlanetaryComputer)
        {
            self.sign(unit)
                .map_err(|e| crate::acquisition::safe_error(&unit.request, "sign unit", e))?
        } else {
            unit.request.clone()
        };
        crate::acquisition::prepare_signed_unit(unit, &signed)
    }
}

/// The record a unit runner prints for a unit that failed: the unit's id and
/// job when known, and the error with any URL removed. Errors from
/// [`Worker::prepare`] and execution are already scrubbed of the unit's
/// locators and query values.
pub fn failure(
    unit: Option<&Unit>,
    error: Box<dyn std::error::Error + Send + Sync>,
) -> serde_json::Value {
    serde_json::json!({
        "unit": unit.map(|unit| &unit.id),
        "job": unit.map(|unit| &unit.job),
        "status": "failed",
        "error": crate::acquisition::scrub_urls(error.to_string()),
    })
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

    const PC_A: &str = "https://hls2euwest.blob.core.windows.net/hls2/S30/18/M/VS/2025/07/13/HLS.S30.T18MVS.2025194T151729.v2.0/HLS.S30.T18MVS.2025194T151729.v2.0.B04.tif";
    const PC_B: &str = "https://hls2euwest.blob.core.windows.net/hls2/S30/18/M/VS/2025/07/18/HLS.S30.T18MVS.2025199T151721.v2.0/HLS.S30.T18MVS.2025199T151721.v2.0.B04.tif";
    fn sas(canonical: &str, sig: &str) -> String {
        format!("{canonical}?sp=rl&sr=c&sig={sig}&se=2099-01-01T00%3A00%3A00Z&sv=2024-05-04")
    }
    fn remote(id: &str, locator: &str) -> Asset {
        Asset {
            id: id.into(),
            locator: locator.into(),
            format: Format::Cog,
            datetime: None,
            etag: Some("\"0x8DDC77CCDFA0AD4\"".into()),
        }
    }
    fn with_assets(assets: Vec<Asset>) -> Request {
        let mut r = request();
        r.source = Source::Assets { assets };
        r
    }

    #[test]
    fn planetary_signatures_are_reduced_to_canonical_urls_for_the_job() {
        let signed = |sig: &str| {
            with_assets(vec![
                remote("a", &sas(PC_A, sig)),
                remote("b", &sas(PC_B, sig)),
                asset(SOUTH),
            ])
        };
        let (first, access) = unit_base(&signed("first-signature")).unwrap();
        let (second, _) = unit_base(&signed("second-signature")).unwrap();
        let Source::Assets { assets } = &first.source else {
            unreachable!()
        };
        assert_eq!(assets[0].locator, PC_A);
        assert_eq!(assets[1].locator, PC_B);
        assert_eq!(assets[2].locator, asset(SOUTH).locator);
        assert_eq!(access["a"], Access::PlanetaryComputer);
        assert_eq!(access["b"], Access::PlanetaryComputer);
        assert_eq!(access[SOUTH], Access::Anonymous);
        let text = serde_json::to_string(&first).unwrap();
        assert!(
            !text.contains("sig=") && !text.contains("signature"),
            "{text}"
        );
        assert_eq!(text, serde_json::to_string(&second).unwrap());
        assert_eq!(
            digest(&serde_json::to_vec(&first).unwrap()),
            digest(&serde_json::to_vec(&second).unwrap())
        );
    }

    #[test]
    fn only_valid_planetary_signatures_are_canonicalised() {
        for locator in [
            // Not an admitted Planetary Computer object.
            sas("https://example.blob.core.windows.net/hls2/S30/a.tif", "x"),
            sas(
                "https://hls2euwest.blob.core.windows.net/hls/S30/a.tif",
                "x",
            ),
            // Admitted object, but not a qualified read grant.
            sas(PC_A, "x").replace("sp=rl", "sp=rlw"),
            sas(PC_A, "x").replace("2099", "2000"),
            format!("{PC_A}?token=x"),
            PC_A.replace("https://", "https://user:pass@"),
        ] {
            let error = canonical(&remote("a", &locator)).err().unwrap().to_string();
            assert!(error.contains("signed or credentialed locator"), "{error}");
            assert!(
                !error.contains("sig=") && !error.contains("pass"),
                "{error}"
            );
        }
        assert_eq!(
            canonical(&remote("a", PC_A)).unwrap(),
            (PC_A.to_string(), Access::Anonymous)
        );
    }

    #[test]
    fn validation_admits_planetary_access_only_on_canonical_planetary_objects() {
        let anonymous = driver().units(1).unwrap().remove(0);
        let text = serde_json::to_string(&anonymous).unwrap();
        assert!(!text.contains("access"), "{text}");
        anonymous.validate().unwrap();

        let planetary = |locator: &str| {
            let mut unit = anonymous.clone();
            unit.request.source = Source::Assets {
                assets: vec![remote(&unit.sources[0].asset_id, locator)],
            };
            unit.sources[0].bytes = Some(1 << 20);
            unit.sources[0].access = Access::PlanetaryComputer;
            reseal(&mut unit);
            unit
        };
        let unit = planetary(PC_A);
        unit.validate().unwrap();
        let text = serde_json::to_string(&unit).unwrap();
        assert!(text.contains(r#""access":"planetary_computer""#), "{text}");
        through_json(&unit).validate().unwrap();

        for locator in [
            "https://example.com/hls2/S30/a.tif".to_string(),
            "https://hls2euwest.blob.core.windows.net/other/a.tif".to_string(),
        ] {
            let error = planetary(&locator).validate().err().unwrap().to_string();
            assert!(
                error.contains("not an admitted Planetary Computer object"),
                "{error}"
            );
        }
        let error = planetary(&sas(PC_A, "x"))
            .validate()
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("without query strings"), "{error}");

        let mut local = anonymous.clone();
        local.sources[0].access = Access::PlanetaryComputer;
        reseal(&mut local);
        let error = local.validate().err().unwrap().to_string();
        assert!(
            error.contains("not an admitted Planetary Computer object"),
            "{error}"
        );
    }

    fn mixed_unit() -> Unit {
        let mut unit = driver().units(1).unwrap().remove(0);
        let local = unit.sources[0].clone();
        unit.request.source = Source::Assets {
            assets: vec![remote("a", PC_A), remote("b", PC_B), asset(&local.asset_id)],
        };
        let source = |id: &str| UnitSource {
            asset_id: id.into(),
            bytes: Some(1 << 20),
            access: Access::PlanetaryComputer,
            ..local.clone()
        };
        unit.sources = vec![source("a"), source("b"), local];
        unit
    }

    /// A worker whose signer records each href and answers with a container
    /// grant expiring `seconds` from now.
    fn recording_worker(seconds: i64) -> (Worker, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = calls.clone();
        let worker = Worker::with_signer(move |href| {
            log.lock().unwrap().push(href.to_string());
            Ok(expiring(href, seconds))
        });
        (worker, calls)
    }
    fn expiring(canonical: &str, seconds: i64) -> String {
        let expires = (chrono::Utc::now() + chrono::Duration::seconds(seconds))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        format!("{canonical}?sp=rl&sr=c&sig=worker-signature&se={expires}&sv=2024-05-04")
    }
    /// A unit with one Planetary Computer source at `locator`.
    fn planetary_unit(locator: &str) -> Unit {
        let mut unit = mixed_unit();
        unit.request.source = Source::Assets {
            assets: vec![remote("a", locator)],
        };
        unit.sources.truncate(1);
        unit
    }
    const PC_OTHER_CONTAINER: &str =
        "https://landsateuwest.blob.core.windows.net/landsat-c2/level-2/a.tif";

    #[test]
    fn workers_sign_planetary_sources_only_and_once_per_container() {
        let unit = mixed_unit();
        let (mut worker, calls) = recording_worker(3600);
        let signed = worker.sign(&unit).unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            [PC_A],
            "one container grant serves both objects"
        );
        let Source::Assets { assets } = &signed.source else {
            unreachable!()
        };
        assert_eq!(assets[0].locator, expiring(PC_A, 3600));
        assert_eq!(
            reqwest::Url::parse(&assets[1].locator).unwrap().path(),
            reqwest::Url::parse(PC_B).unwrap().path()
        );
        assert!(assets[1].locator.contains("sig=worker-signature"));
        let Source::Assets { assets: original } = &unit.request.source else {
            unreachable!()
        };
        assert_eq!(assets[2].locator, original[2].locator);
        // The unit itself never holds a signature.
        assert!(!serde_json::to_string(&unit).unwrap().contains("sig="));
    }

    #[test]
    fn one_worker_signs_each_container_once_across_units() {
        let (mut worker, calls) = recording_worker(3600);
        for _ in 0..3 {
            for locator in [PC_A, PC_B] {
                worker.sign(&planetary_unit(locator)).unwrap();
            }
        }
        assert_eq!(*calls.lock().unwrap(), [PC_A], "six units, one container");
        worker.sign(&planetary_unit(PC_OTHER_CONTAINER)).unwrap();
        worker.sign(&planetary_unit(PC_A)).unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            [PC_A, PC_OTHER_CONTAINER],
            "a second container needs its own grant; the first is still cached"
        );
    }

    #[test]
    fn a_worker_signs_again_when_its_cached_grant_nears_expiry() {
        let margin = routing::UNIT_GRANT_MARGIN_SECONDS;
        // Valid now, but inside the renewal margin: reused by no later unit.
        let (mut worker, calls) = recording_worker(margin - 60);
        worker.sign(&planetary_unit(PC_A)).unwrap();
        worker.sign(&planetary_unit(PC_B)).unwrap();
        assert_eq!(*calls.lock().unwrap(), [PC_A, PC_B]);

        // An expired cached grant is replaced, not reused and not fatal.
        let (mut worker, calls) = recording_worker(3600);
        worker.sign(&planetary_unit(PC_A)).unwrap();
        *worker
            .signatures
            .containers_mut()
            .values_mut()
            .next()
            .unwrap() = expiring(PC_A, -60).split_once('?').unwrap().1.to_string();
        let signed = worker.sign(&planetary_unit(PC_B)).unwrap();
        assert_eq!(*calls.lock().unwrap(), [PC_A, PC_B]);
        let Source::Assets { assets } = &signed.source else {
            unreachable!()
        };
        routing::validate_signature(PC_B, &assets[0].locator).unwrap();

        // Comfortably outside the margin: reused.
        let (mut worker, calls) = recording_worker(margin + 600);
        worker.sign(&planetary_unit(PC_A)).unwrap();
        worker.sign(&planetary_unit(PC_B)).unwrap();
        assert_eq!(*calls.lock().unwrap(), [PC_A]);
    }

    fn grant_for(canonical: &str, seconds: i64) -> Grant {
        let signed = reqwest::Url::parse(&expiring(canonical, seconds)).unwrap();
        Grant {
            host: signed.host_str().unwrap().into(),
            container: signed.path_segments().unwrap().next().unwrap().into(),
            query: signed.query().unwrap().into(),
        }
    }
    fn panicking_worker() -> Worker {
        Worker::with_signer(|_| panic!("a seeded grant must not be signed again"))
    }

    #[test]
    fn a_seeded_grant_signs_its_container_without_the_signer() {
        let mut worker = panicking_worker();
        worker.seed(&[grant_for(PC_A, 3600)]);
        for locator in [PC_A, PC_B] {
            let signed = worker.sign(&planetary_unit(locator)).unwrap();
            let Source::Assets { assets } = &signed.source else {
                unreachable!()
            };
            routing::validate_signature(locator, &assets[0].locator).unwrap();
        }
    }

    #[test]
    fn a_seeded_grant_inside_the_renewal_margin_is_replaced() {
        let (mut worker, calls) = recording_worker(3600);
        worker.seed(&[grant_for(PC_A, routing::UNIT_GRANT_MARGIN_SECONDS - 60)]);
        worker.sign(&planetary_unit(PC_A)).unwrap();
        worker.sign(&planetary_unit(PC_B)).unwrap();
        assert_eq!(*calls.lock().unwrap(), [PC_A], "one renewal, then reused");
    }

    #[test]
    fn a_grant_does_not_debug_print_its_query() {
        let grant = grant_for(PC_A, 3600);
        let shown = format!("{grant:?}");
        assert!(!shown.contains(&grant.query) && !shown.contains("worker-signature"));
        assert!(shown.contains("<redacted>") && shown.contains(&grant.container));
    }

    #[cfg(unix)]
    #[test]
    fn grants_files_round_trip_privately_and_refuse_unsafe_input() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tile-ripper-grants-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("grants.json");
        let grants = [grant_for(PC_A, 3600), grant_for(PC_OTHER_CONTAINER, 3600)];
        write_grants(&path, &grants).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let read = read_grants(&path).unwrap();
        assert_eq!(read.len(), 2);
        for (read, written) in read.iter().zip(&grants) {
            assert_eq!(
                (&read.host, &read.container, &read.query),
                (&written.host, &written.container, &written.query)
            );
        }

        let error = write_grants(&path, &grants).unwrap_err().to_string();
        assert!(error.contains("grants.json") && !error.contains("worker-signature"));
        assert_eq!(read_grants(&path).unwrap().len(), 2, "not overwritten");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = read_grants(&path).unwrap_err().to_string();
        assert!(
            error.contains("grants.json") && error.contains("644"),
            "{error}"
        );
        assert!(!error.contains("worker-signature"));

        let blob = dir.join("blob.json");
        let blob_grant = Grant {
            query: grants[0].query.replace("sr=c", "sr=b"),
            ..grants[0].clone()
        };
        write_grants(&blob, &[blob_grant]).unwrap();
        let error = read_grants(&blob).unwrap_err().to_string();
        assert!(
            error.contains("blob.json") && error.contains("sr=c"),
            "{error}"
        );
        assert!(!error.contains("worker-signature"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_signer_that_moves_the_object_is_refused_without_echoing_it() {
        let unit = mixed_unit();
        for moved in [
            sas(&PC_A.replace("hls2euwest", "evil"), "LEAKED-SIGNATURE"),
            sas(&PC_A.replace("B04", "B05"), "LEAKED-SIGNATURE"),
            sas(PC_A, "LEAKED-SIGNATURE").replace("sp=rl", "sp=rlw"),
        ] {
            let mut worker = Worker::with_signer(move |_| Ok(moved.clone()));
            let error = worker.sign(&unit).err().unwrap();
            let error = acquisition::safe_error(&unit.request, "sign unit", error).to_string();
            assert!(error.contains("could not be signed"), "{error}");
            assert!(!error.contains("LEAKED-SIGNATURE"), "{error}");
            assert!(!error.contains("sig="), "{error}");
        }
        let mut unadmitted = mixed_unit();
        let Source::Assets { assets } = &mut unadmitted.request.source else {
            unreachable!()
        };
        assets[0].locator = "https://example.com/hls2/S30/a.tif".into();
        let error =
            Worker::with_signer(|_| panic!("an unadmitted object must not reach the signer"))
                .sign(&unadmitted)
                .err()
                .unwrap()
                .to_string();
        assert!(error.contains("signing policy"), "{error}");
    }
}
