// SPDX-License-Identifier: GPL-3.0-only
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use hongguo_playback::{
    range::ByteRange,
    source::{RemoteMp4, SelectedSource},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

const LOCAL_STREAM_CHUNK: usize = 64 * 1024;
const REMOTE_STREAM_MAX_RETRIES: usize = 2;
const REMOTE_RETRY_BACKOFF: Duration = Duration::from_millis(150);

pub(crate) struct CachedFile {
    path: PathBuf,
    size: u64,
}

impl CachedFile {
    pub(crate) fn new(path: PathBuf, size: u64) -> Self {
        Self { path, size }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }
}

impl Drop for CachedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Clone)]
pub(crate) enum MediaSource {
    Remote(Arc<RemoteMp4>),
    Cached(Arc<CachedFile>),
}

impl MediaSource {
    pub(crate) fn size(&self) -> u64 {
        match self {
            Self::Remote(remote) => remote.size(),
            Self::Cached(file) => file.size(),
        }
    }

    pub(crate) fn is_cached(&self) -> bool {
        matches!(self, Self::Cached(_))
    }

    pub(crate) fn can_recover(&self, source: &SelectedSource) -> bool {
        match self {
            Self::Remote(remote) => remote.can_recover(source),
            Self::Cached(_) => source.backup_url.is_some(),
        }
    }

    pub(crate) async fn read_decrypted_range(
        &self,
        start: u64,
        end: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>> {
        ensure!(end >= start, "字节范围无效");
        let expected = usize::try_from(end - start + 1).context("字节范围过大")?;
        match self {
            Self::Remote(media) => {
                let mut last_error = None;
                for attempt in 0..=REMOTE_STREAM_MAX_RETRIES {
                    if attempt > 0 {
                        tokio::select! {
                            _ = cancel.cancelled() => bail!("播放会话已关闭"),
                            _ = tokio::time::sleep(REMOTE_RETRY_BACKOFF) => {}
                        }
                    }
                    let attempt_result: Result<Vec<u8>> = async {
                        let mut response = cancel
                            .run_until_cancelled(media.read_range(ByteRange { start, end }))
                            .await
                            .context("播放会话已关闭")??;
                        let mut raw = Vec::with_capacity(expected);
                        while raw.len() < expected {
                            let chunk = tokio::select! {
                                _ = cancel.cancelled() => bail!("播放会话已关闭"),
                                chunk = response.chunk() => chunk?,
                            };
                            match chunk {
                                Some(bytes) => {
                                    let need = expected - raw.len();
                                    raw.extend_from_slice(&bytes[..bytes.len().min(need)]);
                                }
                                None => bail!("视频流读取提前结束"),
                            }
                        }
                        media.decode_chunk(start, &raw)
                    }
                    .await;
                    match attempt_result {
                        Ok(decoded) => return Ok(decoded),
                        Err(err) if cancel.is_cancelled() => return Err(err),
                        Err(err) => last_error = Some(err),
                    }
                }
                Err(last_error.unwrap_or_else(|| anyhow::anyhow!("视频流读取失败")))
            }
            Self::Cached(cached) => {
                if cancel.is_cancelled() {
                    bail!("播放会话已关闭");
                }
                let mut file = tokio::fs::File::open(cached.path())
                    .await
                    .context("本地缓存视频读取失败")?;
                file.seek(io::SeekFrom::Start(start))
                    .await
                    .context("本地缓存视频定位失败")?;
                let mut out = vec![0u8; expected];
                tokio::select! {
                    _ = cancel.cancelled() => bail!("播放会话已关闭"),
                    res = file.read_exact(&mut out) => {
                        res.context("本地缓存视频读取不完整")?;
                    }
                }
                Ok(out)
            }
        }
    }
}

async fn open_remote_range_with_retry(
    remote: &RemoteMp4,
    range: ByteRange,
    cancellation: &CancellationToken,
) -> Result<reqwest::Response> {
    let mut last_error = None;
    for attempt in 0..=REMOTE_STREAM_MAX_RETRIES {
        if attempt > 0 {
            tokio::select! {
                _ = cancellation.cancelled() => bail!("播放会话已关闭"),
                _ = tokio::time::sleep(REMOTE_RETRY_BACKOFF) => {}
            }
        }
        match cancellation
            .run_until_cancelled(remote.read_range(range))
            .await
        {
            None => bail!("播放会话已关闭"),
            Some(Ok(response)) => return Ok(response),
            Some(Err(err)) if cancellation.is_cancelled() => return Err(err),
            Some(Err(err)) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("获取视频失败，请重试")))
}

pub(crate) async fn serve(
    media: &MediaSource,
    method: Method,
    headers: HeaderMap,
    cancellation: CancellationToken,
    permit: Option<OwnedSemaphorePermit>,
) -> Result<Response> {
    let total = media.size();
    let range_header = headers.get(header::RANGE);
    let range = match range_header {
        None => ByteRange {
            start: 0,
            end: total - 1,
        },
        Some(value) => match value
            .to_str()
            .ok()
            .and_then(|value| ByteRange::from_header(value, total))
        {
            Some(part) => part,
            None => {
                return Ok(Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{}", total))
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(Body::empty())?);
            }
        },
    };
    let builder = Response::builder()
        .status(if range_header.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(header::CONTENT_LENGTH, range.length().to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store");
    let builder = if range_header.is_some() {
        builder.header(header::CONTENT_RANGE, range.content_range(total))
    } else {
        builder
    };
    if method == Method::HEAD {
        return Ok(builder.body(Body::empty())?);
    }

    match media {
        MediaSource::Remote(remote) => {
            let mut response = open_remote_range_with_retry(remote, range, &cancellation).await?;
            let remote = remote.clone();
            let body = Body::from_stream(async_stream::stream! {
                let _permit = permit;
                let mut remaining = range.length();
                let mut consecutive_retries = 0usize;
                while remaining > 0 {
                    let result = tokio::select! {
                        _ = cancellation.cancelled() => break,
                        result = response.chunk() => result
                    };
                    match result {
                        Ok(Some(chunk)) if chunk.is_empty() => continue,
                        Ok(Some(chunk)) if chunk.len() as u64 <= remaining => {
                            consecutive_retries = 0;
                            let start = range.end + 1 - remaining;
                            match remote.decode_chunk(start, &chunk) {
                                Ok(bytes) => {
                                    remaining -= bytes.len() as u64;
                                    yield Ok::<_, io::Error>(bytes);
                                }
                                Err(_) => { yield Err(io::Error::other("视频分段解密失败")); break; }
                            }
                        }
                        _ => {
                            if cancellation.is_cancelled()
                                || consecutive_retries >= REMOTE_STREAM_MAX_RETRIES
                            {
                                yield Err(io::Error::other("视频流读取中断"));
                                break;
                            }
                            consecutive_retries += 1;
                            tokio::select! {
                                _ = cancellation.cancelled() => break,
                                _ = tokio::time::sleep(REMOTE_RETRY_BACKOFF) => {}
                            }
                            let resume_start = range.end + 1 - remaining;
                            let resume = ByteRange {
                                start: resume_start,
                                end: range.end,
                            };
                            match cancellation
                                .run_until_cancelled(remote.read_range(resume))
                                .await
                            {
                                Some(Ok(next_response)) => {
                                    response = next_response;
                                }
                                _ => {
                                    yield Err(io::Error::other("视频流读取中断"));
                                    break;
                                }
                            }
                        }
                    }
                }
            });
            Ok(builder.body(body)?)
        }
        MediaSource::Cached(cached) => {
            let cached = cached.clone();
            let mut file = tokio::fs::File::open(cached.path())
                .await
                .context("本地缓存视频打开失败")?;
            file.seek(io::SeekFrom::Start(range.start))
                .await
                .context("本地缓存视频定位失败")?;
            let body = Body::from_stream(async_stream::stream! {
                // Keep CachedFile alive until the File handle closes before Drop deletes it.
                let _guard = cached;
                let _permit = permit;
                let mut file = file;
                let mut remaining = range.length();
                let mut buf = vec![0u8; LOCAL_STREAM_CHUNK];
                while remaining > 0 {
                    let want = (remaining as usize).min(buf.len());
                    let read = tokio::select! {
                        _ = cancellation.cancelled() => break,
                        res = file.read(&mut buf[..want]) => res
                    };
                    match read {
                        Ok(0) => {
                            yield Err(io::Error::other("本地缓存视频读取提前结束"));
                            break;
                        }
                        Ok(n) => {
                            remaining -= n as u64;
                            yield Ok::<_, io::Error>(buf[..n].to_vec());
                        }
                        Err(err) => {
                            yield Err(err);
                            break;
                        }
                    }
                }
                drop(file);
            });
            Ok(builder.body(body)?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hongguo_playback::source::{PlaybackScope, SelectedSource};
    use reqwest::{Client, Url};

    #[tokio::test]
    async fn relays_ranges_and_head_through_the_same_player_entry_point() {
        let mut fixture = [0; 64];
        fixture[4..8].copy_from_slice(b"ftyp");
        fixture[60..].copy_from_slice(b"tail");
        let source = axum::Router::new().route(
            "/clip",
            axum::routing::get(move |headers: HeaderMap| async move {
                let raw = headers[header::RANGE].to_str().unwrap();
                let part = ByteRange::from_header(raw, fixture.len() as u64).unwrap();
                let bytes = fixture[part.start as usize..=part.end as usize].to_vec();
                Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, "video/mp4")
                    .header(
                        header::CONTENT_RANGE,
                        part.content_range(fixture.len() as u64),
                    )
                    .body(Body::from(bytes))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = Url::parse(&format!("http://{}/clip", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, source).await.unwrap();
        });
        let media = MediaSource::Remote(Arc::new(
            RemoteMp4::open(Client::new(), url, None).await.unwrap(),
        ));
        let readers = Arc::new(tokio::sync::Semaphore::new(1));
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=-4".parse().unwrap());
        let response = serve(
            &media,
            Method::GET,
            headers,
            CancellationToken::new(),
            Some(readers.clone().acquire_owned().await.unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 60-63/64");
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 64)
                .await
                .unwrap(),
            b"tail"[..]
        );
        let response = serve(
            &media,
            Method::HEAD,
            HeaderMap::new(),
            CancellationToken::new(),
            Some(readers.acquire_owned().await.unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "64");
        assert!(
            axum::body::to_bytes(response.into_body(), 64)
                .await
                .unwrap()
                .is_empty()
        );
        task.abort();
    }

    #[tokio::test]
    async fn serves_ranges_and_head_from_cached_file_and_deletes_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cached.mp4");
        let mut fixture = [0u8; 64];
        fixture[4..8].copy_from_slice(b"ftyp");
        fixture[60..].copy_from_slice(b"tail");
        std::fs::write(&path, fixture).unwrap();

        let media = MediaSource::Cached(Arc::new(CachedFile::new(path.clone(), 64)));
        let readers = Arc::new(tokio::sync::Semaphore::new(1));
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=60-63".parse().unwrap());
        let response = serve(
            &media,
            Method::GET,
            headers,
            CancellationToken::new(),
            Some(readers.clone().acquire_owned().await.unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 64)
                .await
                .unwrap(),
            b"tail"[..]
        );
        assert_eq!(
            media
                .read_decrypted_range(4, 7, &CancellationToken::new())
                .await
                .unwrap(),
            b"ftyp"
        );
        assert!(path.exists());
        drop(media);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn recovers_by_opening_an_independent_file_after_a_read_fails() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicBool, Ordering};
        let broken = Arc::new(AtomicBool::new(false));
        let flag = broken.clone();
        let primary = move |headers: HeaderMap| {
            let failed = flag.load(Ordering::SeqCst);
            async move {
                if failed {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                } else {
                    mock_mp4_range(headers, *b"main")
                }
            }
        };
        let backup = |headers: HeaderMap| async move { mock_mp4_range(headers, *b"back") };
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let router = axum::Router::new()
            .route("/main", axum::routing::get(primary))
            .route("/backup", axum::routing::get(backup));
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let source = SelectedSource {
            url: base.join("main").unwrap(),
            backup_url: Some(base.join("backup").unwrap()),
            referer: None,
            quality: 720,
            qualities: vec![720],
            scope: PlaybackScope::Full,
            key: None,
        };
        let original = RemoteMp4::open_source(Client::new(), &source)
            .await
            .unwrap();
        let tail = ByteRange { start: 60, end: 63 };
        assert_eq!(
            original
                .read_range(tail)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
            &b"main"[..]
        );
        assert!(original.can_recover(&source));
        broken.store(true, Ordering::SeqCst);
        assert!(original.read_range(tail).await.is_err());

        let recovered = original.recover(&source).await.unwrap();
        assert_eq!(
            recovered
                .read_range(tail)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
            &b"back"[..]
        );
        assert!(!recovered.can_recover(&source));
        assert!(original.read_range(tail).await.is_err());
        task.abort();
    }

    fn mock_mp4_range(headers: HeaderMap, tail: [u8; 4]) -> Response {
        let mut fixture = [0; 64];
        fixture[4..8].copy_from_slice(b"ftyp");
        fixture[60..].copy_from_slice(&tail);
        let part = ByteRange::from_header(headers[header::RANGE].to_str().unwrap(), 64).unwrap();
        Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, "video/mp4")
            .header(header::CONTENT_RANGE, part.content_range(64))
            .body(Body::from(
                fixture[part.start as usize..=part.end as usize].to_vec(),
            ))
            .unwrap()
    }

    #[tokio::test]
    async fn opens_authorized_backup_and_keeps_all_reads_on_that_file() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = attempts.clone();
        let mut fixture = [0; 64];
        fixture[4..8].copy_from_slice(b"ftyp");
        fixture[60..].copy_from_slice(b"tail");
        let router = axum::Router::new()
            .route(
                "/primary",
                axum::routing::get(move || {
                    observed.fetch_add(1, Ordering::SeqCst);
                    async { StatusCode::SERVICE_UNAVAILABLE }
                }),
            )
            .route(
                "/backup",
                axum::routing::get(move |headers: HeaderMap| async move {
                    let part = ByteRange::from_header(headers[header::RANGE].to_str().unwrap(), 64)
                        .unwrap();
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_TYPE, "video/mp4")
                        .header(header::CONTENT_RANGE, part.content_range(64))
                        .body(Body::from(
                            fixture[part.start as usize..=part.end as usize].to_vec(),
                        ))
                        .unwrap()
                }),
            );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut source = SelectedSource {
            url: base.join("primary").unwrap(),
            backup_url: Some(base.join("backup").unwrap()),
            referer: None,
            quality: 720,
            qualities: vec![720],
            scope: PlaybackScope::Full,
            key: None,
        };
        let media = RemoteMp4::open_source(Client::new(), &source)
            .await
            .unwrap();
        assert_eq!(media.size(), 64);
        assert_eq!(
            media
                .read_range(ByteRange { start: 60, end: 63 })
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
            b"tail"[..]
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        source.backup_url = Some(base.join("missing").unwrap());
        let error = RemoteMp4::open_source(Client::new(), &source)
            .await
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "主源和备用源均无法播放");
        source.url = base.join("backup").unwrap();
        assert!(RemoteMp4::open_source(Client::new(), &source).await.is_ok());
        source.url = base.join("primary").unwrap();
        source.backup_url = None;
        assert!(
            RemoteMp4::open_source(Client::new(), &source)
                .await
                .is_err()
        );
        task.abort();
    }

    #[tokio::test]
    async fn resumes_remote_stream_transparently_after_mid_stream_truncation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut fixture = vec![0u8; 256];
        fixture[4..8].copy_from_slice(b"ftyp");
        for (i, byte) in fixture[8..].iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        let expected = fixture.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let router = axum::Router::new().route(
            "/clip",
            axum::routing::get(move |headers: HeaderMap| {
                let fixture = fixture.clone();
                let seen = seen.clone();
                async move {
                    let part = ByteRange::from_header(
                        headers[header::RANGE].to_str().unwrap(),
                        fixture.len() as u64,
                    )
                    .unwrap();
                    let call_no = seen.fetch_add(1, Ordering::SeqCst);
                    let mut slice = fixture[part.start as usize..=part.end as usize].to_vec();
                    // Call 0 is RemoteMp4::open probe (bytes=0-31).
                    // Call 1 simulates CDN dropping the connection halfway through the range.
                    if call_no == 1 && slice.len() > 64 {
                        slice.truncate(64);
                    }
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_TYPE, "video/mp4")
                        .header(
                            header::CONTENT_RANGE,
                            part.content_range(fixture.len() as u64),
                        )
                        .body(Body::from(slice))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = Url::parse(&format!("http://{}/clip", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let media = MediaSource::Remote(Arc::new(
            RemoteMp4::open(Client::new(), url, None).await.unwrap(),
        ));
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=0-255".parse().unwrap());
        let response = serve(&media, Method::GET, headers, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let body = axum::body::to_bytes(response.into_body(), 512)
            .await
            .unwrap();
        assert_eq!(&body[..], &expected[..]);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        task.abort();
    }
}
