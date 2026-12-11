//! `browse` finds all trace files for a given timerange / filter set
use std::collections::VecDeque;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::task::JoinSet;
use tracing::Instrument;

use crate::server::AppState;
use crate::server::credentials::MaybeCreds;
use crate::server::error::storage_error_response;
use crate::server::metrics::OperationMetrics;
use crate::source_layout::{DayLayout, Version1Services};
use crate::storage::{ObjectInfo, StorageBackend, StorageError};

#[cfg(test)]
use crate::source_layout::LayoutSet;

/// Per-prefix object cap. A 10-minute (or minute) prefix can legitimately fan
/// out across many hosts; 10k absorbs a very busy bucket while still bounding
/// the response. When a single prefix exceeds this, the result is reported as
/// truncated so the UI warns rather than silently showing partial data.
const PER_PREFIX_CAP: usize = 10_000;

/// Bound on how many time prefixes a single browse request may fan out to.
const MAX_PREFIXES: usize = 2_000;

/// Max S3 list calls in flight at once. Overlaps the network-bound list calls
/// without exhausting the connection pool on a wide fan-out.
const LIST_CONCURRENCY: usize = 32;

/// Window at or below which we drop to minute-granularity prefixes. A short
/// focus window over a busy bucket would otherwise lump 10 minutes of every
/// host into a single list call and risk the per-prefix cap.
const MINUTE_GRANULARITY_THRESHOLD_SECS: i64 = 600;

#[derive(Deserialize)]
pub struct BrowseParams {
    pub bucket: Option<String>,
    /// Optional key prefix before the layout root, e.g. `traces`. When omitted
    /// the server's default prefix (if any) is used.
    pub prefix: Option<String>,
    /// Optional exact service value. Empty values are treated as absent.
    pub service: Option<String>,
    /// Opaque layout-discovery result returned by `/api/services`.
    pub layout_hint: Option<String>,
    /// Inclusive start of the window, unix seconds.
    pub from: i64,
    /// Inclusive end of the window, unix seconds.
    pub to: i64,
}

#[derive(Serialize)]
pub struct BrowseResponse {
    pub objects: Vec<ObjectInfo>,
    /// True if discovery or any object list was truncated. The UI shows a
    /// warning so the user knows some traces may be missing.
    pub truncated: bool,
}

/// Granularity of the time prefixes scanned in S3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Granularity {
    /// Two-character hour prefix.
    Hour,
    /// Four-character minute prefix.
    Minute,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ListingPrefix {
    key: String,
    granularity: Granularity,
}

type BrowseOk = (Extension<OperationMetrics>, Response);

pub async fn browse(
    State(state): State<AppState>,
    creds: MaybeCreds,
    Query(params): Query<BrowseParams>,
) -> Result<BrowseOk, (StatusCode, String)> {
    let service = normalize_service(params.service.as_deref());
    let backend = state.resolve(creds).await?;

    let bucket = params
        .bucket
        .or(state.default_bucket.clone())
        .ok_or((StatusCode::BAD_REQUEST, "bucket is required".to_string()))?;

    if params.to < params.from {
        return Err((
            StatusCode::BAD_REQUEST,
            "`to` must be greater than or equal to `from`".to_string(),
        ));
    }

    // Combine the user's key prefix with the server's default prefix.
    let key_prefix = params
        .prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let base = resolve_base(state.default_prefix.as_deref(), key_prefix);

    // Flat-layout mode: one listing, with no date-prefix fan-out.
    if !state.time_partitioned_source {
        return browse_local(backend, &bucket, &base, service).await;
    }

    browse_s3(
        backend,
        &bucket,
        &base,
        params.from,
        params.to,
        service,
        params.layout_hint.as_deref(),
    )
    .await
}

fn normalize_service(service: Option<&str>) -> Option<&str> {
    service.map(str::trim).filter(|service| !service.is_empty())
}

/// Flat-layout mode: one listing filtered to trace segments.
/// No time filtering — the frontend shows all results, positioned by mtime.
async fn browse_local(
    backend: Arc<dyn StorageBackend>,
    bucket: &str,
    base: &str,
    service: Option<&str>,
) -> Result<BrowseOk, (StatusCode, String)> {
    let page = backend
        .list_objects(bucket, base, PER_PREFIX_CAP)
        .await
        .map_err(storage_error_response)?;
    let objects: Vec<ObjectInfo> = page
        .objects
        .into_iter()
        .filter(|o| crate::ingest::aggregate::is_trace_segment(&o.key))
        // Local flat listings cannot infer a service from legacy buffer paths.
        // Supported S3 layouts provide an exact parsed service value.
        .filter(|o| service.is_none_or(|wanted| key_service(&o.key).as_deref() == Some(wanted)))
        .collect();
    let op = OperationMetrics::browse(objects.len(), 0, page.truncated, false);
    Ok((
        Extension(op),
        Json(BrowseResponse {
            objects,
            truncated: page.truncated,
        })
        .into_response(),
    ))
}

/// S3 mode: date-prefix fan-out with overflow refinement.
async fn browse_s3(
    backend: Arc<dyn StorageBackend>,
    bucket: &str,
    base: &str,
    from: i64,
    to: i64,
    service: Option<&str>,
    layout_hint: Option<&str>,
) -> Result<BrowseOk, (StatusCode, String)> {
    let window = to - from;
    let gran = if window < MINUTE_GRANULARITY_THRESHOLD_SECS {
        Granularity::Minute
    } else {
        Granularity::Hour
    };

    let (prefixes, range_truncated) = match service {
        Some(service) => {
            let resolved = crate::source_layout::resolve_service_layouts(
                &*backend,
                bucket,
                base,
                from,
                to,
                service,
                layout_hint,
            )
            .await
            .map_err(storage_error_response)?;
            let (prefixes, truncated) = service_time_prefixes(base, &resolved.days, service, gran);
            (prefixes, truncated || resolved.truncated)
        }
        None => {
            let version1 =
                crate::source_layout::discover_version1_services(&*backend, bucket, base, from, to)
                    .await
                    .map_err(storage_error_response)?;
            let (prefixes, truncated) = unscoped_time_prefixes(base, gran, &version1);
            (prefixes, truncated || version1.truncated())
        }
    };

    // Per-request operational detail — the request-rate/latency signal lives in
    // the per-request EMF metrics now, so keep this at debug to avoid log spam.
    tracing::debug!(
        bucket = %bucket,
        prefixes = prefixes.len(),
        service,
        "browse fan-out"
    );

    // The prefixes are disjoint key-spaces (each is a distinct time bucket), so
    // no object can appear under two of them — no dedup needed.
    let jobs = listing_jobs(&prefixes, PER_PREFIX_CAP);
    let listing = fan_out(backend, bucket, service, jobs)
        .await
        .map_err(storage_error_response)?;

    // Operation-specific metrics: `truncated` is silent data loss behind a 200,
    // and `prefixes_fanned_out`/`refined` show how hard the listing worked.
    let truncated = range_truncated || listing.truncated;
    let op = OperationMetrics::browse(listing.objects, prefixes.len(), truncated, listing.refined);
    Ok((Extension(op), browse_body(listing.chunks, truncated)))
}

/// One listing per time prefix, in key order; hour prefixes refine into their
/// 10-minute sub-prefixes when they overflow `cap`.
///
/// No prefix is a prefix of another, so each one's keys sort together and
/// ordering the listings by prefix orders the whole response by key.
fn listing_jobs(prefixes: &[ListingPrefix], cap: usize) -> Vec<ListJob> {
    let mut prefixes: Vec<&ListingPrefix> = prefixes.iter().collect();
    prefixes.sort_by(|a, b| a.key.cmp(&b.key));
    // Every key between a prefix and one nested in it also starts with it, so
    // checking neighbours covers every pair.
    debug_assert!(
        prefixes
            .windows(2)
            .all(|pair| !pair[1].key.starts_with(pair[0].key.as_str())),
        "browse prefixes must not nest"
    );
    prefixes
        .into_iter()
        .enumerate()
        .map(|(index, prefix)| ListJob {
            order: (index, 0, 0),
            prefix: prefix.key.clone(),
            start_after: None,
            cap,
            refine_on_overflow: prefix.granularity == Granularity::Hour,
        })
        .collect()
}

/// One paginated listing in the browse fan-out.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListJob {
    /// Where the result goes in the response: (time prefix, 10-minute
    /// sub-prefix plus one, part of that sub-prefix). Sorting results by it
    /// puts them in key order.
    order: (usize, u8, u8),
    prefix: String,
    /// List only keys after this one, to carry on a listing already read up to
    /// it.
    start_after: Option<String>,
    cap: usize,
    /// An hour listing that refines into its 10-minute sub-prefixes when it
    /// overflows the cap.
    refine_on_overflow: bool,
}

/// What one finished [`ListJob`] contributes.
struct JobResult {
    order: (usize, u8, u8),
    chunk: ObjectChunk,
    truncated: bool,
    /// An hour that overflowed its cap and was refined.
    refined: bool,
    /// Listings still needed to finish an overflowed hour.
    follow_ups: Vec<ListJob>,
}

/// The objects a listing returned that the browse filter keeps, already
/// serialized: JSON values joined by commas, ready to splice into the
/// response's `objects` array.
#[derive(Default)]
struct ObjectChunk {
    json: Vec<u8>,
    count: usize,
}

impl ObjectChunk {
    fn matching(objects: &[ObjectInfo], service: Option<&str>) -> Self {
        let mut chunk = Self::default();
        for object in objects.iter().filter(|object| keep_object(object, service)) {
            if chunk.count > 0 {
                chunk.json.push(b',');
            }
            serde_json::to_writer(&mut chunk.json, object).expect("ObjectInfo serializes to JSON");
            chunk.count += 1;
        }
        chunk
    }
}

/// The merged result of a browse fan-out, in key order.
struct Listing {
    chunks: Vec<ObjectChunk>,
    objects: usize,
    truncated: bool,
    refined: bool,
}

/// Run the browse listings, at most [`LIST_CONCURRENCY`] at a time.
///
/// Each listing runs as its own task, so decoding the S3 responses — the
/// dominant CPU cost of a dense browse — spreads across the runtime's workers
/// instead of serializing on the request's task. Filtering and serializing the
/// kept objects happen in the same task, off the request's critical path.
/// An overflowed hour's 10-minute follow-ups run ahead of untouched prefixes.
/// The first failed listing fails the browse; dropping the [`JoinSet`] aborts
/// the rest. Each task runs in the request's span, so its logs and timing keep
/// the request's context.
async fn fan_out(
    backend: Arc<dyn StorageBackend>,
    bucket: &str,
    service: Option<&str>,
    jobs: Vec<ListJob>,
) -> Result<Listing, StorageError> {
    let bucket: Arc<str> = Arc::from(bucket);
    let service: Option<Arc<str>> = service.map(Arc::from);
    let mut queue: VecDeque<ListJob> = jobs.into();
    let mut running = JoinSet::new();
    let mut results = Vec::new();
    let mut refined = false;
    loop {
        while running.len() < LIST_CONCURRENCY
            && let Some(job) = queue.pop_front()
        {
            running.spawn(
                run_job(backend.clone(), bucket.clone(), service.clone(), job).in_current_span(),
            );
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        let mut result = match joined {
            Ok(result) => result?,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => return Err(StorageError::Other(format!("listing task failed: {error}"))),
        };
        if result.refined {
            refined = true;
            tracing::debug!(
                refined_prefixes = result.follow_ups.len(),
                "browse refining an overflowed hour at 10-minute granularity"
            );
        }
        for job in result.follow_ups.drain(..).rev() {
            queue.push_front(job);
        }
        results.push(result);
    }

    results.sort_unstable_by_key(|result| result.order);
    let objects = results.iter().map(|result| result.chunk.count).sum();
    let truncated = results.iter().any(|result| result.truncated);
    Ok(Listing {
        chunks: results.into_iter().map(|result| result.chunk).collect(),
        objects,
        truncated,
        refined,
    })
}

/// List one prefix, then filter and serialize what the browse keeps.
async fn run_job(
    backend: Arc<dyn StorageBackend>,
    bucket: Arc<str>,
    service: Option<Arc<str>>,
    job: ListJob,
) -> Result<JobResult, StorageError> {
    let page = match &job.start_after {
        Some(start_after) => {
            backend
                .list_objects_after(&bucket, &job.prefix, start_after, job.cap)
                .await?
        }
        None => backend.list_objects(&bucket, &job.prefix, job.cap).await?,
    };
    let service = service.as_deref();
    if job.refine_on_overflow && page.truncated {
        let (kept, follow_ups) =
            refine_overflowed_hour(&job, page.objects, backend.lists_first_keys());
        return Ok(JobResult {
            order: job.order,
            chunk: ObjectChunk::matching(&kept, service),
            // Truncation is decided by the 10-minute listings.
            truncated: false,
            refined: true,
            follow_ups,
        });
    }
    Ok(JobResult {
        order: job.order,
        chunk: ObjectChunk::matching(&page.objects, service),
        truncated: page.truncated,
        refined: false,
        follow_ups: Vec::new(),
    })
}

/// Split an overflowed hour listing across the hour's six 10-minute
/// sub-prefixes, the same sub-prefixes a fresh refinement lists.
///
/// A listing that holds the hour's first `cap` keys in key order, as S3 lists
/// (the backend [lists first keys] and the listing is `cap` sorted keys), is
/// split: each sub-prefix's keys are contiguous in that order, so a
/// sub-prefix that sorts before the last listed key is complete, the one
/// holding that key is read up to it, and the later ones are unread. The
/// returned objects are the complete and partly read sub-prefixes' keys; the
/// follow-ups finish the partly read one after the last key, with the cap it
/// has left, and list the unread ones. Keys under the hour but outside every
/// sub-prefix are dropped, as a fresh 10-minute listing never returns them.
///
/// Any other listing is discarded and every sub-prefix listed afresh. That is a
/// listing filtered after its cap (the cache guard drops protected keys, which
/// still counted against the cap), one out of key order, or one from a backend
/// that may sample.
///
/// [lists first keys]: StorageBackend::lists_first_keys
fn refine_overflowed_hour(
    job: &ListJob,
    mut objects: Vec<ObjectInfo>,
    lists_first_keys: bool,
) -> (Vec<ObjectInfo>, Vec<ListJob>) {
    let sub_prefixes: Vec<String> = (0..6u8)
        .map(|digit| format!("{}{digit}", job.prefix))
        .collect();
    let fresh = |sub: usize, prefix: String| ListJob {
        order: (job.order.0, 1 + sub as u8, 0),
        prefix,
        start_after: None,
        cap: job.cap,
        refine_on_overflow: false,
    };
    let first_keys =
        lists_first_keys && objects.len() == job.cap && objects.is_sorted_by(|a, b| a.key < b.key);
    if !first_keys {
        let follow_ups = sub_prefixes
            .into_iter()
            .enumerate()
            .map(|(sub, prefix)| fresh(sub, prefix))
            .collect();
        return (Vec::new(), follow_ups);
    }

    let last_key = objects.last().map(|object| object.key.clone());
    let mut listed = [0usize; 6];
    objects.retain(|object| {
        match sub_prefixes
            .iter()
            .position(|sub_prefix| object.key.starts_with(sub_prefix.as_str()))
        {
            Some(sub) => {
                listed[sub] += 1;
                true
            }
            None => false,
        }
    });

    let mut follow_ups = Vec::new();
    for (sub, sub_prefix) in sub_prefixes.into_iter().enumerate() {
        match last_key.as_deref() {
            Some(last_key) if last_key.starts_with(sub_prefix.as_str()) => {
                follow_ups.push(ListJob {
                    order: (job.order.0, 1 + sub as u8, 1),
                    prefix: sub_prefix,
                    start_after: Some(last_key.to_string()),
                    cap: job.cap - listed[sub],
                    refine_on_overflow: false,
                });
            }
            Some(last_key) if sub_prefix.as_str() < last_key => {}
            _ => follow_ups.push(fresh(sub, sub_prefix)),
        }
    }
    (objects, follow_ups)
}

/// The browse filter: trace segments of the selected service, if any.
fn keep_object(object: &ObjectInfo, service: Option<&str>) -> bool {
    crate::ingest::aggregate::is_trace_segment(&object.key)
        && service.is_none_or(|wanted| key_service(&object.key).as_deref() == Some(wanted))
}

/// The `/api/browse` JSON body, spliced from serialized chunks: byte for byte
/// what serializing a [`BrowseResponse`] holding the same objects produces,
/// without first collecting every object into one list.
fn browse_body(chunks: Vec<ObjectChunk>, truncated: bool) -> Response {
    let mut parts = Vec::with_capacity(2 * chunks.len() + 2);
    parts.push(Bytes::from_static(b"{\"objects\":["));
    let mut first = true;
    for chunk in chunks.into_iter().filter(|chunk| chunk.count > 0) {
        if !first {
            parts.push(Bytes::from_static(b","));
        }
        first = false;
        parts.push(Bytes::from(chunk.json));
    }
    parts.push(Bytes::from_static(if truncated {
        b"],\"truncated\":true}"
    } else {
        b"],\"truncated\":false}"
    }));
    let length: usize = parts.iter().map(Bytes::len).sum();
    let body = Body::from_stream(futures::stream::iter(
        parts.into_iter().map(Ok::<_, std::convert::Infallible>),
    ));
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::CONTENT_LENGTH, HeaderValue::from(length)),
        ],
        body,
    )
        .into_response()
}

pub(super) fn key_service(key: &str) -> Option<String> {
    let (_, service, _) = crate::source_key_scope::dated_scope_fields(key)?;
    (!service.is_empty()).then_some(service)
}

pub(super) fn key_host(key: &str) -> Option<String> {
    let (_, _, host) = crate::source_key_scope::dated_scope_fields(key)?;
    (!host.is_empty()).then_some(host)
}

/// Build listing prefixes for one selected service from a resolved per-day
/// migration layout. Historical keys need minute buckets because their service
/// follows the time component; v1 keys can use broad time prefixes because the
/// service precedes time.
fn service_time_prefixes(
    base: &str,
    days: &[DayLayout],
    service: &str,
    version1_granularity: Granularity,
) -> (Vec<ListingPrefix>, bool) {
    let mut prefixes = Vec::new();
    let mut truncated = false;
    let encoded_service = crate::segment_object_key_codec::hive_escape(service);

    for day in days {
        if day.layout.historical() {
            append_time_prefixes(
                day.from,
                day.to,
                Granularity::Minute,
                &mut prefixes,
                &mut truncated,
                |date, time| join_prefix(base, &format!("{date}/{time}/{service}/")),
            );
        }
        if !truncated && day.layout.version1() {
            append_time_prefixes(
                day.from,
                day.to,
                version1_granularity,
                &mut prefixes,
                &mut truncated,
                |date, time| {
                    let suffix =
                        format!("version=1/date={date}/service={encoded_service}/time={time}");
                    join_prefix(base, &suffix)
                },
            );
        }
        if truncated {
            break;
        }
    }
    (prefixes, truncated)
}

/// Explicit unscoped fallback: list historical time buckets plus v1 time
/// buckets for the services discovered beneath each v1 date partition.
fn unscoped_time_prefixes(
    base: &str,
    granularity: Granularity,
    version1: &Version1Services,
) -> (Vec<ListingPrefix>, bool) {
    let mut prefixes = Vec::new();
    let mut truncated = false;

    for day in version1.scanned_days() {
        append_time_prefixes(
            day.from,
            day.to,
            granularity,
            &mut prefixes,
            &mut truncated,
            |date, time| join_prefix(base, &format!("{date}/{time}")),
        );
        if truncated {
            break;
        }

        for service in version1.services_on(&day.date) {
            let encoded_service = crate::segment_object_key_codec::hive_escape(service);
            append_time_prefixes(
                day.from,
                day.to,
                granularity,
                &mut prefixes,
                &mut truncated,
                |date, time| {
                    join_prefix(
                        base,
                        &format!("version=1/date={date}/service={encoded_service}/time={time}"),
                    )
                },
            );
            if truncated {
                break;
            }
        }
        if truncated {
            break;
        }
    }
    (prefixes, truncated)
}

pub(super) fn resolve_base(default_prefix: Option<&str>, key_prefix: Option<&str>) -> String {
    match (default_prefix, key_prefix) {
        (Some(pfx), Some(kp)) => {
            let default = pfx.trim_matches('/');
            let requested = kp.trim_matches('/');
            if default.is_empty()
                || requested == default
                || requested.starts_with(&format!("{default}/"))
            {
                requested.to_string()
            } else {
                format!("{default}/{requested}")
            }
        }
        (Some(pfx), None) => pfx.to_string(),
        (None, Some(kp)) => kp.to_string(),
        (None, None) => String::new(),
    }
}

pub(super) fn historical_minute_prefixes(base: &str, from: i64, to: i64) -> (Vec<String>, bool) {
    let mut listing = Vec::new();
    let mut truncated = false;
    append_time_prefixes(
        from,
        to,
        Granularity::Minute,
        &mut listing,
        &mut truncated,
        |date, time| join_prefix(base, &format!("{date}/{time}")),
    );
    (
        listing.into_iter().map(|prefix| prefix.key).collect(),
        truncated,
    )
}

fn append_time_prefixes(
    from: i64,
    to: i64,
    granularity: Granularity,
    prefixes: &mut Vec<ListingPrefix>,
    truncated: &mut bool,
    mut build: impl FnMut(&str, &str) -> String,
) {
    if *truncated {
        return;
    }
    let step = match granularity {
        Granularity::Hour => 3600,
        Granularity::Minute => 60,
    };
    // Align the start down to the bucket boundary. Epoch 0 is midnight UTC and
    // both hour and minute steps divide the day evenly, so floored alignment
    // (rem_euclid, correct even for pre-1970 inputs) lands on a wall-clock boundary.
    let start = from - from.rem_euclid(step);

    let mut t = start;
    while t <= to {
        if prefixes.len() == MAX_PREFIXES {
            *truncated = true;
            break;
        }
        if let Some((date, time)) = bucket_parts(t, granularity) {
            prefixes.push(ListingPrefix {
                key: build(&date, &time),
                granularity,
            });
        }
        let Some(next) = t.checked_add(step) else {
            break;
        };
        t = next;
    }
}

fn bucket_parts(epoch: i64, gran: Granularity) -> Option<(String, String)> {
    let dt = OffsetDateTime::from_unix_timestamp(epoch).ok()?;
    let date = format!(
        "{:04}-{:02}-{:02}",
        dt.year(),
        u8::from(dt.month()),
        dt.day()
    );
    let time = match gran {
        Granularity::Hour => format!("{:02}", dt.hour()),
        Granularity::Minute => format!("{:02}{:02}", dt.hour(), dt.minute()),
    };
    Some((date, time))
}

/// Join a (possibly empty) base key prefix with a time prefix.
fn join_prefix(base: &str, tail: &str) -> String {
    if base.is_empty() {
        tail.to_string()
    } else {
        format!("{}/{}", base.trim_end_matches('/'), tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_service_uses_only_the_resolved_layouts() {
        let from = OffsetDateTime::from_unix_timestamp(1_781_032_200).unwrap(); // 19:10
        let to = from.unix_timestamp() + 2 * 60; // 19:12
        let days = vec![DayLayout {
            date: "2026-06-09".to_string(),
            from: from.unix_timestamp(),
            to,
            layout: LayoutSet::Both,
        }];
        let (prefixes, truncated) =
            service_time_prefixes("traces", &days, "payments/api", Granularity::Hour);
        assert!(!truncated);
        assert_eq!(
            prefixes
                .iter()
                .map(|prefix| prefix.key.as_str())
                .collect::<Vec<_>>(),
            vec![
                "traces/2026-06-09/1910/payments/api/",
                "traces/2026-06-09/1911/payments/api/",
                "traces/2026-06-09/1912/payments/api/",
                "traces/version=1/date=2026-06-09/service=payments%2Fapi/time=19",
            ]
        );
    }

    #[test]
    fn crossover_24_hour_service_range_stays_below_the_prefix_cap() {
        let from = 1_781_049_600; // 2026-06-10T00:00:00Z
        let to = from + 24 * 3600 - 1;
        let days = vec![DayLayout {
            date: "2026-06-10".to_string(),
            from,
            to,
            layout: LayoutSet::Both,
        }];
        let (prefixes, truncated) = service_time_prefixes("", &days, "api", Granularity::Hour);
        assert!(!truncated);
        assert_eq!(prefixes.len(), 1440 + 24);
        assert!(prefixes.len() < MAX_PREFIXES);
    }

    #[test]
    fn unscoped_listing_discovers_v1_services_explicitly() {
        let from = 1_781_032_200;
        let days = crate::source_layout::day_layouts(from, from + 60, LayoutSet::Both).unwrap();
        let version1 = Version1Services::default()
            .with_scanned_days(days)
            .with_service_on("payments/api", "2026-06-09");
        let (prefixes, truncated) = unscoped_time_prefixes("", Granularity::Minute, &version1);
        assert!(!truncated);
        assert_eq!(
            prefixes
                .iter()
                .map(|prefix| prefix.key.as_str())
                .collect::<Vec<_>>(),
            vec![
                "2026-06-09/1910",
                "2026-06-09/1911",
                "version=1/date=2026-06-09/service=payments%2Fapi/time=1910",
                "version=1/date=2026-06-09/service=payments%2Fapi/time=1911",
            ]
        );
    }

    #[test]
    fn scope_prefix_already_under_default_is_not_duplicated() {
        assert_eq!(resolve_base(Some("traces"), Some("traces")), "traces");
        assert_eq!(
            resolve_base(Some("traces"), Some("traces/team-a")),
            "traces/team-a"
        );
        assert_eq!(
            resolve_base(Some("traces"), Some("team-a")),
            "traces/team-a"
        );
    }

    #[test]
    fn service_normalization_trims_and_treats_empty_as_absent() {
        assert_eq!(normalize_service(None), None);
        assert_eq!(normalize_service(Some("")), None);
        assert_eq!(normalize_service(Some(" \t ")), None);
        assert_eq!(normalize_service(Some(" api ")), Some("api"));
    }

    #[test]
    fn service_normalization_accepts_slashes() {
        assert_eq!(normalize_service(Some("api/worker")), Some("api/worker"));
    }

    #[test]
    fn known_layout_service_is_exact() {
        assert_eq!(
            key_service("root/2026-06-09/1910/api/host/boot/1-0.bin.gz"),
            Some("api".to_string())
        );
        assert_eq!(
            key_service("root/2026-06-09/1910/api-worker/host/boot/1-0.bin.gz"),
            Some("api-worker".to_string())
        );
        assert_eq!(
            key_service("root/2026-06-09/1910/api/host/group/boot/1-0.bin.gz"),
            Some("api".to_string())
        );
        assert_eq!(key_service("boot/trace.0.bin"), None);
    }

    #[test]
    fn known_layout_host_is_exact() {
        assert_eq!(
            key_host("root/2026-06-09/1910/api/host-a/boot/1-0.bin.gz"),
            Some("host-a".to_string())
        );
        assert_eq!(
            key_host(
                "root/version=1/date=2026-06-09/service=api%2Fworker/time=1910/instance=host%2Fa/boot=boot/1-0.bin.gz"
            ),
            Some("host/a".to_string())
        );
        assert_eq!(
            key_host("root/2026-06-09/1910/api/host/group/boot/1-0.bin.gz"),
            Some("host".to_string())
        );
        assert_eq!(key_host("boot/trace.0.bin"), None);
    }

    /// An empty base adds no leading slash.
    #[test]
    fn empty_base_has_no_leading_slash() {
        let (prefixes, _) = historical_minute_prefixes("", 1_781_032_200, 1_781_032_200);
        assert_eq!(prefixes, vec!["2026-06-09/1910"]);
    }

    /// A range too wide for the prefix cap is reported truncated.
    #[test]
    fn oversized_range_truncates() {
        let (prefixes, truncated) = historical_minute_prefixes("", 0, MAX_PREFIXES as i64 * 60 * 2);
        assert!(truncated);
        assert_eq!(prefixes.len(), MAX_PREFIXES);
    }
}

/// The browse fan-out against an in-memory bucket, checked against the listing
/// as `/api/browse` ran it before listings ran as their own tasks.
#[cfg(test)]
mod listing_tests {
    use super::*;
    use crate::server::cache_guard::{CacheGuard, ProtectedCache};
    use crate::storage::{BucketInfo, ListPage};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, StorageError>> + Send + 'a>>;

    const BUCKET: &str = "bucket";

    fn object(key: &str) -> ObjectInfo {
        ObjectInfo {
            key: key.to_string(),
            size: key.len() as i64,
            last_modified: Some("2026-04-09T19:00:00Z".to_string()),
        }
    }

    /// Lists like S3: in key order, at most `cap` keys, reporting whether more
    /// matched. Relies on the trait's default `list_objects_after`.
    struct SortedBackend {
        keys: Vec<String>,
        keys_read: AtomicUsize,
        /// The largest cap any listing asked for.
        largest_cap: AtomicUsize,
    }

    impl SortedBackend {
        fn new(mut keys: Vec<String>) -> Self {
            keys.sort();
            keys.dedup();
            Self {
                keys,
                keys_read: AtomicUsize::new(0),
                largest_cap: AtomicUsize::new(0),
            }
        }

        fn page<'a>(&self, matching: impl Iterator<Item = &'a String>, cap: usize) -> ListPage {
            self.largest_cap.fetch_max(cap, Ordering::Relaxed);
            let mut objects = Vec::new();
            let mut truncated = false;
            for key in matching {
                if objects.len() == cap {
                    truncated = true;
                    break;
                }
                objects.push(object(key));
            }
            self.keys_read.fetch_add(objects.len(), Ordering::Relaxed);
            ListPage { objects, truncated }
        }
    }

    impl StorageBackend for SortedBackend {
        fn list_buckets(&self) -> BoxFuture<'_, Vec<BucketInfo>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn list_objects(&self, _bucket: &str, prefix: &str, cap: usize) -> BoxFuture<'_, ListPage> {
            let page = self.page(self.keys.iter().filter(|key| key.starts_with(prefix)), cap);
            Box::pin(async move { Ok(page) })
        }

        fn lists_first_keys(&self) -> bool {
            true
        }

        fn list_objects_all(&self, _bucket: &str, _prefix: &str) -> BoxFuture<'_, Vec<ObjectInfo>> {
            unreachable!("browse never lists without a cap")
        }

        fn list_prefixes(&self, _bucket: &str, _prefix: &str) -> BoxFuture<'_, Vec<String>> {
            unreachable!("the fan-out never lists prefixes")
        }

        fn get_object(&self, _bucket: &str, _key: &str) -> BoxFuture<'_, Vec<u8>> {
            unreachable!("browse never reads objects")
        }

        fn put_object(&self, _bucket: &str, _key: &str, _data: Vec<u8>) -> BoxFuture<'_, ()> {
            unreachable!("browse never writes objects")
        }
    }

    /// [`SortedBackend`] with a native start-after, as S3 has.
    struct StartAfterBackend(Arc<SortedBackend>);

    impl StorageBackend for StartAfterBackend {
        fn list_buckets(&self) -> BoxFuture<'_, Vec<BucketInfo>> {
            self.0.list_buckets()
        }

        fn list_objects(&self, bucket: &str, prefix: &str, cap: usize) -> BoxFuture<'_, ListPage> {
            self.0.list_objects(bucket, prefix, cap)
        }

        fn lists_first_keys(&self) -> bool {
            true
        }

        fn list_objects_after(
            &self,
            _bucket: &str,
            prefix: &str,
            start_after: &str,
            cap: usize,
        ) -> BoxFuture<'_, ListPage> {
            let matching = self
                .0
                .keys
                .iter()
                .filter(|key| key.starts_with(prefix) && key.as_str() > start_after);
            let page = self.0.page(matching, cap);
            Box::pin(async move { Ok(page) })
        }

        fn list_objects_all(&self, bucket: &str, prefix: &str) -> BoxFuture<'_, Vec<ObjectInfo>> {
            self.0.list_objects_all(bucket, prefix)
        }

        fn list_prefixes(&self, bucket: &str, prefix: &str) -> BoxFuture<'_, Vec<String>> {
            self.0.list_prefixes(bucket, prefix)
        }

        fn get_object(&self, bucket: &str, key: &str) -> BoxFuture<'_, Vec<u8>> {
            self.0.get_object(bucket, key)
        }

        fn put_object(&self, bucket: &str, key: &str, data: Vec<u8>) -> BoxFuture<'_, ()> {
            self.0.put_object(bucket, key, data)
        }
    }

    /// The listing as `/api/browse` ran it before: every prefix listed with the
    /// cap, and an overflowed hour's listing discarded for six fresh 10-minute
    /// listings.
    async fn listing_before(
        backend: &dyn StorageBackend,
        prefixes: &[ListingPrefix],
        service: Option<&str>,
        cap: usize,
    ) -> (Vec<ObjectInfo>, bool) {
        let mut objects = Vec::new();
        let mut truncated = false;
        let mut overflowed = Vec::new();
        for prefix in prefixes {
            let page = backend
                .list_objects(BUCKET, &prefix.key, cap)
                .await
                .unwrap();
            if page.truncated && prefix.granularity == Granularity::Hour {
                overflowed.push(prefix.key.clone());
            } else {
                truncated |= page.truncated;
                objects.extend(page.objects);
            }
        }
        for prefix in overflowed {
            for digit in 0..6 {
                let page = backend
                    .list_objects(BUCKET, &format!("{prefix}{digit}"), cap)
                    .await
                    .unwrap();
                truncated |= page.truncated;
                objects.extend(page.objects);
            }
        }
        objects.retain(|object| keep_object(object, service));
        (objects, truncated)
    }

    #[derive(Deserialize)]
    struct Body {
        objects: Vec<ObjectInfo>,
        truncated: bool,
    }

    /// The fan-out's listing, read back from the response body it produces.
    async fn listing_now(
        backend: Arc<dyn StorageBackend>,
        prefixes: &[ListingPrefix],
        service: Option<&str>,
        cap: usize,
    ) -> (Vec<ObjectInfo>, bool) {
        let listing = fan_out(backend, BUCKET, service, listing_jobs(prefixes, cap))
            .await
            .unwrap();
        let count = listing.objects;
        let response = browse_body(listing.chunks, listing.truncated);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Body = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body.objects.len(), count);
        (body.objects, body.truncated)
    }

    fn fields(objects: &[ObjectInfo]) -> Vec<(&str, i64, Option<&str>)> {
        objects
            .iter()
            .map(|o| (o.key.as_str(), o.size, o.last_modified.as_deref()))
            .collect()
    }

    /// Where a test's listings come from.
    #[derive(Clone, Copy, Debug)]
    enum Source {
        /// Lists like S3, through the trait's default `list_objects_after`.
        DefaultStartAfter,
        /// Lists like S3, start-after included.
        NativeStartAfter,
        /// [`Source::NativeStartAfter`] behind the cache guard, which drops
        /// protected keys from a listing after its cap counted them.
        Guarded,
    }

    impl Source {
        fn wrap(self, backend: Arc<dyn StorageBackend>) -> Arc<dyn StorageBackend> {
            match self {
                Source::Guarded => {
                    CacheGuard::wrap(backend, ProtectedCache::new("flamegraph-data"))
                }
                Source::DefaultStartAfter | Source::NativeStartAfter => backend,
            }
        }
    }

    /// Same objects and truncation as before, now in key order. With a native
    /// start-after no more keys are read than before, and no listing asks for
    /// much more than the cap. Returns the listing.
    async fn assert_same_as_before(
        keys: Vec<String>,
        prefixes: &[ListingPrefix],
        service: Option<&str>,
        cap: usize,
        source: Source,
    ) -> Vec<ObjectInfo> {
        let reference = Arc::new(SortedBackend::new(keys.clone()));
        let (mut before, truncated_before) =
            listing_before(&*source.wrap(reference.clone()), prefixes, service, cap).await;
        before.sort_by(|a, b| a.key.cmp(&b.key));
        let read_before = reference.keys_read.load(Ordering::Relaxed);

        let sorted = Arc::new(SortedBackend::new(keys));
        let backend: Arc<dyn StorageBackend> = match source {
            Source::DefaultStartAfter => sorted.clone(),
            Source::NativeStartAfter | Source::Guarded => {
                Arc::new(StartAfterBackend(sorted.clone()))
            }
        };
        let (now, truncated_now) = listing_now(source.wrap(backend), prefixes, service, cap).await;
        assert!(now.is_sorted_by(|a, b| a.key < b.key), "not in key order");
        assert_eq!(fields(&now), fields(&before));
        assert_eq!(truncated_now, truncated_before);
        // The default start-after reads the keys it skips.
        if !matches!(source, Source::DefaultStartAfter) {
            let read_now = sorted.keys_read.load(Ordering::Relaxed);
            assert!(
                read_now <= read_before,
                "read {read_now} keys, before {read_before}"
            );
        }
        let largest_cap = sorted.largest_cap.load(Ordering::Relaxed);
        assert!(
            largest_cap <= 2 * cap + 1,
            "a listing asked for {largest_cap} keys at cap {cap}"
        );
        now
    }

    fn hour(key: &str) -> ListingPrefix {
        ListingPrefix {
            key: key.to_string(),
            granularity: Granularity::Hour,
        }
    }

    fn minute(key: &str) -> ListingPrefix {
        ListingPrefix {
            key: key.to_string(),
            granularity: Granularity::Minute,
        }
    }

    /// `count` trace keys in each listed 10-minute sub-prefix of hour 19.
    fn hour_19(counts: &[(u8, usize)]) -> Vec<String> {
        counts
            .iter()
            .flat_map(|&(ten, count)| {
                (0..count).map(move |n| format!("2026-04-09/19{ten}{n}/api/host-a/{n}-0.bin.gz"))
            })
            .collect()
    }

    #[rstest::rstest]
    #[case::under_cap(&[(0, 1), (3, 2)], 4)]
    #[case::cap_falls_inside_a_sub_prefix(&[(0, 2), (1, 3), (2, 1)], 4)]
    #[case::cap_falls_at_a_sub_prefix_end(&[(0, 2), (1, 2), (4, 3)], 4)]
    #[case::sub_prefix_exactly_at_cap(&[(0, 3), (1, 1)], 3)]
    #[case::sub_prefix_over_cap(&[(0, 4), (5, 1)], 3)]
    #[case::every_sub_prefix_over_cap(&[(0, 4), (1, 4), (2, 4), (3, 4), (4, 4), (5, 4)], 3)]
    #[case::last_sub_prefix_only(&[(5, 5)], 4)]
    #[tokio::test]
    async fn overflowed_hour_lists_the_same_objects(
        #[case] counts: &[(u8, usize)],
        #[case] cap: usize,
        #[values(Source::DefaultStartAfter, Source::NativeStartAfter, Source::Guarded)]
        source: Source,
    ) {
        assert_same_as_before(hour_19(counts), &[hour("2026-04-09/19")], None, cap, source).await;
    }

    /// Keys under an hour but outside its 10-minute sub-prefixes, before and
    /// after them in key order, plus keys the browse filter drops.
    #[rstest::rstest]
    #[case::stray_before_sub_prefixes("2026-04-09/19/stray-0.bin.gz")]
    #[case::stray_after_sub_prefixes("2026-04-09/1960/api/host-a/0-0.bin.gz")]
    #[case::not_a_segment("2026-04-09/1912/api/host-a/0-0.json")]
    #[case::sample_file("2026-04-09/1912/api/host-a/samples/0-0.bin.gz")]
    #[case::other_service("2026-04-09/1912/worker/host-a/0-0.bin.gz")]
    #[case::protected("2026-04-09/1912/api/host-a/../0-0.bin.gz")]
    #[tokio::test]
    async fn overflowed_hour_treats_other_keys_the_same(
        #[case] other: &str,
        #[values(1, 4)] strays: usize,
        #[values(None, Some("api"))] service: Option<&str>,
        #[values(Source::DefaultStartAfter, Source::NativeStartAfter, Source::Guarded)]
        source: Source,
    ) {
        let mut keys = hour_19(&[(1, 2), (2, 2)]);
        keys.extend((0..strays).map(|n| other.replace("0-0", &format!("{n}-9"))));
        assert_same_as_before(keys, &[hour("2026-04-09/19")], service, 3, source).await;
    }

    /// Behind the cache guard an overflowed hour's listing can hold fewer than
    /// the cap, because protected keys counted against it. Its sub-prefixes
    /// are then listed afresh, as before, rather than resumed with a cap that
    /// no longer matches what the backend read.
    #[rstest::rstest]
    #[case::protected_key_first(
        &["1900/api/host-a/../0-0", "1900/api/host-a/1-0", "1900/api/host-a/2-0", "1900/api/host-a/3-0"],
        3
    )]
    #[case::protected_key_in_a_complete_sub_prefix(
        &["1900/api/host-a/../0-0", "1910/api/host-a/1-0", "1910/api/host-a/2-0", "1910/api/host-a/3-0"],
        3
    )]
    #[case::every_key_protected(
        &["1900/api/host-a/../0-0", "1900/api/host-a/../1-0", "1900/api/host-a/../2-0"],
        2
    )]
    #[tokio::test]
    async fn guarded_hour_lists_the_same_objects(#[case] keys: &[&str], #[case] cap: usize) {
        let keys = keys
            .iter()
            .map(|key| format!("2026-04-09/{key}.bin.gz"))
            .collect();
        assert_same_as_before(keys, &[hour("2026-04-09/19")], None, cap, Source::Guarded).await;
    }

    /// The prefix builders go day by day, each day's historical prefixes before
    /// its version=1 ones, which is not key order across midnight. The
    /// response is in key order all the same.
    #[rstest::rstest]
    #[tokio::test]
    async fn prefixes_out_of_key_order_list_in_key_order(
        #[values(Source::DefaultStartAfter, Source::NativeStartAfter, Source::Guarded)]
        source: Source,
    ) {
        let from = 1_781_049_540; // 2026-06-09T23:59:00Z
        let days = crate::source_layout::day_layouts(from, from + 120, LayoutSet::Both).unwrap();
        let (prefixes, _) = service_time_prefixes("traces", &days, "api", Granularity::Hour);
        assert!(
            !prefixes.is_sorted_by(|a, b| a.key < b.key),
            "the builders' order must differ from key order for this test"
        );
        let keys = vec![
            "traces/2026-06-09/2359/api/host-a/1-0.bin.gz".to_string(),
            "traces/version=1/date=2026-06-09/service=api/time=2359/instance=i/boot=b/2-0.bin.gz"
                .to_string(),
            "traces/2026-06-10/0000/api/host-a/3-0.bin.gz".to_string(),
            "traces/version=1/date=2026-06-10/service=api/time=0000/instance=i/boot=b/4-0.bin.gz"
                .to_string(),
        ];
        let listed = assert_same_as_before(keys, &prefixes, Some("api"), 4, source).await;
        assert_eq!(listed.len(), 4);
    }

    /// An overflowed hour is refined, as before, even when its listing already
    /// covers every 10-minute sub-prefix and needs no follow-up.
    #[rstest::rstest]
    #[case::overflowed(2, true)]
    #[case::within_cap(3, false)]
    #[tokio::test]
    async fn overflowed_hour_counts_as_refined(#[case] cap: usize, #[case] refined: bool) {
        let keys = vec![
            "2026-04-09/1900/api/host-a/0-0.bin.gz".to_string(),
            "2026-04-09/1960/api/host-a/1-0.bin.gz".to_string(),
            "2026-04-09/1961/api/host-a/2-0.bin.gz".to_string(),
        ];
        let backend = Arc::new(StartAfterBackend(Arc::new(SortedBackend::new(keys))));
        let listing = fan_out(
            backend,
            BUCKET,
            None,
            listing_jobs(&[hour("2026-04-09/19")], cap),
        )
        .await
        .unwrap();
        assert_eq!(listing.refined, refined);
    }

    /// Walks the keys in reverse, as a directory walk might, keeps the first
    /// `bound` it finds under the prefix, then sorts and caps them: a sorted
    /// listing of `cap` keys that need not be the prefix's first. It keeps the
    /// trait's `lists_first_keys` default.
    struct SamplingBackend {
        keys: Vec<String>,
        bound: usize,
    }

    impl StorageBackend for SamplingBackend {
        fn list_buckets(&self) -> BoxFuture<'_, Vec<BucketInfo>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn list_objects(&self, _bucket: &str, prefix: &str, cap: usize) -> BoxFuture<'_, ListPage> {
            let mut objects: Vec<ObjectInfo> = self
                .keys
                .iter()
                .rev()
                .filter(|key| key.starts_with(prefix))
                .take(self.bound)
                .map(|key| object(key))
                .collect();
            objects.sort_by(|a, b| a.key.cmp(&b.key));
            let truncated = objects.len() > cap;
            objects.truncate(cap);
            Box::pin(async move { Ok(ListPage { objects, truncated }) })
        }

        fn list_objects_all(&self, _bucket: &str, _prefix: &str) -> BoxFuture<'_, Vec<ObjectInfo>> {
            unreachable!("browse never lists without a cap")
        }

        fn list_prefixes(&self, _bucket: &str, _prefix: &str) -> BoxFuture<'_, Vec<String>> {
            unreachable!("the fan-out never lists prefixes")
        }

        fn get_object(&self, _bucket: &str, _key: &str) -> BoxFuture<'_, Vec<u8>> {
            unreachable!("browse never reads objects")
        }

        fn put_object(&self, _bucket: &str, _key: &str, _data: Vec<u8>) -> BoxFuture<'_, ()> {
            unreachable!("browse never writes objects")
        }
    }

    /// The cache guard answers for the backend it wraps.
    #[test]
    fn guard_lists_first_keys_when_its_backend_does() {
        let sorted: Arc<dyn StorageBackend> = Arc::new(SortedBackend::new(Vec::new()));
        let sampling: Arc<dyn StorageBackend> = Arc::new(SamplingBackend {
            keys: Vec::new(),
            bound: 1,
        });
        assert!(Source::Guarded.wrap(sorted).lists_first_keys());
        assert!(!Source::Guarded.wrap(sampling).lists_first_keys());
    }

    /// A backend that may sample is listed afresh, as before, rather than
    /// resumed after a key that need not end the hour's first `cap` keys.
    #[tokio::test]
    async fn sampled_listing_lists_the_same_objects() {
        let backend = Arc::new(SamplingBackend {
            keys: hour_19(&[(0, 3), (1, 3), (2, 3)]),
            bound: 6,
        });
        let prefixes = [hour("2026-04-09/19")];

        let (mut before, truncated_before) = listing_before(&*backend, &prefixes, None, 4).await;
        before.sort_by(|a, b| a.key.cmp(&b.key));
        let (now, truncated_now) = listing_now(backend, &prefixes, None, 4).await;

        assert_eq!(before.len(), 9);
        assert_eq!(fields(&now), fields(&before));
        assert_eq!(truncated_now, truncated_before);
    }

    /// Counts the listings in flight and the listings finished. The hours in
    /// `overflowing` overflow their cap, so each refines into six 10-minute
    /// listings.
    #[derive(Default)]
    struct InFlightBackend {
        overflowing: Vec<String>,
        now: AtomicUsize,
        most: AtomicUsize,
        finished: AtomicUsize,
    }

    impl StorageBackend for InFlightBackend {
        fn list_buckets(&self) -> BoxFuture<'_, Vec<BucketInfo>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn list_objects(
            &self,
            _bucket: &str,
            prefix: &str,
            _cap: usize,
        ) -> BoxFuture<'_, ListPage> {
            let truncated = self.overflowing.iter().any(|hour| hour == prefix);
            Box::pin(async move {
                let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
                tokio::task::yield_now().await;
                self.now.fetch_sub(1, Ordering::SeqCst);
                self.finished.fetch_add(1, Ordering::SeqCst);
                Ok(ListPage {
                    objects: Vec::new(),
                    truncated,
                })
            })
        }

        fn list_objects_all(&self, _bucket: &str, _prefix: &str) -> BoxFuture<'_, Vec<ObjectInfo>> {
            unreachable!("browse never lists without a cap")
        }

        fn list_prefixes(&self, _bucket: &str, _prefix: &str) -> BoxFuture<'_, Vec<String>> {
            unreachable!("the fan-out never lists prefixes")
        }

        fn get_object(&self, _bucket: &str, _key: &str) -> BoxFuture<'_, Vec<u8>> {
            unreachable!("browse never reads objects")
        }

        fn put_object(&self, _bucket: &str, _key: &str, _data: Vec<u8>) -> BoxFuture<'_, ()> {
            unreachable!("browse never writes objects")
        }
    }

    /// The fan-out, follow-ups included, reaches [`LIST_CONCURRENCY`] listings
    /// in flight and never more, and runs every listing. On a current-thread
    /// runtime listings run only while the fan-out waits, and each yields once,
    /// so every listing started is in flight together.
    #[tokio::test(flavor = "current_thread")]
    async fn listings_in_flight_stop_at_the_limit() {
        let keys: Vec<String> = (0..3 * LIST_CONCURRENCY)
            .map(|n| format!("2026-04-{:02}/{:02}", 9 + n / 24, n % 24))
            .collect();
        let backend = Arc::new(InFlightBackend {
            overflowing: keys.iter().step_by(3).cloned().collect(),
            ..InFlightBackend::default()
        });
        let prefixes: Vec<ListingPrefix> = keys.iter().map(|key| hour(key)).collect();

        listing_now(backend.clone(), &prefixes, None, 4).await;

        assert_eq!(backend.most.load(Ordering::SeqCst), LIST_CONCURRENCY);
        let follow_ups = 6 * backend.overflowing.len();
        assert_eq!(
            backend.finished.load(Ordering::SeqCst),
            keys.len() + follow_ups
        );
    }

    /// Yields a seeded number of times before each listing, so listings finish
    /// in a different order from the one they started in.
    struct Shuffled {
        inner: StartAfterBackend,
        seed: u64,
        started: std::sync::Mutex<Vec<String>>,
        finished: std::sync::Mutex<Vec<String>>,
    }

    impl Shuffled {
        fn listing<'a>(
            &'a self,
            prefix: &str,
            listing: BoxFuture<'a, ListPage>,
        ) -> BoxFuture<'a, ListPage> {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::hash::DefaultHasher::new();
            (prefix, self.seed).hash(&mut hasher);
            let yields = hasher.finish() % 16;
            let prefix = prefix.to_string();
            self.started.lock().unwrap().push(prefix.clone());
            Box::pin(async move {
                for _ in 0..yields {
                    tokio::task::yield_now().await;
                }
                let page = listing.await;
                self.finished.lock().unwrap().push(prefix);
                page
            })
        }
    }

    impl StorageBackend for Shuffled {
        fn list_buckets(&self) -> BoxFuture<'_, Vec<BucketInfo>> {
            self.inner.list_buckets()
        }

        fn list_objects(&self, bucket: &str, prefix: &str, cap: usize) -> BoxFuture<'_, ListPage> {
            self.listing(prefix, self.inner.list_objects(bucket, prefix, cap))
        }

        fn lists_first_keys(&self) -> bool {
            self.inner.lists_first_keys()
        }

        fn list_objects_after(
            &self,
            bucket: &str,
            prefix: &str,
            start_after: &str,
            cap: usize,
        ) -> BoxFuture<'_, ListPage> {
            self.listing(
                prefix,
                self.inner
                    .list_objects_after(bucket, prefix, start_after, cap),
            )
        }

        fn list_objects_all(&self, bucket: &str, prefix: &str) -> BoxFuture<'_, Vec<ObjectInfo>> {
            self.inner.list_objects_all(bucket, prefix)
        }

        fn list_prefixes(&self, bucket: &str, prefix: &str) -> BoxFuture<'_, Vec<String>> {
            self.inner.list_prefixes(bucket, prefix)
        }

        fn get_object(&self, bucket: &str, key: &str) -> BoxFuture<'_, Vec<u8>> {
            self.inner.get_object(bucket, key)
        }

        fn put_object(&self, bucket: &str, key: &str, data: Vec<u8>) -> BoxFuture<'_, ()> {
            self.inner.put_object(bucket, key, data)
        }
    }

    /// The listing does not depend on the order the listings finish in,
    /// follow-ups included.
    #[rstest::rstest]
    #[tokio::test]
    async fn finishing_order_does_not_change_the_listing(#[values(1, 2, 3, 4, 5)] seed: u64) {
        let mut keys = Vec::new();
        for hour in ["19", "20", "21", "22"] {
            for ten in 0..6 {
                for n in 0..3 {
                    keys.push(format!("2026-04-09/{hour}{ten}{n}/api/host-a/{n}-0.bin.gz"));
                }
            }
        }
        let prefixes = [
            hour("2026-04-09/19"),
            hour("2026-04-09/20"),
            minute("2026-04-09/2230"),
            hour("2026-04-09/21"),
        ];
        let reference = SortedBackend::new(keys.clone());
        let (mut before, truncated_before) = listing_before(&reference, &prefixes, None, 5).await;
        before.sort_by(|a, b| a.key.cmp(&b.key));
        let backend = Arc::new(Shuffled {
            inner: StartAfterBackend(Arc::new(SortedBackend::new(keys))),
            seed,
            started: Default::default(),
            finished: Default::default(),
        });

        let (now, truncated_now) = listing_now(backend.clone(), &prefixes, None, 5).await;

        assert_eq!(fields(&now), fields(&before));
        assert_eq!(truncated_now, truncated_before);
        assert_ne!(
            *backend.finished.lock().unwrap(),
            *backend.started.lock().unwrap(),
            "the listings must finish out of order"
        );
    }

    /// A small deterministic generator, so the sweep needs no new dependency.
    struct XorShift(u64);

    impl XorShift {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }
    }

    /// Random dense and sparse hours, stray, filtered and protected keys, both
    /// services, caps from 1 to 6 and prefixes in any order, against the
    /// listing before.
    #[rstest::rstest]
    #[tokio::test]
    async fn random_listings_match_the_listing_before(
        #[values(Source::DefaultStartAfter, Source::NativeStartAfter, Source::Guarded)]
        source: Source,
    ) {
        let services = ["api", "worker"];
        for seed in 1..=400u64 {
            let mut rng = XorShift(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let cap = 1 + rng.below(6) as usize;
            let mut keys = Vec::new();
            for hour in ["19", "20", "21"] {
                let density = rng.below(4);
                for ten in 0..7 {
                    for n in 0..rng.below(density * cap as u64 + 1) {
                        let minute = rng.below(10);
                        let service = services[rng.below(2) as usize];
                        let host = ["host-a", "host-b", "host-a/.."][rng.below(3) as usize];
                        let suffix = match rng.below(12) {
                            0 => ".json",
                            1 => "/samples/x.bin.gz",
                            2 => ".bin",
                            _ => ".bin.gz",
                        };
                        keys.push(format!(
                            "2026-04-09/{hour}{ten}{minute}/{service}/{host}/{seed}-{n}{suffix}"
                        ));
                    }
                }
                if rng.below(3) == 0 {
                    keys.push(format!("2026-04-09/{hour}/stray-{seed}.bin.gz"));
                }
            }
            let mut prefixes = [
                hour("2026-04-09/19"),
                hour("2026-04-09/20"),
                minute("2026-04-09/2130"),
            ];
            prefixes.rotate_left(rng.below(3) as usize);
            let service = [None, Some("api")][rng.below(2) as usize];
            assert_same_as_before(keys, &prefixes, service, cap, source).await;
        }
    }

    #[test]
    fn overflowed_hour_resumes_the_sub_prefix_it_stopped_in() {
        let job = ListJob {
            order: (3, 0, 0),
            prefix: "2026-04-09/19".to_string(),
            start_after: None,
            cap: 4,
            refine_on_overflow: true,
        };
        let objects = hour_19(&[(0, 2), (2, 3)])
            .iter()
            .take(4)
            .map(|key| object(key))
            .collect();

        let (kept, follow_ups) = refine_overflowed_hour(&job, objects, true);

        assert_eq!(kept.len(), 4);
        let follow_ups: Vec<_> = follow_ups
            .iter()
            .map(|job| {
                (
                    job.order,
                    job.prefix.as_str(),
                    job.start_after.as_deref(),
                    job.cap,
                )
            })
            .collect();
        assert_eq!(
            follow_ups,
            [
                (
                    (3, 3, 1),
                    "2026-04-09/192",
                    Some("2026-04-09/1921/api/host-a/1-0.bin.gz"),
                    2
                ),
                ((3, 4, 0), "2026-04-09/193", None, 4),
                ((3, 5, 0), "2026-04-09/194", None, 4),
                ((3, 6, 0), "2026-04-09/195", None, 4),
            ]
        );
    }

    /// A listing that is not the hour's first `cap` keys in key order is not
    /// split: every sub-prefix is listed afresh with the full cap, as before.
    #[rstest::rstest]
    #[case::filtered_after_the_cap(hour_19(&[(0, 2), (2, 3)]).into_iter().take(3).collect(), true)]
    #[case::out_of_key_order(hour_19(&[(0, 2), (2, 3)]).into_iter().take(4).rev().collect(), true)]
    #[case::backend_may_sample(hour_19(&[(0, 2), (2, 3)]).into_iter().take(4).collect(), false)]
    fn listing_that_is_not_the_first_keys_refines_afresh(
        #[case] keys: Vec<String>,
        #[case] lists_first_keys: bool,
    ) {
        let job = ListJob {
            order: (3, 0, 0),
            prefix: "2026-04-09/19".to_string(),
            start_after: None,
            cap: 4,
            refine_on_overflow: true,
        };

        let (kept, follow_ups) = refine_overflowed_hour(
            &job,
            keys.iter().map(|key| object(key)).collect(),
            lists_first_keys,
        );

        assert!(kept.is_empty());
        let follow_ups: Vec<_> = follow_ups
            .into_iter()
            .map(|job| (job.order, job.prefix, job.start_after, job.cap))
            .collect();
        let fresh: Vec<_> = (0..6u8)
            .map(|digit| ((3, digit + 1, 0), format!("2026-04-09/19{digit}"), None, 4))
            .collect();
        assert_eq!(follow_ups, fresh);
    }

    /// The spliced body is byte for byte what serializing a [`BrowseResponse`]
    /// gives, including empty chunks and keys that need JSON escaping.
    #[rstest::rstest]
    #[case::no_objects(vec![vec![], vec![]], false)]
    #[case::one_chunk(vec![vec!["a.bin.gz"]], true)]
    #[case::empty_chunks_between(vec![vec![], vec!["a.bin.gz", "b.bin.gz"], vec![], vec!["c.bin.gz"], vec![]], false)]
    #[case::escaping(vec![vec!["q\"uote\\.bin.gz", "tab\t\u{1}.bin.gz"], vec!["é😀.bin.gz"]], true)]
    #[tokio::test]
    async fn body_matches_serde(#[case] chunks: Vec<Vec<&str>>, #[case] truncated: bool) {
        let chunks: Vec<Vec<ObjectInfo>> = chunks
            .iter()
            .map(|keys| {
                keys.iter()
                    .enumerate()
                    .map(|(n, key)| ObjectInfo {
                        key: key.to_string(),
                        size: n as i64,
                        last_modified: (n % 2 == 0).then(|| "2026-04-09T19:00:00Z".to_string()),
                    })
                    .collect()
            })
            .collect();
        let expected = serde_json::to_vec(&BrowseResponse {
            objects: chunks.concat(),
            truncated,
        })
        .unwrap();

        let response = browse_body(
            chunks
                .iter()
                .map(|objects| ObjectChunk::matching(objects, None))
                .collect(),
            truncated,
        );

        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            expected.len().to_string().as_str()
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(body.to_vec()).unwrap(),
            String::from_utf8(expected).unwrap()
        );
    }

    /// Fails its listing of `fail`, never finishes `stall`, and panics on
    /// `panic`; every other prefix lists empty.
    struct FailingBackend {
        fail: &'static str,
        stall: &'static str,
        panic: &'static str,
        /// Fires when the stalled listing is dropped unfinished.
        stall_dropped: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        /// The span each listing started in.
        spans: std::sync::Mutex<Vec<Option<&'static str>>>,
    }

    impl FailingBackend {
        fn new(fail: &'static str, stall: &'static str, panic: &'static str) -> Self {
            Self {
                fail,
                stall,
                panic,
                stall_dropped: std::sync::Mutex::new(None),
                spans: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    /// Sends on drop.
    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                // The test may have stopped waiting; then nobody is told.
                sender.send(()).ok();
            }
        }
    }

    impl StorageBackend for FailingBackend {
        fn list_buckets(&self) -> BoxFuture<'_, Vec<BucketInfo>> {
            unreachable!()
        }

        fn list_objects(
            &self,
            _bucket: &str,
            prefix: &str,
            _cap: usize,
        ) -> BoxFuture<'_, ListPage> {
            let span = tracing::Span::current().metadata().map(|meta| meta.name());
            self.spans.lock().unwrap().push(span);
            let prefix = prefix.to_string();
            Box::pin(async move {
                if prefix == self.fail {
                    return Err(StorageError::Other(format!("cannot list {prefix}")));
                }
                if prefix == self.stall {
                    let _signal = DropSignal(self.stall_dropped.lock().unwrap().take());
                    std::future::pending::<()>().await;
                }
                if prefix == self.panic {
                    panic!("listing {prefix} panicked");
                }
                Ok(ListPage {
                    objects: vec![],
                    truncated: false,
                })
            })
        }

        fn list_objects_all(&self, _bucket: &str, _prefix: &str) -> BoxFuture<'_, Vec<ObjectInfo>> {
            unreachable!()
        }

        fn list_prefixes(&self, _bucket: &str, _prefix: &str) -> BoxFuture<'_, Vec<String>> {
            unreachable!()
        }

        fn get_object(&self, _bucket: &str, _key: &str) -> BoxFuture<'_, Vec<u8>> {
            unreachable!()
        }

        fn put_object(&self, _bucket: &str, _key: &str, _data: Vec<u8>) -> BoxFuture<'_, ()> {
            unreachable!()
        }
    }

    /// The first listing to fail fails the browse at once, and the listings
    /// still running are cancelled rather than awaited.
    #[tokio::test(start_paused = true)]
    async fn first_failure_fails_the_browse_and_cancels_the_rest() {
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let backend = FailingBackend::new("p2", "p0", "none");
        *backend.stall_dropped.lock().unwrap() = Some(dropped_tx);
        let prefixes: Vec<ListingPrefix> = (0..4).map(|n| minute(&format!("p{n}"))).collect();

        // Time is paused, so a browse that awaited the stalled listing fails
        // here at once instead of hanging.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            fan_out(Arc::new(backend), BUCKET, None, listing_jobs(&prefixes, 10)),
        )
        .await
        .expect("the browse must not wait for the stalled listing");

        match result {
            Err(StorageError::Other(message)) => assert_eq!(message, "cannot list p2"),
            Err(other) => panic!("unexpected error {other:?}"),
            Ok(_) => panic!("the failed listing must fail the browse"),
        }
        // The sender is either sent by the stalled listing's drop or dropped
        // with the backend once no task holds it; a leaked listing keeps it.
        tokio::time::timeout(std::time::Duration::from_secs(60), dropped_rx)
            .await
            .expect("the stalled listing is dropped, not leaked")
            .ok();
    }

    /// Each listing task runs in the request's span, so its logs and timing
    /// keep the request's context.
    #[tokio::test]
    async fn listings_run_in_the_request_span() {
        let _subscriber = tracing::subscriber::set_default(tracing_subscriber::registry());
        let backend = Arc::new(FailingBackend::new("none", "none", "none"));
        let prefixes: Vec<ListingPrefix> = (0..3).map(|n| minute(&format!("p{n}"))).collect();

        fan_out(backend.clone(), BUCKET, None, listing_jobs(&prefixes, 10))
            .instrument(tracing::info_span!("browse_request"))
            .await
            .unwrap();

        assert_eq!(*backend.spans.lock().unwrap(), [Some("browse_request"); 3]);
    }

    #[tokio::test]
    #[should_panic(expected = "listing p1 panicked")]
    async fn listing_panic_reaches_the_request() {
        let backend = Arc::new(FailingBackend::new("none", "none", "p1"));
        let prefixes: Vec<ListingPrefix> = (0..3).map(|n| minute(&format!("p{n}"))).collect();
        let listed = fan_out(backend, BUCKET, None, listing_jobs(&prefixes, 10)).await;
        panic!(
            "the listing panic did not reach the request: {:?}",
            listed.is_ok()
        );
    }
}
