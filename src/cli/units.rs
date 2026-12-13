use std::io::{BufRead, Write};
use std::path::Path;
use tile_ripper::{
    acquisition,
    cog::LayoutCache,
    products::{self, ProductRequest},
    units, Request, Result,
};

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
            _ => return Err(format!("unexpected units arguments\n{HELP}").into()),
        };
        match (flags.next(), slot.is_some()) {
            (Some(value), false) => *slot = Some(value),
            _ => return Err(format!("unexpected units arguments\n{HELP}").into()),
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
            .ok_or_else(|| format!("--target-mib {value}: expected a positive number of MiB"))?,
    };
    let input: serde_json::Value = serde_json::from_slice(&std::fs::read(&args[0])?)
        .map_err(|e| format!("{}: not JSON ({e})", args[0]))?;
    let mut cache = LayoutCache::default();
    let prepared = if input.get("product").is_some() {
        let request: ProductRequest = serde_json::from_value(input)
            .map_err(|e| format!("{}: invalid product request ({e})", args[0]))?;
        products::prepare(&request, &mut cache)?
    } else {
        let request: Request = serde_json::from_value(input)
            .map_err(|e| format!("{}: not a Tile-Ripper request ({e})", args[0]))?;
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
    let text = std::fs::read_to_string(input).map_err(|e| format!("{input}: cannot read ({e})"))?;
    let unit: units::Unit = serde_json::from_str(text.trim()).map_err(|e| {
        format!("{input}: not one work unit ({e}); pass a single unit, or use run - for JSON lines")
    })?;
    println!("{}", serde_json::to_string(&run_one(&mut worker, &unit)?)?);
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
        let line = line.map_err(|e| format!("stdin line {}: cannot read ({e})", index + 1))?;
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
        return Err(format!(
            "{failed} of {ran} work units failed; see the failure lines on stdout"
        )
        .into());
    }
    Ok(())
}
