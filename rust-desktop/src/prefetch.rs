// SPDX-License-Identifier: GPL-3.0-only
//! Background episode prefetcher with a bounded local decrypted cache.
//!
//! While watching an episode, serially downloads and decrypts up to the next
//! 10 episodes into `<data_dir>/prefetch-cache` so episode transitions (both
//! progressive MP4 on Windows/macOS and fMP4 MSE on macOS >2x) start instantly.
//! Every cached file is owned by an `Arc<CachedFile>` whose `Drop` unlinks it
//! after all file handles close, keeping cleanup safe on both Windows and macOS.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use hongguo_playback::{
    range::ByteRange,
    registered::RegisteredSource,
    source::{AuthorizedSources, PlaybackScope, RemoteMp4, SelectedSource},
};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::account::Account;
use crate::catalog::Site;
use crate::media::CachedFile;

pub(crate) const PREFETCH_AHEAD: usize = 10;
const MAX_CACHED_EPISODES: usize = 12;
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 80 * 1024 * 1024;
const INITIAL_DELAY: Duration = Duration::from_millis(800);
const BETWEEN_EPISODES_DELAY: Duration = Duration::from_millis(400);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PrefetchKey {
    pub(crate) account_revision: Uuid,
    pub(crate) series_id: String,
    pub(crate) episode_id: String,
    pub(crate) full: bool,
    pub(crate) prefer_avc: bool,
}

impl PrefetchKey {
    pub(crate) fn new(
        account_revision: Uuid,
        series_id: impl Into<String>,
        episode_id: impl Into<String>,
        scope: PlaybackScope,
        prefer_avc: bool,
    ) -> Self {
        Self {
            account_revision,
            series_id: series_id.into(),
            episode_id: episode_id.into(),
            full: matches!(scope, PlaybackScope::Full),
            prefer_avc,
        }
    }

    pub(crate) fn scope(&self) -> PlaybackScope {
        if self.full {
            PlaybackScope::Full
        } else {
            PlaybackScope::Preview
        }
    }
}

#[derive(Clone)]
pub(crate) struct CachedEpisode {
    pub(crate) file: Arc<CachedFile>,
    pub(crate) source: SelectedSource,
    pub(crate) compatible_source: Option<SelectedSource>,
    pub(crate) avc: bool,
    pub(crate) registered_source: bool,
    pub(crate) requested_maximum: u16,
    last_used: Instant,
}

#[derive(Clone)]
pub(crate) struct PrefetchContext {
    pub(crate) registered: Arc<RegisteredSource>,
    pub(crate) site: Site,
    pub(crate) sources: Arc<AuthorizedSources>,
    pub(crate) full_media: reqwest::Client,
    pub(crate) account: Arc<Account>,
    pub(crate) account_revision: Uuid,
    pub(crate) maximum_quality: u16,
    pub(crate) prefer_avc: bool,
}

struct PrefetchState {
    entries: HashMap<PrefetchKey, CachedEpisode>,
    active_window: HashSet<PrefetchKey>,
    inflight: Option<PrefetchKey>,
    cancel: CancellationToken,
    worker: Option<JoinHandle<()>>,
    max_episodes: usize,
    max_bytes: u64,
}

#[derive(Clone)]
pub(crate) struct PrefetchManager {
    cache_dir: PathBuf,
    state: Arc<Mutex<PrefetchState>>,
}

impl PrefetchManager {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self::with_limits(data_dir, MAX_CACHED_EPISODES, MAX_CACHE_BYTES)
    }

    fn with_limits(data_dir: &Path, max_episodes: usize, max_bytes: u64) -> Self {
        let cache_dir = data_dir.join("prefetch-cache");
        sweep_directory(&cache_dir);
        Self {
            cache_dir,
            state: Arc::new(Mutex::new(PrefetchState {
                entries: HashMap::new(),
                active_window: HashSet::new(),
                inflight: None,
                cancel: CancellationToken::new(),
                worker: None,
                max_episodes,
                max_bytes,
            })),
        }
    }

    pub(crate) fn lookup(
        &self,
        key: &PrefetchKey,
        maximum: u16,
        explicit_quality: Option<u16>,
    ) -> Option<CachedEpisode> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let matches = state.entries.get(key).is_some_and(|entry| {
            let quality_ok = match explicit_quality {
                Some(q) => entry.source.quality == q,
                None => entry.requested_maximum == maximum,
            };
            quality_ok && entry.file.path().exists()
        });
        if !matches {
            if let Some(entry) = state.entries.get(key)
                && !entry.file.path().exists()
            {
                state.entries.remove(key);
            }
            return None;
        }
        let entry = state.entries.get_mut(key)?;
        entry.last_used = Instant::now();
        Some(entry.clone())
    }

    pub(crate) fn cancel_if_downloading(&self, key: &PrefetchKey) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.inflight.as_ref() == Some(key) {
            state.cancel.cancel();
            state.inflight = None;
        }
    }

    pub(crate) fn cached_episodes(&self, account_revision: Uuid, series_id: &str) -> Vec<String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .entries
            .keys()
            .filter(|k| k.account_revision == account_revision && k.series_id == series_id)
            .map(|k| k.episode_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn schedule(
        &self,
        current: PrefetchKey,
        upcoming: Vec<PrefetchKey>,
        ctx: PrefetchContext,
    ) {
        let targets: Vec<PrefetchKey> = upcoming.into_iter().take(PREFETCH_AHEAD).collect();
        let cancel = CancellationToken::new();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.cancel.cancel();
            if let Some(handle) = state.worker.take() {
                handle.abort();
            }
            state.inflight = None;
            state.cancel = cancel.clone();
            state.active_window.clear();
            state.active_window.insert(current);
            for key in &targets {
                state.active_window.insert(key.clone());
            }
            if targets.is_empty() {
                return;
            }
            let manager = self.clone();
            let handle = tokio::spawn(async move {
                manager.run_worker(targets, ctx, cancel).await;
            });
            state.worker = Some(handle);
        }
    }

    pub(crate) fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.cancel.cancel();
        if let Some(handle) = state.worker.take() {
            handle.abort();
        }
        state.inflight = None;
        state.active_window.clear();
        state.entries.clear();
    }

    pub(crate) fn shutdown(&self) {
        self.clear();
        sweep_directory(&self.cache_dir);
    }

    async fn run_worker(
        &self,
        targets: Vec<PrefetchKey>,
        ctx: PrefetchContext,
        cancel: CancellationToken,
    ) {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(INITIAL_DELAY) => {}
        }

        for target in targets {
            if cancel.is_cancelled() {
                break;
            }
            if ctx.account.authorization().await.0 != ctx.account_revision {
                break;
            }
            if self.is_already_cached(&target, ctx.maximum_quality) {
                continue;
            }
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if cancel.is_cancelled() {
                    break;
                }
                state.inflight = Some(target.clone());
            }

            let downloaded = self.download_episode(&target, &ctx, &cancel).await;

            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.inflight.as_ref() == Some(&target) {
                    state.inflight = None;
                }
            }

            match downloaded {
                Ok(entry) => {
                    if !cancel.is_cancelled()
                        && ctx.account.authorization().await.0 == ctx.account_revision
                    {
                        self.insert_entry(target, entry);
                    }
                }
                Err(_) if cancel.is_cancelled() => break,
                Err(_) => {
                    // Best-effort prefetch: skip a single failing episode and keep going.
                }
            }

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(BETWEEN_EPISODES_DELAY) => {}
            }
        }
    }

    fn is_already_cached(&self, key: &PrefetchKey, maximum: u16) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .entries
            .get(key)
            .is_some_and(|entry| entry.requested_maximum == maximum && entry.file.path().exists())
    }

    fn insert_entry(&self, key: PrefetchKey, entry: CachedEpisode) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.insert(key.clone(), entry);
        evict_locked(&mut state, &key);
    }

    async fn download_episode(
        &self,
        key: &PrefetchKey,
        ctx: &PrefetchContext,
        cancel: &CancellationToken,
    ) -> Result<CachedEpisode> {
        let (sources, registered_source) = match key.scope() {
            PlaybackScope::Full => match ctx.sources.for_episode(&key.series_id, &key.episode_id) {
                Some(ladder) => (ladder.clone(), false),
                None => {
                    let ladder = if ctx.prefer_avc {
                        cancel
                            .run_until_cancelled(ctx.registered.ladder_prefer_avc(&key.episode_id))
                            .await
                            .context("预缓存已取消")?
                            .map_err(anyhow::Error::from)?
                    } else {
                        cancel
                            .run_until_cancelled(ctx.registered.ladder(&key.episode_id))
                            .await
                            .context("预缓存已取消")?
                            .map_err(anyhow::Error::from)?
                    };
                    (ladder, true)
                }
            },
            PlaybackScope::Preview => (
                cancel
                    .run_until_cancelled(ctx.site.public_media(&key.series_id, &key.episode_id))
                    .await
                    .context("预缓存已取消")??,
                false,
            ),
        };
        let source = sources
            .clone()
            .select_with_codec(ctx.maximum_quality, None, ctx.prefer_avc)
            .context("无可用清晰度")?;
        let avc = sources.is_avc(&source);
        let compatible_source = sources.avc_alternative(&source);
        let client = match source.scope {
            PlaybackScope::Full => ctx.full_media.clone(),
            PlaybackScope::Preview => ctx.site.media_client.clone(),
        };
        let media = cancel
            .run_until_cancelled(RemoteMp4::open_source(client, &source))
            .await
            .context("预缓存已取消")??;
        let file = download_remote_mp4(&self.cache_dir, &media, cancel).await?;
        Ok(CachedEpisode {
            file,
            source,
            compatible_source,
            avc,
            registered_source,
            requested_maximum: ctx.maximum_quality,
            last_used: Instant::now(),
        })
    }
}

pub(crate) async fn download_remote_mp4(
    cache_dir: &Path,
    media: &RemoteMp4,
    cancel: &CancellationToken,
) -> Result<Arc<CachedFile>> {
    let total = media.size();
    ensure!(
        total > 0 && total <= MAX_ENTRY_BYTES,
        "剧集体积超出预缓存限制"
    );
    tokio::fs::create_dir_all(cache_dir)
        .await
        .context("无法创建预缓存目录")?;

    let id = Uuid::new_v4().simple();
    let part_path = cache_dir.join(format!("{id}.part"));
    let final_path = cache_dir.join(format!("{id}.mp4"));

    let mut response = cancel
        .run_until_cancelled(media.read_range(ByteRange {
            start: 0,
            end: total - 1,
        }))
        .await
        .context("预缓存已取消")??;

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .context("无法创建预缓存临时文件")?;
    let mut written = 0u64;
    let download_result: Result<()> = async {
        while written < total {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => bail!("预缓存已取消"),
                chunk = response.chunk() => chunk?,
            };
            match chunk {
                Some(bytes) if !bytes.is_empty() => {
                    let remaining = (total - written) as usize;
                    let slice = &bytes[..bytes.len().min(remaining)];
                    let decoded = media.decode_chunk(written, slice)?;
                    file.write_all(&decoded).await?;
                    written += decoded.len() as u64;
                }
                Some(_) => {}
                None => bail!("预缓存下载提前结束"),
            }
        }
        file.flush().await?;
        Ok(())
    }
    .await;

    // Explicitly close handle before rename/remove so Windows never hits sharing violations.
    drop(file);

    if let Err(err) = download_result {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(err);
    }

    if let Err(err) = tokio::fs::rename(&part_path, &final_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(err).context("预缓存落盘失败");
    }

    Ok(Arc::new(CachedFile::new(final_path, total)))
}

fn evict_locked(state: &mut PrefetchState, keep: &PrefetchKey) {
    loop {
        let total_bytes: u64 = state.entries.values().map(|e| e.file.size()).sum();
        if state.entries.len() <= state.max_episodes && total_bytes <= state.max_bytes {
            break;
        }
        // Prefer evicting episodes outside the current active 10-episode window first.
        let victim = state
            .entries
            .iter()
            .filter(|(k, _)| *k != keep && !state.active_window.contains(*k))
            .min_by_key(|(_, v)| v.last_used)
            .or_else(|| {
                state
                    .entries
                    .iter()
                    .filter(|(k, _)| *k != keep)
                    .min_by_key(|(_, v)| v.last_used)
            })
            .map(|(k, _)| k.clone());
        match victim {
            Some(key) => {
                state.entries.remove(&key);
            }
            None => break,
        }
    }
}

fn sweep_directory(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::Response;
    use reqwest::{Client, Url};

    fn dummy_source(quality: u16) -> SelectedSource {
        SelectedSource {
            url: Url::parse("http://127.0.0.1/clip.mp4").unwrap(),
            backup_url: None,
            referer: None,
            quality,
            qualities: vec![quality],
            scope: PlaybackScope::Full,
            key: None,
        }
    }

    #[tokio::test]
    async fn downloads_remote_mp4_to_local_cache_and_cleans_up_on_clear() {
        let dir = tempfile::tempdir().unwrap();
        let mut fixture = vec![0u8; 4096];
        fixture[4..8].copy_from_slice(b"ftyp");
        fixture[4092..].copy_from_slice(b"done");
        let payload = Arc::new(fixture);
        let served = payload.clone();
        let router = axum::Router::new().route(
            "/clip",
            axum::routing::get(move |headers: HeaderMap| {
                let served = served.clone();
                async move {
                    let part = ByteRange::from_header(
                        headers[header::RANGE].to_str().unwrap(),
                        served.len() as u64,
                    )
                    .unwrap();
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_TYPE, "video/mp4")
                        .header(
                            header::CONTENT_RANGE,
                            part.content_range(served.len() as u64),
                        )
                        .body(Body::from(
                            served[part.start as usize..=part.end as usize].to_vec(),
                        ))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = Url::parse(&format!("http://{}/clip", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let media = RemoteMp4::open(Client::new(), url, None).await.unwrap();
        let manager = PrefetchManager::new(dir.path());
        let cached = download_remote_mp4(&manager.cache_dir, &media, &CancellationToken::new())
            .await
            .unwrap();
        let cached_path = cached.path().to_path_buf();
        assert!(cached_path.exists());
        assert_eq!(std::fs::read(&cached_path).unwrap(), *payload);

        let rev_a = Uuid::new_v4();
        let rev_b = Uuid::new_v4();
        let key_a = PrefetchKey::new(rev_a, "s1", "e1", PlaybackScope::Full, false);
        let key_a_avc = PrefetchKey::new(rev_a, "s1", "e1", PlaybackScope::Full, true);
        let key_b = PrefetchKey::new(rev_b, "s1", "e1", PlaybackScope::Full, false);
        manager.insert_entry(
            key_a.clone(),
            CachedEpisode {
                file: cached,
                source: dummy_source(720),
                compatible_source: None,
                avc: false,
                registered_source: true,
                requested_maximum: 1080,
                last_used: Instant::now(),
            },
        );
        // Same account & matching preference hits cache; other account, codec preference, or quality misses.
        assert!(manager.lookup(&key_a, 1080, None).is_some());
        assert!(manager.lookup(&key_a_avc, 1080, None).is_none());
        assert!(manager.lookup(&key_a, 720, None).is_none());
        assert!(manager.lookup(&key_a, 1080, Some(720)).is_some());
        assert!(manager.lookup(&key_a, 1080, Some(1080)).is_none());
        assert!(manager.lookup(&key_b, 1080, None).is_none());

        manager.clear();
        assert!(!cached_path.exists());
        server.abort();
    }

    #[test]
    fn evicts_outside_window_entries_when_over_budget_and_sweeps_stale_files() {
        let dir = tempfile::tempdir().unwrap();
        let stale_dir = dir.path().join("prefetch-cache");
        std::fs::create_dir_all(&stale_dir).unwrap();
        let stale = stale_dir.join("stale.part");
        std::fs::write(&stale, b"stale").unwrap();
        assert!(stale.exists());

        let manager = PrefetchManager::with_limits(dir.path(), 2, 100);
        assert!(!stale.exists());

        let rev = Uuid::new_v4();
        let p1 = stale_dir.join("1.mp4");
        let p2 = stale_dir.join("2.mp4");
        let p3 = stale_dir.join("3.mp4");
        std::fs::write(&p1, vec![1u8; 40]).unwrap();
        std::fs::write(&p2, vec![2u8; 40]).unwrap();
        std::fs::write(&p3, vec![3u8; 40]).unwrap();

        let k1 = PrefetchKey::new(rev, "s1", "e1", PlaybackScope::Full, false);
        let k2 = PrefetchKey::new(rev, "s1", "e2", PlaybackScope::Full, false);
        let k3 = PrefetchKey::new(rev, "s1", "e3", PlaybackScope::Full, false);
        {
            let mut state = manager.state.lock().unwrap();
            state.active_window.insert(k2.clone());
            state.active_window.insert(k3.clone());
        }
        manager.insert_entry(
            k1.clone(),
            CachedEpisode {
                file: Arc::new(CachedFile::new(p1.clone(), 40)),
                source: dummy_source(720),
                compatible_source: None,
                avc: false,
                registered_source: true,
                requested_maximum: 1080,
                last_used: Instant::now(),
            },
        );
        manager.insert_entry(
            k2.clone(),
            CachedEpisode {
                file: Arc::new(CachedFile::new(p2.clone(), 40)),
                source: dummy_source(720),
                compatible_source: None,
                avc: false,
                registered_source: true,
                requested_maximum: 1080,
                last_used: Instant::now(),
            },
        );
        manager.insert_entry(
            k3.clone(),
            CachedEpisode {
                file: Arc::new(CachedFile::new(p3.clone(), 40)),
                source: dummy_source(720),
                compatible_source: None,
                avc: false,
                registered_source: true,
                requested_maximum: 1080,
                last_used: Instant::now(),
            },
        );
        // k1 was outside active_window and should be evicted first.
        assert!(manager.lookup(&k1, 1080, None).is_none());
        assert!(!p1.exists());
        assert!(manager.lookup(&k2, 1080, None).is_some());
        assert!(manager.lookup(&k3, 1080, None).is_some());
    }
}
