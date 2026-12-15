//! Prometheus metrics on their own port (RGIS_METRICS_ADDR), off the public ingress. Labels are
//! fixed sets or project layer names: client input as a label would mint unlimited series.
//! Per-file and per-layer labels only with RGIS_METRICS_DETAIL=1: × pods (and HPA pod churn)
//! a deployment with hundreds of files and layers gets most of its series from them. Off, `file`
//! is the FlatGeobuf's folder and `layer` the project.

use std::sync::LazyLock;
use std::time::Duration;

use prometheus::{
    Histogram, HistogramVec, IntCounter, IntCounterVec, IntGauge, histogram_opts,
    register_histogram, register_histogram_vec, register_int_counter, register_int_counter_vec,
    register_int_gauge,
};

/// RGIS_METRICS_DETAIL=1 (or true): label remote reads by file and renders by layer, not by
/// folder and project.
static DETAIL: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("RGIS_METRICS_DETAIL").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
});

const REQUEST_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
];

static REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_requests_total",
        "OWS requests by service, request and HTTP status",
        &["service", "request", "status"]
    )
    .expect("static metric")
});
static REQUEST_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        histogram_opts!(
            "rgis_request_duration_seconds",
            "OWS request duration",
            REQUEST_BUCKETS.to_vec()
        ),
        &["service", "request"]
    )
    .expect("static metric")
});
static RESPONSE_BYTES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_response_bytes_total",
        "Response body bytes",
        &["service", "request"]
    )
    .expect("static metric")
});
static IN_FLIGHT: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!("rgis_requests_in_flight", "OWS requests being handled")
        .expect("static metric")
});
static OVERRUNS: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "rgis_request_overruns_total",
        "Clients answered 504 while their render thread kept running"
    )
    .expect("static metric")
});

static MEMORY_SHEDS: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "rgis_memory_shed_total",
        "Memory-guard episodes: RSS near the limit, in-flight requests answered 503"
    )
    .expect("static metric")
});
static MEMORY_SHED_REQUESTS: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "rgis_memory_shed_requests_total",
        "Requests answered 503 by the memory guard"
    )
    .expect("static metric")
});

// Counters, not a histogram: a topo deployment has hundreds of layers, and buckets × layers
// is real series load. Sum and count give the average, which is what finds the slow layer.
static LAYER_SECONDS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_layer_render_microseconds_total",
        "Time reading and drawing each layer",
        &["layer"]
    )
    .expect("static metric")
});
static LAYER_RENDERS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_layer_renders_total",
        "Renders of each layer",
        &["layer"]
    )
    .expect("static metric")
});
static LAYER_FEATURES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_layer_features_total",
        "Features drawn per vector layer",
        &["layer"]
    )
    .expect("static metric")
});
static GATE_WAIT: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(histogram_opts!(
        "rgis_render_gate_wait_seconds",
        "Time waiting for RGIS_RENDER_BUDGET_MPX",
        vec![0.001, 0.01, 0.1, 0.5, 1.0, 5.0, 15.0, 60.0]
    ))
    .expect("static metric")
});

static REMOTE_REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_remote_requests_total",
        "HTTP attempts on remote files: ok, retry (failed, will retry), error (gave up)",
        &["result", "file"]
    )
    .expect("static metric")
});
/// Bytes read from remote files: with GCS this is the egress bill. Rasters are not in it (GDAL
/// reads /vsigs/ itself); this is rGIS's own reader: FlatGeobuf, projects.
static REMOTE_BYTES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_remote_bytes_total",
        "Bytes fetched from remote files by rGIS's reader (FlatGeobuf, projects; not GDAL rasters)",
        &["file"]
    )
    .expect("static metric")
});
/// What the decoders read from remote files (cache hits included): fetched / logical per file
/// shows over-reading (> 1: whole 256 KB blocks for a few features) or cache reuse (< 1).
static REMOTE_LOGICAL_BYTES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_remote_logical_bytes_total",
        "Bytes the decoders read from remote files, from cache or network",
        &["file"]
    )
    .expect("static metric")
});
static BLOCKS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_block_cache_requests_total",
        "Remote-file block cache lookups",
        &["result"]
    )
    .expect("static metric")
});
// Resolved once: the block read path is hot enough to skip the label lookup.
static BLOCK_HIT: LazyLock<IntCounter> = LazyLock::new(|| BLOCKS.with_label_values(&["hit"]));
static BLOCK_MISS: LazyLock<IntCounter> = LazyLock::new(|| BLOCKS.with_label_values(&["miss"]));
static BLOCK_BYTES: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!("rgis_block_cache_bytes", "Bytes held in the block cache")
        .expect("static metric")
});

static RASTER_BLOCKS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_raster_block_cache_total",
        "Raster input blocks: hit = shared with another layer/request (raster::input_block)",
        &["result"]
    )
    .expect("static metric")
});

/// SERVICE as a label: client input, so anything unknown collapses to `other`.
fn service_label(service: &str) -> &'static str {
    match service {
        "WMS" => "WMS",
        "WFS" => "WFS",
        "" => "none",
        _ => "other",
    }
}

/// REQUEST as a label: client input, so anything unknown collapses to `other`.
fn request_label(request: &str) -> &'static str {
    const KNOWN: [&str; 7] = [
        "GetCapabilities",
        "GetMap",
        "GetFeatureInfo",
        "GetLegendGraphic",
        "GetStyles",
        "GetFeature",
        "DescribeFeatureType",
    ];
    if request.is_empty() {
        return "none";
    }
    KNOWN
        .into_iter()
        .find(|k| k.eq_ignore_ascii_case(request))
        .unwrap_or("other")
}

/// Counts a request as in flight until dropped, panics included.
pub struct InFlight(());

pub fn in_flight() -> InFlight {
    IN_FLIGHT.inc();
    InFlight(())
}

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT.dec();
        crate::alloc::request_done();
    }
}

/// Requests being handled now.
pub fn in_flight_now() -> i64 {
    IN_FLIGHT.get()
}

pub fn request(service: &str, request: &str, status: u16, took: Duration, bytes: usize) {
    let (service, request) = (service_label(service), request_label(request));
    REQUESTS
        .with_label_values(&[service, request, status.to_string().as_str()])
        .inc();
    REQUEST_SECONDS
        .with_label_values(&[service, request])
        .observe(took.as_secs_f64());
    RESPONSE_BYTES
        .with_label_values(&[service, request])
        .inc_by(bytes as u64);
}

pub fn memory_shed() {
    MEMORY_SHEDS.inc();
}

pub fn memory_shed_request() {
    MEMORY_SHED_REQUESTS.inc();
}

pub fn overrun() {
    OVERRUNS.inc();
}

pub fn layer_rendered(layer: &str, features: usize, took: Duration) {
    let project;
    let layer = if *DETAIL {
        layer
    } else {
        project = crate::server::current_project();
        project.as_str()
    };
    LAYER_SECONDS
        .with_label_values(&[layer])
        .inc_by(took.as_micros() as u64);
    LAYER_RENDERS.with_label_values(&[layer]).inc();
    if features > 0 {
        LAYER_FEATURES
            .with_label_values(&[layer])
            .inc_by(features as u64);
    }
}

// PNG output split into its two CPU steps: un-premultiplying the pixmap and deflate. With
// rgis_layer_render_microseconds_total this shows how much of a GetMap is encoding.
static PNG_ENCODE: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_png_encode_microseconds_total",
        "Time encoding PNG responses, by step (unpremultiply, deflate)",
        &["step"]
    )
    .expect("static metric")
});

static EMPTY_IMAGES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "rgis_empty_images_total",
        "GetMap responses with nothing drawn (cached empty PNG, X-Empty-Image)"
    )
    .expect("static metric")
});

pub fn empty_image() {
    EMPTY_IMAGES.inc();
}

// Render phases outside the per-layer timer (wall time on the request thread): label registration
// per layer, label placement + drawing (PAL), scaling to the requested size. With
// rgis_layer_render_microseconds_total and rgis_png_encode_microseconds_total this splits a GetMap.
static RENDER_PHASE: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "rgis_render_phase_microseconds_total",
        "Time in render phases outside the layer timer (label_register, labels, scale)",
        &["phase"]
    )
    .expect("static metric")
});

pub fn render_phase(phase: &str, took: Duration) {
    RENDER_PHASE
        .with_label_values(&[phase])
        .inc_by(took.as_micros() as u64);
}

pub fn png_encoded(unpremultiply: Duration, deflate: Duration) {
    PNG_ENCODE
        .with_label_values(&["unpremultiply"])
        .inc_by(unpremultiply.as_micros() as u64);
    PNG_ENCODE
        .with_label_values(&["deflate"])
        .inc_by(deflate.as_micros() as u64);
}

pub fn gate_waited(took: Duration) {
    GATE_WAIT.observe(took.as_secs_f64());
}

/// `file` label of a remote URL: the FlatGeobuf's file name (a few hundred at most) or, without
/// RGIS_METRICS_DETAIL, its folder (`<folder>/`), `project` for project files, else `other`.
pub fn remote_file_label(url: &str) -> String {
    file_label(url, *DETAIL)
}

pub(crate) fn file_label(url: &str, detail: bool) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".fgb") {
        if detail {
            name.to_string()
        } else {
            // Parent folder; bucket-root files (or a bare name) are `/`.
            let mut segs = path.rsplit('/').skip(1);
            match (segs.next(), segs.next()) {
                (Some(dir), Some(_)) if !dir.is_empty() && !dir.contains(':') => format!("{dir}/"),
                _ => "/".into(),
            }
        }
    } else if lower.ends_with(".qgs") || lower.ends_with(".qlr") || lower.ends_with(".qgz") {
        "project".into()
    } else {
        "other".into()
    }
}

/// `result`: ok, retry or error.
pub fn remote_request(result: &'static str, file: &str) {
    REMOTE_REQUESTS.with_label_values(&[result, file]).inc();
}

pub fn remote_bytes(n: usize, file: &str) {
    REMOTE_BYTES.with_label_values(&[file]).inc_by(n as u64);
}

/// The logical-bytes counter of one file, resolved once: the read path is hot (every decoder
/// read), so it must not do a label lookup per call.
pub fn remote_logical_counter(file: &str) -> IntCounter {
    REMOTE_LOGICAL_BYTES.with_label_values(&[file])
}

pub fn block_lookup(hit: bool) {
    if hit { &BLOCK_HIT } else { &BLOCK_MISS }.inc();
}

pub fn raster_block_cache(hit: bool) {
    RASTER_BLOCKS
        .with_label_values(&[if hit { "hit" } else { "miss" }])
        .inc();
}

pub fn block_cache_size(bytes: usize) {
    BLOCK_BYTES.set(bytes as i64);
}

/// The metrics endpoint: `GET /metrics` in Prometheus text format.
pub fn router() -> axum::Router {
    axum::Router::new().route(
        "/metrics",
        axum::routing::get(|| async {
            use axum::response::IntoResponse;
            match prometheus::TextEncoder::new().encode_to_string(&prometheus::gather()) {
                Ok(text) => ([("content-type", prometheus::TEXT_FORMAT)], text).into_response(),
                Err(e) => {
                    tracing::warn!("metrics encoding failed: {e}");
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_input_never_becomes_a_label() {
        assert_eq!(request_label("getmap"), "GetMap");
        assert_eq!(request_label("GETMAP"), "GetMap");
        assert_eq!(request_label("x'; DROP"), "other");
        assert_eq!(request_label(""), "none");
        assert_eq!(service_label("WMS"), "WMS");
        assert_eq!(service_label("<script>"), "other");
        assert_eq!(service_label(""), "none");
    }

    #[test]
    fn file_label_detail_only_on_request() {
        let u = "https://example.org/bucket/roads/roads_major.fgb?x=1";
        assert_eq!(file_label(u, true), "roads_major.fgb");
        assert_eq!(file_label(u, false), "roads/");
        assert_eq!(
            file_label("https://example.org/bucket/top.fgb", false),
            "bucket/"
        );
        assert_eq!(file_label("top.fgb", false), "/");
        assert_eq!(
            file_label("https://example.org/projects/water.qgs", false),
            "project"
        );
        assert_eq!(file_label("https://h/x.tif", true), "other");
    }
}
