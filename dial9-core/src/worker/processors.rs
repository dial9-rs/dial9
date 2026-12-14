//! Built-in segment processors: gzip compression and disk write-back.

use crate::payload::Payload;
use crate::pipeline::{ProcessError, SegmentData, SegmentProcessor};
use crate::rate_limit::rate_limited;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

/// Gzips the segment payload in-memory. Sets the `content_encoding` and
/// `write_back_extension` metadata keys so downstream stages know the
/// payload is gzipped. Already-gzipped segments (detected by magic bytes)
/// pass through unchanged.
#[derive(Debug, Default)]
pub struct GzipCompressor;

impl SegmentProcessor for GzipCompressor {
    fn name(&self) -> &'static str {
        "Gzip"
    }

    fn process(
        &mut self,
        mut data: SegmentData,
    ) -> Pin<Box<dyn Future<Output = Result<SegmentData, ProcessError>> + Send + '_>> {
        Box::pin(async move {
            // Skip already-compressed segments to avoid double-gzip.
            if data.payload().starts_with(&[0x1f, 0x8b]) {
                data.metadata_mut()
                    .insert("content_encoding".into(), "gzip".into());
                data.metadata_mut()
                    .insert("write_back_extension".into(), ".gz".into());
                return Ok(data);
            }
            let raw = data.take_payload();
            let compressed = tokio::task::spawn_blocking(move || {
                // The payload holds this buffer through the upload, so give
                // back what the reservation over-estimated.
                gzip(&raw).map(|mut out| {
                    out.shrink_to_fit();
                    out
                })
            })
            .await;
            match compressed {
                Ok(Ok(bytes)) => {
                    data.set_compressed_size(bytes.len() as u64);
                    data.set_payload(Payload::from_vec(bytes));
                    data.metadata_mut()
                        .insert("content_encoding".into(), "gzip".into());
                    data.metadata_mut()
                        .insert("write_back_extension".into(), ".gz".into());
                    Ok(data)
                }
                Ok(Err(e)) => Err(ProcessError::io(data, e)),
                Err(e) => Err(ProcessError::io(data, std::io::Error::other(e))),
            }
        })
    }
}

/// Gzips `raw` into a buffer reserved up front, so the output does not grow
/// by doubling.
pub(super) fn gzip(raw: &Payload) -> std::io::Result<Vec<u8>> {
    use flate2::write::GzEncoder;
    use std::io::Write;
    // Segments compress to about half: 0.46 with flate2's default
    // miniz_oxide backend and 0.47-0.51 with zlib-rs, which blazesym enables
    // in Linux builds with dial9-perf-self-profile. 9/16 fits either.
    let mut encoder = GzEncoder::new(
        Vec::with_capacity(raw.len() / 2 + raw.len() / 16),
        flate2::Compression::fast(),
    );
    for chunk in raw.chunks() {
        encoder.write_all(chunk)?;
    }
    encoder.finish()
}

/// Writes `chunks` to `{dest}.partial`, then renames it over `dest`, so a
/// write cut off part-way by the process exiting or crashing never leaves a
/// truncated file under `dest`, and an in-place write-back never truncates the
/// segment. There is no `fsync`, so this does not cover a power loss. In the
/// trace directory a leftover `.partial` is in the segment's file family, so
/// eviction removes it with the segment; elsewhere it stays until the segment
/// is written back again.
pub(super) fn write_back_file<'a>(
    dest: &Path,
    chunks: impl IntoIterator<Item = &'a [u8]>,
) -> std::io::Result<()> {
    use std::io::{BufWriter, Write};
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut partial = dest.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    let mut f = BufWriter::new(std::fs::File::create(&partial)?);
    for chunk in chunks {
        f.write_all(chunk)?;
    }
    f.flush()?;
    drop(f);
    std::fs::rename(&partial, dest)
}

/// Writes the current payload bytes back to disk. If a
/// `write_back_extension` metadata key is present, the bytes are written to
/// `{original}{extension}` and the original segment file is removed.
/// When `dir` is set, the file is written to that directory instead of
/// alongside the original. The file is written under a `.partial` name and
/// renamed into place, so a process that exits or crashes mid-write never
/// leaves it half-written.
#[derive(Debug, Default)]
pub struct WriteBackProcessor {
    dir: Option<PathBuf>,
}

impl WriteBackProcessor {
    /// Write to `dir` instead of alongside the original segment.
    pub fn to_dir(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }
}

impl SegmentProcessor for WriteBackProcessor {
    fn name(&self) -> &'static str {
        "WriteBack"
    }

    fn process(
        &mut self,
        data: SegmentData,
    ) -> Pin<Box<dyn Future<Output = Result<SegmentData, ProcessError>> + Send + '_>> {
        let output_dir = self.dir.clone();
        Box::pin(async move {
            let original_path = match data.segment().disk_path() {
                Some(p) => p.to_owned(),
                None => {
                    return Err(ProcessError::io(
                        data,
                        std::io::Error::other(
                            "WriteBackProcessor requires a disk-backed segment; \
                             memory-backed segments must not use write_back()",
                        ),
                    ));
                }
            };
            let base_path = match &output_dir {
                Some(dir) => dir.join(original_path.file_name().unwrap_or_default()),
                None => original_path.clone(),
            };
            let dest_path = match data.metadata().get("write_back_extension") {
                Some(ext) => {
                    let mut p = base_path.as_os_str().to_owned();
                    p.push(ext);
                    std::path::PathBuf::from(p)
                }
                None => base_path,
            };
            let payload = data.payload().clone();
            let write_dest = dest_path.clone();
            let result = tokio::task::spawn_blocking(move || {
                write_back_file(&write_dest, payload.chunks().iter().map(|c| c.as_ref()))
            })
            .await;
            match result {
                Ok(Ok(())) => {
                    if dest_path != original_path {
                        // Remove the original .bin now that the output exists elsewhere.
                        // If the writer already evicted it, clean up the dest
                        // file we just wrote so it doesn't leak on disk.
                        match std::fs::remove_file(&original_path) {
                            Ok(()) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                let _ = std::fs::remove_file(&dest_path);
                            }
                            Err(e) => {
                                rate_limited!(Duration::from_secs(60), {
                                    tracing::warn!(
                                        "failed to remove original segment {}: {e}",
                                        original_path.display()
                                    );
                                });
                            }
                        }
                    }
                    Ok(data)
                }
                Ok(Err(e)) => Err(ProcessError::io(data, e)),
                Err(e) => Err(ProcessError::io(data, std::io::Error::other(e))),
            }
        })
    }
}
