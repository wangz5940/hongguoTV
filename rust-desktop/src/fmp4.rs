// SPDX-License-Identifier: GPL-3.0-only
//! Progressive MP4 to fragmented MP4 (fMP4) remuxer for MediaSource playback.
//!
//! macOS WKWebView's AVPlayer backend switches to keyframe-only trick play when
//! `playbackRate > 2.0`, causing frozen/choppy video while audio remains normal.
//! Feeding keyframe-aligned fMP4 segments through MediaSource routes playback to
//! AVSampleBufferDisplayLayer, preserving smooth full-rate video at 2.5x and 3x.

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::media::MediaSource;

const MAX_MOOV_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SAMPLES: usize = 300_000;
const TARGET_SEGMENT_SECS: f64 = 3.5;
const MERGE_GAP_BYTES: u64 = 128 * 1024;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Fmp4Manifest {
    pub(crate) mime: String,
    pub(crate) duration: f64,
    pub(crate) segments: Vec<SegmentInfo>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SegmentInfo {
    pub(crate) index: usize,
    pub(crate) start: f64,
    pub(crate) end: f64,
}

#[derive(Clone)]
struct SampleEntry {
    offset: u64,
    size: u32,
    duration: u32,
    dts: u64,
    cts_offset: i32,
    is_sync: bool,
}

struct Track {
    id: u32,
    timescale: u32,
    has_ctts: bool,
    signed_ctts: bool,
    samples: Vec<SampleEntry>,
}

#[derive(Clone, Copy)]
struct SegmentPlan {
    v_start: usize,
    v_end: usize,
    a_start: usize,
    a_end: usize,
}

pub(crate) struct Fmp4Index {
    manifest: Fmp4Manifest,
    init: Vec<u8>,
    video: Track,
    audio: Option<Track>,
    plans: Vec<SegmentPlan>,
}

#[derive(Clone, Copy)]
struct BoxSpan {
    start: usize,
    body: usize,
    end: usize,
    kind: [u8; 4],
}

impl Fmp4Index {
    pub(crate) async fn open(media: &MediaSource, cancel: CancellationToken) -> Result<Self> {
        let total = media.size();
        ensure!(total >= 16, "视频文件过小");
        let moov = fetch_moov_box(media, total, &cancel).await?;
        Self::from_moov(&moov, total)
    }

    pub(crate) fn from_moov(moov_bytes: &[u8], file_size: u64) -> Result<Self> {
        let moov = parse_box(moov_bytes, 0, moov_bytes.len())?;
        ensure!(&moov.kind == b"moov", "缺少 moov 容器");
        let top = children(moov_bytes, moov)?;
        let mvhd = find_child(&top, b"mvhd").context("缺少 mvhd")?;
        let (mvhd_timescale, mvhd_duration) = parse_mvhd_timing(moov_bytes, mvhd)?;
        let mvhd_zeroed = zero_box_duration(moov_bytes, mvhd, 16, 24)?;

        let mut video_track: Option<(Track, String, Vec<u8>)> = None;
        let mut audio_track: Option<(Track, String, Vec<u8>)> = None;

        for trak in top.iter().copied().filter(|b| &b.kind == b"trak") {
            let parsed = match parse_track(moov_bytes, trak, file_size)? {
                Some(track) => track,
                None => continue,
            };
            match parsed.handler {
                TrackKind::Video if video_track.is_none() => {
                    video_track = Some((parsed.track, parsed.codec, parsed.init_trak));
                }
                TrackKind::Audio if audio_track.is_none() => {
                    audio_track = Some((parsed.track, parsed.codec, parsed.init_trak));
                }
                _ => {}
            }
        }

        let (video, video_codec, video_trak) = video_track.context("未找到视频轨道")?;
        ensure!(!video.samples.is_empty(), "视频轨道没有样本");

        let mut codecs = vec![video_codec];
        let mut track_ids = vec![video.id];
        let mut init_traks = vec![video_trak];
        let audio = match audio_track {
            Some((track, codec, init_trak)) if !track.samples.is_empty() => {
                codecs.push(codec);
                track_ids.push(track.id);
                init_traks.push(init_trak);
                Some(track)
            }
            _ => None,
        };

        let init = build_init_segment(&mvhd_zeroed, &init_traks, &track_ids);
        let plans = build_segment_plans(&video, audio.as_ref());
        ensure!(!plans.is_empty(), "无法切分视频分片");

        let video_duration = track_duration_secs(&video);
        let audio_duration = audio.as_ref().map_or(0.0, track_duration_secs);
        let mvhd_secs = if mvhd_timescale > 0 {
            mvhd_duration as f64 / f64::from(mvhd_timescale)
        } else {
            0.0
        };
        let media_duration = video_duration.max(audio_duration);
        let duration = if media_duration > 0.0 {
            media_duration
        } else {
            mvhd_secs
        };

        let seg_starts: Vec<f64> = plans
            .iter()
            .map(|plan| {
                let min_pts = video.samples[plan.v_start..plan.v_end]
                    .iter()
                    .take(16)
                    .map(|s| (s.dts as i64 + i64::from(s.cts_offset)).max(0) as u64)
                    .min()
                    .unwrap_or(video.samples[plan.v_start].dts);
                min_pts as f64 / f64::from(video.timescale)
            })
            .collect();
        let segments = plans
            .iter()
            .enumerate()
            .map(|(index, plan)| {
                let start = seg_starts[index];
                let end = if index + 1 < seg_starts.len() {
                    seg_starts[index + 1]
                } else {
                    let last = &video.samples[plan.v_end - 1];
                    let max_pts = (last.dts as i64 + i64::from(last.cts_offset)).max(0) as u64
                        + u64::from(last.duration);
                    (max_pts as f64 / f64::from(video.timescale)).max(duration)
                };
                SegmentInfo { index, start, end }
            })
            .collect();

        let mime = format!("video/mp4; codecs=\"{}\"", codecs.join(", "));
        Ok(Self {
            manifest: Fmp4Manifest {
                mime,
                duration,
                segments,
            },
            init,
            video,
            audio,
            plans,
        })
    }

    pub(crate) fn manifest(&self) -> &Fmp4Manifest {
        &self.manifest
    }

    pub(crate) fn init_segment(&self) -> &[u8] {
        &self.init
    }

    pub(crate) async fn render_segment(
        &self,
        index: usize,
        media: &MediaSource,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        let plan = *self.plans.get(index).context("分片编号越界")?;
        let video_samples = &self.video.samples[plan.v_start..plan.v_end];
        let audio_samples = self
            .audio
            .as_ref()
            .map(|audio| &audio.samples[plan.a_start..plan.a_end])
            .unwrap_or(&[]);

        let spans = collect_fetch_ranges(video_samples, audio_samples);
        let mut fetched = Vec::with_capacity(spans.len());
        for (start, end) in spans {
            let bytes = media.read_decrypted_range(start, end, &cancel).await?;
            fetched.push((start, bytes));
        }

        self.assemble_segment(index, video_samples, audio_samples, |offset, size| {
            slice_from_fetched(&fetched, offset, size)
        })
    }

    #[cfg(test)]
    fn render_segment_from_slice(&self, index: usize, file: &[u8]) -> Result<Vec<u8>> {
        let plan = *self.plans.get(index).context("分片编号越界")?;
        let video_samples = &self.video.samples[plan.v_start..plan.v_end];
        let audio_samples = self
            .audio
            .as_ref()
            .map(|audio| &audio.samples[plan.a_start..plan.a_end])
            .unwrap_or(&[]);
        self.assemble_segment(index, video_samples, audio_samples, |offset, size| {
            let start = usize::try_from(offset).context("样本偏移越界")?;
            let end = start.checked_add(size).context("样本长度越界")?;
            file.get(start..end).context("样本超出文件范围")
        })
    }

    fn assemble_segment<'a, F>(
        &self,
        index: usize,
        video_samples: &[SampleEntry],
        audio_samples: &[SampleEntry],
        mut read_sample: F,
    ) -> Result<Vec<u8>>
    where
        F: FnMut(u64, usize) -> Result<&'a [u8]>,
    {
        let video_payload_len: usize = video_samples.iter().map(|s| s.size as usize).sum();
        let audio_payload_len: usize = audio_samples.iter().map(|s| s.size as usize).sum();
        let total_mdat_payload = video_payload_len + audio_payload_len;

        let mfhd = build_mfhd((index + 1) as u32);
        let video_traf_dummy = build_traf(
            self.video.id,
            video_samples,
            true,
            self.video.has_ctts,
            self.video.signed_ctts,
            0,
        );
        let audio_traf_dummy = self
            .audio
            .as_ref()
            .filter(|_| !audio_samples.is_empty())
            .map(|audio| build_traf(audio.id, audio_samples, false, false, false, 0));

        let moof_size =
            8 + mfhd.len() + video_traf_dummy.len() + audio_traf_dummy.as_ref().map_or(0, Vec::len);
        let video_data_offset = i32::try_from(moof_size + 8).context("moof 尺寸超限")?;
        let audio_data_offset =
            i32::try_from(moof_size + 8 + video_payload_len).context("分片尺寸超限")?;

        let video_traf = build_traf(
            self.video.id,
            video_samples,
            true,
            self.video.has_ctts,
            self.video.signed_ctts,
            video_data_offset,
        );
        let audio_traf = self
            .audio
            .as_ref()
            .filter(|_| !audio_samples.is_empty())
            .map(|audio| {
                build_traf(
                    audio.id,
                    audio_samples,
                    false,
                    false,
                    false,
                    audio_data_offset,
                )
            });

        let mut out = Vec::with_capacity(moof_size + 8 + total_mdat_payload);
        out.extend_from_slice(&(moof_size as u32).to_be_bytes());
        out.extend_from_slice(b"moof");
        out.extend_from_slice(&mfhd);
        out.extend_from_slice(&video_traf);
        if let Some(audio_traf) = &audio_traf {
            out.extend_from_slice(audio_traf);
        }

        let mdat_size = u32::try_from(8 + total_mdat_payload).context("mdat 尺寸超限")?;
        out.extend_from_slice(&mdat_size.to_be_bytes());
        out.extend_from_slice(b"mdat");
        for sample in video_samples {
            out.extend_from_slice(read_sample(sample.offset, sample.size as usize)?);
        }
        for sample in audio_samples {
            out.extend_from_slice(read_sample(sample.offset, sample.size as usize)?);
        }
        Ok(out)
    }
}

async fn fetch_moov_box(
    media: &MediaSource,
    total: u64,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    let mut offset = 0u64;
    for _ in 0..64 {
        ensure!(offset + 8 <= total, "未找到 moov 容器");
        let header_end = (offset + 15).min(total - 1);
        let header = media
            .read_decrypted_range(offset, header_end, cancel)
            .await?;
        let size32 = u32_at(&header, 0)?;
        let kind: [u8; 4] = header[4..8].try_into()?;
        let size = match size32 {
            0 => total - offset,
            1 => {
                ensure!(header.len() >= 16, "扩展容器头截断");
                u64_at(&header, 8)?
            }
            n => u64::from(n),
        };
        let min_header = if size32 == 1 { 16 } else { 8 };
        ensure!(size >= min_header && offset + size <= total, "容器尺寸异常");
        if &kind == b"moov" {
            ensure!(size <= MAX_MOOV_BYTES, "moov 容器过大");
            return media
                .read_decrypted_range(offset, offset + size - 1, cancel)
                .await;
        }
        offset += size;
    }
    bail!("未找到 moov 容器")
}

fn collect_fetch_ranges(video: &[SampleEntry], audio: &[SampleEntry]) -> Vec<(u64, u64)> {
    let mut spans: Vec<(u64, u64)> = video
        .iter()
        .chain(audio.iter())
        .filter(|s| s.size > 0)
        .map(|s| (s.offset, s.offset + u64::from(s.size) - 1))
        .collect();
    spans.sort_unstable_by_key(|span| span.0);
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in spans {
        if let Some(last) = merged.last_mut()
            && start <= last.1.saturating_add(1).saturating_add(MERGE_GAP_BYTES)
        {
            last.1 = last.1.max(end);
            continue;
        }
        merged.push((start, end));
    }
    merged
}

fn slice_from_fetched(fetched: &[(u64, Vec<u8>)], offset: u64, size: usize) -> Result<&[u8]> {
    if size == 0 {
        return Ok(&[]);
    }
    for (base, bytes) in fetched {
        let end = base.saturating_add(bytes.len() as u64);
        if offset >= *base && offset + size as u64 <= end {
            let rel = (offset - *base) as usize;
            return Ok(&bytes[rel..rel + size]);
        }
    }
    bail!("分片样本数据缺失")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackKind {
    Video,
    Audio,
}

struct ParsedTrack {
    handler: TrackKind,
    track: Track,
    codec: String,
    init_trak: Vec<u8>,
}

fn parse_track(data: &[u8], trak: BoxSpan, file_size: u64) -> Result<Option<ParsedTrack>> {
    let trak_children = children(data, trak)?;
    let tkhd = find_child(&trak_children, b"tkhd").context("缺少 tkhd")?;
    let track_id = parse_tkhd_id(data, tkhd)?;
    let mdia = find_child(&trak_children, b"mdia").context("缺少 mdia")?;
    let mdia_children = children(data, mdia)?;
    let mdhd = find_child(&mdia_children, b"mdhd").context("缺少 mdhd")?;
    let hdlr = find_child(&mdia_children, b"hdlr").context("缺少 hdlr")?;
    ensure!(hdlr.body + 12 <= hdlr.end, "hdlr 截断");
    let handler = match &data[hdlr.body + 8..hdlr.body + 12] {
        b"vide" => TrackKind::Video,
        b"soun" => TrackKind::Audio,
        _ => return Ok(None),
    };
    let (timescale, _) = parse_mvhd_timing(data, mdhd)?;
    ensure!(timescale > 0, "轨道 timescale 为零");

    let minf = find_child(&mdia_children, b"minf").context("缺少 minf")?;
    let minf_children = children(data, minf)?;
    let stbl = find_child(&minf_children, b"stbl").context("缺少 stbl")?;
    let stbl_children = children(data, stbl)?;
    let stsd = find_child(&stbl_children, b"stsd").context("缺少 stsd")?;
    let codec = extract_codec_string(data, stsd, handler)?;

    let (samples, has_ctts, signed_ctts) = parse_sample_table(data, &stbl_children, file_size)?;

    let tkhd_zeroed = zero_box_duration(data, tkhd, 20, 28)?;
    let mdhd_zeroed = zero_box_duration(data, mdhd, 16, 24)?;
    let media_header = match handler {
        TrackKind::Video => find_child(&minf_children, b"vmhd").context("缺少 vmhd")?,
        TrackKind::Audio => find_child(&minf_children, b"smhd").context("缺少 smhd")?,
    };
    let dinf = find_child(&minf_children, b"dinf").context("缺少 dinf")?;
    let init_stbl = build_container(
        b"stbl",
        &[
            &data[stsd.start..stsd.end],
            &empty_full_box(b"stts", 8),
            &empty_full_box(b"stsc", 8),
            &empty_full_box(b"stsz", 12),
            &empty_full_box(b"stco", 8),
        ],
    );
    let init_minf = build_container(
        b"minf",
        &[
            &data[media_header.start..media_header.end],
            &data[dinf.start..dinf.end],
            &init_stbl,
        ],
    );
    let init_mdia = build_container(
        b"mdia",
        &[&mdhd_zeroed, &data[hdlr.start..hdlr.end], &init_minf],
    );
    let init_trak = build_container(b"trak", &[&tkhd_zeroed, &init_mdia]);

    Ok(Some(ParsedTrack {
        handler,
        track: Track {
            id: track_id,
            timescale,
            has_ctts,
            signed_ctts,
            samples,
        },
        codec,
        init_trak,
    }))
}

fn parse_sample_table(
    data: &[u8],
    stbl: &[BoxSpan],
    file_size: u64,
) -> Result<(Vec<SampleEntry>, bool, bool)> {
    let stsz = find_child(stbl, b"stsz").context("缺少 stsz")?;
    ensure!(stsz.body + 12 <= stsz.end, "stsz 截断");
    let default_size = u32_at(data, stsz.body + 4)?;
    let sample_count = u32_at(data, stsz.body + 8)? as usize;
    ensure!(sample_count <= MAX_SAMPLES, "样本数量过大");
    let sizes: Vec<u32> = if default_size > 0 {
        vec![default_size; sample_count]
    } else {
        ensure!(stsz.body + 12 + sample_count * 4 <= stsz.end, "stsz 越界");
        (0..sample_count)
            .map(|i| u32_at(data, stsz.body + 12 + i * 4))
            .collect::<Result<_>>()?
    };

    let stts = find_child(stbl, b"stts").context("缺少 stts")?;
    ensure!(stts.body + 8 <= stts.end, "stts 截断");
    let stts_count = u32_at(data, stts.body + 4)? as usize;
    ensure!(stts.body + 8 + stts_count * 8 <= stts.end, "stts 越界");
    let mut durations = Vec::with_capacity(sample_count);
    for i in 0..stts_count {
        let count = u32_at(data, stts.body + 8 + i * 8)? as usize;
        let delta = u32_at(data, stts.body + 12 + i * 8)?;
        ensure!(
            durations.len().saturating_add(count) <= sample_count + 16,
            "stts 数量异常"
        );
        for _ in 0..count {
            if durations.len() < sample_count {
                durations.push(delta);
            }
        }
    }
    let fallback_dur = durations.last().copied().unwrap_or(1);
    while durations.len() < sample_count {
        durations.push(fallback_dur);
    }

    let mut cts_offsets = vec![0i32; sample_count];
    let mut has_ctts = false;
    let mut signed_ctts = false;
    if let Some(ctts) = find_child(stbl, b"ctts") {
        ensure!(ctts.body + 8 <= ctts.end, "ctts 截断");
        let version = data[ctts.body];
        let entry_count = u32_at(data, ctts.body + 4)? as usize;
        ensure!(ctts.body + 8 + entry_count * 8 <= ctts.end, "ctts 越界");
        let mut idx = 0usize;
        for i in 0..entry_count {
            let count = u32_at(data, ctts.body + 8 + i * 8)? as usize;
            let raw = u32_at(data, ctts.body + 12 + i * 8)?;
            let offset = if version == 1 {
                let v = raw as i32;
                if v < 0 {
                    signed_ctts = true;
                }
                v
            } else {
                i32::try_from(raw).unwrap_or(i32::MAX)
            };
            for _ in 0..count {
                if idx < sample_count {
                    cts_offsets[idx] = offset;
                    idx += 1;
                }
            }
        }
        has_ctts = true;
    }

    let chunk_offsets: Vec<u64> = if let Some(stco) = find_child(stbl, b"stco") {
        ensure!(stco.body + 8 <= stco.end, "stco 截断");
        let count = u32_at(data, stco.body + 4)? as usize;
        ensure!(stco.body + 8 + count * 4 <= stco.end, "stco 越界");
        (0..count)
            .map(|i| u32_at(data, stco.body + 8 + i * 4).map(u64::from))
            .collect::<Result<_>>()?
    } else if let Some(co64) = find_child(stbl, b"co64") {
        ensure!(co64.body + 8 <= co64.end, "co64 截断");
        let count = u32_at(data, co64.body + 4)? as usize;
        ensure!(co64.body + 8 + count * 8 <= co64.end, "co64 越界");
        (0..count)
            .map(|i| u64_at(data, co64.body + 8 + i * 8))
            .collect::<Result<_>>()?
    } else {
        bail!("缺少 stco/co64");
    };

    let stsc = find_child(stbl, b"stsc").context("缺少 stsc")?;
    ensure!(stsc.body + 8 <= stsc.end, "stsc 截断");
    let stsc_count = u32_at(data, stsc.body + 4)? as usize;
    ensure!(
        stsc_count > 0 && stsc.body + 8 + stsc_count * 12 <= stsc.end,
        "stsc 越界"
    );
    let stsc_entries: Vec<(usize, usize)> = (0..stsc_count)
        .map(|i| {
            Ok((
                u32_at(data, stsc.body + 8 + i * 12)? as usize,
                u32_at(data, stsc.body + 12 + i * 12)? as usize,
            ))
        })
        .collect::<Result<_>>()?;

    let mut offsets = Vec::with_capacity(sample_count);
    let mut stsc_idx = 0usize;
    for (chunk_idx, &chunk_offset) in chunk_offsets.iter().enumerate() {
        while stsc_idx + 1 < stsc_entries.len() && stsc_entries[stsc_idx + 1].0 <= chunk_idx + 1 {
            stsc_idx += 1;
        }
        let samples_in_chunk = stsc_entries[stsc_idx].1;
        let mut pos = chunk_offset;
        for _ in 0..samples_in_chunk {
            if offsets.len() == sample_count {
                break;
            }
            let sz = u64::from(sizes[offsets.len()]);
            ensure!(
                pos <= file_size && sz <= file_size - pos,
                "样本位置超出文件大小"
            );
            offsets.push(pos);
            pos += sz;
        }
        if offsets.len() == sample_count {
            break;
        }
    }
    ensure!(offsets.len() == sample_count, "样本偏移数量与 stsz 不一致");

    let mut is_sync = vec![true; sample_count];
    if let Some(stss) = find_child(stbl, b"stss") {
        ensure!(stss.body + 8 <= stss.end, "stss 截断");
        let count = u32_at(data, stss.body + 4)? as usize;
        ensure!(stss.body + 8 + count * 4 <= stss.end, "stss 越界");
        is_sync.fill(false);
        for i in 0..count {
            let sample_no = u32_at(data, stss.body + 8 + i * 4)? as usize;
            if sample_no >= 1 && sample_no <= sample_count {
                is_sync[sample_no - 1] = true;
            }
        }
    }

    let mut samples = Vec::with_capacity(sample_count);
    let mut dts = 0u64;
    for i in 0..sample_count {
        samples.push(SampleEntry {
            offset: offsets[i],
            size: sizes[i],
            duration: durations[i],
            dts,
            cts_offset: cts_offsets[i],
            is_sync: is_sync[i],
        });
        dts += u64::from(durations[i]);
    }
    Ok((samples, has_ctts, signed_ctts))
}

fn build_segment_plans(video: &Track, audio: Option<&Track>) -> Vec<SegmentPlan> {
    let mut v_bounds = vec![0usize];
    let mut seg_start_dts = video.samples[0].dts;
    let target_ticks = (TARGET_SEGMENT_SECS * f64::from(video.timescale)) as u64;
    for (i, sample) in video.samples.iter().enumerate().skip(1) {
        if sample.is_sync && sample.dts.saturating_sub(seg_start_dts) >= target_ticks {
            v_bounds.push(i);
            seg_start_dts = sample.dts;
        }
    }
    v_bounds.push(video.samples.len());

    let audio_len = audio.map_or(0, |a| a.samples.len());
    let mut a_cursor = 0usize;
    let mut plans = Vec::with_capacity(v_bounds.len() - 1);
    for seg_idx in 0..v_bounds.len() - 1 {
        let v_start = v_bounds[seg_idx];
        let v_end = v_bounds[seg_idx + 1];
        let a_start = a_cursor;
        let a_end = if let Some(audio) = audio {
            if seg_idx + 1 == v_bounds.len() - 1 {
                audio_len
            } else {
                let next_v_secs = video.samples[v_end].dts as f64 / f64::from(video.timescale);
                while a_cursor < audio_len {
                    let a_secs = audio.samples[a_cursor].dts as f64 / f64::from(audio.timescale);
                    if a_secs >= next_v_secs {
                        break;
                    }
                    a_cursor += 1;
                }
                a_cursor
            }
        } else {
            0
        };
        plans.push(SegmentPlan {
            v_start,
            v_end,
            a_start,
            a_end,
        });
    }
    plans
}

fn track_duration_secs(track: &Track) -> f64 {
    match track.samples.last() {
        Some(last) => (last.dts + u64::from(last.duration)) as f64 / f64::from(track.timescale),
        None => 0.0,
    }
}

fn extract_codec_string(data: &[u8], stsd: BoxSpan, handler: TrackKind) -> Result<String> {
    ensure!(stsd.body + 8 <= stsd.end, "stsd 截断");
    let count = u32_at(data, stsd.body + 4)?;
    ensure!(count >= 1, "stsd 为空");
    let entry = parse_box(data, stsd.body + 8, stsd.end)?;
    let tag = std::str::from_utf8(&entry.kind).unwrap_or("");
    match handler {
        TrackKind::Video => match &entry.kind {
            b"avc1" | b"avc3" => {
                let avcc = find_nested_box(data, entry.body + 78, entry.end, b"avcC")
                    .context("缺少 avcC")?;
                ensure!(avcc.body + 4 <= avcc.end, "avcC 截断");
                Ok(format!(
                    "{tag}.{:02x}{:02x}{:02x}",
                    data[avcc.body + 1],
                    data[avcc.body + 2],
                    data[avcc.body + 3]
                ))
            }
            b"hvc1" | b"hev1" => {
                let hvcc = find_nested_box(data, entry.body + 78, entry.end, b"hvcC")
                    .context("缺少 hvcC")?;
                parse_hvcc_codec(tag, &data[hvcc.body..hvcc.end])
            }
            _ => bail!("暂不支持的视频编码: {tag}"),
        },
        TrackKind::Audio => match &entry.kind {
            b"mp4a" => {
                if let Some(esds) = find_nested_box(data, entry.body + 28, entry.end, b"esds")
                    .or_else(|| {
                        find_nested_box(data, entry.body + 28, entry.end, b"wave")
                            .and_then(|wave| find_nested_box(data, wave.body, wave.end, b"esds"))
                    })
                    && let Some(codec) = parse_esds_codec(&data[esds.body..esds.end])
                {
                    return Ok(codec);
                }
                Ok("mp4a.40.2".to_owned())
            }
            _ => bail!("暂不支持的音频编码: {tag}"),
        },
    }
}

fn parse_hvcc_codec(tag: &str, body: &[u8]) -> Result<String> {
    ensure!(body.len() >= 13, "hvcC 截断");
    let profile_space = (body[1] >> 6) & 0x03;
    let tier_flag = (body[1] >> 5) & 0x01;
    let profile_idc = body[1] & 0x1f;
    let compat_flags = u32::from_be_bytes(body[2..6].try_into()?);
    let reversed_compat = compat_flags.reverse_bits();
    let constraints = &body[6..12];
    let level_idc = body[12];

    let space_prefix = match profile_space {
        1 => "A",
        2 => "B",
        3 => "C",
        _ => "",
    };
    let tier_char = if tier_flag == 1 { 'H' } else { 'L' };
    let mut codec =
        format!("{tag}.{space_prefix}{profile_idc}.{reversed_compat:X}.{tier_char}{level_idc}");
    let last_nonzero = constraints.iter().rposition(|&b| b != 0);
    if let Some(last) = last_nonzero {
        for &b in &constraints[..=last] {
            codec.push_str(&format!(".{b:02X}"));
        }
    }
    Ok(codec)
}

fn parse_esds_codec(body: &[u8]) -> Option<String> {
    // FullBox: 4 bytes version+flags, then ES_Descriptor (0x03) -> DecoderConfigDescriptor (0x04)
    if body.len() < 8 {
        return None;
    }
    let mut pos = 4usize;
    while pos + 2 <= body.len() {
        let tag = body[pos];
        pos += 1;
        let len = read_descr_len(body, &mut pos)?;
        if pos + len > body.len() {
            return None;
        }
        match tag {
            0x03 => {
                // ES_Descriptor: 2 bytes ES_ID + 1 byte flags (+ optional fields)
                if len < 3 {
                    return None;
                }
                let flags = body[pos + 2];
                pos += 3;
                if flags & 0x80 != 0 {
                    pos += 2;
                }
                if flags & 0x40 != 0 {
                    let url_len = *body.get(pos)? as usize;
                    pos += 1 + url_len;
                }
                if flags & 0x20 != 0 {
                    pos += 2;
                }
            }
            0x04 => {
                let oti = *body.get(pos)?;
                let dcd_end = pos + len;
                pos += 13; // 1 OTI + 1 streamType + 3 bufferSize + 4 maxBitrate + 4 avgBitrate
                if oti == 0x40 {
                    while pos + 2 <= dcd_end {
                        let sub_tag = body[pos];
                        pos += 1;
                        let sub_len = read_descr_len(body, &mut pos)?;
                        if sub_tag == 0x05 && sub_len >= 1 && pos < dcd_end {
                            let aot = body[pos] >> 3;
                            if aot > 0 {
                                return Some(format!("mp4a.40.{aot}"));
                            }
                        }
                        pos = pos.saturating_add(sub_len);
                    }
                    return Some("mp4a.40.2".to_owned());
                }
                return Some(format!("mp4a.{oti:02x}"));
            }
            _ => {
                pos += len;
            }
        }
    }
    None
}

fn read_descr_len(body: &[u8], pos: &mut usize) -> Option<usize> {
    let mut len = 0usize;
    for _ in 0..4 {
        let b = *body.get(*pos)?;
        *pos += 1;
        len = (len << 7) | usize::from(b & 0x7f);
        if b & 0x80 == 0 {
            return Some(len);
        }
    }
    Some(len)
}

fn find_nested_box(data: &[u8], start: usize, end: usize, kind: &[u8; 4]) -> Option<BoxSpan> {
    if start >= end {
        return None;
    }
    let mut pos = start;
    while pos + 8 <= end {
        let span = parse_box(data, pos, end).ok()?;
        if &span.kind == kind {
            return Some(span);
        }
        pos = span.end;
    }
    None
}

fn build_init_segment(mvhd: &[u8], traks: &[Vec<u8>], track_ids: &[u32]) -> Vec<u8> {
    let mut ftyp = Vec::with_capacity(28);
    ftyp.extend_from_slice(&28u32.to_be_bytes());
    ftyp.extend_from_slice(b"ftyp");
    ftyp.extend_from_slice(b"isom");
    ftyp.extend_from_slice(&512u32.to_be_bytes());
    ftyp.extend_from_slice(b"isomiso6mp41");

    let trex_boxes: Vec<Vec<u8>> = track_ids.iter().map(|&id| build_trex(id)).collect();
    let trex_refs: Vec<&[u8]> = trex_boxes.iter().map(Vec::as_slice).collect();
    let mvex = build_container(b"mvex", &trex_refs);

    let mut moov_parts: Vec<&[u8]> = Vec::with_capacity(traks.len() + 2);
    moov_parts.push(mvhd);
    for trak in traks {
        moov_parts.push(trak);
    }
    moov_parts.push(&mvex);
    let moov = build_container(b"moov", &moov_parts);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out
}

fn build_trex(track_id: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(&32u32.to_be_bytes());
    out.extend_from_slice(b"trex");
    out.extend_from_slice(&0u32.to_be_bytes()); // version + flags
    out.extend_from_slice(&track_id.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    out.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
    out.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    out.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    out
}

fn build_mfhd(sequence_number: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&16u32.to_be_bytes());
    out.extend_from_slice(b"mfhd");
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&sequence_number.to_be_bytes());
    out
}

fn build_traf(
    track_id: u32,
    samples: &[SampleEntry],
    is_video: bool,
    has_ctts: bool,
    signed_ctts: bool,
    data_offset: i32,
) -> Vec<u8> {
    let mut tfhd = Vec::with_capacity(16);
    tfhd.extend_from_slice(&16u32.to_be_bytes());
    tfhd.extend_from_slice(b"tfhd");
    tfhd.extend_from_slice(&0x0002_0000u32.to_be_bytes()); // default-base-is-moof
    tfhd.extend_from_slice(&track_id.to_be_bytes());

    let base_dts = samples.first().map_or(0, |s| s.dts);
    let mut tfdt = Vec::with_capacity(20);
    tfdt.extend_from_slice(&20u32.to_be_bytes());
    tfdt.extend_from_slice(b"tfdt");
    tfdt.extend_from_slice(&0x0100_0000u32.to_be_bytes()); // version 1
    tfdt.extend_from_slice(&base_dts.to_be_bytes());

    let mut flags: u32 = 0x0000_0001 | 0x0000_0100 | 0x0000_0200; // data_offset | duration | size
    if is_video {
        flags |= 0x0000_0400; // sample_flags
    }
    if has_ctts {
        flags |= 0x0000_0800; // sample_composition_time_offset
    }
    let fields_per_sample = 2 + usize::from(is_video) + usize::from(has_ctts);
    let trun_size = 20 + samples.len() * fields_per_sample * 4;
    let version = u32::from(signed_ctts) << 24;
    let mut trun = Vec::with_capacity(trun_size);
    trun.extend_from_slice(&(trun_size as u32).to_be_bytes());
    trun.extend_from_slice(b"trun");
    trun.extend_from_slice(&(version | flags).to_be_bytes());
    trun.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    trun.extend_from_slice(&data_offset.to_be_bytes());
    for sample in samples {
        trun.extend_from_slice(&sample.duration.to_be_bytes());
        trun.extend_from_slice(&sample.size.to_be_bytes());
        if is_video {
            let sample_flags: u32 = if sample.is_sync {
                0x0200_0000
            } else {
                0x0101_0000
            };
            trun.extend_from_slice(&sample_flags.to_be_bytes());
        }
        if has_ctts {
            trun.extend_from_slice(&sample.cts_offset.to_be_bytes());
        }
    }

    build_container(b"traf", &[&tfhd, &tfdt, &trun])
}

fn build_container(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let size: usize = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(kind);
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

fn empty_full_box(kind: &[u8; 4], body_len: usize) -> Vec<u8> {
    let size = 8 + body_len;
    let mut out = vec![0u8; size];
    out[0..4].copy_from_slice(&(size as u32).to_be_bytes());
    out[4..8].copy_from_slice(kind);
    out
}

fn parse_mvhd_timing(data: &[u8], b: BoxSpan) -> Result<(u32, u64)> {
    ensure!(b.body < b.end, "时间头截断");
    match data[b.body] {
        0 => {
            ensure!(b.body + 20 <= b.end, "v0 时间头截断");
            Ok((
                u32_at(data, b.body + 12)?,
                u64::from(u32_at(data, b.body + 16)?),
            ))
        }
        1 => {
            ensure!(b.body + 32 <= b.end, "v1 时间头截断");
            Ok((u32_at(data, b.body + 20)?, u64_at(data, b.body + 24)?))
        }
        v => bail!("不支持的时间头版本: {v}"),
    }
}

fn parse_tkhd_id(data: &[u8], tkhd: BoxSpan) -> Result<u32> {
    ensure!(tkhd.body < tkhd.end, "tkhd 截断");
    match data[tkhd.body] {
        0 => {
            ensure!(tkhd.body + 16 <= tkhd.end, "v0 tkhd 截断");
            u32_at(data, tkhd.body + 12)
        }
        1 => {
            ensure!(tkhd.body + 24 <= tkhd.end, "v1 tkhd 截断");
            u32_at(data, tkhd.body + 20)
        }
        v => bail!("不支持的 tkhd 版本: {v}"),
    }
}

fn zero_box_duration(
    data: &[u8],
    b: BoxSpan,
    v0_offset: usize,
    v1_offset: usize,
) -> Result<Vec<u8>> {
    let mut copy = data[b.start..b.end].to_vec();
    let header_len = b.body - b.start;
    ensure!(header_len < copy.len(), "容器头截断");
    match copy[header_len] {
        0 => {
            let at = header_len + v0_offset;
            ensure!(at + 4 <= copy.len(), "v0 时长字段越界");
            copy[at..at + 4].fill(0);
        }
        1 => {
            let at = header_len + v1_offset;
            ensure!(at + 8 <= copy.len(), "v1 时长字段越界");
            copy[at..at + 8].fill(0);
        }
        v => bail!("不支持的容器版本: {v}"),
    }
    Ok(copy)
}

fn parse_box(data: &[u8], at: usize, limit: usize) -> Result<BoxSpan> {
    ensure!(
        limit <= data.len() && at <= limit && limit - at >= 8,
        "容器截断"
    );
    let size32 = u32_at(data, at)?;
    let header = if size32 == 1 { 16 } else { 8 };
    let size = match size32 {
        0 => (limit - at) as u64,
        1 => {
            ensure!(limit - at >= 16, "扩展容器截断");
            u64_at(data, at + 8)?
        }
        n => u64::from(n),
    };
    ensure!(
        size >= header as u64 && size <= (limit - at) as u64,
        "容器越界"
    );
    Ok(BoxSpan {
        start: at,
        body: at + header,
        end: at + size as usize,
        kind: data[at + 4..at + 8].try_into()?,
    })
}

fn children(data: &[u8], parent: BoxSpan) -> Result<Vec<BoxSpan>> {
    let mut out = Vec::new();
    let mut at = parent.body;
    while at < parent.end {
        let next = parse_box(data, at, parent.end)?;
        at = next.end;
        out.push(next);
    }
    Ok(out)
}

fn find_child(list: &[BoxSpan], kind: &[u8; 4]) -> Option<BoxSpan> {
    list.iter().copied().find(|b| &b.kind == kind)
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(
        data.get(at..at + 4).context("读取 u32 截断")?.try_into()?,
    ))
}

fn u64_at(data: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_be_bytes(
        data.get(at..at + 8).context("读取 u64 截断")?.try_into()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_with(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        build_container(kind, &[body])
    }

    fn synthetic_mp4() -> Vec<u8> {
        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&6000u32.to_be_bytes());
        let mvhd = box_with(b"mvhd", &mvhd);

        let mut tkhd = vec![0u8; 84];
        tkhd[12..16].copy_from_slice(&1u32.to_be_bytes());
        tkhd[20..24].copy_from_slice(&6000u32.to_be_bytes());
        let tkhd = box_with(b"tkhd", &tkhd);

        let mut mdhd = vec![0u8; 24];
        mdhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mdhd[16..20].copy_from_slice(&6000u32.to_be_bytes());
        let mdhd = box_with(b"mdhd", &mdhd);

        let mut hdlr = vec![0u8; 25];
        hdlr[8..12].copy_from_slice(b"vide");
        let hdlr = box_with(b"hdlr", &hdlr);

        let vmhd = box_with(b"vmhd", &[0u8; 12]);
        let dinf = box_with(b"dinf", &box_with(b"dref", &[0u8; 8]));

        let avcc = box_with(b"avcC", &[1, 0x64, 0x00, 0x1f, 0xff]);
        let mut avc1_body = vec![0u8; 78];
        avc1_body.extend_from_slice(&avcc);
        let avc1 = box_with(b"avc1", &avc1_body);
        let mut stsd_body = vec![0u8; 8];
        stsd_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&avc1);
        let stsd = box_with(b"stsd", &stsd_body);

        // 6 samples, 1000ms each, sync on sample 1 and sample 5
        let mut stts = vec![0u8; 16];
        stts[4..8].copy_from_slice(&1u32.to_be_bytes());
        stts[8..12].copy_from_slice(&6u32.to_be_bytes());
        stts[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let stts = box_with(b"stts", &stts);

        let mut stss = vec![0u8; 16];
        stss[4..8].copy_from_slice(&2u32.to_be_bytes());
        stss[8..12].copy_from_slice(&1u32.to_be_bytes());
        stss[12..16].copy_from_slice(&5u32.to_be_bytes());
        let stss = box_with(b"stss", &stss);

        let mut stsc = vec![0u8; 20];
        stsc[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsc[8..12].copy_from_slice(&1u32.to_be_bytes());
        stsc[12..16].copy_from_slice(&6u32.to_be_bytes());
        stsc[16..20].copy_from_slice(&1u32.to_be_bytes());
        let stsc = box_with(b"stsc", &stsc);

        let mut stsz = vec![0u8; 12];
        stsz[4..8].copy_from_slice(&4u32.to_be_bytes());
        stsz[8..12].copy_from_slice(&6u32.to_be_bytes());
        let stsz = box_with(b"stsz", &stsz);

        let mut stco = vec![0u8; 12];
        stco[4..8].copy_from_slice(&1u32.to_be_bytes());
        let stco_placeholder = box_with(b"stco", &stco);

        let stbl_tmp = build_container(
            b"stbl",
            &[&stsd, &stts, &stss, &stsc, &stsz, &stco_placeholder],
        );
        let minf_tmp = build_container(b"minf", &[&vmhd, &dinf, &stbl_tmp]);
        let mdia_tmp = build_container(b"mdia", &[&mdhd, &hdlr, &minf_tmp]);
        let trak_tmp = build_container(b"trak", &[&tkhd, &mdia_tmp]);
        let moov_tmp = build_container(b"moov", &[&mvhd, &trak_tmp]);

        let mdat_payload_offset = (moov_tmp.len() + 8) as u32;
        stco[8..12].copy_from_slice(&mdat_payload_offset.to_be_bytes());
        let stco = box_with(b"stco", &stco);
        let stbl = build_container(b"stbl", &[&stsd, &stts, &stss, &stsc, &stsz, &stco]);
        let minf = build_container(b"minf", &[&vmhd, &dinf, &stbl]);
        let mdia = build_container(b"mdia", &[&mdhd, &hdlr, &minf]);
        let trak = build_container(b"trak", &[&tkhd, &mdia]);
        let moov = build_container(b"moov", &[&mvhd, &trak]);
        let mdat = box_with(
            b"mdat",
            &[
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
                24,
            ],
        );
        [moov, mdat].concat()
    }

    #[test]
    fn remuxes_mp4_into_valid_init_and_keyframe_segments() {
        let mp4 = synthetic_mp4();
        let moov = parse_box(&mp4, 0, mp4.len()).unwrap();
        let index = Fmp4Index::from_moov(&mp4[moov.start..moov.end], mp4.len() as u64).unwrap();
        assert_eq!(index.manifest().mime, "video/mp4; codecs=\"avc1.64001f\"");
        assert!((index.manifest().duration - 6.0).abs() < 0.001);
        assert_eq!(index.manifest().segments.len(), 2);
        assert_eq!(index.manifest().segments[0].start, 0.0);
        assert_eq!(index.manifest().segments[0].end, 4.0);
        assert_eq!(index.manifest().segments[1].start, 4.0);
        assert_eq!(index.manifest().segments[1].end, 6.0);

        let init = index.init_segment();
        let ftyp = parse_box(init, 0, init.len()).unwrap();
        assert_eq!(&ftyp.kind, b"ftyp");
        let init_moov = parse_box(init, ftyp.end, init.len()).unwrap();
        assert_eq!(&init_moov.kind, b"moov");
        let moov_kids = children(init, init_moov).unwrap();
        assert!(find_child(&moov_kids, b"mvex").is_some());

        let seg0 = index.render_segment_from_slice(0, &mp4).unwrap();
        let moof0 = parse_box(&seg0, 0, seg0.len()).unwrap();
        assert_eq!(&moof0.kind, b"moof");
        let mdat0 = parse_box(&seg0, moof0.end, seg0.len()).unwrap();
        assert_eq!(&mdat0.kind, b"mdat");
        assert_eq!(
            &seg0[mdat0.body..mdat0.end],
            &(1u8..=16u8).collect::<Vec<_>>()
        );

        let seg1 = index.render_segment_from_slice(1, &mp4).unwrap();
        let moof1 = parse_box(&seg1, 0, seg1.len()).unwrap();
        let mdat1 = parse_box(&seg1, moof1.end, seg1.len()).unwrap();
        assert_eq!(
            &seg1[mdat1.body..mdat1.end],
            &(17u8..=24u8).collect::<Vec<_>>()
        );
    }

    #[test]
    fn formats_hevc_codec_string_from_hvcc() {
        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1; // configurationVersion
        hvcc[1] = 0x01; // profile_space=0, tier=0 (L), profile_idc=1 (Main)
        hvcc[2..6].copy_from_slice(&0x6000_0000u32.to_be_bytes()); // compat bits 1,2 -> reversed 0x6
        hvcc[6] = 0xb0;
        hvcc[12] = 93; // level 3.1
        assert_eq!(parse_hvcc_codec("hvc1", &hvcc).unwrap(), "hvc1.1.6.L93.B0");
    }
}
