use assert2::check;
use dial9_viewer::server::{AppState, UploadLimits, router};
use dial9_viewer::storage::{
    BucketInfo, ListPage, LocalBackend, ObjectInfo, S3Backend, StorageBackend, StorageError,
};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// In-memory fake backend for tests that don't need S3.
struct FakeBackend;

impl StorageBackend for FakeBackend {
    fn list_buckets(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BucketInfo>, StorageError>> + Send + '_>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn list_objects(
        &self,
        _bucket: &str,
        _prefix: &str,
        _cap: usize,
    ) -> Pin<Box<dyn Future<Output = Result<ListPage, StorageError>> + Send + '_>> {
        Box::pin(async {
            Ok(ListPage {
                objects: vec![],
                truncated: false,
            })
        })
    }

    fn list_objects_all(
        &self,
        _bucket: &str,
        _prefix: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ObjectInfo>, StorageError>> + Send + '_>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn list_prefixes(
        &self,
        _bucket: &str,
        _prefix: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, StorageError>> + Send + '_>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn get_object(
        &self,
        _bucket: &str,
        _key: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, StorageError>> + Send + '_>> {
        Box::pin(async { Err(StorageError::NotFound("fake".into())) })
    }

    fn put_object(
        &self,
        _bucket: &str,
        _key: &str,
        _data: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), StorageError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

fn fake_s3_client(fs_root: &std::path::Path) -> aws_sdk_s3::Client {
    let s3_config = aws_sdk_s3::Config::builder()
        .behavior_version_latest()
        .credentials_provider(aws_sdk_s3::config::Credentials::new(
            "test", "test", None, None, "test",
        ))
        .region(aws_sdk_s3::config::Region::new("us-east-1"))
        .http_client(fake_s3_http_client(fs_root))
        .force_path_style(true)
        .build();

    aws_sdk_s3::Client::from_conf(s3_config)
}

/// Build the s3s-backed HTTP client (without wrapping it in an `aws_sdk_s3`
/// client). Used both by [`fake_s3_client`] and by the ephemeral
/// bring-your-own-credentials path, which needs to inject this connector into
/// `EphemeralS3Config`.
fn fake_s3_http_client(fs_root: &std::path::Path) -> aws_sdk_s3::config::SharedHttpClient {
    let fs = s3s_fs::FileSystem::new(fs_root).unwrap();
    let mut builder = s3s::service::S3ServiceBuilder::new(fs);
    builder.set_auth(s3s::auth::SimpleAuth::from_single("test", "test"));
    let s3_service = builder.build();
    let s3_client: s3s_aws::Client = s3_service.into();
    aws_sdk_s3::config::SharedHttpClient::new(s3_client)
}

/// An `EphemeralS3Config` pointed at the s3s fake, so the header → ephemeral
/// client → fake-S3 path can be exercised in tests.
fn fake_ephemeral_config(fs_root: &std::path::Path) -> dial9_viewer::storage::EphemeralS3Config {
    dial9_viewer::storage::EphemeralS3Config {
        http_client: fake_s3_http_client(fs_root),
        // s3s ignores the host, but an endpoint is required so the SDK doesn't
        // try to resolve real S3 DNS.
        endpoint_url: Some("http://localhost:0".to_string()),
        force_path_style: true,
    }
}

/// A backend that always errors — used to prove a request was served by the
/// header-supplied ephemeral backend and NOT the server's default backend.
struct ErroringBackend;

impl StorageBackend for ErroringBackend {
    fn list_buckets(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BucketInfo>, StorageError>> + Send + '_>> {
        Box::pin(async { Err(StorageError::Other("default backend used".into())) })
    }

    fn list_objects(
        &self,
        _bucket: &str,
        _prefix: &str,
        _cap: usize,
    ) -> Pin<Box<dyn Future<Output = Result<ListPage, StorageError>> + Send + '_>> {
        Box::pin(async { Err(StorageError::Other("default backend used".into())) })
    }

    fn list_objects_all(
        &self,
        _bucket: &str,
        _prefix: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ObjectInfo>, StorageError>> + Send + '_>> {
        Box::pin(async { Err(StorageError::Other("default backend used".into())) })
    }

    fn list_prefixes(
        &self,
        _bucket: &str,
        _prefix: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, StorageError>> + Send + '_>> {
        Box::pin(async { Err(StorageError::Other("default backend used".into())) })
    }

    fn get_object(
        &self,
        _bucket: &str,
        _key: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, StorageError>> + Send + '_>> {
        Box::pin(async { Err(StorageError::Other("default backend used".into())) })
    }

    fn put_object(
        &self,
        _bucket: &str,
        _key: &str,
        _data: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), StorageError>> + Send + '_>> {
        Box::pin(async { Err(StorageError::Other("default backend used".into())) })
    }
}

async fn start_server(state: AppState) -> String {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let state = state.with_dev_ui_dir(ui_dir);
    let app = router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

// --- basic tests ---

#[tokio::test]
async fn serves_static_files() {
    let state = AppState::new(Arc::new(FakeBackend), None, None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/index.html"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body = resp.text().await.unwrap();
    check!(body.contains("dial9"));

    let resp = client
        .get(format!("{base}/viewer.html"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body = resp.text().await.unwrap();
    check!(body.contains("Trace Viewer"));
}

#[tokio::test]
async fn config_returns_defaults() {
    let state = AppState::new(
        Arc::new(FakeBackend),
        Some("my-bucket".into()),
        Some("my-prefix".into()),
    );
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp: serde_json::Value = client
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp["default_bucket"] == "my-bucket");
    check!(resp["default_prefix"] == "my-prefix");
    check!(resp.get("browser_home_path").is_none());
    // T15: the bucket-picker filter is config-driven; "dial9" is the default.
    check!(resp["bucket_filter"] == "dial9");
}

/// `/api/config` advertises a server-configured `bucket_filter` (T15): the
/// picker's trace-bucket predicate is no longer hardcoded client-side, so a
/// deployment whose buckets are not named `*dial9*` can surface them.
#[tokio::test]
async fn config_reports_custom_bucket_filter() {
    let state = AppState::new(Arc::new(FakeBackend), None, None).with_bucket_filter("acme-traces");
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp: serde_json::Value = client
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp["bucket_filter"] == "acme-traces");
}

#[tokio::test]
async fn config_returns_nulls_when_no_defaults() {
    let state = AppState::new(Arc::new(FakeBackend), None, None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp: serde_json::Value = client
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp["default_bucket"].is_null());
    check!(resp["default_prefix"].is_null());
}

// --- s3s integration tests ---

/// Upload a test object via the S3 API.
async fn put_object(client: &aws_sdk_s3::Client, bucket: &str, key: &str, data: &[u8]) {
    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(data.to_vec().into())
        .send()
        .await
        .unwrap();
}

fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// Set up a fake S3 environment: returns (upload_client, backend, base_url).
async fn setup_s3_test(
    bucket: &str,
    default_bucket: Option<String>,
    default_prefix: Option<String>,
) -> (aws_sdk_s3::Client, String, tempfile::TempDir) {
    let s3_root = tempfile::tempdir().unwrap();
    std::fs::create_dir(s3_root.path().join(bucket)).unwrap();

    // One client for uploading test data
    let upload_client = fake_s3_client(s3_root.path());
    // Separate client for the backend (s3s-fs doesn't share state across instances,
    // but they share the same filesystem root)
    let backend = S3Backend::from_client(fake_s3_client(s3_root.path()));

    let state =
        AppState::new(Arc::new(backend), default_bucket, default_prefix).with_byo_creds(true);
    let base = start_server(state).await;
    (upload_client, base, s3_root)
}

#[tokio::test]
async fn prefixes_discovers_top_level_prefixes() {
    let (s3, base, _dir) = setup_s3_test("test-bucket", Some("test-bucket".into()), None).await;
    let client = reqwest::Client::new();

    put_object(&s3, "test-bucket", "traces/2026-04-09/file.bin", b"data").await;
    put_object(&s3, "test-bucket", "logs/other.bin", b"data").await;

    let resp: Vec<String> = client
        .get(format!("{base}/api/prefixes"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp.contains(&"traces/".to_string()));
    check!(resp.contains(&"logs/".to_string()));
}

// --- /api/object (raw single-object passthrough) tests ---

/// The defining property of /api/object: it serves a `.bin.gz` object's bytes
/// VERBATIM, still gzipped — it must NOT decompress (that's the browser's job
/// via fetchTraces).
#[tokio::test]
async fn object_serves_raw_gzipped_bytes() {
    let (s3, base, _dir) = setup_s3_test("obj-bucket", Some("obj-bucket".into()), None).await;
    let client = reqwest::Client::new();

    let plaintext = b"DECOMPRESSED_TRACE_BODY";
    let gzipped = gzip_bytes(plaintext);
    put_object(&s3, "obj-bucket", "seg.bin.gz", &gzipped).await;

    let resp = client
        .get(format!("{base}/api/object?key=seg.bin.gz"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body = resp.bytes().await.unwrap();
    // Bytes are the raw gzip stream, NOT the decompressed plaintext.
    check!(body.as_ref() == gzipped.as_slice());
    check!(body.as_ref() != plaintext.as_slice());
    // Sanity: a gzip stream starts with the 0x1f 0x8b magic.
    check!(body.len() >= 2 && body[0] == 0x1f && body[1] == 0x8b);
}

/// An uncompressed object is returned verbatim too.
#[tokio::test]
async fn object_serves_uncompressed_bytes() {
    let (s3, base, _dir) = setup_s3_test("obj-bucket", Some("obj-bucket".into()), None).await;
    let client = reqwest::Client::new();

    let data = b"raw uncompressed object";
    put_object(&s3, "obj-bucket", "raw.bin", data).await;

    let resp = client
        .get(format!("{base}/api/object?key=raw.bin"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body = resp.bytes().await.unwrap();
    check!(body.as_ref() == data);
}

/// An S3 object carries its ETag, a matching `If-None-Match` gets a bodiless
/// 304, and a rewritten key is served fresh.
#[tokio::test]
async fn object_revalidates_with_etag() {
    let (s3, base, _dir) = setup_s3_test("obj-bucket", Some("obj-bucket".into()), None).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/api/object?key=seg.bin");
    put_object(&s3, "obj-bucket", "seg.bin", b"v1").await;

    let resp = client.get(&url).send().await.unwrap();
    check!(resp.status().as_u16() == 200);
    check!(resp.headers()["cache-control"] == "private, max-age=86400, immutable");
    let etag = resp.headers()["etag"].clone();

    let resp = client
        .get(&url)
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 304);
    check!(resp.headers()["cache-control"] == "private, max-age=86400, immutable");
    check!(resp.bytes().await.unwrap().is_empty());

    put_object(&s3, "obj-bucket", "seg.bin", b"v2").await;
    let resp = client
        .get(&url)
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    check!(resp.headers()["etag"] != etag);
    check!(resp.bytes().await.unwrap().as_ref() == b"v2");
}

/// A large object must stream back byte-for-byte intact. Because the handler
/// now uses `Body::from_stream` instead of buffering, this exercises the
/// multi-chunk path: the s3s fake delivers the body in several `ByteStream`
/// chunks and they must reassemble exactly. Kept to a few MB so it stays cheap.
#[tokio::test]
async fn object_streams_large_object_intact() {
    let (s3, base, _dir) = setup_s3_test("obj-bucket", Some("obj-bucket".into()), None).await;
    let client = reqwest::Client::new();

    // 4MB of non-trivial bytes so a single read can't accidentally satisfy it.
    let big: Vec<u8> = (0..4 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    put_object(&s3, "obj-bucket", "big.bin", &big).await;

    let resp = client
        .get(format!("{base}/api/object?key=big.bin"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body = resp.bytes().await.unwrap();
    check!(body.len() == big.len());
    check!(body.as_ref() == big.as_slice());
}

#[tokio::test]
async fn object_requires_key() {
    let state = AppState::new(Arc::new(FakeBackend), Some("test-bucket".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/object?key=&bucket=test-bucket"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
}

/// BYO credentials: /api/object must be served by the header-supplied ephemeral
/// backend (the s3s fake), not the erroring default backend.
#[tokio::test]
async fn byo_credentials_serve_object_from_headers() {
    let (s3, base, _dir) = setup_byo_test("byo-bucket").await;
    let client = reqwest::Client::new();

    let data = b"BYO_OBJECT_BYTES";
    let gzipped = gzip_bytes(data);
    put_object(&s3, "byo-bucket", "seg.bin.gz", &gzipped).await;

    let resp = client
        .get(format!(
            "{base}/api/object?key=seg.bin.gz&bucket=byo-bucket"
        ))
        .header(H_AKID, "test")
        .header(H_SECRET, "test")
        .header(H_REGION, "us-east-1")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body = resp.bytes().await.unwrap();
    // Served raw (still gzipped) by the ephemeral backend.
    check!(body.as_ref() == gzipped.as_slice());
}

/// `/api/browse` must fan a window out across the finer time buckets that
/// cover it and merge the results. This is the fix for the silent-truncation
/// bug: the browser used to query one *hour* prefix per hour, overflowing the
/// listing cap on busy hours. Here three segments land in two different
/// 10-minute buckets (1910 and 1925) within the same window; a single browse
/// call must return all three.
#[tokio::test]
async fn browse_fans_out_across_time_buckets() {
    let (s3, base, _dir) = setup_s3_test("traces-bucket", Some("traces-bucket".into()), None).await;
    let client = reqwest::Client::new();

    // 2026-04-09 19:10:00Z .. 19:25:00Z, split across the v1 and historical
    // layouts to exercise migration listings.
    put_object(
        &s3,
        "traces-bucket",
        "version=1/date=2026-04-09/service=svc/time=1910/instance=hostA/boot=boot/1000-0.bin.gz",
        &gzip_bytes(b"a"),
    )
    .await;
    put_object(
        &s3,
        "traces-bucket",
        "2026-04-09/1912/svc/hostB/1001-0.bin.gz",
        &gzip_bytes(b"b"),
    )
    .await;
    put_object(
        &s3,
        "traces-bucket",
        "version=1/date=2026-04-09/service=svc/time=1925/instance=hostC/boot=boot/1002-0.bin.gz",
        &gzip_bytes(b"c"),
    )
    .await;
    // Outside the window — must NOT be returned.
    put_object(
        &s3,
        "traces-bucket",
        "2026-04-09/2010/svc/hostD/1003-0.bin.gz",
        &gzip_bytes(b"d"),
    )
    .await;

    // 19:08:00Z .. 19:30:00Z (epoch seconds). Spans the 1910 and 1920 ten-minute
    // buckets; the 20:10 segment is an hour later and excluded.
    let from = 1_775_761_680; // 2026-04-09T19:08:00Z
    let to = from + 22 * 60; // 19:30:00Z
    let resp = client
        .get(format!(
            "{base}/api/browse?bucket=traces-bucket&from={from}&to={to}"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let objects = body["objects"].as_array().unwrap();
    check!(objects.len() == 3);
    check!(body["truncated"] == false);
    let keys: Vec<&str> = objects.iter().map(|o| o["key"].as_str().unwrap()).collect();
    check!(keys.iter().any(|k| k.contains("1910")));
    check!(keys.iter().any(|k| k.contains("1912")));
    check!(keys.iter().any(|k| k.contains("1925")));
    check!(!keys.iter().any(|k| k.contains("2010")));
}

/// `/api/browse` combines the server's default prefix with the request's
/// `prefix` param.
#[tokio::test]
async fn browse_honors_default_and_request_prefix() {
    let (s3, base, _dir) = setup_s3_test(
        "test-bucket",
        Some("test-bucket".into()),
        Some("root".into()),
    )
    .await;
    let client = reqwest::Client::new();

    put_object(
        &s3,
        "test-bucket",
        "root/team-a/2026-04-09/1910/svc/host/1000-0.bin.gz",
        &gzip_bytes(b"a"),
    )
    .await;
    // Different sub-prefix under the same default — must be excluded by `prefix`.
    put_object(
        &s3,
        "test-bucket",
        "root/team-b/2026-04-09/1910/svc/host/1000-0.bin.gz",
        &gzip_bytes(b"b"),
    )
    .await;

    let from = 1_775_761_680; // 19:08:00Z
    let to = from + 22 * 60;
    let resp = client
        .get(format!(
            "{base}/api/browse?bucket=test-bucket&prefix=team-a&from={from}&to={to}"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let objects = body["objects"].as_array().unwrap();
    check!(objects.len() == 1);
    check!(objects[0]["key"].as_str().unwrap().contains("team-a"));
}

/// A focus window under 10 minutes drops to minute-granularity prefixes. A
/// 4-char `HHMM` prefix is exact, so a segment in an adjacent minute outside
/// the window is not even listed.
#[tokio::test]
async fn browse_uses_minute_granularity_for_short_window() {
    let (s3, base, _dir) = setup_s3_test("traces-bucket", Some("traces-bucket".into()), None).await;
    let client = reqwest::Client::new();

    put_object(
        &s3,
        "traces-bucket",
        "version=1/date=2026-04-09/service=svc/time=1910/instance=host/boot=boot/1000-0.bin.gz",
        &gzip_bytes(b"a"),
    )
    .await;
    put_object(
        &s3,
        "traces-bucket",
        "2026-04-09/1911/svc/host/1001-0.bin.gz",
        &gzip_bytes(b"b"),
    )
    .await;

    // 19:10:00Z .. 19:10:30Z — a 30s window, well under the 10-minute threshold.
    let from = 1_775_761_680 + 2 * 60; // 19:10:00Z
    let to = from + 30; // 19:10:30Z
    let resp = client
        .get(format!(
            "{base}/api/browse?bucket=traces-bucket&from={from}&to={to}"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let objects = body["objects"].as_array().unwrap();
    // Only the 1910 minute bucket is scanned; 1911 is never listed.
    check!(objects.len() == 1);
    check!(objects[0]["key"].as_str().unwrap().contains("1910"));
}

/// A selected service uses exact service prefixes even for a window that would
/// otherwise use broad hour prefixes.
#[tokio::test]
async fn browse_filters_exact_service_for_wide_window() {
    let (s3, base, _dir) = setup_s3_test("traces-bucket", Some("traces-bucket".into()), None).await;
    let client = reqwest::Client::new();

    for (key, payload) in [
        (
            "2026-04-09/1910/api/host/group/boot/1000-0.bin.gz",
            b"a".as_slice(),
        ),
        (
            "version=1/date=2026-04-09/service=api-worker/time=1910/instance=host/boot=boot/1000-0.bin.gz",
            b"b".as_slice(),
        ),
    ] {
        put_object(&s3, "traces-bucket", key, &gzip_bytes(payload)).await;
    }

    let from = 1_775_761_680; // 19:08:00Z
    let to = from + 22 * 60; // wide enough to use hour prefixes when unfiltered
    let resp = client
        .get(format!(
            "{base}/api/browse?bucket=traces-bucket&service=api&from={from}&to={to}"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let objects = body["objects"].as_array().unwrap();
    check!(objects.len() == 1);
    check!(objects[0]["key"].as_str().unwrap().contains("/1910/api/"));
}

#[tokio::test]
async fn services_discovers_current_services_and_previous_day_cutover() {
    let (s3, base, _dir) = setup_s3_test("traces-bucket", Some("traces-bucket".into()), None).await;
    let client = reqwest::Client::new();

    for key in [
        "version=1/date=2026-04-08/service=api/time=1925/instance=host-a/boot=boot/1000-0.bin.gz",
        "version=1/date=2026-04-08/service=previous-only/time=1925/instance=host-a/boot=boot/1000-0.bin.gz",
        "2026-04-09/1925/api/legacy-host/1000-0.bin.gz",
        "2026-04-09/1925/worker/host-a/1000-0.bin.gz",
        "version=1/date=2026-04-09/service=api/time=1925/instance=host-a/boot=boot/1000-0.bin.gz",
        "version=1/date=2026-04-09/service=api/time=1926/instance=host-b/boot=boot/1001-0.bin.gz",
        "version=1/date=2026-04-09/service=payments%2Fapi/time=1926/instance=host%2Fone/boot=boot/1001-1.bin.gz",
        "2026-04-09/2010/outside/host/1002-0.bin.gz",
    ] {
        put_object(&s3, "traces-bucket", key, &gzip_bytes(b"trace")).await;
    }

    let from = 1_775_761_680; // 19:08:00Z
    let to = from + 22 * 60;
    let resp = client
        .get(format!(
            "{base}/api/services?bucket=traces-bucket&from={from}&to={to}"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    check!(body["services"] == serde_json::json!(["api", "payments/api", "worker"]));
    let metadata = body["service_metadata"].as_array().unwrap();
    check!(metadata.len() == 3);
    check!(
        metadata
            .iter()
            .all(|entry| entry.get("host_count").is_none())
    );
    check!(
        metadata
            .iter()
            .all(|entry| entry["layout_hint"].is_string())
    );
    let api_hint = metadata
        .iter()
        .find(|entry| entry["service"] == "api")
        .and_then(|entry| entry["layout_hint"].as_str())
        .unwrap();
    let decoded_hint: serde_json::Value = serde_json::from_str(api_hint).unwrap();
    check!(decoded_hint["first_v1_day"] == "2026-04-08");
    check!(body["truncated"] == false);
    check!(body.get("objects").is_none());

    let resp = client
        .get(format!(
            "{base}/api/browse?bucket=traces-bucket&service=api&from={from}&to={to}\
             &layout_hint={}",
            urlencoding::encode(api_hint)
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let objects = body["objects"].as_array().unwrap();
    check!(objects.len() == 2);
    check!(
        objects
            .iter()
            .all(|object| object["key"].as_str().unwrap().starts_with("version=1/"))
    );
}

#[tokio::test]
async fn services_discovers_only_the_trailing_ten_minutes_of_a_long_range() {
    let (s3, base, _dir) = setup_s3_test("traces-bucket", Some("traces-bucket".into()), None).await;

    for key in [
        "2026-04-09/1910/old-service/host/1000-0.bin.gz",
        "2026-04-09/2005/recent-service/host/1001-0.bin.gz",
    ] {
        put_object(&s3, "traces-bucket", key, &gzip_bytes(b"trace")).await;
    }

    let from = 1_775_761_680; // 19:08:00Z
    let to = from + 60 * 60; // 20:08:00Z
    let resp = reqwest::Client::new()
        .get(format!(
            "{base}/api/services?bucket=traces-bucket&from={from}&to={to}"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    check!(body["services"] == serde_json::json!(["recent-service"]));
    check!(body["service_metadata"][0]["service"] == "recent-service");
    check!(body["service_metadata"][0].get("host_count").is_none());
    check!(body["service_metadata"][0]["layout_hint"].is_string());
    check!(body["truncated"] == false);
}

#[tokio::test]
async fn wide_versioned_ranges_report_discovery_truncation() {
    let state =
        AppState::new(Arc::new(FakeBackend), Some("b".into()), None).with_time_partitioned_source();
    let base = start_server(state).await;
    let to = 2_000_i64 * 86_400; // 2,001 inclusive UTC days.

    for endpoint in ["services", "browse?service=api"] {
        let separator = if endpoint.contains('?') { '&' } else { '?' };
        let response = reqwest::Client::new()
            .get(format!(
                "{base}/api/{endpoint}{separator}bucket=b&from=0&to={to}"
            ))
            .send()
            .await
            .unwrap();
        check!(response.status().as_u16() == 200);
        let body: serde_json::Value = response.json().await.unwrap();
        check!(body["truncated"] == true);
    }
}

#[tokio::test]
async fn services_honors_default_and_request_prefix() {
    let (s3, base, _dir) = setup_s3_test(
        "traces-bucket",
        Some("traces-bucket".into()),
        Some("root".into()),
    )
    .await;

    for key in [
        "root/team-a/version=1/date=2026-04-09/service=api/time=1925/instance=host/boot=boot/1000-0.bin.gz",
        "root/team-b/version=1/date=2026-04-09/service=worker/time=1925/instance=host/boot=boot/1000-0.bin.gz",
    ] {
        put_object(&s3, "traces-bucket", key, &gzip_bytes(b"trace")).await;
    }

    let from = 1_775_761_680;
    let resp = reqwest::Client::new()
        .get(format!(
            "{base}/api/services?bucket=traces-bucket&prefix=team-a&from={from}&to={}",
            from + 22 * 60
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    check!(body["services"] == serde_json::json!(["api"]));
    check!(body["service_metadata"][0]["service"] == "api");
    check!(body["service_metadata"][0].get("host_count").is_none());
    check!(body["service_metadata"][0]["layout_hint"].is_string());
}

#[tokio::test]
async fn browse_empty_service_is_unfiltered_and_escaped_service_is_supported() {
    let (s3, base, _dir) = setup_s3_test("traces-bucket", Some("traces-bucket".into()), None).await;
    let client = reqwest::Client::new();

    for service in ["api", "worker"] {
        put_object(
            &s3,
            "traces-bucket",
            &format!("2026-04-09/1910/{service}/host/1000-0.bin.gz"),
            &gzip_bytes(b"trace"),
        )
        .await;
    }
    put_object(
        &s3,
        "traces-bucket",
        "version=1/date=2026-04-09/service=api%2Fworker/time=1910/instance=host%2Fa/boot=boot/1000-0.bin.gz",
        &gzip_bytes(b"trace"),
    )
    .await;

    let from = 1_775_761_680;
    let to = from + 22 * 60;
    let resp = client
        .get(format!(
            "{base}/api/browse?bucket=traces-bucket&service=%20%20&from={from}&to={to}"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    check!(body["objects"].as_array().unwrap().len() == 3);

    let resp = client
        .get(format!(
            "{base}/api/browse?bucket=traces-bucket&service=api%2Fworker&from={from}&to={to}"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let objects = body["objects"].as_array().unwrap();
    check!(objects.len() == 1);
    check!(
        objects[0]["key"]
            .as_str()
            .unwrap()
            .contains("service=api%2Fworker")
    );
}

#[tokio::test]
async fn browse_rediscovers_when_layout_hint_is_invalid_or_stale() {
    let (s3, base, _dir) = setup_s3_test("traces-bucket", Some("traces-bucket".into()), None).await;
    put_object(
        &s3,
        "traces-bucket",
        "version=1/date=2026-04-09/service=api/time=1910/instance=host/boot=boot/1000-0.bin.gz",
        &gzip_bytes(b"trace"),
    )
    .await;

    let from = 1_775_761_680;
    let to = from + 22 * 60;
    let stale = serde_json::json!({
        "v": 1,
        "bucket": "traces-bucket",
        "base": "",
        "service": "api",
        "first_day": "2026-04-09",
        "last_day": "2026-04-09",
        "first_v1_day": "2026-04-09",
        "expires_at": 0,
    })
    .to_string();

    for hint in ["not-json", stale.as_str()] {
        let response = reqwest::Client::new()
            .get(format!(
                "{base}/api/browse?bucket=traces-bucket&service=api&from={from}&to={to}\
                 &layout_hint={}",
                urlencoding::encode(hint)
            ))
            .send()
            .await
            .unwrap();
        check!(response.status().as_u16() == 200);
        let body: serde_json::Value = response.json().await.unwrap();
        check!(body["objects"].as_array().unwrap().len() == 1);
    }
}

/// `/api/browse` rejects a window where `to` precedes `from`.
#[tokio::test]
async fn browse_rejects_inverted_range() {
    let state = AppState::new(Arc::new(FakeBackend), Some("b".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/browse?from=2000&to=1000"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
}

/// Regression test for the browse fan-out misattribution bug.
///
/// The overflow-collection loop correlates each per-prefix list result with its
/// prefix by input position (`prefixes[i]`). The fan-out previously used
/// `buffer_unordered`, which yields results in *completion* order, not input
/// order. When a later prefix's list completed first, its overflow was
/// attributed to the *wrong* prefix: the overflowed prefix was never refined,
/// so its objects silently vanished, while a perfectly fine prefix got
/// needlessly refined. The fix is `buffered`, which preserves input order.
///
/// [`ReorderingBackend`] forces a deterministic completion order that differs
/// from input order: the second prefix (`…/20`) overflows and completes first;
/// the first prefix (`…/19`) is gated on a oneshot and only completes after.
/// Under the bug the overflow is attributed to `…/19`, so `…/20`'s refined
/// object (under `…/201`) is lost; under the fix it is present.
struct ReorderingBackend {
    /// Fires when the "fast" second prefix finishes, releasing the slow first.
    release_tx: std::sync::Mutex<Option<futures::channel::oneshot::Sender<()>>>,
    release_rx: std::sync::Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
}

fn obj_info(key: &str) -> ObjectInfo {
    ObjectInfo {
        key: key.to_string(),
        size: 1,
        last_modified: None,
    }
}

impl StorageBackend for ReorderingBackend {
    fn list_buckets(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BucketInfo>, StorageError>> + Send + '_>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn list_objects(
        &self,
        _bucket: &str,
        prefix: &str,
        _cap: usize,
    ) -> Pin<Box<dyn Future<Output = Result<ListPage, StorageError>> + Send + '_>> {
        match prefix {
            // Second input prefix: overflows at hour granularity and completes
            // first, releasing the gated first prefix on its way out.
            "2026-04-09/20" => {
                let tx = self.release_tx.lock().unwrap().take();
                Box::pin(async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    Ok(ListPage {
                        objects: vec![],
                        truncated: true,
                    })
                })
            }
            // First input prefix: gated so it only completes after the second,
            // making completion order the reverse of input order.
            "2026-04-09/19" => {
                let rx = self.release_rx.lock().unwrap().take();
                Box::pin(async move {
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    Ok(ListPage {
                        objects: vec![obj_info("2026-04-09/19/svc/host/1000-0.bin.gz")],
                        truncated: false,
                    })
                })
            }
            // Refinement of the *correct* overflowed prefix (`…/20`) hits its
            // ten-minute sub-prefixes; the object lives under `…/201`.
            "2026-04-09/201" => Box::pin(async {
                Ok(ListPage {
                    objects: vec![obj_info("2026-04-09/201/svc/host/2000-0.bin.gz")],
                    truncated: false,
                })
            }),
            _ => Box::pin(async {
                Ok(ListPage {
                    objects: vec![],
                    truncated: false,
                })
            }),
        }
    }

    fn list_objects_all(
        &self,
        _bucket: &str,
        _prefix: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ObjectInfo>, StorageError>> + Send + '_>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn list_prefixes(
        &self,
        _bucket: &str,
        _prefix: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, StorageError>> + Send + '_>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn get_object(
        &self,
        _bucket: &str,
        _key: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, StorageError>> + Send + '_>> {
        Box::pin(async { Err(StorageError::NotFound("fake".into())) })
    }

    fn put_object(
        &self,
        _bucket: &str,
        _key: &str,
        _data: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), StorageError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn browse_overflow_attribution_survives_out_of_order_completion() {
    let (tx, rx) = futures::channel::oneshot::channel();
    let backend = ReorderingBackend {
        release_tx: std::sync::Mutex::new(Some(tx)),
        release_rx: std::sync::Mutex::new(Some(rx)),
    };
    let state =
        AppState::new(Arc::new(backend), Some("traces-bucket".into()), None).with_byo_creds(true);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    // 2026-04-09 19:00:00Z .. 20:30:00Z — a 90-minute window, so hour
    // granularity, producing prefixes [`…/19`, `…/20`].
    let from = 1_775_761_200; // 2026-04-09T19:00:00Z
    let to = from + 90 * 60; // 20:30:00Z
    let resp = client
        .get(format!(
            "{base}/api/browse?bucket=traces-bucket&from={from}&to={to}"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let keys: Vec<&str> = body["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["key"].as_str().unwrap())
        .collect();

    // The direct (non-overflowed) `…/19` object, and the refined `…/20` object.
    // Under the old `buffer_unordered`, the overflow was misattributed to `…/19`
    // and `…/201` was never listed, so this object would be missing.
    check!(keys.iter().any(|k| k.contains("2026-04-09/19/")));
    check!(keys.iter().any(|k| k.contains("2026-04-09/201/")));
    check!(keys.len() == 2);
    check!(body["truncated"] == false);
}

// --- bring-your-own-credentials tests ---

const H_AKID: &str = "x-dial9-aws-access-key-id";
const H_SECRET: &str = "x-dial9-aws-secret-access-key";
const H_REGION: &str = "x-dial9-aws-region";

/// Set up a BYO server: the default backend always errors, so any successful
/// data response must have been served by the header-supplied ephemeral
/// backend pointed at the s3s fake.
async fn setup_byo_test(bucket: &str) -> (aws_sdk_s3::Client, String, tempfile::TempDir) {
    let s3_root = tempfile::tempdir().unwrap();
    std::fs::create_dir(s3_root.path().join(bucket)).unwrap();

    let upload_client = fake_s3_client(s3_root.path());

    let state = AppState::new(Arc::new(ErroringBackend), Some(bucket.to_string()), None)
        .with_byo_creds(true)
        .with_ephemeral_s3(fake_ephemeral_config(s3_root.path()));
    let base = start_server(state).await;
    (upload_client, base, s3_root)
}

#[tokio::test]
async fn byo_credentials_list_buckets_from_headers() {
    // The s3s fake exposes buckets that exist as directories under its root.
    let (s3, base, dir) = setup_byo_test("byo-bucket").await;
    // Create a second bucket so the listing returns more than one.
    std::fs::create_dir(dir.path().join("dial9-traces")).unwrap();
    // Touch the fake so the dir is recognized as a bucket (PutObject creates it
    // lazily otherwise); upload into both.
    put_object(&s3, "byo-bucket", "x", b"x").await;

    let resp = client_list_buckets(&base).await;
    check!(resp.status().as_u16() == 200);
    let buckets: Vec<BucketInfo> = resp.json().await.unwrap();
    check!(buckets.iter().any(|bucket| bucket.name == "byo-bucket"));
    check!(buckets.iter().any(|bucket| bucket.name == "dial9-traces"));
}

#[tokio::test]
async fn credentials_check_succeeds_for_existing_bucket() {
    // HeadBucket against the s3s fake succeeds for a bucket that exists, so the
    // check endpoint reports ok:true. (The wrong-credentials → ok:false path is
    // validated live against real S3; s3s does not enforce sigv4 the same way.)
    let (_s3, base, _dir) = setup_byo_test("byo-bucket").await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/credentials/check?bucket=byo-bucket"))
        .header(H_AKID, "test")
        .header(H_SECRET, "test")
        .header(H_REGION, "us-east-1")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    check!(body["ok"] == true);
}

#[tokio::test]
async fn credentials_check_requires_credentials() {
    // No headers → the check endpoint reports the missing-credentials 400.
    let (_s3, base, _dir) = setup_byo_test("byo-bucket").await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/credentials/check?bucket=byo-bucket"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
}

#[tokio::test]
async fn list_buckets_without_credentials_uses_default_backend() {
    // No headers → the (erroring) default backend, not the ephemeral path.
    let (_s3, base, _dir) = setup_byo_test("byo-bucket").await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/api/buckets"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 500);
}

/// GET /api/buckets with the s3s test credentials in headers.
async fn client_list_buckets(base: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("{base}/api/buckets"))
        .header(H_AKID, "test")
        .header(H_SECRET, "test")
        .header(H_REGION, "us-east-1")
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn without_credentials_falls_back_to_default_backend() {
    // No headers → the (erroring) default backend is used. Proves credentials
    // are genuinely optional AND that the default path is still taken.
    let (_s3, base, _dir) = setup_byo_test("byo-bucket").await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "{base}/api/browse?prefix=traces/&bucket=byo-bucket&from=0&to=9999999999"
        ))
        .send()
        .await
        .unwrap();
    // ErroringBackend → 500, not a 200 from the ephemeral path.
    check!(resp.status().as_u16() == 500);
}

#[tokio::test]
async fn incomplete_credentials_rejected_with_400() {
    let (_s3, base, _dir) = setup_byo_test("byo-bucket").await;
    let client = reqwest::Client::new();

    // Access key id without a secret → 400, never a silent fallback.
    let resp = client
        .get(format!(
            "{base}/api/browse?prefix=traces/&bucket=byo-bucket&from=0&to=9999999999"
        ))
        .header(H_AKID, "test")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
}

#[tokio::test]
async fn config_reports_credential_support() {
    let (_s3, base, _dir) = setup_byo_test("byo-bucket").await;
    let client = reqwest::Client::new();

    let resp: serde_json::Value = client
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp["supports_byo_credentials"] == true);
}

#[tokio::test]
async fn config_reports_no_credential_support_by_default() {
    // A plain (non-BYO) server should not advertise credential support.
    let state = AppState::new(Arc::new(FakeBackend), Some("b".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp: serde_json::Value = client
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp["supports_byo_credentials"] == false);
}

// --- local backend tests ---

fn setup_local_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    // Create a directory structure mimicking trace output:
    //   2026-04-09/1910/svc/host/123-0.bin.gz
    //   2026-04-09/1910/svc/host/123-1.bin.gz
    //   2026-04-09/1920/svc/host/456-0.bin.gz
    let base = dir.path().join("2026-04-09/1910/svc/host");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("123-0.bin.gz"), gzip_bytes(b"trace seg 0")).unwrap();
    std::fs::write(base.join("123-1.bin.gz"), gzip_bytes(b"trace seg 1")).unwrap();

    let base2 = dir.path().join("2026-04-09/1920/svc/host");
    std::fs::create_dir_all(&base2).unwrap();
    std::fs::write(base2.join("456-0.bin.gz"), gzip_bytes(b"other trace")).unwrap();
    dir
}

fn local_state(dir: &std::path::Path) -> AppState {
    AppState::new(Arc::new(LocalBackend::new(dir)), Some("local".into()), None)
}

/// /api/object on the local backend serves the file's raw (gzipped) bytes
/// without decompressing.
#[tokio::test]
async fn local_object_serves_raw_bytes() {
    let dir = setup_local_dir();
    let base = start_server(local_state(dir.path())).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "{base}/api/object?key=2026-04-09/1910/svc/host/123-0.bin.gz"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    // Local files have no ETag, so nothing tells the browser to cache them.
    check!(resp.headers().get("cache-control").is_none());
    let body = resp.bytes().await.unwrap();
    // The on-disk file is gzip(b"trace seg 0"); served verbatim.
    check!(body.as_ref() == gzip_bytes(b"trace seg 0").as_slice());
}

#[tokio::test]
async fn local_object_not_found() {
    let dir = setup_local_dir();
    let base = start_server(local_state(dir.path())).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/object?key=nonexistent.bin"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 404);
}

#[tokio::test]
async fn local_object_path_traversal_rejected() {
    let dir = setup_local_dir();
    let base = start_server(local_state(dir.path())).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/object?key=../../../etc/passwd"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() != 200);
}

#[tokio::test]
async fn local_prefixes_lists_subdirs() {
    let dir = setup_local_dir();
    let base = start_server(local_state(dir.path())).await;
    let client = reqwest::Client::new();

    // Top-level prefixes
    let resp: Vec<String> = client
        .get(format!("{base}/api/prefixes"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp == vec!["2026-04-09/"]);

    // Nested prefixes
    let resp: Vec<String> = client
        .get(format!("{base}/api/prefixes?prefix=2026-04-09/"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp.contains(&"2026-04-09/1910/".to_string()));
    check!(resp.contains(&"2026-04-09/1920/".to_string()));
}

/// In local mode (allow_byo_creds=false), browse does a flat mtime-based
/// listing and finds on-disk buffer traces regardless of path structure.
#[tokio::test]
async fn browse_local_mode_finds_buffer_traces() {
    let dir = tempfile::tempdir().unwrap();
    let boot_dir = dir.path().join("aczi-148206");
    std::fs::create_dir_all(&boot_dir).unwrap();
    std::fs::write(boot_dir.join("trace.0.bin"), b"TRC\0fake-trace").unwrap();
    std::fs::write(boot_dir.join("trace.1.bin"), b"TRC\0fake-trace-2").unwrap();
    std::fs::write(boot_dir.join(".lock"), b"").unwrap();

    let boot_dir2 = dir.path().join("bxyz-999999");
    std::fs::create_dir_all(&boot_dir2).unwrap();
    std::fs::write(boot_dir2.join("trace.0.bin.gz"), gzip_bytes(b"TRC\0other")).unwrap();

    // No with_byo_creds → local mode → flat listing
    let state = AppState::new(
        Arc::new(LocalBackend::new(dir.path())),
        Some("local".into()),
        None,
    );
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let resp = client
        .get(format!(
            "{base}/api/browse?bucket=local&from={}&to={}",
            now - 86400,
            now + 60
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let objects = body["objects"].as_array().unwrap();

    check!(
        objects.len() == 3,
        "expected 3 traces, got {}",
        objects.len()
    );
    let keys: Vec<&str> = objects.iter().map(|o| o["key"].as_str().unwrap()).collect();
    check!(keys.contains(&"aczi-148206/trace.0.bin"));
    check!(keys.contains(&"aczi-148206/trace.1.bin"));
    check!(keys.contains(&"bxyz-999999/trace.0.bin.gz"));
}

#[tokio::test]
async fn browse_local_mode_filters_known_layout_by_exact_service() {
    let dir = tempfile::tempdir().unwrap();
    for service in ["api", "api-worker"] {
        let path = dir.path().join(format!("2026-04-09/1910/{service}/host"));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("1000-0.bin.gz"), gzip_bytes(b"trace")).unwrap();
    }

    let base = start_server(local_state(dir.path())).await;
    let resp = reqwest::Client::new()
        .get(format!(
            "{base}/api/browse?bucket=local&service=api&from=0&to=1"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let objects = body["objects"].as_array().unwrap();
    check!(objects.len() == 1);
    check!(objects[0]["key"].as_str().unwrap().contains("/api/"));
}

#[tokio::test]
async fn services_local_mode_reports_unique_hosts() {
    let dir = tempfile::tempdir().unwrap();
    for (service, host) in [
        ("api", "host-a"),
        ("api", "host-b"),
        ("api", "host-a"),
        ("worker", "host-c"),
    ] {
        let minute = if host == "host-a" { "1910" } else { "1911" };
        let path = dir
            .path()
            .join(format!("2026-04-09/{minute}/{service}/{host}"));
        std::fs::create_dir_all(&path).unwrap();
        let segment = path.join(format!(
            "{}-0.bin.gz",
            std::fs::read_dir(&path).unwrap().count()
        ));
        std::fs::write(segment, gzip_bytes(b"trace")).unwrap();
    }

    let base = start_server(local_state(dir.path())).await;
    let resp = reqwest::Client::new()
        .get(format!("{base}/api/services?bucket=local&from=0&to=1"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    check!(body["services"] == serde_json::json!(["api", "worker"]));
    check!(
        body["service_metadata"]
            == serde_json::json!([
                {"service": "api", "host_count": 2},
                {"service": "worker", "host_count": 1}
            ])
    );
}

// --- trace upload tests ---

/// A minimal but valid trace prefix: the `TRC\0` magic the upload validator
/// looks for. The bytes after it don't matter for the upload path (the viewer
/// decodes client-side), so we just need recognizable content to round-trip.
const TRACE_MAGIC_BYTES: &[u8] = b"TRC\0sample-trace-bytes";

/// An `AppState` with the (opt-in) upload feature enabled at default caps.
fn upload_state() -> AppState {
    AppState::new(Arc::new(FakeBackend), None, None).with_uploads(UploadLimits::default())
}

/// Uploads are opt-in: without `.with_uploads(...)` (i.e. no `--enable-upload`),
/// both upload endpoints answer 404.
#[tokio::test]
async fn upload_disabled_by_default() {
    let state = AppState::new(Arc::new(FakeBackend), None, None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let post = client
        .post(format!("{base}/api/upload"))
        .body(TRACE_MAGIC_BYTES.to_vec())
        .send()
        .await
        .unwrap();
    check!(post.status().as_u16() == 404);

    let get = client
        .get(format!("{base}/api/uploaded/anything"))
        .send()
        .await
        .unwrap();
    check!(get.status().as_u16() == 404);
}

/// POST a trace, then GET it back via the returned `trace_url`. The bytes must
/// survive verbatim.
#[tokio::test]
async fn upload_round_trips() {
    let base = start_server(upload_state()).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/upload"))
        .body(TRACE_MAGIC_BYTES.to_vec())
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);

    let body: serde_json::Value = resp.json().await.unwrap();
    let trace_url = body["trace_url"].as_str().unwrap();
    check!(body["id"].as_str().is_some());
    check!(trace_url.starts_with("/api/uploaded/"));
    // viewer_url points the viewer at the trace via the existing ?trace= param.
    check!(
        body["viewer_url"]
            .as_str()
            .unwrap()
            .starts_with("/viewer.html?trace=%2Fapi%2Fuploaded%2F")
    );

    let trace_resp = client
        .get(format!("{base}{trace_url}"))
        .send()
        .await
        .unwrap();
    check!(trace_resp.status().as_u16() == 200);
    let fetched = trace_resp.bytes().await.unwrap();
    check!(fetched.as_ref() == TRACE_MAGIC_BYTES);
}

/// The second GET of an uploaded trace 404s — uploads are single-use.
#[tokio::test]
async fn upload_is_single_use() {
    let base = start_server(upload_state()).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/upload"))
        .body(TRACE_MAGIC_BYTES.to_vec())
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = resp.json().await.unwrap();
    let trace_url = body["trace_url"].as_str().unwrap().to_string();

    let first = client
        .get(format!("{base}{trace_url}"))
        .send()
        .await
        .unwrap();
    check!(first.status().as_u16() == 200);

    let second = client
        .get(format!("{base}{trace_url}"))
        .send()
        .await
        .unwrap();
    check!(second.status().as_u16() == 404);
}

/// GET of an id that was never uploaded 404s.
#[tokio::test]
async fn uploaded_unknown_id_not_found() {
    let base = start_server(upload_state()).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/uploaded/does-not-exist"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 404);
}

/// Empty bodies and bytes lacking the gzip/`TRC\0` magic are rejected with 400.
#[tokio::test]
async fn upload_rejects_invalid_bodies() {
    let base = start_server(upload_state()).await;
    let client = reqwest::Client::new();

    let empty = client
        .post(format!("{base}/api/upload"))
        .body(Vec::<u8>::new())
        .send()
        .await
        .unwrap();
    check!(empty.status().as_u16() == 400);

    let junk = client
        .post(format!("{base}/api/upload"))
        .body(b"not a trace at all".to_vec())
        .send()
        .await
        .unwrap();
    check!(junk.status().as_u16() == 400);
}

/// A gzipped body is accepted (matches how traces are stored on the wire).
#[tokio::test]
async fn upload_accepts_gzipped_body() {
    let base = start_server(upload_state()).await;
    let client = reqwest::Client::new();

    let gz = gzip_bytes(b"TRC\0whatever");
    let resp = client
        .post(format!("{base}/api/upload"))
        .body(gz.clone())
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);

    // Stored verbatim: the bytes come back gzipped, the viewer gunzips client-side.
    let body: serde_json::Value = resp.json().await.unwrap();
    let trace_url = body["trace_url"].as_str().unwrap();
    let fetched = client
        .get(format!("{base}{trace_url}"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    check!(fetched.as_ref() == gz.as_slice());
}

/// A body larger than the per-upload limit is rejected by the body-limit layer
/// (413 Payload Too Large).
#[tokio::test]
async fn upload_rejects_oversized_body() {
    let limits = UploadLimits::builder().max_upload_bytes(64).build();
    let state = AppState::new(Arc::new(FakeBackend), None, None).with_uploads(limits);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let mut big = b"TRC\0".to_vec();
    big.resize(256, 0);
    let resp = client
        .post(format!("{base}/api/upload"))
        .body(big)
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 413);
}

/// Once the count cap is reached, further uploads are rejected with 507.
#[tokio::test]
async fn upload_rejects_when_full() {
    let limits = UploadLimits::builder().max_uploads(1).build();
    let state = AppState::new(Arc::new(FakeBackend), None, None).with_uploads(limits);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let first = client
        .post(format!("{base}/api/upload"))
        .body(TRACE_MAGIC_BYTES.to_vec())
        .send()
        .await
        .unwrap();
    check!(first.status().as_u16() == 200);

    let second = client
        .post(format!("{base}/api/upload"))
        .body(TRACE_MAGIC_BYTES.to_vec())
        .send()
        .await
        .unwrap();
    check!(second.status().as_u16() == 507);
}

/// Once the total-bytes cap is reached, further uploads are rejected with 507
/// (exercises the byte cap over HTTP, distinct from the count cap above).
#[tokio::test]
async fn upload_rejects_when_total_bytes_full() {
    // Big enough per-upload limit to accept one body, but a tiny total budget
    // so the second body tips it over.
    let limits = UploadLimits::builder()
        .max_total_bytes(TRACE_MAGIC_BYTES.len())
        .build();
    let state = AppState::new(Arc::new(FakeBackend), None, None).with_uploads(limits);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let first = client
        .post(format!("{base}/api/upload"))
        .body(TRACE_MAGIC_BYTES.to_vec())
        .send()
        .await
        .unwrap();
    check!(first.status().as_u16() == 200);

    // Without fetching the first (which would free its bytes), the second 507s.
    let second = client
        .post(format!("{base}/api/upload"))
        .body(TRACE_MAGIC_BYTES.to_vec())
        .send()
        .await
        .unwrap();
    check!(second.status().as_u16() == 507);
}

/// A cross-origin preflight (OPTIONS) is answered with permissive CORS headers,
/// and the actual POST response carries `access-control-allow-origin`.
#[tokio::test]
async fn upload_supports_cors() {
    let base = start_server(upload_state()).await;
    let client = reqwest::Client::new();

    let preflight = client
        .request(reqwest::Method::OPTIONS, format!("{base}/api/upload"))
        .header("Origin", "https://example.com")
        .header("Access-Control-Request-Method", "POST")
        .send()
        .await
        .unwrap();
    check!(preflight.status().is_success());
    check!(
        preflight
            .headers()
            .contains_key("access-control-allow-origin")
    );

    let posted = client
        .post(format!("{base}/api/upload"))
        .header("Origin", "https://example.com")
        .body(TRACE_MAGIC_BYTES.to_vec())
        .send()
        .await
        .unwrap();
    check!(posted.status().as_u16() == 200);
    check!(posted.headers().contains_key("access-control-allow-origin"));

    // The single-use trace URL stays readable from the other site, as before.
    let body: serde_json::Value = posted.json().await.unwrap();
    let trace_url = body["trace_url"].as_str().unwrap();
    let fetched = client
        .get(format!("{base}{trace_url}"))
        .header("Origin", "https://example.com")
        .send()
        .await
        .unwrap();
    check!(fetched.status().as_u16() == 200);
    check!(
        fetched
            .headers()
            .contains_key("access-control-allow-origin")
    );
}

/// Sends a cross-origin request and a cross-origin preflight (carrying a
/// credential header) to `path`, and requires neither response to grant CORS.
async fn check_refuses_cross_origin(base: &str, method: reqwest::Method, path: &str) {
    let client = reqwest::Client::new();

    let read = client
        .request(method.clone(), format!("{base}{path}"))
        .header("Origin", "https://example.com")
        .send()
        .await
        .unwrap();
    check!(!read.headers().contains_key("access-control-allow-origin"));

    let preflight = client
        .request(reqwest::Method::OPTIONS, format!("{base}{path}"))
        .header("Origin", "https://example.com")
        .header("Access-Control-Request-Method", method.as_str())
        .header("Access-Control-Request-Headers", "x-dial9-aws-role-arn")
        .send()
        .await
        .unwrap();
    check!(
        !preflight
            .headers()
            .contains_key("access-control-allow-origin")
    );
}

/// Only the upload routes accept cross-origin requests. Every other API route
/// sends no CORS headers, so a page on another origin cannot read it, nor
/// preflight a request that carries credential headers.
#[rstest::rstest]
#[case::config(reqwest::Method::GET, "/api/config")]
#[case::buckets(reqwest::Method::GET, "/api/buckets")]
#[case::prefixes(reqwest::Method::GET, "/api/prefixes?bucket=b")]
#[case::services(reqwest::Method::GET, "/api/services?bucket=b")]
#[case::browse(reqwest::Method::GET, "/api/browse?bucket=b")]
#[case::object(reqwest::Method::GET, "/api/object?bucket=b&key=k")]
#[case::flamegraph(reqwest::Method::GET, "/api/flamegraph?bucket=b")]
#[case::tokio_stats(reqwest::Method::GET, "/api/tokio-stats?bucket=b")]
#[case::span_stats(reqwest::Method::GET, "/api/span-stats?bucket=b")]
#[case::span_stats_post(reqwest::Method::POST, "/api/span-stats")]
#[case::span_tail(reqwest::Method::GET, "/api/span-tail?bucket=b")]
#[case::span_tail_post(reqwest::Method::POST, "/api/span-tail")]
#[case::credentials_check(reqwest::Method::POST, "/api/credentials/check")]
#[tokio::test]
async fn non_upload_api_routes_refuse_cross_origin(
    #[case] method: reqwest::Method,
    #[case] path: &str,
) {
    let base = start_server(upload_state()).await;
    check_refuses_cross_origin(&base, method, path).await;
}

/// With uploads disabled the upload routes refuse requests and grant no CORS
/// either, so a page on another origin learns nothing from them.
#[rstest::rstest]
#[case::upload(reqwest::Method::POST, "/api/upload")]
#[case::uploaded(reqwest::Method::GET, "/api/uploaded/anything")]
#[tokio::test]
async fn disabled_upload_routes_refuse_cross_origin(
    #[case] method: reqwest::Method,
    #[case] path: &str,
) {
    let base = start_server(AppState::new(Arc::new(FakeBackend), None, None)).await;
    check_refuses_cross_origin(&base, method, path).await;
}

// --- assume-role path tests ---

const H_ROLE_ARN: &str = "x-dial9-aws-role-arn";

use dial9_viewer::server::credentials::{AssumeRoleError, RoleArn, RoleAssumer, TempCredentials};
use std::sync::Mutex;

/// Fake [`RoleAssumer`] that mints the s3s fake's static "test"/"test"
/// credentials (so the resulting ephemeral S3 client talks to the same in-process
/// fake the BYOC tests use) WITHOUT a real STS call. Records the ARN it was asked
/// to assume so a test can assert the header reached the assumer.
struct FakeRoleAssumer {
    assumed: Arc<Mutex<Vec<String>>>,
}

impl FakeRoleAssumer {
    fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
        let assumed = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                assumed: Arc::clone(&assumed),
            },
            assumed,
        )
    }
}

impl RoleAssumer for FakeRoleAssumer {
    fn assume_role<'a>(
        &'a self,
        role_arn: &'a RoleArn,
        region: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TempCredentials, AssumeRoleError>> + Send + 'a>,
    > {
        self.assumed
            .lock()
            .unwrap()
            .push(role_arn.as_str().to_string());
        let region = region.map(str::to_string);
        Box::pin(async move {
            // Same static creds the s3s fake's SimpleAuth accepts.
            Ok(TempCredentials::new(
                "test",
                "test",
                Some("token".into()),
                region,
            ))
        })
    }
}

/// A [`RoleAssumer`] that always fails — proves an STS failure maps to 401.
struct FailingRoleAssumer;

impl RoleAssumer for FailingRoleAssumer {
    fn assume_role<'a>(
        &'a self,
        _role_arn: &'a RoleArn,
        _region: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TempCredentials, AssumeRoleError>> + Send + 'a>,
    > {
        Box::pin(async { Err(AssumeRoleError("access denied (fake)".into())) })
    }
}

/// BYO server with an assumer wired: the default backend errors, so a successful
/// data response proves the assumed-role ephemeral backend served it.
async fn setup_assume_role_test(
    bucket: &str,
) -> (String, tempfile::TempDir, Arc<Mutex<Vec<String>>>) {
    let s3_root = tempfile::tempdir().unwrap();
    std::fs::create_dir(s3_root.path().join(bucket)).unwrap();
    let (assumer, assumed) = FakeRoleAssumer::new();

    let state = AppState::new(Arc::new(ErroringBackend), Some(bucket.to_string()), None)
        .with_byo_creds(true)
        .with_ephemeral_s3(fake_ephemeral_config(s3_root.path()))
        .with_role_assumer(Arc::new(assumer));
    let base = start_server(state).await;
    (base, s3_root, assumed)
}

#[tokio::test]
async fn assume_role_lists_bucket_via_assumed_creds() {
    // A role-arn request: the viewer assumes the role (fake), then lists buckets
    // through the resulting ephemeral backend (the s3s fake). The erroring
    // default backend would 500, so a 200 proves the assumed path served it.
    let (base, _dir, assumed) = setup_assume_role_test("byo-bucket").await;
    let resp = reqwest::Client::new()
        .get(format!("{base}/api/buckets"))
        .header(H_ROLE_ARN, "arn:aws:iam::123456789012:role/dial9-reader")
        .header(H_REGION, "us-east-1")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let buckets: Vec<BucketInfo> = resp.json().await.unwrap();
    check!(buckets.iter().any(|bucket| bucket.name == "byo-bucket"));
    // The exact ARN from the header reached the assumer.
    let assumed = assumed.lock().unwrap();
    check!(assumed.as_slice() == ["arn:aws:iam::123456789012:role/dial9-reader"]);
}

#[tokio::test]
async fn assume_role_via_query_params_is_linkable() {
    // The whole point of the query-param path: a plain GET URL (no headers) with
    // ?aws_role_arn=…&aws_region=… reads through the assumed role. reqwest's
    // .query() percent-encodes the ARN's colons/slashes for us.
    let (base, _dir, assumed) = setup_assume_role_test("byo-bucket").await;
    let resp = reqwest::Client::new()
        .get(format!("{base}/api/buckets"))
        .query(&[
            (
                "aws_role_arn",
                "arn:aws:iam::123456789012:role/dial9-reader",
            ),
            ("aws_region", "us-east-1"),
        ])
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let buckets: Vec<BucketInfo> = resp.json().await.unwrap();
    check!(buckets.iter().any(|bucket| bucket.name == "byo-bucket"));
    let assumed = assumed.lock().unwrap();
    check!(assumed.as_slice() == ["arn:aws:iam::123456789012:role/dial9-reader"]);
}

#[tokio::test]
async fn invalid_role_arn_in_query_is_400() {
    let (base, _dir, _assumed) = setup_assume_role_test("byo-bucket").await;
    let resp = reqwest::Client::new()
        .get(format!("{base}/api/buckets"))
        .query(&[("aws_role_arn", "not-an-arn")])
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
}

#[tokio::test]
async fn assume_role_without_assumer_is_rejected() {
    // BYO enabled but NO assumer wired → a role-arn request is a 400 (feature
    // off here), not a silent fallback to the ambient/default backend.
    let (_s3, base, _dir) = setup_byo_test("byo-bucket").await;
    let resp = reqwest::Client::new()
        .get(format!("{base}/api/buckets"))
        .header(H_ROLE_ARN, "arn:aws:iam::123456789012:role/dial9-reader")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
}

#[tokio::test]
async fn assume_role_failure_maps_to_401() {
    // STS failure → 401, and the body never echoes the role/account/SDK text.
    let s3_root = tempfile::tempdir().unwrap();
    std::fs::create_dir(s3_root.path().join("byo-bucket")).unwrap();
    let state = AppState::new(Arc::new(ErroringBackend), Some("byo-bucket".into()), None)
        .with_byo_creds(true)
        .with_ephemeral_s3(fake_ephemeral_config(s3_root.path()))
        .with_role_assumer(Arc::new(FailingRoleAssumer));
    let base = start_server(state).await;

    let resp = reqwest::Client::new()
        .get(format!("{base}/api/buckets"))
        .header(H_ROLE_ARN, "arn:aws:iam::123456789012:role/dial9-reader")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 401);
    let body = resp.text().await.unwrap();
    check!(!body.contains("123456789012"));
    check!(!body.contains("access denied (fake)"));
}

#[tokio::test]
async fn byoc_and_role_arn_together_is_400() {
    // Supplying both transports is the ambiguous combination → 400.
    let (base, _dir, _assumed) = setup_assume_role_test("byo-bucket").await;
    let resp = reqwest::Client::new()
        .get(format!("{base}/api/buckets"))
        .header(H_AKID, "test")
        .header(H_SECRET, "test")
        .header(H_ROLE_ARN, "arn:aws:iam::123456789012:role/dial9-reader")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
}

#[tokio::test]
async fn invalid_role_arn_is_400() {
    let (base, _dir, _assumed) = setup_assume_role_test("byo-bucket").await;
    let resp = reqwest::Client::new()
        .get(format!("{base}/api/buckets"))
        .header(H_ROLE_ARN, "not-an-arn")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
}

#[tokio::test]
async fn config_reports_assume_role_support() {
    // With an assumer wired, /api/config advertises supports_assume_role: true.
    let (base, _dir, _assumed) = setup_assume_role_test("byo-bucket").await;
    let resp: serde_json::Value = reqwest::Client::new()
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp["supports_assume_role"] == true);

    // Without one (plain BYO), it is false.
    let (_s3, base2, _dir2) = setup_byo_test("byo-bucket").await;
    let resp2: serde_json::Value = reqwest::Client::new()
        .get(format!("{base2}/api/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    check!(resp2["supports_assume_role"] == false);
}

#[tokio::test]
async fn credentials_check_succeeds_via_assumed_role() {
    // /api/credentials/check has its own assume path; exercise it. The fake
    // assumer mints the s3s creds, HeadBucket against the fake succeeds → ok.
    let (base, _dir, assumed) = setup_assume_role_test("byo-bucket").await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/credentials/check?bucket=byo-bucket"))
        .header(H_ROLE_ARN, "arn:aws:iam::123456789012:role/dial9-reader")
        .header(H_REGION, "us-east-1")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    check!(body["ok"] == true);
    // The check actually went through the assume path, not BYOC.
    check!(assumed.lock().unwrap().len() == 1);
}

#[tokio::test]
async fn credentials_check_assume_role_failure_maps_to_401() {
    // check shares AppState::assume, so an STS failure here is a 401 with no
    // account/SDK leak — same policy as the data path.
    let s3_root = tempfile::tempdir().unwrap();
    std::fs::create_dir(s3_root.path().join("byo-bucket")).unwrap();
    let state = AppState::new(Arc::new(ErroringBackend), Some("byo-bucket".into()), None)
        .with_byo_creds(true)
        .with_ephemeral_s3(fake_ephemeral_config(s3_root.path()))
        .with_role_assumer(Arc::new(FailingRoleAssumer));
    let base = start_server(state).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/api/credentials/check?bucket=byo-bucket"))
        .header(H_ROLE_ARN, "arn:aws:iam::123456789012:role/dial9-reader")
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 401);
    let body = resp.text().await.unwrap();
    check!(!body.contains("123456789012"));
    check!(!body.contains("access denied (fake)"));
}

#[cfg(test)]
mod skills_unpack_tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn validate_skill_frontmatter(skill_dir: &Path, content: &str) {
        assert!(
            content.starts_with("---\n"),
            "SKILL.md in {skill_dir:?} missing frontmatter delimiter"
        );

        // Validate name field matches directory name
        let dir_name = skill_dir.file_name().unwrap().to_string_lossy().to_string();
        let name_line = content
            .lines()
            .find(|l| l.starts_with("name:"))
            .unwrap_or_else(|| panic!("SKILL.md in {skill_dir:?} missing name field"));
        let name = name_line.strip_prefix("name:").unwrap().trim();
        assert_eq!(
            name, dir_name,
            "name field {:?} doesn't match directory {:?}",
            name, dir_name
        );

        // Validate name format: lowercase + hyphens, no leading/trailing/consecutive hyphens
        assert!(
            !name.is_empty() && name.len() <= 64,
            "name {:?} invalid length",
            name
        );
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "name {:?} contains invalid characters",
            name
        );
        assert!(
            !name.starts_with('-') && !name.ends_with('-'),
            "name {:?} has leading/trailing hyphen",
            name
        );
        assert!(
            !name.contains("--"),
            "name {:?} has consecutive hyphens",
            name
        );

        // Validate description field exists and is a non-empty scalar string.
        let desc_line = content
            .lines()
            .find(|l| l.starts_with("description:"))
            .unwrap_or_else(|| panic!("SKILL.md in {skill_dir:?} missing description field"));
        let desc = desc_line.strip_prefix("description:").unwrap().trim();
        assert!(!desc.is_empty(), "empty description in {skill_dir:?}");
        assert!(
            !(desc.starts_with('[') || desc.starts_with('{')),
            "description must be a scalar string in {skill_dir:?}: {desc:?}"
        );
        // build.rs reads the value verbatim, so it must be a valid unquoted YAML
        // scalar: `: ` would start a nested mapping and ` #` a comment, which strict
        // parsers reject or truncate.
        assert!(
            !desc.starts_with(['"', '\'', '|', '>', '&', '*', '!', '%', '@', '`']),
            "description must be an unquoted plain scalar in {skill_dir:?}: {desc:?}"
        );
        assert!(
            !desc.contains(": ") && !desc.ends_with(':') && !desc.contains(" #"),
            "description contains `: ` or ` #`, invalid in a plain YAML scalar, in {skill_dir:?}: {desc:?}"
        );
        assert!(
            desc.len() <= 1024,
            "description too long ({}) in {:?}",
            desc.len(),
            skill_dir
        );
    }

    /// Validates source skill definitions in `dial9-viewer/skills/` have valid frontmatter.
    #[test]
    fn source_skills_have_valid_frontmatter() {
        let skills_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
        let mut skill_count = 0;

        for entry in std::fs::read_dir(&skills_dir).unwrap() {
            let entry = entry.unwrap();
            if !entry.path().is_dir() {
                continue;
            }
            skill_count += 1;
            let skill_md = entry.path().join("SKILL.md");
            assert!(skill_md.exists(), "Missing SKILL.md in {:?}", entry.path());

            let content = std::fs::read_to_string(&skill_md).unwrap();
            validate_skill_frontmatter(&entry.path(), &content);
        }

        assert!(
            skill_count >= 6,
            "expected at least 6 source skills, got {skill_count}"
        );
    }

    /// Validates that `agents skills <dir>` produces a valid Agent Skills directory.
    /// Each skill must have a SKILL.md with valid frontmatter (name + description).
    #[test]
    fn unpack_produces_valid_agent_skills_layout() {
        let bin = env!("CARGO_BIN_EXE_dial9-viewer");
        let dir = tempfile::tempdir().unwrap();
        let output = Command::new(bin)
            .args(["agents", "skills", dir.path().to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "agents skills failed: {:?}",
            output
        );

        // Each subdirectory must have a SKILL.md with valid frontmatter
        let mut skill_count = 0;
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let entry = entry.unwrap();
            if !entry.path().is_dir() {
                continue;
            }
            skill_count += 1;
            let skill_md = entry.path().join("SKILL.md");
            assert!(skill_md.exists(), "Missing SKILL.md in {:?}", entry.path());

            let content = std::fs::read_to_string(&skill_md).unwrap();
            validate_skill_frontmatter(&entry.path(), &content);
        }
        assert!(
            skill_count >= 6,
            "expected at least 6 skills, got {skill_count}"
        );
    }

    /// The unpack and a copy of `skills/` (what Symposium and the crate
    /// packages deliver) must hand out the same skills with the same content.
    #[test]
    fn unpack_matches_source_skills() {
        let source = files_under(&Path::new(env!("CARGO_MANIFEST_DIR")).join("skills"));
        let unpacked_dir = unpack_skills();
        let unpacked = files_under(unpacked_dir.path());
        assert_eq!(
            source.keys().collect::<Vec<_>>(),
            unpacked.keys().collect::<Vec<_>>(),
            "skills/ and the unpack hold different files"
        );
        for (path, content) in &source {
            assert!(
                &unpacked[path] == content,
                "{path} differs between skills/ and the unpack"
            );
        }
    }

    fn files_under(skills_root: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = format!("{prefix}{}", path.file_name().unwrap().to_string_lossy());
                if path.is_dir() {
                    walk(&path, &format!("{name}/"), out);
                } else {
                    out.insert(name, std::fs::read(&path).unwrap());
                }
            }
        }
        let mut files = BTreeMap::new();
        for entry in std::fs::read_dir(skills_root).unwrap() {
            let skill = entry.unwrap().path();
            if skill.is_dir() {
                let name = skill.file_name().unwrap().to_string_lossy().to_string();
                walk(&skill, &format!("{name}/"), &mut files);
            }
        }
        files
    }

    /// Validates that `agents toolkit <dir>` produces the expected JS files.
    #[test]
    fn toolkit_produces_expected_files() {
        let bin = env!("CARGO_BIN_EXE_dial9-viewer");
        let dir = tempfile::tempdir().unwrap();
        let output = Command::new(bin)
            .args(["agents", "toolkit", dir.path().to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "agents toolkit failed: {:?}",
            output
        );

        let expected = [
            "analyze.js",
            "decode.js",
            "package.json",
            "trace_parser.js",
            "trace_analysis.js",
        ];
        for name in &expected {
            let path = dir.path().join(name);
            assert!(path.exists(), "missing toolkit file: {name}");
            assert!(
                std::fs::metadata(&path).unwrap().len() > 0,
                "empty toolkit file: {name}"
            );
        }
    }

    /// The `dial9` and `dial9-viewer` binaries share this CLI, and a reader may
    /// have installed only one of them, so the `agents` overview must print its
    /// commands under the name it was run as.
    #[cfg(unix)]
    #[test]
    fn agents_overview_names_the_invoked_binary() {
        use std::os::unix::process::CommandExt;

        let bin = env!("CARGO_BIN_EXE_dial9-viewer");
        for name in ["dial9", "dial9-viewer"] {
            let output = Command::new(bin).arg0(name).arg("agents").output().unwrap();
            assert!(output.status.success(), "agents failed: {output:?}");
            let overview = String::from_utf8(output.stdout).unwrap();
            for command in [
                "agents toolkit /tmp/d9-toolkit",
                "agents skills /tmp/d9-skills",
            ] {
                assert!(
                    overview.contains(&format!("\n{name} {command}\n")),
                    "run as {name}, the overview should say `{name} {command}`:\n{overview}"
                );
            }
        }
    }

    fn unpack_skills() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        run_agents("skills", dir.path());
        dir
    }

    fn run_agents(action: &str, dir: &Path) -> std::process::Output {
        let bin = env!("CARGO_BIN_EXE_dial9-viewer");
        let output = Command::new(bin)
            .args(["agents", action, dir.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "agents {action} failed: {output:?}"
        );
        output
    }

    /// The unpacked toolkit is found by content: its directory name is
    /// exactly what these tests must not depend on.
    fn unpacked_toolkit_dir(skills_root: &Path) -> PathBuf {
        std::fs::read_dir(skills_root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|dir| dir.join("scripts").join("trace_parser.js").is_file())
            .expect("no unpacked skill ships scripts/trace_parser.js")
    }

    fn trace_fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("ui")
            .join("test-traces")
            .join("block_in_place.bin")
    }

    /// These tests run the JS tools rather than inspect the file layout, so
    /// `node` is required.
    fn run_node(script: &Path, args: &[&str]) -> std::process::Output {
        Command::new("node")
            .arg(script)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("`node` is required for this test: {e}"))
    }

    /// Every analysis tool in an unpacked skills directory, with arguments
    /// that make it analyze `fixture`.
    fn unpacked_tools<'a>(
        skills_root: &Path,
        toolkit: &Path,
        fixture: &'a str,
    ) -> [(PathBuf, Vec<&'a str>); 5] {
        let scripts = skills_root;
        [
            (
                scripts
                    .join("dial9-red-flags")
                    .join("scripts")
                    .join("red_flag_scan.js"),
                vec![fixture],
            ),
            (
                scripts
                    .join("dial9-diagnose-long-poll")
                    .join("scripts")
                    .join("diagnose_long_poll.js"),
                vec![fixture],
            ),
            (
                scripts
                    .join("dial9-zoom-window")
                    .join("scripts")
                    .join("zoom.js"),
                vec![fixture, "100"],
            ),
            (toolkit.join("scripts").join("analyze.js"), vec![fixture]),
            (
                toolkit.join("scripts").join("diagnose_setup.js"),
                vec![fixture],
            ),
        ]
    }

    /// Every analysis tool runs whatever the toolkit skill's directory is
    /// called. The installer owns that name (Symposium suffixes a hash on a
    /// collision), so the tools locate the shared libraries by content.
    #[test]
    fn analysis_tools_run_with_toolkit_dir_renamed() {
        let dir = unpack_skills();
        let toolkit = dir.path().join("renamed-by-the-installer");
        std::fs::rename(unpacked_toolkit_dir(dir.path()), &toolkit).unwrap();

        let fixture = trace_fixture();
        let tools = unpacked_tools(dir.path(), &toolkit, fixture.to_str().unwrap());
        for (script, args) in &tools {
            let output = run_node(script, args);
            assert!(
                output.status.success(),
                "{} failed with the toolkit renamed:\n{}",
                script.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                !output.stdout.is_empty(),
                "{} printed nothing",
                script.display()
            );
        }
    }

    /// The scripts are CommonJS, and Node and Deno take a `.js` file's module
    /// system from the nearest package.json. Each scripts directory carries
    /// its own, so an enclosing `"type": "module"` package (common in JS/TS
    /// repos) does not turn them into ES modules.
    #[test]
    fn analysis_tools_run_inside_an_esm_package() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("package.json"), r#"{"type": "module"}"#).unwrap();
        let fixture = trace_fixture();
        let fixture = fixture.to_str().unwrap();

        let skills_root = project.path().join("skills");
        run_agents("skills", &skills_root);
        let mut tools =
            unpacked_tools(&skills_root, &unpacked_toolkit_dir(&skills_root), fixture).to_vec();
        let toolkit = project.path().join("toolkit");
        run_agents("toolkit", &toolkit);
        tools.push((toolkit.join("analyze.js"), vec![fixture]));

        for (script, args) in &tools {
            let output = run_node(script, args);
            assert!(
                output.status.success(),
                "{} failed inside an ESM package:\n{}",
                script.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                !output.stdout.is_empty(),
                "{} printed nothing",
                script.display()
            );
        }
    }

    /// Extracting the toolkit into a project root must not replace the
    /// project's own package.json.
    #[test]
    fn toolkit_keeps_an_existing_package_json() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("package.json");
        let original = r#"{"name": "someone-elses-project", "type": "module"}"#;
        std::fs::write(&manifest, original).unwrap();

        let output = run_agents("toolkit", dir.path());
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), original);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Left the existing") && stderr.contains("empty directory"),
            "stderr: {stderr}"
        );
        assert!(dir.path().join("analyze.js").is_file());
    }

    /// With no toolkit anywhere, a tool that needs it says so and names the
    /// locations it searched instead of failing on a source-tree path.
    #[test]
    fn analysis_tools_name_searched_locations_when_toolkit_is_missing() {
        let dir = unpack_skills();
        std::fs::remove_dir_all(unpacked_toolkit_dir(dir.path())).unwrap();

        let script = dir
            .path()
            .join("dial9-zoom-window")
            .join("scripts")
            .join("zoom.js");
        let output = run_node(&script, &["unused.bin", "100"]);
        assert!(!output.status.success());

        let stderr = String::from_utf8_lossy(&output.stderr);
        // Node reports paths through symlinks resolved, so compare canonical.
        let skills_root = dir.path().canonicalize().unwrap();
        assert!(stderr.contains("Searched:"), "stderr: {stderr}");
        assert!(
            stderr.contains(skills_root.to_str().unwrap()),
            "stderr: {stderr}"
        );
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }

    /// Locating the toolkit by content means several copies can qualify, and
    /// they may be different versions. The tool picks one and says so: choosing
    /// silently would surface later as a decode failure inside the parser.
    #[test]
    fn analysis_tools_warn_when_several_toolkit_copies_exist() {
        let dir = unpack_skills();
        let toolkit = unpacked_toolkit_dir(dir.path());
        // Sorts before the real toolkit, so it is the copy that gets picked.
        copy_dir(
            &toolkit.join("scripts"),
            &dir.path().join("aaa-second-copy").join("scripts"),
        );

        let script = dir
            .path()
            .join("dial9-zoom-window")
            .join("scripts")
            .join("zoom.js");
        let output = run_node(&script, &[trace_fixture().to_str().unwrap(), "100"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "stderr: {stderr}");
        assert!(!output.stdout.is_empty(), "zoom.js printed nothing");
        assert!(
            stderr.contains("2 dial9 toolkit copies found"),
            "stderr: {stderr}"
        );
        assert!(stderr.contains("aaa-second-copy"), "stderr: {stderr}");
    }

    /// Running from a checkout still works, and stays quiet: there the toolkit's
    /// scripts/ is symlinked at ui/, so both qualify while being one copy.
    #[test]
    fn analysis_tools_run_from_the_source_checkout_without_warning() {
        let skills = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
        let fixture = trace_fixture();
        let tools: [(PathBuf, Vec<&str>); 5] = [
            (
                skills.join("dial9-red-flags/scripts/red_flag_scan.js"),
                vec![fixture.to_str().unwrap()],
            ),
            (
                skills.join("dial9-diagnose-long-poll/scripts/diagnose_long_poll.js"),
                vec![fixture.to_str().unwrap()],
            ),
            (
                skills.join("dial9-zoom-window/scripts/zoom.js"),
                vec![fixture.to_str().unwrap(), "100"],
            ),
            (
                skills.join("dial9-toolkit/scripts/analyze.js"),
                vec![fixture.to_str().unwrap()],
            ),
            (
                skills.join("dial9-toolkit/scripts/diagnose_setup.js"),
                vec![fixture.to_str().unwrap()],
            ),
        ];
        for (script, args) in &tools {
            let output = run_node(script, args);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "{} failed from the checkout:\n{stderr}",
                script.display()
            );
            assert!(
                !output.stdout.is_empty(),
                "{} printed nothing",
                script.display()
            );
            assert!(
                !stderr.contains("toolkit copies found"),
                "{} warned about duplicate toolkits in a checkout:\n{stderr}",
                script.display()
            );
        }
    }
}

// --- router composition: downstream embedders can customize the server ---

/// An embedder can merge custom routes onto the router returned by
/// `server::router()`.
#[tokio::test]
async fn router_supports_merged_routes() {
    let state = AppState::new(Arc::new(FakeBackend), None, None);
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let state = state.with_dev_ui_dir(ui_dir);

    let app = router(state).merge(axum::Router::new().route(
        "/api/feedback",
        axum::routing::post(|| async { "feedback received" }),
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // Custom route is reachable
    let resp = client
        .post(format!("{base}/api/feedback"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    check!(resp.text().await.unwrap() == "feedback received");

    // Built-in route still works
    let resp = client
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
}

/// An embedder can layer middleware (e.g. auth) onto the router.
#[tokio::test]
async fn router_supports_middleware_layers() {
    let state = AppState::new(Arc::new(FakeBackend), None, None);
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let state = state.with_dev_ui_dir(ui_dir);

    let app = router(state).layer(axum::middleware::from_fn(
        |req: axum::extract::Request, next: axum::middleware::Next| async move {
            let mut resp = next.run(req).await;
            resp.headers_mut().insert(
                axum::http::header::HeaderName::from_static("x-custom-embedder"),
                axum::http::HeaderValue::from_static("my-internal-tool"),
            );
            resp
        },
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 200);
    check!(resp.headers().get("x-custom-embedder").unwrap() == "my-internal-tool");
}

// ── Flamegraph parameter validation tests (finding 1) ────────────────────────
// These prove that malformed span filter params return 400 BEFORE attempting
// any agg_context_for resolution. The FakeBackend has no agg context configured,
// so if validation happened after context resolution, we'd get 404 instead of 400.

#[tokio::test]
async fn flamegraph_malformed_span_type_uid_returns_400_without_agg_context() {
    // FakeBackend has no agg context → if validation is after context lookup, we'd get 404.
    let state = AppState::new(Arc::new(FakeBackend), Some("bucket".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    // Invalid hex (odd length)
    let resp = client
        .get(format!("{base}/api/flamegraph?span_type_uid=abc"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("invalid span_type_uid"));

    // Too short (valid hex but not 16 bytes)
    let resp = client
        .get(format!("{base}/api/flamegraph?span_type_uid=aabbccdd"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
}

#[tokio::test]
async fn flamegraph_negative_span_bounds_returns_400_without_agg_context() {
    let state = AppState::new(Arc::new(FakeBackend), Some("bucket".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "{base}/api/flamegraph?span_type_uid=00112233445566778899aabbccddeeff&min_span_ns=-5"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("non-negative"));
}

#[tokio::test]
async fn flamegraph_inverted_span_bounds_returns_400_without_agg_context() {
    let state = AppState::new(Arc::new(FakeBackend), Some("bucket".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "{base}/api/flamegraph?span_type_uid=00112233445566778899aabbccddeeff&min_span_ns=100&max_span_ns=50"
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("inverted"));
}

#[tokio::test]
async fn flamegraph_span_bounds_without_type_uid_returns_400_without_agg_context() {
    let state = AppState::new(Arc::new(FakeBackend), Some("bucket".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/flamegraph?min_span_ns=100"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("require span_type_uid"));
}

#[tokio::test]
async fn flamegraph_invalid_phase_returns_400_without_agg_context() {
    let state = AppState::new(Arc::new(FakeBackend), Some("bucket".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/flamegraph?phase=invalid_value"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("invalid phase"));
}

/// Finding 1: Empty span_type_uid is an explicit 400 before agg context.
/// The FakeBackend has no agg context → if this validation happened after
/// context resolution, we'd get 404 instead of 400.
#[tokio::test]
async fn flamegraph_empty_span_type_uid_returns_400_without_agg_context() {
    let state = AppState::new(Arc::new(FakeBackend), Some("bucket".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    // `axum_extra::Query` maps the empty optional value to `None`; RawQuery
    // must still distinguish this explicit empty value from an absent key.
    let resp = client
        .get(format!("{base}/api/flamegraph?span_type_uid="))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("must not be empty"));

    // Whitespace-only span_type_uid is invalid hex → 400 before agg context.
    let resp = client
        .get(format!("{base}/api/flamegraph?span_type_uid=%20%20"))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("span_type_uid"));
}

/// Percent-encoded key names like `%73pan_type_uid=` (decodes to `span_type_uid=`)
/// and `ph%61se=` (decodes to `phase=`) must be rejected as empty before any
/// aggregation context is resolved. This prevents attackers from bypassing the
/// validation by encoding the key name.
#[tokio::test]
async fn flamegraph_percent_encoded_empty_params_rejected() {
    let state = AppState::new(Arc::new(FakeBackend), Some("bucket".into()), None);
    let base = start_server(state).await;
    let client = reqwest::Client::new();

    // %73 = 's', so `%73pan_type_uid=` → `span_type_uid=`
    let resp = client
        .get(format!("{base}/api/flamegraph?%73pan_type_uid="))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("must not be empty"));

    // %61 = 'a', so `ph%61se=` → `phase=`
    let resp = client
        .get(format!("{base}/api/flamegraph?ph%61se="))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("must not be empty"));

    // Fully percent-encoded `span_type_uid` without a value.
    let resp = client
        .get(format!(
            "{base}/api/flamegraph?%73%70%61%6e%5f%74%79%70%65%5f%75%69%64="
        ))
        .send()
        .await
        .unwrap();
    check!(resp.status().as_u16() == 400);
    let body = resp.text().await.unwrap();
    check!(body.contains("must not be empty"));
}
