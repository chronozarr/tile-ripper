use std::io::{Read, Write};
use tile_ripper::{acquisition, cog::LayoutCache, units, Request, Result};

const HELP: &str = r#"tile-ripper units REQUEST.json [--target-mib N]
  Prepare the request once and print independent work units, one JSON object
  per line. Each unit pins its sources by ETag and carries their TIFF headers.
  --target-mib N  compressed payload per unit (default 64)
tile-ripper run UNIT.json
tile-ripper run -
  Run one work unit (a file, or one unit on stdin) and print its receipt.
  Pixels are decoded and counted, not written: writing belongs to the caller
  of the library API (Prepared::execute or into_stream on prepare_unit).
  Work units need the native COG backend and cover anonymous or local COG
  sources. See docs/0005-fleet-work-units.md."#;

pub fn units(args: &[String]) -> Result<()> {
    if args.is_empty() || args.iter().any(|s| s == "--help" || s == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let target = match &args[1..] {
        [] => units::DEFAULT_TARGET_BYTES,
        [flag, value] if flag == "--target-mib" => value
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .and_then(|n| n.checked_mul(1024 * 1024))
            .ok_or_else(|| format!("--target-mib {value}: expected a positive integer"))?,
        _ => return Err(format!("unexpected units arguments\n{HELP}").into()),
    };
    let request: Request = serde_json::from_slice(&std::fs::read(&args[0])?)
        .map_err(|e| format!("{}: not a Tile-Ripper request ({e})", args[0]))?;
    let prepared = acquisition::prepare(&request, &mut LayoutCache::default())?;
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
