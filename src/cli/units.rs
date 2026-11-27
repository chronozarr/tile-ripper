use std::io::{Read, Write};
use tile_ripper::{
    acquisition,
    cog::LayoutCache,
    products::{self, ProductRequest},
    units, Request, Result,
};

const HELP: &str = r#"tile-ripper units REQUEST.json [--target-mib MIB]
  Prepare the request once and print independent work units, one JSON object
  per line. Each unit pins its sources by ETag and carries their TIFF headers.
  REQUEST.json is a request or a product request; a product request uses its
  credential-free route (Planetary Computer for HLS and Landsat).
  --target-mib MIB  compressed payload per unit, a positive number such as 64 or
                    0.25 (default 64)
tile-ripper run UNIT.json
tile-ripper run -
  Run one work unit (a file, or one unit on stdin) and print its receipt.
  Pixels are decoded and counted, not written: writing belongs to the caller
  of the library API (Prepared::execute or into_stream on prepare_unit).
  Work units need the native COG backend and cover anonymous, local and
  Planetary Computer COG sources. Units carry canonical URLs; the worker signs
  Planetary Computer sources itself. See docs/0005-fleet-work-units.md."#;

pub fn units(args: &[String]) -> Result<()> {
    if args.is_empty() || args.iter().any(|s| s == "--help" || s == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let target = match &args[1..] {
        [] => units::DEFAULT_TARGET_BYTES,
        [flag, value] if flag == "--target-mib" => value
            .parse::<f64>()
            .ok()
            .filter(|mib| mib.is_finite() && *mib > 0.0)
            .map(|mib| (mib * 1024.0 * 1024.0).round() as u64)
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| format!("--target-mib {value}: expected a positive number of MiB"))?,
        _ => return Err(format!("unexpected units arguments\n{HELP}").into()),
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
    Ok(())
}

pub fn run(args: &[String]) -> Result<()> {
    let [input] = args else {
        println!("{HELP}");
        return Ok(());
    };
    if input == "--help" || input == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    let text = if input == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        text
    } else {
        std::fs::read_to_string(input)?
    };
    let unit: units::Unit = serde_json::from_str(text.trim())
        .map_err(|e| format!("{input}: not one work unit ({e}); pass a single JSONL line"))?;
    let report = acquisition::prepare_unit(&unit)?.execute(|_| Ok(()))?;
    println!("{}", serde_json::to_string(&unit.receipt(&report))?);
    Ok(())
}
