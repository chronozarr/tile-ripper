#![cfg(all(feature = "native-cog", not(feature = "gdal")))]
//! Work units: a job split by a driver and run piecewise must deliver the same
//! pixels as the unsplit job, and a remote unit must issue only conditional
//! tile reads.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tile_ripper::{acquisition, cog::LayoutCache, units::Unit, *};

const FIXTURE: &str = "hls_int16.tif";
const EDGE: usize = 32;

fn fixture_path() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/native_cog")
        .join(FIXTURE)
        .to_string_lossy()
        .into()
}
fn request(locator: String) -> Request {
    Request {
        source: Source::Assets {
            assets: vec![Asset {
                etag: None,
                id: "scene".into(),
                locator,
                format: Format::Cog,
                datetime: None,
            }],
        },
        spatial: Spatial::Bounds {
            crs: "EPSG:32617".into(),
            bbox: [500000., 3999040., 500960., 4000000.],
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
            chunk_edge: 64,
        },
    }
}
/// Place delivered chunks on the source grid by their absolute windows.
fn collect(prepared: &acquisition::Prepared, grid: &mut [Option<i16>]) -> ExecutionReport {
    prepared
        .execute(|chunk| {
            let values = chunk.pixels.as_i16().ok_or("expected Int16")?;
            for row in 0..chunk.window.height {
                for column in 0..chunk.window.width {
                    let cell = &mut grid[(chunk.window.y + row) * EDGE + chunk.window.x + column];
                    assert!(cell.is_none(), "pixel delivered twice");
                    *cell = Some(values[row * chunk.window.width + column]);
                }
            }
            Ok(())
        })
        .unwrap()
}
fn through_json(unit: &Unit) -> Unit {
    serde_json::from_str(&serde_json::to_string(unit).unwrap()).unwrap()
}

#[test]
fn split_units_deliver_every_pixel_of_the_unsplit_job_exactly_once() {
    let prepared =
        acquisition::prepare(&request(fixture_path()), &mut LayoutCache::default()).unwrap();
    let mut whole = vec![None; EDGE * EDGE];
    collect(&prepared, &mut whole);
    assert!(whole.iter().all(Option::is_some));

    // One byte per unit forces a split at every 16-pixel source block row.
    let units = prepared.units(1).unwrap();
    let windows: Vec<_> = units.iter().map(|u| u.sources[0].window.clone()).collect();
    assert_eq!(
        windows,
        [0, 16].map(|y| Window {
            x: 0,
            y,
            width: EDGE,
            height: 16
        })
    );
    assert_eq!(units.iter().map(|u| u.estimate.tiles).sum::<usize>(), 4);
    assert!(units.iter().all(|u| u.job == units[0].job));
    assert_ne!(units[0].id, units[1].id);

    let mut pieces = vec![None; EDGE * EDGE];
    for unit in &units {
        let unit = through_json(unit);
        let report = collect(&acquisition::prepare_unit(&unit).unwrap(), &mut pieces);
        assert_eq!(unit.receipt(&report)["status"], "complete");
    }
    assert_eq!(whole, pieces);

    // A large target keeps the job in one unit covering the whole window.
    let single = prepared.units(units::DEFAULT_TARGET_BYTES).unwrap();
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].sources[0].window.height, EDGE);
}

#[test]
fn split_units_merge_to_the_samples_of_the_unsplit_job() {
    let prepared =
        acquisition::prepare(&request(fixture_path()), &mut LayoutCache::default()).unwrap();
    let whole = prepared.units(units::DEFAULT_TARGET_BYTES).unwrap();
    assert_eq!(whole.len(), 1);
    let split = prepared.units(1).unwrap();
    assert!(split.len() > 1);

    let run = |units: &[Unit]| {
        let mut merged = None;
        let mut receipts = vec![];
        for unit in units {
            let report = prepared_unit_report(unit);
            receipts.push(unit.receipt(&report));
            match &mut merged {
                None => merged = Some(report.samples),
                Some(samples) => samples.merge(report.samples),
            }
        }
        assert!(receipts.iter().all(|r| r["samples"].is_object()));
        merged.unwrap()
    };
    let one = run(&whole);
    let many = run(&split);
    assert_eq!(one, many);
    let counts: Vec<_> = serde_json::to_value(&many)
        .unwrap()
        .as_object()
        .unwrap()
        .values()
        .map(|a| a["count"].as_u64().unwrap())
        .collect();
    assert_eq!(counts, [(EDGE * EDGE) as u64]);
}
fn prepared_unit_report(unit: &Unit) -> ExecutionReport {
    acquisition::prepare_unit(&through_json(unit))
        .unwrap()
        .execute(|_| Ok(()))
        .unwrap()
}

#[test]
fn edited_or_credentialed_units_are_refused_before_any_read() {
    let prepared =
        acquisition::prepare(&request(fixture_path()), &mut LayoutCache::default()).unwrap();
    let unit = prepared.units(1).unwrap().remove(0);

    let mut moved = unit.clone();
    moved.sources[0].window.y = 16;
    let error = acquisition::prepare_unit(&moved).err().unwrap().to_string();
    assert!(error.contains("does not match its contents"), "{error}");

    let mut value = serde_json::to_value(&unit).unwrap();
    value["request"]["source"]["assets"][0]["locator"] =
        "https://example.invalid/scene.tif?sig=test-only".into();
    value["request"]["source"]["assets"][0]["etag"] = "\"v1\"".into();
    value["sources"][0]["bytes"] = 1964.into();
    let signed: Unit = serde_json::from_value(value).unwrap();
    let error = signed.validate().err().unwrap().to_string();
    assert!(error.contains("canonical URLs"), "{error}");

    let mut future = unit;
    future.unit_version += 1;
    let error = future.validate().err().unwrap().to_string();
    assert!(error.contains("not supported by this build"), "{error}");
}

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    range: Option<String>,
    if_match: Option<String>,
}
/// Loopback object store serving one file with HEAD and conditional range GET.
struct Store {
    locator: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    changed: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Store {
    fn new(object: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let locator = format!("http://{}/scene.tif", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let changed = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let (log, change, stop) = (seen.clone(), changed.clone(), stopped.clone());
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let (mut socket, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(_) => break,
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let method = line.split_whitespace().next().unwrap().to_owned();
                let mut headers = BTreeMap::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').unwrap();
                    headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
                }
                let range = headers.get("range").cloned();
                log.lock().unwrap().push(Seen {
                    method: method.clone(),
                    range: range.clone(),
                    if_match: headers.get("if-match").cloned(),
                });
                let etag = if change.load(Ordering::Acquire) {
                    "\"v2\""
                } else {
                    "\"v1\""
                };
                let response = if method == "HEAD" {
                    format!(
                        "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        object.len()
                    )
                    .into_bytes()
                } else if headers.get("if-match").is_some_and(|sent| sent != etag) {
                    b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else {
                    let (start, end) = range
                        .as_deref()
                        .and_then(|r| r.strip_prefix("bytes="))
                        .and_then(|r| r.split_once('-'))
                        .unwrap();
                    let (start, end): (usize, usize) =
                        (start.parse().unwrap(), end.parse().unwrap());
                    let mut response = format!(
                        "HTTP/1.1 206 Partial Content\r\nETag: {etag}\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        object.len(),
                        end - start + 1
                    )
                    .into_bytes();
                    response.extend_from_slice(&object[start..=end]);
                    response
                };
                let _ = socket.write_all(&response);
            }
        });
        Self {
            locator,
            seen,
            changed,
            stopped,
            worker: Some(worker),
        }
    }
    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut self.seen.lock().unwrap())
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn remote_unit_issues_only_conditional_tile_reads_and_fails_when_the_source_changes() {
    let store = Store::new(std::fs::read(fixture_path()).unwrap());
    let prepared =
        acquisition::prepare(&request(store.locator.clone()), &mut LayoutCache::default()).unwrap();
    let mut whole = vec![None; EDGE * EDGE];
    collect(&prepared, &mut whole);
    let baseline = store.take();
    let baseline_heads = baseline.iter().filter(|r| r.method == "HEAD").count();
    assert!(
        baseline_heads > 0,
        "ordinary preparation checks identity by HEAD"
    );

    let units = prepared.units(units::DEFAULT_TARGET_BYTES).unwrap();
    assert_eq!(units.len(), 1);
    let unit = through_json(&units[0]);
    assert_eq!(unit.sources[0].bytes, Some(1964));
    assert!(!unit.sources[0].pages.is_empty());
    assert!(
        store.take().is_empty(),
        "splitting a prepared job reads nothing"
    );

    let mut pieces = vec![None; EDGE * EDGE];
    let report = collect(&acquisition::prepare_unit(&unit).unwrap(), &mut pieces);
    assert_eq!(whole, pieces);
    let seen = store.take();
    assert!(seen.iter().all(|r| r.method == "GET"), "{seen:?}");
    assert!(
        seen.iter().all(|r| r.if_match.as_deref() == Some("\"v1\"")),
        "{seen:?}"
    );
    // Header pages came with the unit, so no request starts at the file header.
    assert!(
        seen.iter()
            .all(|r| !r.range.as_deref().unwrap().starts_with("bytes=0-")),
        "{seen:?}"
    );
    assert_eq!(Some(seen.len() as u64), report.source_data_requests);
    assert!(seen.len() < baseline.len());

    store.changed.store(true, Ordering::Release);
    let mut delivered = 0;
    let stale = acquisition::prepare_unit(&unit).and_then(|prepared| {
        prepared.execute(|_| {
            delivered += 1;
            Ok(())
        })
    });
    assert!(stale.is_err());
    assert_eq!(delivered, 0);
    assert!(store.take().iter().all(|r| r.method == "GET"));
}

#[test]
fn signed_locators_are_refused_by_the_driver() {
    let store = Store::new(std::fs::read(fixture_path()).unwrap());
    let signed = format!("{}?sig=test-only", store.locator);
    let prepared = acquisition::prepare(&request(signed), &mut LayoutCache::default()).unwrap();
    let error = prepared.units(1).err().unwrap().to_string();
    assert!(
        error.contains("do not yet support signed or authenticated sources"),
        "{error}"
    );
    assert!(!error.contains("test-only"), "{error}");
}

fn binary(args: &[&str], stdin: &str) -> std::process::Output {
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_tile-ripper"))
        .args(args)
        .env_remove("TILE_RIPPER_COG_BACKEND")
        .env_remove("TILE_RIPPER_HTTP_TRACE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}
fn lines(output: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn a_unit_stream_reports_each_failure_and_runs_the_units_after_it() {
    let prepared =
        acquisition::prepare(&request(fixture_path()), &mut LayoutCache::default()).unwrap();
    let units = prepared.units(1).unwrap();
    let mut edited = units[0].clone();
    edited.sources[0].window.y = 16;
    let text = |unit: &Unit| serde_json::to_string(unit).unwrap();
    let input = [
        text(&units[0]),
        "{\"not\": \"a unit\", \"locator\": \"https://example.invalid/a.tif?sig=test-only\"}"
            .into(),
        String::new(),
        text(&edited),
        text(&units[1]),
    ]
    .join("\n");
    let output = binary(&["run", "-"], &input);
    assert!(!output.status.success(), "a failed unit must fail the run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("2 of 4 work units failed"), "{stderr}");
    let error = &lines(&output.stderr)[0];
    assert_eq!(error["document_type"], "error");
    assert_eq!(error["error"]["code"], "WORK_UNITS_FAILED");
    assert_eq!(error["error"]["stage"], "units");
    assert_eq!(error["error"]["details"]["failed"], 2);
    assert_eq!(error["error"]["details"]["ran"], 4);
    assert!(!stderr.contains("test-only"), "{stderr}");
    let records = lines(&output.stdout);
    assert_eq!(records.len(), 4, "{records:?}");
    assert_eq!(records[0]["status"], "complete");
    assert_eq!(records[0]["unit"], units[0].id.as_str());
    assert_eq!(records[1]["status"], "failed");
    assert_eq!(records[1]["line"], 2);
    assert!(records[1]["unit"].is_null() && records[1]["job"].is_null());
    assert!(records[1]["error"]
        .as_str()
        .unwrap()
        .contains("not a work unit"));
    assert_eq!(records[2]["status"], "failed");
    assert_eq!(records[2]["line"], 4);
    assert_eq!(records[2]["unit"], edited.id.as_str());
    assert_eq!(records[2]["job"], edited.job.as_str());
    assert!(
        records[2]["error"]
            .as_str()
            .unwrap()
            .contains("does not match its contents"),
        "{records:?}"
    );
    assert_eq!(records[3]["status"], "complete");
    assert_eq!(records[3]["unit"], units[1].id.as_str());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("test-only"), "{stdout}");

    // An all-good stream succeeds; a single-unit file still runs.
    let output = binary(
        &["run", "-"],
        &format!("{}\n{}\n", text(&units[0]), text(&units[1])),
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(lines(&output.stdout).len(), 2);
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join("single-unit.json");
    std::fs::write(&file, serde_json::to_string_pretty(&units[1]).unwrap()).unwrap();
    let output = binary(&["run", file.to_str().unwrap()], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(lines(&output.stdout)[0]["status"], "complete");

    // A failed single-unit file reports on stderr what `run -` printed on stdout.
    std::fs::write(&file, text(&edited)).unwrap();
    let output = binary(&["run", file.to_str().unwrap()], "");
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let error = &lines(&output.stderr)[0]["error"];
    assert_eq!(error["code"], "WORK_UNITS_FAILED");
    assert_eq!(error["message"], records[2]["error"]);
    assert_eq!(error["details"]["failed"], 1);
    assert_eq!(error["details"]["ran"], 1);
    assert_eq!(error["details"]["unit"], edited.id.as_str());
    assert_eq!(error["details"]["job"], edited.job.as_str());

    // An unreadable or malformed unit file is an argument error with a closed label.
    for (name, content, label) in [
        ("never-written-unit.json", None, "cannot read unit file"),
        (
            "not-a-unit.json",
            Some("{\"not\": \"a unit\"}"),
            "not one work unit",
        ),
    ] {
        let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        if let Some(content) = content {
            std::fs::write(&file, content).unwrap();
        }
        let output = binary(&["run", file.to_str().unwrap()], "");
        assert!(!output.status.success(), "{output:?}");
        let error = &lines(&output.stderr)[0]["error"];
        assert_eq!(error["code"], "INVALID_ARGUMENTS", "{error}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(label), "{message}");
        assert!(!message.contains(name), "{message}");
    }
}

#[test]
fn target_mib_accepts_fractions_and_refuses_non_positive_sizes() {
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join("units-request.json");
    std::fs::write(
        &file,
        serde_json::to_string(&request(fixture_path())).unwrap(),
    )
    .unwrap();
    let path = file.to_str().unwrap();
    let count = |mib: &str| {
        let output = binary(&["units", path, "--target-mib", mib], "");
        assert!(output.status.success(), "{mib}: {output:?}");
        lines(&output.stdout).len()
    };
    assert_eq!(count("0.25"), 1);
    // One byte per unit splits at each 16-pixel block row.
    assert_eq!(count("0.000001"), 2);
    for mib in ["0", "-1", "abc", "inf", "0.0000000001"] {
        let output = binary(&["units", path, "--target-mib", mib], "");
        assert!(!output.status.success(), "{mib}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("expected a positive number of MiB"),
            "{mib}: {stderr}"
        );
        let error = &lines(&output.stderr)[0]["error"];
        assert_eq!(error["code"], "INVALID_ARGUMENTS", "{mib}: {error}");
        assert_eq!(error["stage"], "cli");
        assert_eq!(error["retryable"], false);
        assert!(
            !error["message"].as_str().unwrap().contains(mib),
            "{mib}: {error}"
        );
    }
}

/// Live and read-only: two southern HLS S30 scenes of one band over a ~3 km
/// reach of the Ucayali River (inside the bench/hls_river_30day.py AOI), on
/// Planetary Computer. Run with
/// `cargo test --locked --no-default-features --features native-cog --test units -- --ignored --nocapture planetary_computer_units_match_the_unsplit_job`.
#[test]
#[ignore = "live: reads public Planetary Computer HLS data and its signing service"]
fn planetary_computer_units_match_the_unsplit_job() {
    let request: products::ProductRequest = serde_json::from_value(serde_json::json!({
        "product": "hls-s30",
        "provider": "planetary_computer",
        "aoi": {"kind": "bounds", "crs": "EPSG:4326", "bbox": [-75.04, -7.65, -75.01, -7.62]},
        "start": "2025-07-12T00:00:00Z",
        "end": "2025-07-19T23:59:59Z",
        "bands": ["B04"],
        "max_observations": 2
    }))
    .unwrap();
    let collect = |prepared: &acquisition::Prepared,
                   pixels: &mut BTreeMap<(String, usize, usize), i16>| {
        prepared
            .execute(|chunk| {
                let values = chunk.pixels.as_i16().ok_or("expected Int16")?;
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
            })
            .unwrap()
    };
    let prepared = products::prepare(&request, &mut LayoutCache::default()).unwrap();
    let mut whole = BTreeMap::new();
    let report = collect(&prepared, &mut whole);
    assert!(!whole.is_empty());

    let units = prepared.units(1).unwrap();
    let mut pieces = BTreeMap::new();
    let mut unit_requests = Vec::new();
    for unit in &units {
        let text = serde_json::to_string(unit).unwrap();
        assert!(!text.contains("sig="), "unit carries a signature");
        assert!(text.contains(r#""access":"planetary_computer""#), "{text}");
        assert!(text.contains(r#""kind":"extended_northern_utm""#), "{text}");
        let unit: Unit = serde_json::from_str(&text).unwrap();
        let worker = collect(&acquisition::prepare_unit(&unit).unwrap(), &mut pieces);
        let receipt = unit.receipt(&worker);
        assert_eq!(receipt["status"], "complete");
        unit_requests.push(receipt["source_data_requests"].clone());
    }
    assert_eq!(whole, pieces);
    eprintln!(
        "units: {}; source data requests: unsplit {:?}, per unit {unit_requests:?}",
        units.len(),
        report.source_data_requests
    );
}
