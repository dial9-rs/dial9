//! `/api/browse` for a dense service, served end to end by the viewer's router
//! over a fake S3 that answers `ListObjectsV2` in S3's wire format, so the
//! listing goes through the AWS SDK's real request and decode path.
//!
//! The bucket is synthetic and dense, the case where every listing overflows:
//! - every 10-minute bucket holds more keys than the 10,000-key per-prefix cap;
//! - a segment every 20 s from each instance of a large, rotating fleet;
//! - UUID instance ids, hex boot ids, and sizes mostly 16–32 KB with one in
//!   ten up to 1 MB;
//! - each `<Contents>` carries the elements S3 returns for a standard object:
//!   Key, LastModified, ETag, ChecksumAlgorithm, ChecksumType, Size,
//!   StorageClass.
//!
//! `BROWSE_BENCH_HOURS` (default 2) sets the browsed window. Pin the process to
//! fewer CPUs (`taskset`) to see a smaller host: the runtime sizes its workers
//! from the CPUs it may run on.

use std::sync::Arc;

use aws_smithy_types::body::SdkBody;
use criterion::{Criterion, criterion_group, criterion_main};
use dial9_viewer::server::{AppState, router};
use dial9_viewer::storage::{S3Backend, StorageBackend};

const BUCKET: &str = "bench-bucket";
const BASE: &str = "traces";
const SERVICE: &str = "example-service";
/// 2026-01-15T10:00:00Z.
const WINDOW_START: i64 = 1_768_471_200;
/// Keys per minute: 20% over the 10,000-key cap per 10-minute bucket.
const KEYS_PER_MINUTE: usize = 1_200;
const SEGMENTS_PER_INSTANCE_MINUTE: usize = 3;
const FLEET: u64 = 50_000;

/// A sorted bucket, with each key's `<Contents>` element prebuilt so serving a
/// page costs little next to decoding it.
struct FakeS3 {
    keys: Vec<String>,
    contents: Vec<String>,
}

fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

fn instance_id(instance: u64) -> String {
    let (a, b) = (mix(instance), mix(!instance));
    format!(
        "{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0xfff,
        b >> 52,
        b & 0xffff_ffff_ffff
    )
}

fn boot_id(instance: u64) -> String {
    format!("{:08x}", mix(instance ^ 0xb007) >> 32)
}

fn size(n: u64) -> u64 {
    match mix(n) % 10 {
        9 => 64_000 + mix(n ^ 1) % 960_000,
        _ => 16_000 + mix(n ^ 2) % 16_000,
    }
}

impl FakeS3 {
    fn new(hours: i64) -> Self {
        let mut keys = Vec::new();
        let mut serial = 0u64;
        for minute in 0..hours * 60 {
            let start = WINDOW_START + minute * 60;
            let at = time::OffsetDateTime::from_unix_timestamp(start).unwrap();
            let date = format!(
                "{:04}-{:02}-{:02}",
                at.year(),
                u8::from(at.month()),
                at.day()
            );
            let hhmm = format!("{:02}{:02}", at.hour(), at.minute());
            for slot in 0..KEYS_PER_MINUTE / SEGMENTS_PER_INSTANCE_MINUTE {
                let instance = mix(minute as u64 * 7_919 + slot as u64) % FLEET;
                let id = instance_id(instance);
                let boot = boot_id(instance);
                for segment in 0..SEGMENTS_PER_INSTANCE_MINUTE {
                    serial += 1;
                    keys.push(format!(
                        "{BASE}/version=1/date={date}/service={SERVICE}/time={hhmm}/instance={id}/boot={boot}/{}-{serial}.bin.gz",
                        start + (60 / SEGMENTS_PER_INSTANCE_MINUTE * segment) as i64
                    ));
                }
            }
        }
        keys.sort();
        let contents = keys
            .iter()
            .enumerate()
            .map(|(n, key)| {
                format!(
                    "<Contents><Key>{key}</Key><LastModified>2026-01-15T10:00:23.000Z</LastModified>\
                     <ETag>&quot;{:032x}&quot;</ETag><ChecksumAlgorithm>CRC32</ChecksumAlgorithm>\
                     <ChecksumType>FULL_OBJECT</ChecksumType><Size>{}</Size>\
                     <StorageClass>STANDARD</StorageClass></Contents>",
                    mix(n as u64) as u128 * 0x85eb,
                    size(n as u64)
                )
            })
            .collect();
        Self { keys, contents }
    }

    /// Answer one `ListObjectsV2` request.
    fn list(&self, query: &str) -> String {
        let mut prefix = String::new();
        let mut delimiter = None;
        let mut after = String::new();
        let mut max_keys = 1000usize;
        for (name, value) in form_urlencoded::parse(query.as_bytes()) {
            match name.as_ref() {
                "prefix" => prefix = value.into_owned(),
                "delimiter" => delimiter = Some(value.into_owned()),
                "max-keys" => max_keys = value.parse().unwrap(),
                // The token is the hex of the last key returned.
                "continuation-token" => {
                    after = String::from_utf8(hex::decode(value.as_ref()).unwrap()).unwrap();
                }
                "start-after" if after.is_empty() => after = value.into_owned(),
                _ => {}
            }
        }
        let begin = self.keys.partition_point(|key| {
            key.as_str() < prefix.as_str() || key.as_str() <= after.as_str()
        });
        let mut body = String::new();
        let mut count = 0;
        let mut last = None;
        let mut truncated = false;
        let mut common: Option<String> = None;
        for (index, key) in self.keys[begin..].iter().enumerate() {
            if !key.starts_with(&prefix) {
                break;
            }
            let rolled_up = delimiter.as_deref().and_then(|d| {
                key[prefix.len()..]
                    .find(d)
                    .map(|at| key[..prefix.len() + at + d.len()].to_string())
            });
            if let (Some(rolled), Some(current)) = (&rolled_up, &common)
                && rolled == current
            {
                last = Some(key.clone());
                continue;
            }
            if count == max_keys {
                truncated = true;
                break;
            }
            match rolled_up {
                Some(rolled) => {
                    body.push_str(&format!(
                        "<CommonPrefixes><Prefix>{rolled}</Prefix></CommonPrefixes>"
                    ));
                    common = Some(rolled);
                }
                None => body.push_str(&self.contents[begin + index]),
            }
            count += 1;
            last = Some(key.clone());
        }
        let token = match (truncated, last) {
            (true, Some(last)) => format!(
                "<NextContinuationToken>{}</NextContinuationToken>",
                hex::encode(last)
            ),
            _ => String::new(),
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>{BUCKET}</Name><Prefix>{prefix}</Prefix>{token}<KeyCount>{count}</KeyCount><MaxKeys>{max_keys}</MaxKeys><IsTruncated>{truncated}</IsTruncated>{body}</ListBucketResult>"#
        )
    }
}

fn s3_backend(fake: Arc<FakeS3>) -> S3Backend {
    let http_client = aws_smithy_http_client::test_util::infallible_client_fn(
        move |request: http::Request<SdkBody>| {
            let query = request.uri().query().unwrap_or_default();
            http::Response::builder()
                .status(200)
                .header("content-type", "application/xml")
                .body(SdkBody::from(fake.list(query)))
                .unwrap()
        },
    );
    let config = aws_sdk_s3::config::Builder::new()
        .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
        .credentials_provider(aws_sdk_s3::config::Credentials::new(
            "bench", "bench", None, None, "bench",
        ))
        .region(aws_sdk_s3::config::Region::new("us-east-1"))
        .endpoint_url("http://fake-s3.invalid")
        .force_path_style(true)
        .http_client(http_client)
        .build();
    S3Backend::from_client(aws_sdk_s3::Client::from_conf(config))
}

fn bench_browse(c: &mut Criterion) {
    let hours: i64 = std::env::var("BROWSE_BENCH_HOURS")
        .ok()
        .map(|hours| hours.parse().expect("BROWSE_BENCH_HOURS is a whole number"))
        .unwrap_or(2);
    let fake = Arc::new(FakeS3::new(hours));
    let keys = fake.keys.len();
    let runtime = tokio::runtime::Runtime::new().unwrap();

    // One page, as the browse listings fetch it: the SDK's cost per page.
    let backend = s3_backend(fake.clone());
    let minute_prefix = format!("{BASE}/version=1/date=2026-01-15/service={SERVICE}/time=1000/");
    c.bench_function("list_objects_v2_page_1000_keys", |b| {
        b.iter(|| {
            runtime
                .block_on(backend.list_objects(BUCKET, &minute_prefix, 1000))
                .unwrap()
        });
    });

    let state =
        AppState::new(Arc::new(s3_backend(fake)), Some(BUCKET.into()), None).with_byo_creds(true);
    let base = runtime.block_on(async {
        // Loopback only.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
        format!("http://{addr}")
    });
    let url = format!(
        "{base}/api/browse?bucket={BUCKET}&prefix={BASE}&service={SERVICE}&from={WINDOW_START}&to={}",
        WINDOW_START + hours * 3600
    );
    let client = reqwest::Client::new();
    let browse = || async {
        let response = client.get(&url).send().await.unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        response.bytes().await.unwrap()
    };
    let body: serde_json::Value = serde_json::from_slice(&runtime.block_on(browse())).unwrap();
    let objects = body["objects"].as_array().unwrap().len();
    assert_eq!(
        body["truncated"], true,
        "every 10-minute bucket overflows its cap"
    );
    eprintln!("browse bench: {keys} keys in the bucket, {objects} objects returned over {hours} h");

    let mut group = c.benchmark_group("browse_dense_service");
    group.sample_size(10);
    group.bench_function(format!("{hours}h"), |b| {
        b.iter(|| runtime.block_on(browse()))
    });
    group.finish();
}

criterion_group!(benches, bench_browse);
criterion_main!(benches);
