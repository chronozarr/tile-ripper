//! Python binding for Tile-Ripper work units.
//!
//! A driver calls `units(request)` once and queues the returned JSON strings.
//! A worker keeps one `Worker` and calls `stream(unit)` for each unit it takes;
//! the stream yields decoded chunks as numpy arrays and exposes the unit's
//! receipt once every chunk has been delivered and the sources revalidated.
use engine::{
    acquisition,
    cog::LayoutCache,
    products::{self, ProductRequest},
    stream::{ChunkStream, StreamOptions},
    units, Pixels, Request,
};
use numpy::{ndarray::Array2, IntoPyArray};
use pyo3::{create_exception, exceptions::PyException, prelude::*, types::PyString};
use std::sync::Mutex;

create_exception!(
    tile_ripper,
    Error,
    PyException,
    "A request, unit or acquisition failed. The message is the engine's error with URLs removed."
);

type EngineError = Box<dyn std::error::Error + Send + Sync>;

/// The Python exception for an engine failure, with the same scrubbed message
/// `tile-ripper run -` prints for a failed unit.
fn error(unit: Option<&units::Unit>, e: EngineError) -> PyErr {
    let record = units::failure(unit, e);
    Error::new_err(record["error"].as_str().unwrap_or_default().to_owned())
}

fn json_to_python(py: Python<'_>, value: &serde_json::Value) -> PyResult<Py<PyAny>> {
    let text = serde_json::to_string(value).map_err(|e| error(None, e.into()))?;
    Ok(py.import("json")?.call_method1("loads", (text,))?.unbind())
}

/// Prepare `request` once and split it into work units of about `target_mib`
/// MiB of compressed payload each.
///
/// `request` is a dict or a JSON string holding a request or a product
/// request (a `product` key selects the product route). Each unit is returned
/// as one JSON string, identical to a line of `tile-ripper units`. Units are
/// bound to their content by hash: pass them on unchanged.
#[pyfunction(name = "units")]
#[pyo3(signature = (request, target_mib = 64.0))]
fn split(py: Python<'_>, request: &Bound<'_, PyAny>, target_mib: f64) -> PyResult<Vec<String>> {
    let target = Some(target_mib)
        .filter(|mib| mib.is_finite() && *mib > 0.0)
        .map(|mib| (mib * 1024.0 * 1024.0).round() as u64)
        .filter(|bytes| *bytes > 0)
        .ok_or_else(|| {
            Error::new_err(format!(
                "target_mib {target_mib}: expected a positive number of MiB"
            ))
        })?;
    let text = match request.cast::<PyString>() {
        Ok(text) => text.to_str()?.to_owned(),
        Err(_) => py
            .import("json")?
            .call_method1("dumps", (request,))?
            .extract()?,
    };
    py.detach(|| {
        let input: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("request: not JSON ({e})"))?;
        let mut cache = LayoutCache::default();
        let prepared = if input.get("product").is_some() {
            let request: ProductRequest = serde_json::from_value(input)
                .map_err(|e| format!("request: invalid product request ({e})"))?;
            products::prepare(&request, &mut cache)?
        } else {
            let request: Request = serde_json::from_value(input)
                .map_err(|e| format!("request: not a Tile-Ripper request ({e})"))?;
            acquisition::prepare(&request, &mut cache)?
        };
        prepared
            .units(target)?
            .iter()
            .map(|unit| serde_json::to_string(unit).map_err(EngineError::from))
            .collect::<Result<Vec<_>, EngineError>>()
    })
    .map_err(|e| error(None, e))
}

/// Runs many work units in one process. Planetary Computer grants and HTTP
/// connections are kept across units, so create one per process.
#[pyclass(module = "tile_ripper")]
struct Worker {
    inner: Mutex<units::Worker>,
}

#[pymethods]
impl Worker {
    #[new]
    fn new() -> Self {
        Self {
            inner: Mutex::new(units::Worker::new()),
        }
    }

    /// Start one unit and return an iterator over its chunks. Chunks are
    /// provisional until the iterator is exhausted and `receipt` is set.
    fn stream(&self, py: Python<'_>, unit: &str) -> PyResult<UnitStream> {
        let unit: units::Unit = serde_json::from_str(unit.trim())
            .map_err(|e| error(None, format!("not a work unit ({e})").into()))?;
        let stream = py
            .detach(|| {
                let mut worker = self
                    .inner
                    .lock()
                    .map_err(|_| "worker is unusable after a panic in another unit")?;
                worker.prepare(&unit)?.into_stream(StreamOptions::default())
            })
            .map_err(|e| error(Some(&unit), e))?;
        Ok(UnitStream {
            unit,
            stream: Mutex::new(Some(stream)),
            receipt: Mutex::new(None),
        })
    }
}

/// Chunks of one unit, in delivery order. After the last chunk the sources
/// are checked again; only then is `receipt` set. A failure raises
/// `tile_ripper.Error` and ends the stream.
#[pyclass(module = "tile_ripper")]
struct UnitStream {
    unit: units::Unit,
    stream: Mutex<Option<ChunkStream>>,
    receipt: Mutex<Option<serde_json::Value>>,
}

enum Step {
    Chunk(Box<engine::Chunk>),
    Done(Option<serde_json::Value>),
}

#[pymethods]
impl UnitStream {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&self, py: Python<'_>) -> PyResult<Option<Chunk>> {
        let step = py
            .detach(|| -> Result<Step, EngineError> {
                let mut slot = self
                    .stream
                    .lock()
                    .map_err(|_| "unit stream is unusable after a panic")?;
                let Some(stream) = slot.as_mut() else {
                    return Ok(Step::Done(None));
                };
                match stream.next() {
                    Some(Ok(chunk)) => Ok(Step::Chunk(Box::new(chunk))),
                    Some(Err(e)) => {
                        slot.take();
                        Err(e)
                    }
                    None => {
                        let report = slot.take().map(ChunkStream::finish).transpose()?;
                        Ok(Step::Done(report.map(|r| self.unit.receipt(&r))))
                    }
                }
            })
            .map_err(|e| error(Some(&self.unit), e))?;
        match step {
            Step::Chunk(chunk) => Chunk::new(py, *chunk).map(Some),
            Step::Done(receipt) => {
                if let Some(receipt) = receipt {
                    *self
                        .receipt
                        .lock()
                        .map_err(|_| Error::new_err("unit stream receipt lock poisoned"))? =
                        Some(receipt);
                }
                Ok(None)
            }
        }
    }

    /// The unit's receipt as a dict, the same record `tile-ripper run` prints;
    /// None until every chunk has been delivered and the sources revalidated.
    #[getter]
    fn receipt(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        let receipt = self
            .receipt
            .lock()
            .map_err(|_| Error::new_err("unit stream receipt lock poisoned"))?;
        receipt
            .as_ref()
            .map(|value| json_to_python(py, value))
            .transpose()
    }
}

/// One decoded chunk. `array` has shape (window height, window width) and the
/// engine's dtype; `window` is in source pixels of the asset.
#[pyclass(module = "tile_ripper", frozen, get_all)]
struct Chunk {
    array: Py<PyAny>,
    node_id: usize,
    asset_id: String,
    datetime: Option<String>,
    variable: Py<PyAny>,
    indices: Vec<usize>,
    window: Py<PyAny>,
    transform: (f64, f64, f64, f64, f64, f64),
    crs: String,
    nodata: Option<f64>,
    scale: Option<f64>,
    offset: Option<f64>,
    coordinates: Option<(Vec<f64>, Vec<f64>)>,
}

impl Chunk {
    fn new(py: Python<'_>, chunk: engine::Chunk) -> PyResult<Self> {
        let shape = (chunk.window.height, chunk.window.width);
        let mismatch = |e| Error::new_err(format!("chunk pixels do not fit its window ({e})"));
        // The decoded Vec becomes the numpy array's buffer; nothing is copied.
        let array = match chunk.pixels {
            Pixels::UInt8(v) => Array2::from_shape_vec(shape, v)
                .map_err(mismatch)?
                .into_pyarray(py)
                .into_any(),
            Pixels::Int8(v) => Array2::from_shape_vec(shape, v)
                .map_err(mismatch)?
                .into_pyarray(py)
                .into_any(),
            Pixels::UInt16(v) => Array2::from_shape_vec(shape, v)
                .map_err(mismatch)?
                .into_pyarray(py)
                .into_any(),
            Pixels::Int16(v) => Array2::from_shape_vec(shape, v)
                .map_err(mismatch)?
                .into_pyarray(py)
                .into_any(),
            Pixels::UInt32(v) => Array2::from_shape_vec(shape, v)
                .map_err(mismatch)?
                .into_pyarray(py)
                .into_any(),
            Pixels::Float32(v) => Array2::from_shape_vec(shape, v)
                .map_err(mismatch)?
                .into_pyarray(py)
                .into_any(),
            Pixels::Float64(v) => Array2::from_shape_vec(shape, v)
                .map_err(mismatch)?
                .into_pyarray(py)
                .into_any(),
        };
        let variable = serde_json::to_value(&chunk.variable).map_err(|e| error(None, e.into()))?;
        let window = serde_json::to_value(&chunk.window).map_err(|e| error(None, e.into()))?;
        let [a, b, c, d, e, f] = chunk.transform;
        Ok(Self {
            array: array.unbind(),
            node_id: chunk.node_id,
            asset_id: chunk.asset_id,
            datetime: chunk.datetime,
            variable: json_to_python(py, &variable)?,
            indices: chunk.indices,
            window: json_to_python(py, &window)?,
            transform: (a, b, c, d, e, f),
            crs: chunk.crs,
            nodata: chunk.nodata,
            scale: chunk.scale,
            offset: chunk.offset,
            coordinates: chunk.coordinates,
        })
    }
}

#[pymodule]
fn tile_ripper(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(split, m)?)?;
    m.add_class::<Worker>()?;
    m.add_class::<UnitStream>()?;
    m.add_class::<Chunk>()?;
    m.add("Error", m.py().get_type::<Error>())?;
    Ok(())
}
