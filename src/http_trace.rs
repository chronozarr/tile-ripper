//! Opt-in benchmark transaction timelines. Never retain query strings, headers,
//! credentials, or response bodies. Disabled unless a trace path is supplied.
use reqwest::{header::HeaderMap, Method, Url};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) struct Trace {
    id: u64,
    client: &'static str,
    status: Option<u16>,
    /// Body bytes read; null for requests whose body the caller does not count.
    bytes: Option<usize>,
}

fn output() -> Option<&'static Mutex<File>> {
    static OUT: OnceLock<Option<Mutex<File>>> = OnceLock::new();
    OUT.get_or_init(|| {
        let path = std::env::var_os("TILE_RIPPER_HTTP_TRACE")?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
            .map(Mutex::new)
    })
    .as_ref()
}

fn event(mut value: serde_json::Value) {
    let Some(out) = output() else { return };
    value["time_unix_s"] = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| serde_json::json!(d.as_secs_f64()))
        .unwrap_or_default();
    value["pid"] = std::process::id().into();
    if let Ok(mut file) = out.lock() {
        let _ = writeln!(file, "{value}");
    }
}

impl Trace {
    pub(crate) fn head(locator: &str) -> Option<Self> {
        output()?;
        Self::start(&Method::HEAD, &Url::parse(locator).ok()?, &HeaderMap::new())
    }

    pub(crate) fn start(method: &Method, url: &Url, headers: &HeaderMap) -> Option<Self> {
        output()?;
        // File names identify the pinned HLS objects without copying signed
        // routes. A synthetic route's query cannot enter this event.
        let source = url
            .path_segments()
            .and_then(|mut parts| parts.next_back())
            .unwrap_or("");
        Some(Self::begin(
            "native",
            Some(0),
            serde_json::json!({
                "method": method.as_str(),
                "source": source,
                "range": headers.get(reqwest::header::RANGE).and_then(|v| v.to_str().ok()),
                "conditional": headers.contains_key(reqwest::header::IF_MATCH),
            }),
        ))
    }

    /// One request to the Planetary Computer signing service for `object`, a
    /// canonical blob URL. Records the object's host, container and file name
    /// only: never the signing request's query or the grant it returns.
    pub(crate) fn signing(object: &str) -> Option<Self> {
        output()?;
        Some(Self::begin("signing", None, signing_fields(object)))
    }

    /// One STAC catalog search. Records the catalog host and collection only;
    /// the search parameters stay out of the trace.
    pub(crate) fn catalog(url: &Url, collection: &str) -> Option<Self> {
        output()?;
        Some(Self::begin(
            "catalog",
            None,
            serde_json::json!({"method": "GET", "host": url.host_str(), "source": collection}),
        ))
    }

    fn begin(client: &'static str, bytes: Option<usize>, mut fields: serde_json::Value) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        fields["event"] = "start".into();
        fields["id"] = id.into();
        fields["client"] = client.into();
        event(fields);
        Self {
            id,
            client,
            status: None,
            bytes,
        }
    }

    pub(crate) fn received(&mut self, status: u16) {
        self.status = Some(status);
    }

    pub(crate) fn body(&mut self, bytes: usize) {
        *self.bytes.get_or_insert(0) += bytes;
    }
}

/// Start-event fields for signing `object`: host, container and file name of
/// the blob, with nothing taken from any query string.
pub(crate) fn signing_fields(object: &str) -> serde_json::Value {
    let url = Url::parse(object).ok();
    let mut parts = url
        .as_ref()
        .and_then(|url| url.path_segments())
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty());
    let container = parts.next();
    let source = parts.next_back().or(container);
    serde_json::json!({
        "method": "GET",
        "host": url.as_ref().and_then(|url| url.host_str()),
        "container": container,
        "source": source,
    })
}

impl Drop for Trace {
    fn drop(&mut self) {
        event(serde_json::json!({
            "event": "end", "id": self.id, "client": self.client,
            "status": self.status, "bytes": self.bytes,
        }));
    }
}
