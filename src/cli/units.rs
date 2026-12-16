use std::io::{BufRead, Write};
use std::path::Path;
use tile_ripper::{
    acquisition,
    cog::LayoutCache,
    error::Diagnostic,
    products::{self, ProductRequest},
    units, Request, Result,
};

type Cause = Box<dyn std::error::Error + Send + Sync>;

/// An argument or input failure for the JSON error envelope. The label is
/// closed: paths, values and parser text stay in the cause, which is never
/// serialized.
fn argument(label: impl Into<String>) -> Diagnostic {
    Diagnostic::new("INVALID_ARGUMENTS", "cli", label).with_retryable(false)
}

/// The failure of the one unit `run UNIT.json` was given. The message is the
/// scrubbed text `run -` prints for the same unit on stdout.
fn unit_failed(unit: &units::Unit, error: Cause) -> Cause {
    let record = units::failure(Some(unit), error);
    Diagnostic::new(
        "WORK_UNITS_FAILED",
        "units",
        record["error"].as_str().unwrap_or_default(),
    )
    .with_details(serde_json::json!({
        "failed": 1,
        "ran": 1,
        "unit": record["unit"],
        "job": record["job"],
    }))
    .into()
}

const HELP: &str = r#"tile-ripper units REQUEST.json [--target-mib MIB] [--grants NEW_PRIVATE_FILE]
  Prepare the request once and print independent work units, one JSON object
  per line. Each unit pins its sources by ETag and carries their TIFF headers.
  REQUEST.json is a request or a product request; a product request uses its
  credential-free route (Planetary Computer for HLS and Landsat).
  --target-mib MIB  compressed payload per unit, a positive number such as 64 or
                    0.25 (default 64)
  --grants FILE     after the units, write the Planetary Computer container
                    grants (bearer credentials) the driver holds to a new file
                    with mode 0600; an existing path is refused
tile-ripper run [--grants PRIVATE_FILE] UNIT.json
  --grants FILE     seed the worker's grants from a file written by units
                    --grants; it must not be accessible to group or others.
                    Seeded grants are renewed like any other
  Run the one work unit in UNIT.json and print its receipt; exit non-zero if
  it fails.
tile-ripper run [--grants PRIVATE_FILE] -
  Read work units from stdin, one JSON object per line, until EOF. Run them in
  order in this process and print one JSON line per unit as it finishes: its
  receipt, or {"unit", "job", "line", "status": "failed", "error"}. A line that
  is not a unit is reported the same way (unit and job null). Blank lines are
  skipped. Later units run after a failure; the exit status is non-zero if any
  unit failed. Planetary Computer grants are kept across units and renewed
  five minutes before they expire; connections are reused across units.
  Pixels are decoded and counted, not written: writing belongs to the caller
  of the library API (units::Worker::prepare, then Prepared::execute or
  into_stream). Work units need the native COG backend and cover anonymous,
  local and Planetary Computer COG sources. Units carry canonical URLs; the
  worker signs Planetary Computer sources itself. TILE_RIPPER_HTTP_TRACE=PATH
  records tile reads and signing requests (host, container and file name
  only). See docs/0005-fleet-work-units.md."#;

pub fn units(args: &[String]) -> Result<()> {
    if args.is_empty() || args.iter().any(|s| s == "--help" || s == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let (mut target_mib, mut grants) = (None, None);
    let mut flags = args[1..].iter();
    while let Some(flag) = flags.next() {
        let slot = match flag.as_str() {
            "--target-mib" => &mut target_mib,
            "--grants" => &mut grants,
            _ => return Err(argument(format!("unexpected units arguments\n{HELP}")).into()),
        };
        match (flags.next(), slot.is_some()) {
            (Some(value), false) => *slot = Some(value),
            _ => return Err(argument(format!("unexpected units arguments\n{HELP}")).into()),
        }
    }
    let target = match target_mib {
        None => units::DEFAULT_TARGET_BYTES,
        Some(value) => value
            .parse::<f64>()
            .ok()
            .filter(|mib| mib.is_finite() && *mib > 0.0)
            .map(|mib| (mib * 1024.0 * 1024.0).round() as u64)
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| argument("--target-mib: expected a positive number of MiB"))?,
    };
    let bytes = std::fs::read(&args[0]).map_err(|e| {
        argument("cannot read request file; check path and permissions").with_cause(e.into())
    })?;
    let input: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| argument("request file is not JSON").with_cause(e.into()))?;
    let mut cache = LayoutCache::default();
    let prepared = if input.get("product").is_some() {
        let request: ProductRequest = serde_json::from_value(input)
            .map_err(|e| argument("invalid product request").with_cause(e.into()))?;
        products::prepare(&request, &mut cache)?
    } else {
        let request: Request = serde_json::from_value(input)
            .map_err(|e| argument("not a Tile-Ripper request").with_cause(e.into()))?;
        acquisition::prepare(&request, &mut cache)?
    };
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for unit in prepared.units(target)? {
        writeln!(out, "{}", serde_json::to_string(&unit)?)?;
    }
    if let Some(path) = grants {
        units::write_grants(Path::new(path), &prepared.unit_grants()?)?;
    }
    Ok(())
}

pub fn run(args: &[String]) -> Result<()> {
    let (grants, input) = match args {
        [input] => (None, input),
        [flag, path, input] if flag == "--grants" => (Some(path), input),
        _ => {
            println!("{HELP}");
            return Ok(());
        }
    };
    if input == "--help" || input == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    let mut worker = units::Worker::new();
    if let Some(path) = grants {
        worker.seed(&units::read_grants(Path::new(path))?);
    }
    if input == "-" {
        return run_stream(&mut worker);
    }
    let text = std::fs::read_to_string(input).map_err(|e| {
        argument("cannot read unit file; check path and permissions").with_cause(e.into())
    })?;
    let unit: units::Unit = serde_json::from_str(text.trim()).map_err(|e| {
        argument("not one work unit; pass a single unit, or use run - for JSON lines")
            .with_cause(e.into())
    })?;
    let receipt = run_one(&mut worker, &unit).map_err(|e| unit_failed(&unit, e))?;
    println!("{}", serde_json::to_string(&receipt)?);
    Ok(())
}

fn run_one(worker: &mut units::Worker, unit: &units::Unit) -> Result<serde_json::Value> {
    let report = worker.prepare(unit)?.execute(|_| Ok(()))?;
    Ok(unit.receipt(&report))
}

/// Run every unit on stdin with one worker, one output line per input unit.
fn run_stream(worker: &mut units::Worker) -> Result<()> {
    let stdout = std::io::stdout();
    let (mut ran, mut failed) = (0usize, 0usize);
    for (index, line) in std::io::stdin().lock().lines().enumerate() {
        let line = line.map_err(|e| {
            argument("cannot read a work unit line from stdin")
                .with_details(serde_json::json!({"line": index + 1}))
                .with_cause(e.into())
        })?;
        if line.trim().is_empty() {
            continue;
        }
        ran += 1;
        let parsed = serde_json::from_str::<units::Unit>(&line)
            .map_err(|e| format!("not a work unit ({e})").into());
        let (mut record, complete) = match parsed {
            Ok(unit) => match run_one(worker, &unit) {
                Ok(receipt) => (receipt, true),
                Err(e) => (units::failure(Some(&unit), e), false),
            },
            Err(e) => (units::failure(None, e), false),
        };
        if !complete {
            failed += 1;
            record["line"] = (index + 1).into();
        }
        writeln!(stdout.lock(), "{}", serde_json::to_string(&record)?)?;
    }
    if failed > 0 {
        return Err(Diagnostic::new(
            "WORK_UNITS_FAILED",
            "units",
            format!("{failed} of {ran} work units failed; see the failure lines on stdout"),
        )
        .with_details(serde_json::json!({"failed": failed, "ran": ran}))
        .into());
    }
    Ok(())
}
