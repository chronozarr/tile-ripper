use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tile_ripper::{stack, Result};
const HELP: &str = r#"tile-ripper stack INPUT.zarr OUTPUT.zarr [--chunk-edge N]
tile-ripper stack INPUT.zarr --plan
  Stack a completed fetch output: observations of one collection on one exact
  native grid, dtype, nodata and calibration share a [time, band, y, x] axis.
  No resampling, mosaic or composite; ambiguous series are refused with reasons.
  --plan          print stack keys, refusals and calibration breaks; write nothing
  --chunk-edge N  spatial chunk edge of the new store (default 512)
  The input is never modified. See docs/0004-same-grid-time-stacking.md."#;
pub fn run(args: &[String]) -> Result<()> {
    if args.is_empty() || args.iter().any(|s| s == "--help" || s == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let input = Path::new(&args[0]);
    if args[1..] == ["--plan"] {
        println!("{}", serde_json::to_string_pretty(&stack::plan(input)?)?);
        return Ok(());
    }
    let (output, chunk_edge) = match &args[1..] {
        [output] => (output, stack::DEFAULT_CHUNK_EDGE),
        [output, flag, n] if flag == "--chunk-edge" => (
            output,
            n.parse()
                .map_err(|e| format!("--chunk-edge {n}: expected a positive integer ({e})"))?,
        ),
        _ => return Err(format!("unexpected stack arguments {:?}\n{HELP}", &args[1..]).into()),
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    ctrlc::set_handler(move || flag.store(true, Ordering::Release))?;
    let manifest = stack::write(input, Path::new(output), chunk_edge, cancelled)?;
    println!("{}", serde_json::to_string_pretty(&manifest)?);
    Ok(())
}
