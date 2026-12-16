//! Vector data providers (the subset of QGIS's `ogr` provider we support):
//! FlatGeobuf (local or `/vsicurl/` over HTTP range requests), GeoPackage,
//! ESRI Shapefile and GeoJSON.

use std::collections::HashMap;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use flatgeobuf::packed_r_tree::PackedRTree;
use flatgeobuf::{ColumnType, FallibleStreamingIterator, FeatureProperties, FgbReader};
use geo_types::{
    Coord, Geometry, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon,
};
use geozero::{ColumnValue, PropertyProcessor, ToGeo};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::expression::Attrs;
use crate::geom::{Rect, bbox};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FieldKind {
    Int,
    Real,
    Bool,
    Date,
    DateTime,
    String,
}

impl FieldKind {
    pub fn xsd(&self) -> &'static str {
        match self {
            FieldKind::Int => "long",
            FieldKind::Real => "double",
            FieldKind::Bool => "boolean",
            FieldKind::Date => "date",
            FieldKind::DateTime => "dateTime",
            FieldKind::String => "string",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Field {
    pub name: String,
    pub kind: FieldKind,
}

#[derive(Debug, Clone)]
pub struct Feature {
    pub fid: i64,
    pub geometry: Option<Geometry<f64>>,
    pub attrs: Attrs,
}

enum FgbSource {
    File(PathBuf),
    Http(Arc<HttpFile>),
}

struct GpkgSource {
    path: PathBuf,
    table: String,
    geom_col: String,
    fid_col: String,
    rtree: Option<String>,
    subset: Option<String>,
}

enum Kind {
    Fgb(FgbSource),
    Gpkg(GpkgSource),
    Pg(crate::postgis::PgSource),
    Memory(Vec<(Rect, Feature)>),
}

pub struct Provider {
    kind: Kind,
    pub fields: Vec<Field>,
    pub description: String,
    /// Data extent in the layer CRS (QgsVectorDataProvider::extent).
    pub extent: Option<Rect>,
    /// The datasource's `subset=` (OGR attribute filter) for sources without SQL.
    filter: Option<crate::expression::Expr>,
}

/// Parsed OGR datasource string: `path|layername=x|subset=…` or `GPKG:path:layer`.
struct Uri {
    path: String,
    layer: Option<String>,
    subset: Option<String>,
}

fn parse_uri(ds: &str) -> Uri {
    if let Some(rest) = ds.strip_prefix("GPKG:")
        && let Some((p, l)) = rest.rsplit_once(':')
    {
        return Uri {
            path: p.into(),
            layer: Some(l.into()),
            subset: None,
        };
    }
    let mut parts = ds.split('|');
    let path = parts.next().unwrap_or("").to_string();
    let mut uri = Uri {
        path,
        layer: None,
        subset: None,
    };
    for p in parts {
        match p.split_once('=') {
            Some(("layername", v)) => uri.layer = Some(v.to_string()),
            Some(("subset", v)) => uri.subset = Some(v.to_string()).filter(|s| !s.is_empty()),
            _ => {}
        }
    }
    uri
}

impl Provider {
    /// Its remote file changed since open (see HttpFile::etag): reopen to read the new version.
    pub fn is_stale(&self) -> bool {
        matches!(&self.kind, Kind::Fgb(FgbSource::Http(f)) if f.is_stale())
    }

    pub fn open(base_dir: &Path, provider_key: &str, datasource: &str) -> Result<Provider> {
        if provider_key == "postgres" {
            let (pg, fields, description) = crate::postgis::PgSource::open(datasource)?;
            return Ok(Provider {
                kind: Kind::Pg(pg),
                fields,
                description,
                extent: None,
                filter: None,
            });
        }
        if provider_key != "ogr" {
            bail!("provider '{provider_key}' is not supported (only 'ogr' and 'postgres')");
        }
        let uri = parse_uri(datasource);
        let mut p = Self::open_uri(base_dir, &uri)?;
        // QgsOgrProvider::setSubsetString → OGR_L_SetAttributeFilter. GeoPackage applies it
        // in SQL; the other sources filter here.
        if !matches!(p.kind, Kind::Gpkg(_)) {
            p.filter =
                uri.subset
                    .as_deref()
                    .and_then(|s| match crate::expression::Expr::parse(s) {
                        Ok(e) => Some(e),
                        Err(e) => {
                            tracing::warn!("subset '{s}' not supported ({e}); ignored");
                            None
                        }
                    });
        }
        Ok(p)
    }

    fn open_uri(base_dir: &Path, uri: &Uri) -> Result<Provider> {
        if let Some(obj) = uri.path.strip_prefix("/vsigs/") {
            let file = HttpFile::shared_vsigs(obj)?;
            let (fields, extent) = fgb_header(&mut HttpReader::new(file.clone()))?;
            return Ok(Provider {
                filter: None,
                kind: Kind::Fgb(FgbSource::Http(file)),
                fields,
                extent,
                description: format!("FlatGeobuf on GCS /vsigs/{obj}"),
            });
        }
        if let Some(url) = uri.path.strip_prefix("/vsicurl/") {
            let file = HttpFile::shared(url)?;
            let (fields, extent) = fgb_header(&mut HttpReader::new(file.clone()))?;
            return Ok(Provider {
                filter: None,
                kind: Kind::Fgb(FgbSource::Http(file)),
                fields,
                extent,
                description: format!("FlatGeobuf over HTTP {url}"),
            });
        }
        let mut path = PathBuf::from(&uri.path);
        if path.is_relative() {
            path = base_dir.join(path);
        }
        if !path.exists() {
            bail!("data source not found: {}", path.display());
        }
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "fgb" => {
                let (fields, extent) =
                    fgb_header(&mut BufReader::new(std::fs::File::open(&path)?))?;
                Ok(Provider {
                    filter: None,
                    kind: Kind::Fgb(FgbSource::File(path.clone())),
                    fields,
                    extent,
                    description: format!("FlatGeobuf {}", path.display()),
                })
            }
            "gpkg" => open_gpkg(path, uri.layer.clone(), uri.subset.clone()),
            "shp" => open_shapefile(&path),
            "geojson" | "json" => open_geojson(&path),
            "csv" => open_csv(&path),
            other => bail!("unsupported OGR format '.{other}' ({})", path.display()),
        }
    }

    /// Features intersecting `bbox` (in layer CRS), or all features.
    pub fn features(&self, bbox_filter: Option<Rect>) -> Result<Vec<Feature>> {
        self.features_where(bbox_filter, None)
    }

    /// Features in `bbox_filter` whose attributes pass `keep` (and the layer subset). FlatGeobuf
    /// checks `keep` right after decoding properties, so rejected features skip geometry decoding.
    pub fn features_where(
        &self,
        bbox_filter: Option<Rect>,
        keep: Option<&dyn Fn(&Attrs) -> bool>,
    ) -> Result<Vec<Feature>> {
        let started = std::time::Instant::now();
        let out = match &self.kind {
            Kind::Fgb(FgbSource::File(p)) => fgb_features(
                BufReader::new(std::fs::File::open(p)?),
                bbox_filter,
                &self.fields,
                keep,
                None,
            ),
            Kind::Fgb(FgbSource::Http(f)) => {
                // Index levels are fetched at once (small); the selected features go into a
                // plan the reader fetches a window at a time as decoding reaches them.
                let plan = Arc::new(Mutex::new(ReadPlan::default()));
                let prefetch = |ranges: &[(u64, u64)], starts: &[u64]| {
                    if starts.is_empty() {
                        f.prefetch(ranges);
                    } else {
                        let mut p = plan.lock();
                        p.ranges = ranges.iter().copied().collect();
                        p.starts = starts.iter().copied().collect();
                    }
                };
                fgb_features(
                    HttpReader::with_plan(f.clone(), plan.clone()),
                    bbox_filter,
                    &self.fields,
                    keep,
                    Some(&prefetch),
                )
            }
            Kind::Gpkg(g) => gpkg_features(g, &self.fields, bbox_filter),
            Kind::Pg(p) => p.features(bbox_filter, keep),
            Kind::Memory(all) => Ok(all
                .iter()
                .filter(|(r, _)| bbox_filter.is_none_or(|b| b.intersects(r)))
                .map(|(_, f)| f.clone())
                .collect()),
        }?;
        let out: Vec<Feature> = match &self.filter {
            Some(e) => out.into_iter().filter(|f| e.matches(&f.attrs)).collect(),
            None => out,
        };
        let out: Vec<Feature> = match keep {
            Some(k) => out.into_iter().filter(|f| k(&f.attrs)).collect(),
            None => out,
        };
        // OGR's rectangle spatial filter is exact (OGRLayer::FilterGeometry): a feature whose
        // bbox touches the rectangle but whose geometry does not is not returned. QGIS's
        // postgres provider renders with the bbox test (&&) only.
        let out = match bbox_filter.filter(|_| !matches!(self.kind, Kind::Pg(_))) {
            Some(b) => out
                .into_iter()
                .filter(|f| match &f.geometry {
                    Some(g) => {
                        b.contains_rect(&crate::geom::bbox(g))
                            || crate::geom::clip_to_rect(g, &b).is_some()
                    }
                    None => true,
                })
                .collect(),
            None => out,
        };
        debug!(
            "{}: {} features in {:?}",
            self.description,
            out.len(),
            started.elapsed()
        );
        Ok(out)
    }
}

// ---------------------------------------------------------------- FlatGeobuf

struct Props<'a>(&'a mut Attrs);

impl PropertyProcessor for Props<'_> {
    fn property(&mut self, _i: usize, name: &str, v: &ColumnValue) -> geozero::error::Result<bool> {
        let value = match v {
            ColumnValue::Byte(x) => json!(x),
            ColumnValue::UByte(x) => json!(x),
            ColumnValue::Bool(x) => json!(x),
            ColumnValue::Short(x) => json!(x),
            ColumnValue::UShort(x) => json!(x),
            ColumnValue::Int(x) => json!(x),
            ColumnValue::UInt(x) => json!(x),
            ColumnValue::Long(x) => json!(x),
            ColumnValue::ULong(x) => json!(x),
            ColumnValue::Float(x) => json!(x),
            ColumnValue::Double(x) => json!(x),
            ColumnValue::String(s) | ColumnValue::DateTime(s) => json!(s),
            ColumnValue::Json(s) => serde_json::from_str(s).unwrap_or_else(|_| json!(s)),
            ColumnValue::Binary(_) => Value::Null,
        };
        self.0.insert(name.to_string(), value);
        Ok(false)
    }
}

fn fgb_header<R: Read>(r: &mut R) -> Result<(Vec<Field>, Option<Rect>)> {
    let reader = FgbReader::open(r).context("invalid FlatGeobuf file")?;
    let header = reader.header();
    let extent = header
        .envelope()
        .filter(|e| e.len() >= 4)
        .map(|e| Rect::new(e.get(0), e.get(1), e.get(2), e.get(3)))
        .filter(|r| !r.is_empty());
    let fields = header
        .columns()
        .map(|cols| {
            cols.iter()
                .map(|c| Field {
                    name: c.name().to_string(),
                    kind: match c.type_() {
                        ColumnType::Bool => FieldKind::Bool,
                        ColumnType::Float | ColumnType::Double => FieldKind::Real,
                        ColumnType::String | ColumnType::Json | ColumnType::Binary => {
                            FieldKind::String
                        }
                        ColumnType::DateTime => FieldKind::DateTime,
                        _ => FieldKind::Int,
                    },
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((fields, extent))
}

/// PackedRTree::stream_search (same breadth-first order, so the same hit list), except that
/// each level's nodes are prefetched in one parallel round first: the crate reads node by
/// node, one request per index block it reaches. `r` is at the start of the index.
fn index_search<R: Read + Seek>(
    r: &mut R,
    num_items: usize,
    node_size: u16,
    b: &Rect,
    prefetch: Option<&Prefetch>,
) -> Result<Vec<flatgeobuf::packed_r_tree::SearchResultItem>> {
    const ITEM: u64 = 40; // min_x, min_y, max_x, max_y: f64; offset: u64
    let ns = node_size as usize;
    // generate_level_bounds: node ranges per level, leaves first (stored root first); at
    // least one level above the leaves, even for a single feature.
    let mut sizes = vec![num_items];
    loop {
        let n = sizes.last().expect("non-empty").div_ceil(ns);
        sizes.push(n);
        if n == 1 {
            break;
        }
    }
    let num_nodes: usize = sizes.iter().sum();
    let mut levels = Vec::with_capacity(sizes.len());
    let mut end = num_nodes;
    for n in &sizes {
        levels.push(end - n..end);
        end -= n;
    }
    let base = r.stream_position()?;
    let leaf_start = levels[0].start;
    let mut nodes = vec![0usize]; // first item of each node to visit on this level
    let mut hits = vec![];
    let mut buf = vec![];
    for level in (0..levels.len()).rev() {
        let span = |n: usize| (n, (n + ns).min(levels[level].end));
        if let Some(prefetch) = prefetch {
            let mut ranges: Vec<(u64, u64)> = vec![];
            for &n in &nodes {
                let (a, z) = span(n);
                let (a, z) = (base + a as u64 * ITEM, base + z as u64 * ITEM - 1);
                match ranges.last_mut() {
                    Some(last) if a <= last.1 + 1 => last.1 = z,
                    _ => ranges.push((a, z)),
                }
            }
            prefetch(&ranges, &[]);
        }
        let mut next = vec![];
        for &n in &nodes {
            let (a, z) = span(n);
            buf.resize((z - a) * ITEM as usize, 0);
            r.seek(SeekFrom::Start(base + a as u64 * ITEM))?;
            r.read_exact(&mut buf)?;
            for (i, item) in buf.as_chunks::<{ ITEM as usize }>().0.iter().enumerate() {
                let f = |k: usize| {
                    f64::from_le_bytes(item[k * 8..k * 8 + 8].try_into().expect("8 bytes"))
                };
                // NodeItem::intersects (inclusive)
                if f(2) < b.xmin || f(3) < b.ymin || f(0) > b.xmax || f(1) > b.ymax {
                    continue;
                }
                let offset = u64::from_le_bytes(item[32..40].try_into().expect("8 bytes")) as usize;
                if level == 0 {
                    hits.push(flatgeobuf::packed_r_tree::SearchResultItem {
                        offset,
                        index: a + i - leaf_start,
                    });
                } else {
                    next.push(offset);
                }
            }
        }
        nodes = next;
        if nodes.is_empty() {
            break;
        }
    }
    r.seek(SeekFrom::Start(base + num_nodes as u64 * ITEM))?;
    Ok(hits)
}

/// Fetches byte ranges (inclusive) of a remote file ahead of reading them, given the
/// offsets where the selected features start.
type Prefetch<'a> = dyn Fn(&[(u64, u64)], &[u64]) + 'a;

fn memory_extent(all: &[(Rect, Feature)]) -> Option<Rect> {
    let mut e = Rect::empty();
    for (r, _) in all {
        e.union(r);
    }
    (!e.is_empty()).then_some(e)
}

fn fgb_features<R: Read + Seek>(
    mut r: R,
    filter: Option<Rect>,
    fields: &[Field],
    keep: Option<&dyn Fn(&Attrs) -> bool>,
    prefetch: Option<&Prefetch>,
) -> Result<Vec<Feature>> {
    let (count, indexed) = {
        let reader = FgbReader::open(&mut r)?;
        let h = reader.header();
        (h.features_count() as usize, h.index_node_size() > 0)
    };
    let mut out = vec![];
    let mut push = |fid: usize, f: &flatgeobuf::FgbFeature| -> Result<()> {
        let mut attrs = Attrs::default();
        for fl in fields {
            attrs.insert(fl.name.clone(), Value::Null);
        }
        f.process_properties(&mut Props(&mut attrs))?;
        if keep.is_some_and(|k| !k(&attrs)) {
            return Ok(());
        }
        out.push(Feature {
            fid: fid as i64,
            geometry: f.to_geo().ok(),
            attrs,
        });
        Ok(())
    };
    match filter {
        Some(b) if indexed && count > 0 => {
            // The reader is positioned right after the header: search the packed R-tree
            // ourselves to learn feature numbers (= OGR FIDs), then stream the same
            // selection through FgbReader::select_bbox (identical, offset-ordered list).
            let header_end = r.stream_position()?;
            let hits = index_search(&mut r, count, PackedRTree::DEFAULT_NODE_SIZE, &b, prefetch)?;
            // Remote files: the index says where every selected feature is, so fetch those
            // bytes in parallel up front instead of one range request at a time while decoding.
            if let Some(prefetch) = prefetch
                && !hits.is_empty()
            {
                let data_start = header_end
                    + PackedRTree::index_size(count, PackedRTree::DEFAULT_NODE_SIZE) as u64;
                // A feature's size is only in its own prefix: allow 64 KB after the last one of
                // a run; consecutive hits less than 256 KB apart share a run.
                const TAIL: u64 = 64 * 1024;
                // select_bbox reads at the start of the feature data before seeking to the
                // hits: fetch that block in the same round instead of one after.
                let mut ranges: Vec<(u64, u64)> = vec![(data_start, data_start)];
                for h in &hits {
                    let start = data_start + h.offset as u64;
                    match ranges.last_mut() {
                        Some(last) if start <= last.1 + 256 * 1024 => {
                            last.1 = last.1.max(start + TAIL)
                        }
                        _ => ranges.push((start, start + TAIL)),
                    }
                }
                let starts: Vec<u64> = hits.iter().map(|h| data_start + h.offset as u64).collect();
                prefetch(&ranges, &starts);
            }
            r.seek(SeekFrom::Start(0))?;
            let mut it = FgbReader::open(&mut r)?.select_bbox(b.xmin, b.ymin, b.xmax, b.ymax)?;
            let mut ids = hits.iter().map(|h| h.index);
            while let Some(f) = it.next()? {
                if crate::alloc::under_pressure() {
                    anyhow::bail!("shed under memory pressure");
                }
                push(
                    ids.next()
                        .ok_or_else(|| anyhow!("FlatGeobuf index mismatch"))?,
                    f,
                )?;
            }
        }
        _ => {
            r.seek(SeekFrom::Start(0))?;
            let mut it = FgbReader::open(&mut r)?.select_all()?;
            let mut i = 0;
            while let Some(f) = it.next()? {
                if crate::alloc::under_pressure() {
                    anyhow::bail!("shed under memory pressure");
                }
                let keep = match (filter, f.to_geo()) {
                    (Some(b), Ok(g)) => bbox(&g).intersects(&b),
                    _ => true,
                };
                if keep {
                    push(i, f)?;
                }
                i += 1;
            }
        }
    }
    Ok(out)
}

// ------------------------------------------------- HTTP range reads (/vsicurl/)

const BLOCK: u64 = 256 * 1024;
/// Largest read-ahead: 16 blocks = 4 MB per request.
const MAX_READAHEAD_BLOCKS: u64 = 16;

/// Gaps between attempts of a remote read; three retries like the image's
/// GDAL_HTTP_MAX_RETRY, so vector and raster reads ride out the same GCS hiccups.
#[cfg(not(test))]
const RETRY_BACKOFF: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(3),
];
#[cfg(test)]
const RETRY_BACKOFF: [Duration; 3] = [Duration::from_millis(1); 3];

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest silence on a connection. A gap between reads, not a total: a 4 MB read-ahead may
/// legitimately take a while, a stalled socket otherwise blocks its render thread for good.
#[cfg(not(test))]
const READ_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const READ_TIMEOUT: Duration = Duration::from_millis(200);

/// Idle keep-alive sockets kept per host (RGIS_HTTP_MAX_IDLE, default 32). Only matters for
/// HTTP/1.1 hosts: HTTP/2 (GCS) multiplexes every read on one connection.
fn max_idle() -> usize {
    std::env::var("RGIS_HTTP_MAX_IDLE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(32)
}

fn build_http_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("rGIS/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .pool_max_idle_per_host(max_idle())
        // HTTP/2 via ALPN (GCS offers h2; plain-http test servers stay on 1.1). Over HTTP/1.1
        // each in-flight range GET held its own socket: INFLIGHT_MB 192 = up to 768 per seed pod,
        // ~420 open/pod + ~2 reconnects/s in prod 2026-12-16, idle cap or not.
        // Adaptive windows: fixed 64 KB stream windows would throttle 4 MB read-aheads.
        .http2_adaptive_window(true)
        // One connection carries all reads: notice a dead one in ~30 s, not per-read timeouts.
        .http2_keep_alive_interval(Duration::from_secs(20))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .build()
}

/// One client (= one connection pool) per process; a client per open file kept a pool per file.
#[cfg(not(test))]
fn http_client() -> Result<reqwest::Client> {
    static CLIENT: LazyLock<std::result::Result<reqwest::Client, String>> =
        LazyLock::new(|| build_http_client().map_err(|e| format!("{e:#}")));
    CLIENT
        .clone()
        .map_err(|e| anyhow!("cannot build http client: {e}"))
}

/// Tests: fresh per call, each #[tokio::test] has its own runtime and pooled sockets die with it.
#[cfg(test)]
fn http_client() -> Result<reqwest::Client> {
    Ok(build_http_client()?)
}

/// A delay stretched by up to 50 %, so reads that failed together don't retry together.
fn jittered(d: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |t| t.subsec_nanos());
    d + d.mul_f64((nanos % 1000) as f64 / 2000.0)
}

/// What GCS's retry guidance lists: rate limits and server-side failures. Anything else
/// (403, 404) answers the same next time.
fn transient_status(s: reqwest::StatusCode) -> bool {
    matches!(s.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
}

/// A remote file response, body read straight into BLOCK-sized buffers: block reads go into the
/// cache without a whole-body buffer and a copy of it (2x the response, 4 MB contiguous each).
struct Fetched {
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    body: Vec<Vec<u8>>,
}

impl Fetched {
    fn len(&self) -> usize {
        self.body.iter().map(Vec::len).sum()
    }

    /// The body in one buffer (projects, small reads).
    fn into_bytes(self) -> Vec<u8> {
        self.body.concat()
    }
}

/// GET with a retry per `backoff` entry on transport errors (resets mid-body included) and
/// transient statuses, while `deadline` allows. `get` builds every attempt anew: GOOG1 signs
/// the Date header. Answers success or 304; anything else is an error.
async fn fetch(
    get: impl Fn() -> reqwest::RequestBuilder,
    url: &str,
    backoff: &[Duration],
    deadline: Option<Instant>,
) -> Result<Fetched> {
    async fn attempt(req: reqwest::RequestBuilder) -> reqwest::Result<Fetched> {
        let mut resp = req.send().await?;
        let (status, headers) = (resp.status(), resp.headers().clone());
        // Error bodies stay unread: they would count as egress and say nothing we log.
        let mut body: Vec<Vec<u8>> = vec![];
        if status.is_success() {
            let mut left = resp.content_length();
            while let Some(chunk) = resp.chunk().await? {
                let mut c = &chunk[..];
                while !c.is_empty() {
                    if body.last().is_none_or(|b| b.len() == BLOCK as usize) {
                        // Sized to what is still coming: a short last block wastes nothing.
                        let cap = left.map_or(BLOCK, |l| l.clamp(1, BLOCK)) as usize;
                        body.push(Vec::with_capacity(cap));
                    }
                    let b = body.last_mut().expect("pushed above");
                    let n = (BLOCK as usize - b.len()).min(c.len());
                    b.extend_from_slice(&c[..n]);
                    c = &c[n..];
                    left = left.map(|l| l.saturating_sub(n as u64));
                }
            }
        }
        Ok(Fetched {
            status,
            headers,
            body,
        })
    }
    let file = crate::metrics::remote_file_label(url);
    let mut waits = backoff.iter();
    loop {
        let error = match attempt(get()).await {
            Ok(f) if f.status.is_success() || f.status == reqwest::StatusCode::NOT_MODIFIED => {
                crate::metrics::remote_request("ok", &file);
                crate::metrics::remote_bytes(f.len(), &file);
                return Ok(f);
            }
            // Only block reads send If-Match: the object was overwritten since open.
            Ok(f) if f.status == reqwest::StatusCode::PRECONDITION_FAILED => {
                crate::metrics::remote_request("error", &file);
                return Err(ObjectChanged(url.to_string()).into());
            }
            Ok(f) if !transient_status(f.status) => {
                crate::metrics::remote_request("error", &file);
                bail!("HTTP {} from {url}", f.status);
            }
            Ok(f) => anyhow!("HTTP {} from {url}", f.status),
            Err(e) if e.is_builder() => {
                crate::metrics::remote_request("error", &file);
                return Err(e.into());
            }
            Err(e) => e.into(),
        };
        let wait = waits
            .next()
            .map(|d| jittered(*d))
            .filter(|w| deadline.is_none_or(|d| Instant::now() + *w < d));
        let Some(wait) = wait else {
            crate::metrics::remote_request("error", &file);
            return Err(error);
        };
        crate::metrics::remote_request("retry", &file);
        warn!("{error:#}; retrying in {wait:?}");
        tokio::time::sleep(wait).await;
    }
}

/// Blocks of all remote files, evicted LRU beyond RGIS_HTTP_CACHE_MB (default 256). One
/// process-wide budget: a per-file cap grows with the number of files opened.
struct BlockCache {
    /// Block → (data, stamp of its newest entry in `order`).
    blocks: HashMap<(u64, u64), (Arc<Vec<u8>>, u64)>,
    /// Eviction queue; entries whose stamp is no longer the block's are stale and skipped.
    order: std::collections::VecDeque<((u64, u64), u64)>,
    tick: u64,
    bytes: usize,
    budget: usize,
}

impl BlockCache {
    /// A cached block. Hits re-queue it after aging a quarter of the cache (second chance without a
    /// push per read): FIFO evicted every file's FlatGeobuf root index blocks first, though every
    /// request reads them.
    fn get(&mut self, key: (u64, u64)) -> Option<Arc<Vec<u8>>> {
        let refresh_after = (self.budget as u64 / BLOCK / 4).max(1);
        let tick = self.tick;
        let (data, stamp) = self.blocks.get_mut(&key)?;
        let data = data.clone();
        if *stamp + refresh_after < tick {
            *stamp = tick + 1;
            self.tick += 1;
            self.order.push_back((key, tick + 1));
            // Below budget nothing pops stale entries: drop them once they dominate.
            if self.order.len() > 2 * self.blocks.len() + 1024 {
                let blocks = &self.blocks;
                self.order
                    .retain(|(k, st)| blocks.get(k).is_some_and(|(_, s)| s == st));
            }
        }
        Some(data)
    }

    fn contains(&self, key: (u64, u64)) -> bool {
        self.blocks.contains_key(&key)
    }

    /// Store a block (kept as is when already cached), then evict down to the budget.
    fn insert(&mut self, key: (u64, u64), data: Arc<Vec<u8>>) {
        if self.blocks.contains_key(&key) {
            return;
        }
        self.tick += 1;
        self.bytes += data.len();
        self.blocks.insert(key, (data, self.tick));
        self.order.push_back((key, self.tick));
        while self.bytes > self.budget {
            let Some((k, stamp)) = self.order.pop_front() else {
                break;
            };
            if self.blocks.get(&k).is_some_and(|(_, s)| *s == stamp)
                && let Some((b, _)) = self.blocks.remove(&k)
            {
                self.bytes -= b.len();
            }
        }
    }
}

static BLOCK_CACHE: LazyLock<Mutex<BlockCache>> = LazyLock::new(|| {
    let mb = std::env::var("RGIS_HTTP_CACHE_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(256);
    Mutex::new(BlockCache {
        blocks: HashMap::new(),
        order: Default::default(),
        tick: 0,
        bytes: 0,
        budget: mb << 20,
    })
});

static NEXT_FILE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

static IO_RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("vsicurl")
        .enable_all()
        .build()
        .expect("io runtime")
});

/// A remote file read with HTTP Range requests and an in-memory block cache,
/// shared by all requests (the equivalent of GDAL's /vsicurl/). One per object version
/// (HttpFile::shared): layers reading the same file share its cached blocks.
pub struct HttpFile {
    url: String,
    len: u64,
    client: reqwest::Client,
    /// Key of this file's blocks in BLOCK_CACHE.
    id: u64,
    /// GCS canonical resource (`/bucket/object`) when requests are HMAC-signed (/vsigs/).
    gcs_resource: Option<String>,
    /// rgis_remote_logical_bytes_total{file} for this file, resolved once (hot read path).
    logical: prometheus::IntCounter,
    /// Version probed at open, sent as If-Match on block reads: an object overwritten in place
    /// answers 412 instead of new bytes at the old header's offsets (garbage FlatGeobuf decodes,
    /// multi-GB allocations; prod seed OOMs 2026-12-15). Weak ETags can't If-Match: None.
    etag: Option<String>,
    /// Set on a 412: the object changed since open. MapLayer::provider reopens on it.
    stale: std::sync::atomic::AtomicBool,
}

/// A remote object changed since it was opened (If-Match → 412). Never ignored as a rendering
/// error: a tile without the layer would be cached.
#[derive(Debug)]
pub struct ObjectChanged(pub String);

impl std::fmt::Display for ObjectChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} changed since it was opened", self.0)
    }
}

impl std::error::Error for ObjectChanged {}

/// Whether `e` (anywhere in its chain) is an ObjectChanged.
pub fn is_object_changed(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<ObjectChanged>())
}

/// Open remote files by (URL, ETag or length): the topo projects point dozens of layers at the
/// same FlatGeobuf (one per subset), and a file each cached the same index blocks once per
/// layer. Weak, so a file still goes (blocks freed) with the last layer using it.
static OPEN_FILES: LazyLock<Mutex<HashMap<(String, String), std::sync::Weak<HttpFile>>>> =
    LazyLock::new(Default::default);

/// Bytes of remote reads in flight and not yet in the block cache, process-wide
/// (RGIS_HTTP_INFLIGHT_MB, default 64). The block budget only counts cached blocks: without
/// this, concurrent renders each holding 8 x 4 MB bodies went GBs past it.
static INFLIGHT: LazyLock<Arc<tokio::sync::Semaphore>> = LazyLock::new(|| {
    let mb = std::env::var("RGIS_HTTP_INFLIGHT_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(64);
    Arc::new(tokio::sync::Semaphore::new(inflight_blocks(mb) as usize))
});

/// The in-flight budget in blocks, never below one maximal read.
fn inflight_blocks(mb: u64) -> u64 {
    ((mb << 20) / BLOCK).max(MAX_READAHEAD_BLOCKS)
}

/// A share of INFLIGHT for `blocks` blocks, waiting at most until `deadline`.
async fn inflight_permit(
    blocks: u64,
    deadline: Option<Instant>,
) -> Result<tokio::sync::OwnedSemaphorePermit> {
    let n = blocks.clamp(1, MAX_READAHEAD_BLOCKS) as u32;
    let acquire = INFLIGHT.clone().acquire_many_owned(n);
    let permit = match deadline {
        Some(d) => tokio::time::timeout_at(d.into(), acquire)
            .await
            .map_err(|_| anyhow!("request timed out waiting for remote read capacity"))?,
        None => acquire.await,
    };
    permit.map_err(|_| anyhow!("remote read capacity closed"))
}

/// GDAL's /vsigs/ HMAC credentials (GS_ACCESS_KEY_ID / GS_SECRET_ACCESS_KEY), if set.
static GCS_HMAC: LazyLock<Option<(String, String)>> = LazyLock::new(|| {
    Some((
        std::env::var("GS_ACCESS_KEY_ID").ok()?,
        std::env::var("GS_SECRET_ACCESS_KEY").ok()?,
    ))
});

/// URL and canonical resource of a /vsigs/ path (`bucket/object`), at CPL_GS_ENDPOINT.
fn gcs_location(path: &str) -> Result<(String, String)> {
    let (bucket, object) = path
        .split_once('/')
        .ok_or_else(|| anyhow!("/vsigs/{path}: no object key"))?;
    let object: Vec<String> = object
        .split('/')
        .map(|s| urlencoding::encode(s).into_owned())
        .collect();
    let resource = format!("/{bucket}/{}", object.join("/"));
    let endpoint = std::env::var("CPL_GS_ENDPOINT")
        .unwrap_or_else(|_| "https://storage.googleapis.com/".into());
    Ok((
        format!("{}{}", endpoint.trim_end_matches('/'), resource),
        resource,
    ))
}

/// A GET, signed like GDAL's /vsigs/ with HMAC keys (legacy GOOG1 scheme: HMAC-SHA1 over
/// "GET\n\n\n<Date>\n<resource>"); unsigned without keys or resource.
fn gcs_get(client: &reqwest::Client, url: &str, resource: Option<&str>) -> reqwest::RequestBuilder {
    let mut req = client.get(url);
    let Some(resource) = resource else { return req };
    let Some((key, secret)) = GCS_HMAC.as_ref() else {
        // GDAL_HTTP_HEADERS ("Name: value", one per line), e.g. a Bearer token.
        for line in std::env::var("GDAL_HTTP_HEADERS")
            .unwrap_or_default()
            .split(['\r', '\n'])
        {
            if let Some((k, v)) = line.split_once(':') {
                req = req.header(k.trim(), v.trim());
            }
        }
        return req;
    };
    use base64::Engine;
    use hmac::{KeyInit, Mac};
    let date = httpdate::fmt_http_date(std::time::SystemTime::now());
    let mut mac = hmac::Hmac::<sha1::Sha1>::new_from_slice(secret.as_bytes())
        .expect("HMAC takes any key length");
    mac.update(format!("GET\n\n\n{date}\n{resource}").as_bytes());
    let signature = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    req.header("Date", date)
        .header("Authorization", format!("GOOG1 {key}:{signature}"))
}

/// A /vsigs/ object only if its ETag differs from `etag` (If-None-Match; GCS answers 304
/// when unchanged → Ok(None)). Returns the content and its ETag.
pub fn fetch_vsigs_if_changed(
    path: &str,
    etag: Option<&str>,
) -> Result<Option<(Vec<u8>, Option<String>)>> {
    let (url, resource) = gcs_location(path)?;
    let client = http_client()?;
    let etag = etag.map(str::to_string);
    let deadline = crate::server::deadline();
    run(async move {
        let get = || {
            let req = gcs_get(&client, &url, Some(&resource));
            match &etag {
                Some(e) => req.header("If-None-Match", e),
                None => req,
            }
        };
        let f = fetch(get, &url, &RETRY_BACKOFF, deadline).await?;
        if f.status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(None);
        }
        let etag = f
            .headers
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Ok(Some((f.into_bytes(), etag)))
    })
    .with_context(|| format!("cannot read /vsigs/{path}"))
}

/// Start a background task on the I/O runtime (postgres connection drivers).
pub(crate) fn spawn_io(fut: impl std::future::Future<Output = ()> + Send + 'static) {
    IO_RUNTIME.spawn(fut);
}

/// Run async HTTP work from synchronous provider code on a dedicated runtime.
pub(crate) fn run<T: Send + 'static>(
    fut: impl std::future::Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    IO_RUNTIME.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.recv().map_err(|_| anyhow!("http task aborted"))?
}

impl HttpFile {
    #[cfg(test)]
    fn open(url: &str) -> Result<HttpFile> {
        let (len, etag) = Self::probe(&http_client()?, url, None)?;
        Ok(Self::new(url, len, None, etag))
    }

    /// The open file for a URL (shared, see OPEN_FILES).
    fn shared(url: &str) -> Result<Arc<HttpFile>> {
        Self::shared_with(url, None)
    }

    /// GCS object `bucket/object` (GDAL /vsigs/), shared.
    fn shared_vsigs(path: &str) -> Result<Arc<HttpFile>> {
        let (url, resource) = gcs_location(path)?;
        Self::shared_with(&url, Some(resource))
    }

    /// Probe the object, then reuse the open file for that URL and version (ETag, else length:
    /// a republished object gets fresh blocks) or open it.
    fn shared_with(url: &str, gcs_resource: Option<String>) -> Result<Arc<HttpFile>> {
        let (len, etag) = Self::probe(&http_client()?, url, gcs_resource.as_deref())?;
        let key = (
            url.to_string(),
            etag.clone().unwrap_or_else(|| len.to_string()),
        );
        let mut open = OPEN_FILES.lock();
        if let Some(f) = open
            .get(&key)
            .and_then(std::sync::Weak::upgrade)
            .filter(|f| !f.is_stale())
        {
            debug!("reusing open {url}");
            return Ok(f);
        }
        open.retain(|_, w| w.strong_count() > 0);
        let f = Arc::new(Self::new(url, len, gcs_resource, etag));
        open.insert(key, Arc::downgrade(&f));
        info!("opened {url} ({len} bytes)");
        Ok(f)
    }

    fn new(url: &str, len: u64, gcs_resource: Option<String>, etag: Option<String>) -> HttpFile {
        HttpFile {
            url: url.to_string(),
            len,
            client: http_client().expect("client built in probe"),
            id: NEXT_FILE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            gcs_resource,
            logical: crate::metrics::remote_logical_counter(&crate::metrics::remote_file_label(
                url,
            )),
            etag: etag.filter(|e| !e.starts_with("W/")),
            stale: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The object changed since this file was opened (a block read got 412).
    pub fn is_stale(&self) -> bool {
        self.stale.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Length and ETag of a remote object (a 1-byte range read).
    fn probe(
        client: &reqwest::Client,
        url: &str,
        gcs_resource: Option<&str>,
    ) -> Result<(u64, Option<String>)> {
        let (c, u, r) = (
            client.clone(),
            url.to_string(),
            gcs_resource.map(str::to_string),
        );
        let deadline = crate::server::deadline();
        run(async move {
            let get = || gcs_get(&c, &u, r.as_deref()).header("Range", "bytes=0-0");
            let f = fetch(get, &u, &RETRY_BACKOFF, deadline).await?;
            let total = f
                .headers
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next())
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or_else(|| anyhow!("{u} does not support HTTP range requests"))?;
            let etag = f
                .headers
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            Ok((total, etag))
        })
        .with_context(|| format!("cannot open {url}"))
    }

    /// GET blocks `first`..`first + count` into the cache, holding a share of INFLIGHT until
    /// they are in it. Returns the first block.
    async fn fetch_into_cache(
        c: reqwest::Client,
        u: String,
        r: Option<String>,
        (id, len, etag): (u64, u64, Option<String>),
        (first, count): (u64, u64),
        backoff: &'static [Duration],
        deadline: Option<Instant>,
    ) -> Result<Arc<Vec<u8>>> {
        let _permit = inflight_permit(count, deadline).await?;
        let start = first * BLOCK;
        let end = ((first + count) * BLOCK).min(len) - 1;
        let range = format!("bytes={start}-{end}");
        // GOOG1 signs neither header (as If-None-Match for projects).
        let get = || {
            let req = gcs_get(&c, &u, r.as_deref()).header("Range", &range);
            match &etag {
                Some(e) => req.header("If-Match", e),
                None => req,
            }
        };
        let f = fetch(get, &u, backoff, deadline).await?;
        let mut cache = BLOCK_CACHE.lock();
        let mut head = None;
        for (i, b) in f.body.into_iter().enumerate() {
            let b = Arc::new(b);
            if i == 0 {
                head = Some(b.clone());
            }
            cache.insert((id, first + i as u64), b);
        }
        crate::metrics::block_cache_size(cache.bytes);
        head.ok_or_else(|| anyhow!("empty range response for {u}"))
    }

    /// Prefetch FlatGeobuf features at `starts` (byte offsets) through `ranges` that guess their
    /// ends, then the rest of any longer feature (its size prefix is cached by then) in one more
    /// parallel round, not a miss each while decoding.
    fn prefetch_features(&self, ranges: &[(u64, u64)], starts: &[u64]) {
        self.prefetch(ranges);
        let tails: Vec<(u64, u64)> = {
            let mut c = BLOCK_CACHE.lock();
            starts
                .iter()
                .filter_map(|&at| {
                    let mut size = [0u8; 4];
                    for (i, b) in size.iter_mut().enumerate() {
                        let p = at + i as u64;
                        *b = *c.get((self.id, p / BLOCK))?.get((p % BLOCK) as usize)?;
                    }
                    let end = at + 4 + u32::from_le_bytes(size) as u64 - 1;
                    Some((at, end.min(self.len.max(1) - 1)))
                })
                .collect()
        };
        self.prefetch(&tails);
    }

    /// Fetch the uncached blocks covering `ranges`: consecutive ones in one request (up to
    /// MAX_READAHEAD_BLOCKS), at most 8 requests at a time per call and INFLIGHT overall, each
    /// into the cache as it arrives. Best effort; a failed run is left to the on-demand read.
    fn prefetch(&self, ranges: &[(u64, u64)]) {
        let last_block = (self.len.max(1) - 1) / BLOCK;
        let mut runs: Vec<(u64, u64)> = vec![]; // (first block, count)
        {
            let cache = BLOCK_CACHE.lock();
            let mut wanted: Vec<u64> = ranges
                .iter()
                .flat_map(|&(a, b)| {
                    (a / BLOCK)..=(b.min(self.len.max(1) - 1) / BLOCK).min(last_block)
                })
                .filter(|n| !cache.contains((self.id, *n)))
                .collect();
            wanted.sort_unstable();
            wanted.dedup();
            for n in wanted {
                match runs.last_mut() {
                    Some((first, count))
                        if *first + *count == n && *count < MAX_READAHEAD_BLOCKS =>
                    {
                        *count += 1
                    }
                    _ => runs.push((n, 1)),
                }
            }
        }
        if runs.is_empty() {
            return;
        }
        let started = std::time::Instant::now();
        let n_runs = runs.len();
        let (c, u, r, file) = (
            self.client.clone(),
            self.url.clone(),
            self.gcs_resource.clone(),
            (self.id, self.len, self.etag.clone()),
        );
        let deadline = crate::server::deadline();
        let _ = run(async move {
            let limit = Arc::new(tokio::sync::Semaphore::new(8));
            let mut set = tokio::task::JoinSet::new();
            for run in runs {
                let (c, u, r, limit, file) =
                    (c.clone(), u.clone(), r.clone(), limit.clone(), file.clone());
                set.spawn(async move {
                    let _permit = limit.acquire_owned().await.ok()?;
                    // No retries: the on-demand read retries what this leaves behind (a 412
                    // there marks the file stale).
                    Self::fetch_into_cache(c, u, r, file, run, &[], deadline)
                        .await
                        .ok()
                });
            }
            while set.join_next().await.is_some() {}
            Ok(())
        });
        debug!(
            "vsicurl: prefetched {n_runs} range(s) of {} in {:?}",
            self.url,
            started.elapsed()
        );
    }

    /// Block `n`, fetched on a miss. `ra` is the reader's sequential-read state: (block after
    /// its last fetch, blocks per request).
    fn block(&self, n: u64, ra: &mut (u64, u64)) -> Result<Arc<Vec<u8>>> {
        let cached = BLOCK_CACHE.lock().get((self.id, n));
        crate::metrics::block_lookup(cached.is_some());
        if let Some(b) = cached {
            return Ok(b);
        }
        // A miss right after the previous fetch is a sequential scan (FlatGeobuf bbox features are
        // contiguous): double the request up to 4 MB, as GDAL's /vsicurl/; else a lookup, one
        // block. One request per 256 KB took minutes for a 200 km view of a national file at GCS
        // latency.
        ra.1 = if n == ra.0 {
            (ra.1 * 2).min(MAX_READAHEAD_BLOCKS)
        } else {
            1
        };
        let last_block = (self.len - 1) / BLOCK;
        let mut count = 1;
        {
            let cache = BLOCK_CACHE.lock();
            while count < ra.1 && n + count <= last_block && !cache.contains((self.id, n + count)) {
                count += 1;
            }
        }
        let (c, u, r, file) = (
            self.client.clone(),
            self.url.clone(),
            self.gcs_resource.clone(),
            (self.id, self.len, self.etag.clone()),
        );
        let deadline = crate::server::deadline();
        let head = run(Self::fetch_into_cache(
            c,
            u,
            r,
            file,
            (n, count),
            &RETRY_BACKOFF,
            deadline,
        ))
        .inspect_err(|e| {
            if is_object_changed(e) {
                self.stale.store(true, std::sync::atomic::Ordering::Relaxed);
                warn!(
                    "{} changed since it was opened; layers using it reopen",
                    self.url
                );
            }
        })?;
        debug!("vsicurl: fetched blocks {n}+{count} of {}", self.url);
        ra.0 = n + count;
        Ok(head)
    }
}

// The last layer using a file is gone (project reload); its blocks go with it.
impl Drop for HttpFile {
    fn drop(&mut self) {
        let mut c = BLOCK_CACHE.lock();
        let c = &mut *c;
        let id = self.id;
        c.order.retain(|(k, _)| k.0 != id);
        let mut freed = 0;
        c.blocks.retain(|k, (b, _)| {
            let keep = k.0 != id;
            if !keep {
                freed += b.len();
            }
            keep
        });
        c.bytes -= freed;
    }
}

/// Feature byte ranges a request is going to read, fetched one window ahead of the decoder
/// (HttpReader::read on a miss) instead of all up front: a wide view of a national file asked
/// for more than the whole block cache, evicted its own blocks and fetched them again.
#[derive(Default)]
struct ReadPlan {
    /// Inclusive byte ranges, ascending.
    ranges: std::collections::VecDeque<(u64, u64)>,
    /// Feature starts, ascending (for the tails of features longer than their range).
    starts: std::collections::VecDeque<u64>,
}

impl ReadPlan {
    /// The planned ranges and feature starts from `pos` on, up to `max` bytes; dropped from
    /// the plan. Ranges ending before `pos` are skipped (already read).
    fn next_window(&mut self, pos: u64, max: u64) -> (Vec<(u64, u64)>, Vec<u64>) {
        while self.ranges.front().is_some_and(|r| r.1 < pos) {
            self.ranges.pop_front();
        }
        let mut out = vec![];
        let mut budget = max.max(1);
        while budget > 0
            && let Some((a, z)) = self.ranges.pop_front()
        {
            let a = a.max(pos);
            let take = (z - a + 1).min(budget);
            out.push((a, a + take - 1));
            budget -= take;
            if a + take <= z {
                self.ranges.push_front((a + take, z));
            }
        }
        let hi = out.last().map_or(0, |r| r.1);
        let mut starts = vec![];
        while let Some(&s) = self.starts.front()
            && s <= hi
        {
            self.starts.pop_front();
            if s >= pos {
                starts.push(s);
            }
        }
        (out, starts)
    }
}

/// Bytes fetched ahead per window: a quarter of the block cache (so a window survives until it
/// is read, with other requests filling the rest), at most 32 MB.
fn plan_window() -> u64 {
    (BLOCK_CACHE.lock().budget as u64 / 4).clamp(BLOCK, 32 << 20)
}

struct HttpReader {
    file: Arc<HttpFile>,
    pos: u64,
    /// Sequential-read state per reader: a shared one mixed up concurrent requests' scans.
    readahead: (u64, u64),
    plan: Option<Arc<Mutex<ReadPlan>>>,
}

impl HttpReader {
    fn new(file: Arc<HttpFile>) -> HttpReader {
        HttpReader {
            file,
            pos: 0,
            readahead: (u64::MAX, 1),
            plan: None,
        }
    }

    fn with_plan(file: Arc<HttpFile>, plan: Arc<Mutex<ReadPlan>>) -> HttpReader {
        HttpReader {
            plan: Some(plan),
            ..Self::new(file)
        }
    }

    /// On a miss inside the plan: fetch its next window from here in parallel.
    fn fetch_planned(&mut self, n: u64) {
        let Some(plan) = &self.plan else { return };
        let (ranges, starts) = plan.lock().next_window(n * BLOCK, plan_window());
        if !ranges.is_empty() && ranges[0].0 / BLOCK == n {
            self.file.prefetch_features(&ranges, &starts);
        } else if !ranges.is_empty() {
            // The miss is outside the plan: put the window back for later.
            let mut p = plan.lock();
            for r in ranges.into_iter().rev() {
                p.ranges.push_front(r);
            }
            for s in starts.into_iter().rev() {
                p.starts.push_front(s);
            }
        }
    }
}

impl Read for HttpReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.file.len || buf.is_empty() {
            return Ok(0);
        }
        let n = self.pos / BLOCK;
        if self.plan.is_some() && !BLOCK_CACHE.lock().contains((self.file.id, n)) {
            self.fetch_planned(n);
        }
        let block = self
            .file
            .block(n, &mut self.readahead)
            .map_err(std::io::Error::other)?;
        let off = (self.pos - n * BLOCK) as usize;
        let len = buf.len().min(block.len() - off);
        buf[..len].copy_from_slice(&block[off..off + len]);
        self.pos += len as u64;
        self.file.logical.inc_by(len as u64);
        Ok(len)
    }
}

impl Seek for HttpReader {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.pos = match pos {
            SeekFrom::Start(p) => p,
            SeekFrom::Current(d) => self.pos.saturating_add_signed(d),
            SeekFrom::End(d) => self.file.len.saturating_add_signed(d),
        };
        Ok(self.pos)
    }
}

// --------------------------------------------------------------- GeoPackage

fn quote(id: &str) -> String {
    format!("\"{}\"", id.replace('"', "\"\""))
}

fn sqlite_kind(decl: &str) -> FieldKind {
    let d = decl.to_ascii_uppercase();
    if d.contains("INT") {
        FieldKind::Int
    } else if d.contains("REAL")
        || d.contains("FLOAT")
        || d.contains("DOUBLE")
        || d.contains("NUMERIC")
    {
        FieldKind::Real
    } else if d.contains("BOOL") {
        FieldKind::Bool
    } else if d == "DATE" {
        FieldKind::Date
    } else if d.contains("DATETIME") {
        FieldKind::DateTime
    } else {
        FieldKind::String
    }
}

fn open_gpkg(path: PathBuf, layer: Option<String>, subset: Option<String>) -> Result<Provider> {
    let db =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let table: String = match layer {
        Some(l) => l,
        None => db.query_row(
            "SELECT table_name FROM gpkg_contents WHERE data_type = 'features' LIMIT 1",
            [],
            |r| r.get(0),
        )?,
    };
    let geom_col: String = db
        .query_row(
            "SELECT column_name FROM gpkg_geometry_columns WHERE table_name = ?1",
            [&table],
            |r| r.get(0),
        )
        .with_context(|| format!("'{table}' is not a feature table in {}", path.display()))?;
    let mut fid_col = "rowid".to_string();
    let mut fields = vec![];
    let mut stmt = db.prepare(&format!("PRAGMA table_info({})", quote(&table)))?;
    let cols = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(5)?,
        ))
    })?;
    for c in cols {
        let (name, decl, pk) = c?;
        if pk == 1 {
            fid_col = name;
        } else if name != geom_col {
            fields.push(Field {
                name,
                kind: sqlite_kind(&decl),
            });
        }
    }
    drop(stmt);
    let rtree_name = format!("rtree_{table}_{geom_col}");
    let rtree = db
        .query_row(
            "SELECT name FROM sqlite_master WHERE name = ?1",
            [&rtree_name],
            |r| r.get::<_, String>(0),
        )
        .ok();
    let extent = db
        .query_row(
            "SELECT min_x, min_y, max_x, max_y FROM gpkg_contents WHERE table_name = ?1",
            [&table],
            |r| Ok(Rect::new(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()
        .filter(|r| !r.is_empty());
    Ok(Provider {
        filter: None,
        extent,
        description: format!("GeoPackage {}|layername={table}", path.display()),
        kind: Kind::Gpkg(GpkgSource {
            path,
            table,
            geom_col,
            fid_col,
            rtree,
            subset,
        }),
        fields,
    })
}

fn gpkg_features(g: &GpkgSource, fields: &[Field], filter: Option<Rect>) -> Result<Vec<Feature>> {
    let db =
        rusqlite::Connection::open_with_flags(&g.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let cols: String = fields
        .iter()
        .map(|f| format!(", {}", quote(&f.name)))
        .collect();
    let mut sql = format!(
        "SELECT {}, {}{cols} FROM {}",
        quote(&g.fid_col),
        quote(&g.geom_col),
        quote(&g.table)
    );
    let mut wheres = vec![];
    if let (Some(b), Some(rt)) = (filter, &g.rtree) {
        wheres.push(format!(
            "{} IN (SELECT id FROM {} WHERE minx <= {} AND maxx >= {} AND miny <= {} AND maxy >= {})",
            quote(&g.fid_col),
            quote(rt),
            b.xmax,
            b.xmin,
            b.ymax,
            b.ymin
        ));
    }
    if let Some(s) = &g.subset {
        // Subset strings come from the (trusted) project file, as in QGIS.
        wheres.push(format!("({s})"));
    }
    if !wheres.is_empty() {
        sql += &format!(" WHERE {}", wheres.join(" AND "));
    }
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    let mut out = vec![];
    while let Some(row) = rows.next()? {
        let geometry = match row.get_ref(1)? {
            rusqlite::types::ValueRef::Blob(b) => geozero::wkb::GpkgWkb(b.to_vec()).to_geo().ok(),
            _ => None,
        };
        if let (Some(b), None, Some(geo)) = (filter, &g.rtree, &geometry)
            && !bbox(geo).intersects(&b)
        {
            continue;
        }
        let mut attrs = Attrs::default();
        for (i, f) in fields.iter().enumerate() {
            use rusqlite::types::ValueRef::*;
            let v = match row.get_ref(i + 2)? {
                Null => Value::Null,
                Integer(n) if f.kind == FieldKind::Bool => json!(n != 0),
                Integer(n) => json!(n),
                Real(x) => json!(x),
                Text(t) => json!(String::from_utf8_lossy(t)),
                Blob(_) => Value::Null,
            };
            attrs.insert(f.name.clone(), v);
        }
        out.push(Feature {
            fid: row.get(0)?,
            geometry,
            attrs,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------- Shapefile

/// Field names and kinds from the dBase header (keeps column order).
fn dbf_fields(path: &Path) -> Result<Vec<Field>> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    if bytes.len() < 32 {
        bail!("{} is not a dBase file", path.display());
    }
    let header_len = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
    let mut out = vec![];
    let mut off = 32;
    while off + 32 <= header_len.min(bytes.len()) && bytes[off] != 0x0D {
        let d = &bytes[off..off + 32];
        let name = String::from_utf8_lossy(&d[..11])
            .trim_end_matches('\0')
            .to_string();
        let kind = match d[11] {
            b'N' if d[17] == 0 => FieldKind::Int,
            b'N' | b'F' | b'B' | b'Y' | b'O' => FieldKind::Real,
            b'I' | b'+' => FieldKind::Int,
            b'L' => FieldKind::Bool,
            b'D' => FieldKind::Date,
            b'T' | b'@' => FieldKind::DateTime,
            _ => FieldKind::String,
        };
        out.push(Field { name, kind });
        off += 32;
    }
    Ok(out)
}

fn open_shapefile(path: &Path) -> Result<Provider> {
    let fields = dbf_fields(&path.with_extension("dbf"))?;
    let mut reader = shapefile::Reader::from_path(path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let mut all = vec![];
    for (i, item) in reader.iter_shapes_and_records().enumerate() {
        let (shape, record) = item?;
        let geometry = Geometry::<f64>::try_from(shape).ok();
        let mut values: HashMap<String, shapefile::dbase::FieldValue> =
            record.into_iter().collect();
        let mut attrs = Attrs::default();
        for f in &fields {
            use shapefile::dbase::FieldValue as F;
            let v = match values.remove(&f.name) {
                Some(F::Character(s)) => s.map(|s| json!(s.trim_end())).unwrap_or(Value::Null),
                Some(F::Numeric(Some(n))) if f.kind == FieldKind::Int => json!(n as i64),
                Some(F::Numeric(n)) => n.map(|n| json!(n)).unwrap_or(Value::Null),
                Some(F::Float(n)) => n.map(|n| json!(n)).unwrap_or(Value::Null),
                Some(F::Logical(b)) => b.map(|b| json!(b)).unwrap_or(Value::Null),
                Some(F::Date(d)) => d
                    .map(|d| json!(format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())))
                    .unwrap_or(Value::Null),
                Some(F::Integer(n)) => json!(n),
                Some(F::Double(n)) | Some(F::Currency(n)) => json!(n),
                Some(F::Memo(s)) => json!(s),
                Some(other) => json!(format!("{other:?}")),
                None => Value::Null,
            };
            attrs.insert(f.name.clone(), v);
        }
        let r = geometry.as_ref().map(bbox).unwrap_or(Rect::empty());
        all.push((
            r,
            Feature {
                fid: i as i64,
                geometry,
                attrs,
            },
        ));
    }
    info!("loaded {} features from {}", all.len(), path.display());
    Ok(Provider {
        filter: None,
        extent: memory_extent(&all),
        kind: Kind::Memory(all),
        fields,
        description: format!("Shapefile {}", path.display()),
    })
}

// ---------------------------------------------------------------------- CSV

/// Split one CSV record (RFC 4180 quoting).
fn csv_fields(line: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let (mut quoted, mut chars) = (false, line.chars().peekable());
    while let Some(c) = chars.next() {
        match (c, quoted) {
            ('"', true) if chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            ('"', _) => quoted = !quoted,
            (',', false) => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// Records of a CSV file; quoted fields may span lines.
fn csv_records(text: &str) -> Vec<Vec<String>> {
    let mut records = vec![];
    let mut pending = String::new();
    for line in text.lines() {
        if !pending.is_empty() {
            pending.push('\n');
        }
        pending.push_str(line.trim_end_matches('\r'));
        if pending.matches('"').count().is_multiple_of(2) {
            records.push(csv_fields(&std::mem::take(&mut pending)));
        }
    }
    records
}

/// GDAL's CSV driver: a `WKT` column becomes the geometry (and stays an attribute),
/// field types come from an optional `.csvt` file (else strings), unnamed columns are
/// `field_N`, and FIDs start at 1.
fn open_csv(path: &Path) -> Result<Provider> {
    use wkt::TryFromWkt;
    let text = std::fs::read_to_string(path)?;
    let mut records = csv_records(&text).into_iter();
    let header = records
        .next()
        .ok_or_else(|| anyhow!("empty CSV {}", path.display()))?;
    let types: Vec<String> = std::fs::read_to_string(path.with_extension("csvt"))
        .ok()
        .and_then(|t| csv_records(&t).into_iter().next())
        .unwrap_or_default();
    let fields: Vec<Field> = header
        .iter()
        .enumerate()
        .map(|(i, n)| Field {
            name: if n.trim().is_empty() {
                format!("field_{}", i + 1)
            } else {
                n.trim().to_string()
            },
            kind: match types.get(i).map(|t| t.trim().to_ascii_lowercase()) {
                Some(t) if t.starts_with("integer") => FieldKind::Int,
                Some(t) if t.starts_with("real") => FieldKind::Real,
                Some(t) if t == "date" => FieldKind::Date,
                Some(t) if t == "datetime" => FieldKind::DateTime,
                _ => FieldKind::String,
            },
        })
        .collect();
    let wkt_col = fields
        .iter()
        .position(|f| f.name.eq_ignore_ascii_case("wkt"));
    let mut all = vec![];
    for (i, rec) in records.enumerate() {
        if rec.len() == 1 && rec[0].is_empty() {
            continue;
        }
        let mut attrs = Attrs::default();
        for (j, f) in fields.iter().enumerate() {
            let raw = rec.get(j).map(|s| s.as_str()).unwrap_or("");
            let v = match f.kind {
                _ if raw.is_empty() => Value::Null,
                FieldKind::Int => raw
                    .trim()
                    .parse::<i64>()
                    .map(|n| json!(n))
                    .unwrap_or(Value::Null),
                FieldKind::Real => raw
                    .trim()
                    .parse::<f64>()
                    .map(|n| json!(n))
                    .unwrap_or(Value::Null),
                _ => json!(raw),
            };
            attrs.insert(f.name.clone(), v);
        }
        let geometry = wkt_col
            .and_then(|c| rec.get(c))
            .filter(|w| !w.trim().is_empty())
            .and_then(|w| Geometry::<f64>::try_from_wkt_str(w).ok());
        let r = geometry.as_ref().map(bbox).unwrap_or(Rect::empty());
        all.push((
            r,
            Feature {
                fid: i as i64 + 1,
                geometry,
                attrs,
            },
        ));
    }
    Ok(Provider {
        filter: None,
        extent: memory_extent(&all),
        kind: Kind::Memory(all),
        fields,
        description: format!("CSV {}", path.display()),
    })
}

// ------------------------------------------------------------------ GeoJSON

fn coord(v: &Value) -> Option<Coord<f64>> {
    let a = v.as_array()?;
    Some(Coord {
        x: a.first()?.as_f64()?,
        y: a.get(1)?.as_f64()?,
    })
}

fn line(v: &Value) -> Option<LineString<f64>> {
    Some(v.as_array()?.iter().filter_map(coord).collect())
}

fn poly(v: &Value) -> Option<Polygon<f64>> {
    let mut rings = v.as_array()?.iter().filter_map(line);
    Some(Polygon::new(rings.next()?, rings.collect()))
}

pub fn geojson_geometry(g: &Value) -> Option<Geometry<f64>> {
    let items = || g.get("coordinates").and_then(|c| c.as_array());
    Some(match g.get("type")?.as_str()? {
        "Point" => Point(coord(g.get("coordinates")?)?).into(),
        "LineString" => line(g.get("coordinates")?)?.into(),
        "Polygon" => poly(g.get("coordinates")?)?.into(),
        "MultiPoint" => MultiPoint(
            items()?
                .iter()
                .filter_map(|v| coord(v).map(Point))
                .collect(),
        )
        .into(),
        "MultiLineString" => MultiLineString(items()?.iter().filter_map(line).collect()).into(),
        "MultiPolygon" => MultiPolygon(items()?.iter().filter_map(poly).collect()).into(),
        "GeometryCollection" => Geometry::GeometryCollection(
            g.get("geometries")?
                .as_array()?
                .iter()
                .filter_map(geojson_geometry)
                .collect(),
        ),
        _ => return None,
    })
}

fn open_geojson(path: &Path) -> Result<Provider> {
    let doc: Value = serde_json::from_slice(&std::fs::read(path)?)
        .with_context(|| format!("invalid GeoJSON {}", path.display()))?;
    let features = doc
        .get("features")
        .and_then(|f| f.as_array())
        .ok_or_else(|| anyhow!("not a FeatureCollection"))?;
    let mut fields: Vec<Field> = vec![];
    let mut all = vec![];
    for (i, f) in features.iter().enumerate() {
        let mut attrs = Attrs::default();
        if let Some(props) = f.get("properties").and_then(|p| p.as_object()) {
            for (k, v) in props {
                if !fields.iter().any(|f| f.name == *k) {
                    let kind = match v {
                        Value::Number(n) if n.is_i64() => FieldKind::Int,
                        Value::Number(_) => FieldKind::Real,
                        Value::Bool(_) => FieldKind::Bool,
                        _ => FieldKind::String,
                    };
                    fields.push(Field {
                        name: k.clone(),
                        kind,
                    });
                }
                attrs.insert(k.clone(), v.clone());
            }
        }
        let geometry = f.get("geometry").and_then(geojson_geometry);
        let r = geometry.as_ref().map(bbox).unwrap_or(Rect::empty());
        let fid = f.get("id").and_then(|v| v.as_i64()).unwrap_or(i as i64);
        all.push((
            r,
            Feature {
                fid,
                geometry,
                attrs,
            },
        ));
    }
    for (_, f) in all.iter_mut() {
        for fl in &fields {
            f.attrs.entry(fl.name.clone()).or_insert(Value::Null);
        }
    }
    Ok(Provider {
        filter: None,
        extent: memory_extent(&all),
        kind: Kind::Memory(all),
        fields,
        description: format!("GeoJSON {}", path.display()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the scripted server does with one connection.
    #[derive(Clone, Copy)]
    enum Step {
        Answer(&'static str),
        /// Promise more body than is sent, then close: a reset mid-transfer.
        Truncate,
        /// Say nothing for longer than READ_TIMEOUT.
        Stall,
        /// Serve this file, honouring `Range: bytes=a-b`.
        Ranges(&'static [u8]),
    }

    const OK: &str = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata";
    const UNAVAILABLE: &str =
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const MISSING: &str =
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    /// A server playing `script` one connection per step (the last step repeats); returns its
    /// URL and the connection count.
    async fn scripted(script: Vec<Step>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/f", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let i = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let step = script[i.min(script.len() - 1)];
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    match step {
                        Step::Answer(a) => {
                            let _ = sock.write_all(a.as_bytes()).await;
                        }
                        Step::Truncate => {
                            let head =
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\n\r\nda";
                            let _ = sock.write_all(head.as_bytes()).await;
                        }
                        Step::Stall => tokio::time::sleep(Duration::from_secs(5)).await,
                        Step::Ranges(file) => {
                            let req = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                            let (a, z) = req
                                .split("range: bytes=")
                                .nth(1)
                                .and_then(|r| r.split("\r\n").next())
                                .and_then(|r| r.split_once('-'))
                                .and_then(|(a, z)| Some((a.parse().ok()?, z.parse().ok()?)))
                                .unwrap_or((0usize, file.len() - 1));
                            let z = z.min(file.len() - 1);
                            let head = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{z}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                file.len(),
                                z - a + 1
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(&file[a..=z]).await;
                        }
                    }
                });
            }
        });
        (url, seen)
    }

    async fn get(url: &str, deadline: Option<Instant>) -> Result<Fetched> {
        let client = http_client().unwrap();
        fetch(|| client.get(url), url, &RETRY_BACKOFF, deadline).await
    }

    fn calls(n: &std::sync::atomic::AtomicUsize) -> usize {
        n.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test]
    async fn transient_failures_are_retried() {
        let (url, n) = scripted(vec![
            Step::Answer(UNAVAILABLE),
            Step::Truncate,
            Step::Stall,
            Step::Answer(OK),
        ])
        .await;
        let f = get(&url, None).await.unwrap();
        assert_eq!(f.into_bytes(), b"data");
        assert_eq!(calls(&n), 4);
    }

    #[tokio::test]
    async fn bodies_arrive_in_blocks() {
        let body: &'static [u8] = Box::leak(vec![7u8; BLOCK as usize + 10].into_boxed_slice());
        let (url, _) = scripted(vec![Step::Ranges(body)]).await;
        let f = get(&url, None).await.unwrap();
        let sizes: Vec<usize> = f.body.iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![BLOCK as usize, 10]);
        // Sized from Content-Length: the short last block has no spare capacity.
        assert_eq!(f.body[1].capacity(), 10);
    }

    #[test]
    fn read_plan_windows() {
        let mut p = ReadPlan {
            ranges: [(0, 99), (200, 1099), (5000, 5009)].into(),
            starts: [0, 50, 200, 600, 1000, 5000].into(),
        };
        // A window ends inside a range; the rest stays planned.
        assert_eq!(
            p.next_window(0, 500),
            (vec![(0, 99), (200, 599)], vec![0, 50, 200])
        );
        // Reading resumed further on: what lies before `pos` is skipped.
        assert_eq!(
            p.next_window(700, 1000),
            (vec![(700, 1099), (5000, 5009)], vec![1000, 5000])
        );
        assert_eq!(p.next_window(6000, 1000), (vec![], vec![]));
    }

    #[tokio::test]
    async fn layers_share_an_open_file() {
        let (url, n) = scripted(vec![Step::Answer(OK)]).await;
        let (a, b) = tokio::task::spawn_blocking(move || {
            (
                HttpFile::shared(&url).unwrap(),
                HttpFile::shared(&url).unwrap(),
            )
        })
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(calls(&n), 2, "each open still probes the object");
        // Once nobody holds it, a new open is a new file (fresh blocks).
        let id = a.id;
        drop((a, b));
        let (url, _) = scripted(vec![Step::Answer(OK)]).await;
        let c = tokio::task::spawn_blocking(move || HttpFile::shared(&url).unwrap())
            .await
            .unwrap();
        assert_ne!(c.id, id);
    }

    #[tokio::test]
    async fn planned_reads_return_the_file() {
        let len = 3 * BLOCK as usize + 1234;
        let file: &'static [u8] = Box::leak(
            (0..len)
                .map(|i| (i * 31 % 251) as u8)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let (url, _) = scripted(vec![Step::Ranges(file)]).await;
        tokio::task::spawn_blocking(move || {
            let f = HttpFile::shared(&url).unwrap();
            let plan = Arc::new(Mutex::new(ReadPlan {
                ranges: [
                    (10, 20),
                    (BLOCK + 5, 2 * BLOCK + 9),
                    (3 * BLOCK, len as u64 - 1),
                ]
                .into(),
                starts: [10, BLOCK + 5, 3 * BLOCK].into(),
            }));
            let mut r = HttpReader::with_plan(f.clone(), plan.clone());
            for (a, z) in [
                (10, 20),
                (BLOCK + 5, 2 * BLOCK + 9),
                (3 * BLOCK, len as u64 - 1),
            ] {
                r.seek(SeekFrom::Start(a)).unwrap();
                let mut buf = vec![0u8; (z - a + 1) as usize];
                r.read_exact(&mut buf).unwrap();
                assert_eq!(buf, &file[a as usize..=z as usize]);
            }
            assert!(plan.lock().ranges.is_empty(), "plan consumed");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn permanent_failures_are_not_retried() {
        let (url, n) = scripted(vec![Step::Answer(MISSING)]).await;
        let e = get(&url, None).await.err().unwrap();
        assert!(e.to_string().contains("404"), "{e:#}");
        assert_eq!(calls(&n), 1);
    }

    #[tokio::test]
    async fn retries_run_out() {
        let (url, n) = scripted(vec![Step::Answer(UNAVAILABLE)]).await;
        let e = get(&url, None).await.err().unwrap();
        assert!(e.to_string().contains("503"), "{e:#}");
        assert_eq!(calls(&n), 1 + RETRY_BACKOFF.len());
    }

    #[tokio::test]
    async fn no_retry_past_the_deadline() {
        let (url, n) = scripted(vec![Step::Answer(UNAVAILABLE)]).await;
        assert!(get(&url, Some(Instant::now())).await.is_err());
        assert_eq!(calls(&n), 1);
    }

    /// Per-file accounting: fetched bytes (network) vs logical bytes (what the decoder read,
    /// cache hits included), labelled with the FlatGeobuf's name.
    #[tokio::test(flavor = "multi_thread")]
    async fn remote_bytes_are_counted_per_file() {
        let data: &'static [u8] = Box::leak(
            (0..600_000u32)
                .map(|i| i as u8)
                .collect::<Vec<u8>>()
                .into_boxed_slice(),
        );
        let (base, _) = scripted(vec![Step::Ranges(data)]).await;
        // Own folder too: without RGIS_METRICS_DETAIL the label is the folder, still unique.
        let url = format!("{base}_metrics_dir/metrics_test.fgb");
        let label = crate::metrics::remote_file_label(&url);
        assert!(
            label == "metrics_test.fgb" || label == "f_metrics_dir/",
            "{label}"
        );
        let value = move |name: &str| -> u64 {
            prometheus::gather()
                .iter()
                .filter(|m| m.name() == name)
                .flat_map(|m| m.get_metric().iter())
                .filter(|m| {
                    m.get_label()
                        .iter()
                        .any(|l| l.name() == "file" && l.value() == label)
                })
                .map(|m| m.get_counter().get_value() as u64)
                .sum()
        };
        let (fetched, logical) = tokio::task::spawn_blocking(move || {
            let f = Arc::new(HttpFile::open(&url).unwrap());
            let mut r = HttpReader::new(f);
            let mut buf = [0u8; 100];
            for _ in 0..2 {
                r.seek(SeekFrom::Start(10)).unwrap();
                r.read_exact(&mut buf).unwrap();
                assert_eq!(buf[0], 10);
            }
            (
                value("rgis_remote_bytes_total"),
                value("rgis_remote_logical_bytes_total"),
            )
        })
        .await
        .unwrap();
        // 1-byte probe + one 256 KB block; the second read is a cache hit.
        assert_eq!(fetched, 1 + BLOCK);
        assert_eq!(logical, 200);
    }

    #[test]
    fn remote_file_labels() {
        let l = |u: &str| crate::metrics::file_label(u, true);
        assert_eq!(
            l("https://storage.googleapis.com/b/landcover/landcover_areas.fgb"),
            "landcover_areas.fgb"
        );
        assert_eq!(
            l("https://storage.googleapis.com/b/x/Y.FGB?alt=media"),
            "Y.FGB"
        );
        assert_eq!(
            l("https://storage.googleapis.com/b/projects/water.qgs"),
            "project"
        );
        assert_eq!(l("https://example.org/data.geojson"), "other");
    }

    #[tokio::test]
    async fn remote_file_reads_survive_a_failed_block() {
        // Open, then a block read that fails once.
        let (url, n) = scripted(vec![
            Step::Answer(OK),
            Step::Answer(UNAVAILABLE),
            Step::Answer(OK),
        ])
        .await;
        let block = tokio::task::spawn_blocking(move || {
            let f = HttpFile::open(&url)?;
            assert_eq!(f.len, 4);
            f.block(0, &mut (u64::MAX, 1))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(block.as_slice(), b"data");
        assert_eq!(calls(&n), 3);
    }

    #[tokio::test]
    async fn republished_object_fails_block_reads_and_goes_stale() {
        // Open with an ETag, then GCS-like 412 for the block read: an error, not new bytes.
        const TAGGED: &str = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nETag: \"v1\"\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata";
        const CHANGED: &str =
            "HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (url, n) = scripted(vec![Step::Answer(TAGGED), Step::Answer(CHANGED)]).await;
        let (stale, err) = tokio::task::spawn_blocking(move || {
            let f = HttpFile::open(&url).unwrap();
            assert_eq!(f.etag.as_deref(), Some("\"v1\""));
            let e = f.block(0, &mut (u64::MAX, 1)).unwrap_err();
            (f.is_stale(), e)
        })
        .await
        .unwrap();
        assert!(is_object_changed(&err), "{err:#}");
        assert!(stale);
        assert_eq!(calls(&n), 2, "412 is not retried");
    }

    #[test]
    fn index_search_matches_stream_search() {
        for name in ["countries", "boundaries", "lakes"] {
            let path = format!(
                "{}/demo/natural_earth/{name}.fgb",
                env!("CARGO_MANIFEST_DIR")
            );
            let mut r = BufReader::new(std::fs::File::open(&path).unwrap());
            let count = FgbReader::open(&mut r).unwrap().header().features_count() as usize;
            let start = r.stream_position().unwrap();
            for i in 0..12 {
                for j in 0..6 {
                    let (x, y, w) = (
                        -180.0 + 30.0 * i as f64,
                        -90.0 + 30.0 * j as f64,
                        7.0 + (i * j) as f64,
                    );
                    let b = Rect::new(x, y, x + w, y + w);
                    r.seek(SeekFrom::Start(start)).unwrap();
                    let ours =
                        index_search(&mut r, count, PackedRTree::DEFAULT_NODE_SIZE, &b, None)
                            .unwrap();
                    let ours_end = r.stream_position().unwrap();
                    r.seek(SeekFrom::Start(start)).unwrap();
                    let theirs = PackedRTree::stream_search(
                        &mut r,
                        count,
                        PackedRTree::DEFAULT_NODE_SIZE,
                        b.xmin,
                        b.ymin,
                        b.xmax,
                        b.ymax,
                    )
                    .unwrap();
                    let pairs = |v: &[flatgeobuf::packed_r_tree::SearchResultItem]| {
                        v.iter().map(|h| (h.offset, h.index)).collect::<Vec<_>>()
                    };
                    assert_eq!(pairs(&ours), pairs(&theirs), "{name} {b:?}");
                    assert_eq!(ours_end, r.stream_position().unwrap());
                }
            }
        }
    }

    #[test]
    fn parses_csv_records() {
        let recs = csv_records(
            "WKT,name\n\"POINT (1 2)\",\"a, \"\"b\"\"\"\n\"POLYGON ((0 0,\n1 0,1 1,0 0))\",c\n",
        );
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[1], vec!["POINT (1 2)", "a, \"b\""]);
        assert_eq!(recs[2][0], "POLYGON ((0 0,\n1 0,1 1,0 0))");
    }

    #[test]
    fn parses_ogr_uris() {
        let u = parse_uri("./data.gpkg|layername=roads|subset=\"type\" = 1");
        assert_eq!(u.path, "./data.gpkg");
        assert_eq!(u.layer.as_deref(), Some("roads"));
        assert_eq!(u.subset.as_deref(), Some("\"type\" = 1"));
        let u = parse_uri("GPKG:./x.gpkg:osm");
        assert_eq!(
            (u.path.as_str(), u.layer.as_deref()),
            ("./x.gpkg", Some("osm"))
        );
    }
}
