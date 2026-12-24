// SPDX-License-Identifier: GPL-2.0-or-later
//! `usb export`: request → analysis (parallel, cached) → rbl-export → verify.
//!
//! rbl-export takes every track's analysis bytes before it starts copying,
//! so analysis cannot overlap the copy: all analysis is prepared first, in
//! parallel, then one rbl-export run copies, writes both databases,
//! verifies the staged generation and publishes it atomically.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::Serialize;

use crate::analyze::{self, AnalysisMeta};
use crate::anlz::{self, AnalysisFile};
use crate::artwork::ArtworkStore;
use crate::cache::{self, Cache, SourceStamp};
use crate::device::{self, AnalysisIndex, IndexedAnalysis};
use crate::error::{CliError, CliResult};
use crate::output;
use crate::protocol::{ErrorCode, ProgressItem};
use crate::request::{AnalyzeMode, ExportRequest, OnDeviceChanges, RootPreference, TrackInput};

/// Command-line settings of one export.
#[derive(Debug, Clone)]
pub struct ExportArgs {
    pub input: String,
    pub to: Option<PathBuf>,
    pub dry_run: bool,
    pub cache: Cache,
    pub jobs: usize,
    pub stdin_control: bool,
    /// The end of stdin cancels (`--cancel-on-stdin-eof`).
    pub cancel_on_stdin_eof: bool,
}

/// How many tracks rbxport analyses at once by default (its queue's slots).
pub const DEFAULT_JOBS: usize = 3;

// ---------------------------------------------------------------- results

/// Where a track's analysis came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AnalysisSource {
    /// The analysis cache.
    Cache,
    /// Generated in this run (and cached).
    Generated,
    /// Taken from the device, left there by an earlier rbx-cli export.
    Device,
    /// The caller's `analysisPath`.
    Supplied,
    /// Exported without analysis (`analyze: never`, or nothing to use).
    None,
    /// Analysis failed; exported without it (see `error`).
    Failed,
    /// `--dry-run`: would be generated.
    Generate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TrackStatus {
    /// Written to (or kept on) the device.
    Exported,
    /// Left out: the source file is missing and the device holds no copy.
    Skipped,
    /// The device's copy was kept as it is because the source is
    /// unavailable (missing, unreadable) or updating from it failed; see
    /// the item's `warnings`. With `--dry-run`: would be kept.
    Kept,
    /// Left out of the export: its audio could not be read, converted or
    /// copied (see the item's `warnings`). The rest of the export carried on.
    Failed,
    /// `--dry-run`: would be exported.
    Planned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AudioPlan {
    /// The device copy is current and would be left alone (an estimate:
    /// rbl-export confirms by content when it runs).
    Reuse,
    Copy,
}

/// One requested track's outcome.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TrackResult {
    /// Index in the request's `tracks`.
    pub index: usize,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub title: String,
    pub status: TrackStatus,
    pub analysis: AnalysisSource,
    /// Milliseconds spent decoding and analysing (generated only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analysis_ms: Option<u64>,
    /// `--dry-run` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioPlan>,
    /// The caller's grid replaced the analysed one.
    pub grid_override: bool,
    /// The caller's cues were written (`cues` given).
    pub cues_override: bool,
    /// `onDeviceChanges: keepDevice`: the track's cues or grid had changed
    /// on the device since the last sync, so the device's cue lists and
    /// grid were kept and the request's `cues`/`beatGrid` ignored for it
    /// (with `--dry-run`: would be).
    pub device_changes_kept: bool,
    pub artwork: bool,
    /// The id players see (`export.pdb`/`exportLibrary.db`), stable across syncs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<u32>,
    /// The audio's path on the device, from its root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_path: Option<String>,
    /// The analysis directory on the device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analysis_dir: Option<String>,
    /// Problems that did not stop the export (analysis, artwork, grid).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TrackCounts {
    pub requested: usize,
    /// Tracks in the written databases (includes kept and device-only ones).
    pub exported: usize,
    pub copied: usize,
    pub reused: usize,
    pub skipped: usize,
    /// Tracks an earlier export wrote that this one removed.
    pub removed: usize,
    /// Tracks kept on the device although not requested (`prune: false`).
    pub kept: usize,
    /// Requested tracks whose device copy was kept because the source was
    /// unavailable or updating failed (`items[].status` is `kept`).
    pub kept_existing: usize,
    /// Requested tracks left out because their audio could not be read,
    /// converted or copied (`items[].status` is `failed`).
    pub failed: usize,
    /// Tracks whose device cues and grid were kept
    /// (`onDeviceChanges: keepDevice`; see `items[].deviceChangesKept`).
    pub device_changes_kept: usize,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistCounts {
    /// Playlists and folders in the written databases.
    pub written: usize,
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisCounts {
    pub generated: usize,
    pub cache_hits: usize,
    pub device_reuse: usize,
    pub supplied: usize,
    pub none: usize,
    pub failed: usize,
    /// Cache misses (generated + device reuse + failed).
    pub cache_misses: usize,
    pub grid_overrides: usize,
    pub cue_overrides: usize,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ByteCounts {
    pub copied: u64,
    pub reused: u64,
    /// Estimated audio bytes to copy (plan).
    pub to_copy: u64,
    /// Space available on the filesystem holding the destination (a volume
    /// root or any folder), when the OS reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Timings {
    pub plan_ms: u64,
    pub analyze_ms: u64,
    pub export_ms: u64,
    /// rbx-cli's own read-back of the published databases. 0 when
    /// rbl-export already read them back after publishing (inside
    /// `exportMs`); see docs/protocol.md.
    pub verify_ms: u64,
    pub total_ms: u64,
    /// Per-track work of the `analyze` phase, summed over the tracks (the
    /// tracks run in parallel, so the sums can exceed `analyzeMs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prepare: Option<PrepareTimings>,
    /// Building the track list handed to rbl-export (request tracks, and
    /// with `prune: false` the tracks kept from the device). Absent for
    /// `--dry-run`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_ms: Option<u64>,
    /// Within `exportMs`: from the start of the rbl-export call to its first
    /// progress stage (reading the device's databases and analysis,
    /// planning); all of `exportMs` when no stage was reported (a device
    /// already up to date). Absent for `--dry-run`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export_setup_ms: Option<u64>,
    /// Within `exportMs`: time spent in each rbl-export stage, by the
    /// stage's own name (`checking`, `planning`, `copying`, `converting`,
    /// `database`, `verifying`, `publishing`, `finalizing`, `recovering`).
    /// A stage lasts until the next one starts; `finalizing` is rbl-export's
    /// read-back of the published databases and its sync receipt. Absent
    /// for `--dry-run`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export_stages: Option<BTreeMap<String, u64>>,
}

/// Summed per-track times of the `analyze` phase, in milliseconds.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PrepareTimings {
    /// Reading tags from the source files.
    pub tags_ms: u64,
    /// Looking analysis up in (and storing it into) the analysis cache.
    pub cache_ms: u64,
    /// Reading analysis an earlier export left on the device (cache misses only).
    pub device_analysis_ms: u64,
    /// Decoding and analysing audio.
    pub generate_ms: u64,
    /// Preparing artwork.
    pub artwork_ms: u64,
}

/// rbl-export's I/O counters for the export call.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExportMetrics {
    pub audio_bytes_read: u64,
    pub analysis_bytes_read: u64,
    pub database_bytes_read: u64,
    pub metadata_lookups: u64,
    pub database_builds: u64,
    pub conversions: u64,
    pub probes: u64,
}

impl From<&rbl_export::incremental::Metrics> for ExportMetrics {
    fn from(m: &rbl_export::incremental::Metrics) -> Self {
        Self {
            audio_bytes_read: m.audio_bytes_read,
            analysis_bytes_read: m.analysis_bytes_read,
            database_bytes_read: m.database_bytes_read,
            metadata_lookups: m.metadata_lookups,
            database_builds: m.database_builds,
            conversions: m.conversions,
            probes: m.probes,
        }
    }
}

/// `usb export` result (`data` of the `result` line).
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub destination: String,
    /// `PIONEER` or `.PIONEER`.
    pub root: String,
    pub dry_run: bool,
    pub tracks: TrackCounts,
    pub playlists: PlaylistCounts,
    pub analysis: AnalysisCounts,
    pub bytes: ByteCounts,
    pub analysis_files: usize,
    pub artwork_files: usize,
    pub pdb_bytes: usize,
    /// Both databases read back and agreed (absent for `--dry-run`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<String>,
    pub jobs: usize,
    pub timings: Timings,
    /// rbl-export's I/O counters (absent for `--dry-run`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<ExportMetrics>,
    pub items: Vec<TrackResult>,
}

// ---------------------------------------------------------------- preparation

/// What the parallel stage works out for one track.
#[derive(Default)]
struct Prepared {
    source: PathBuf,
    stamp: Option<SourceStamp>,
    tags: Option<rbl_db::import::TrackTags>,
    analysis: Vec<AnalysisFile>,
    from: Option<AnalysisSource>,
    meta: Option<AnalysisMeta>,
    cache_key: Option<String>,
    analysis_ms: Option<u64>,
    artwork: Option<PathBuf>,
    warnings: Vec<String>,
    /// The device's analysis files for this track as `prepare` read them
    /// (cues included), so `build_tracks` need not read them again.
    device_files: Option<Vec<AnalysisFile>>,
    times: PrepareTimes,
}

/// Where one track's preparation spent its time.
#[derive(Default, Clone, Copy)]
struct PrepareTimes {
    tags: Duration,
    cache: Duration,
    device: Duration,
    generate: Duration,
    artwork: Duration,
}

impl PrepareTimes {
    fn add(&mut self, other: &Self) {
        self.tags += other.tags;
        self.cache += other.cache;
        self.device += other.device;
        self.generate += other.generate;
        self.artwork += other.artwork;
    }

    fn to_ms(self) -> PrepareTimings {
        PrepareTimings {
            tags_ms: duration_ms(self.tags),
            cache_ms: duration_ms(self.cache),
            device_analysis_ms: duration_ms(self.device),
            generate_ms: duration_ms(self.generate),
            artwork_ms: duration_ms(self.artwork),
        }
    }
}

/// Runs `f`, adding the time it took to `total`.
fn timed<T>(total: &mut Duration, f: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let value = f();
    *total += started.elapsed();
    value
}

/// Shared, read-only context of the parallel stage.
struct Context<'a> {
    request: &'a ExportRequest,
    destination: &'a Path,
    cache: &'a Cache,
    fingerprint: String,
    manifest: Option<&'a rbl_export::Manifest>,
    entries: &'a ManifestIndex<'a>,
    index: &'a AnalysisIndex,
    artwork: Option<&'a ArtworkStore>,
    dry_run: bool,
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}

fn track_key(track: &TrackInput, source: &Path) -> String {
    rbl_export::track_key(track.id.unwrap_or(0), &source.to_string_lossy())
}

/// A manifest's tracks by `track_key`, so finding each requested track does
/// not scan the whole list (and build every key again) per lookup.
struct ManifestIndex<'m>(HashMap<String, &'m rbl_export::ManifestTrack>);

impl<'m> ManifestIndex<'m> {
    fn new(manifest: Option<&'m rbl_export::Manifest>) -> Self {
        let tracks = manifest.map_or(&[][..], |m| &m.tracks);
        let mut by_key = HashMap::with_capacity(tracks.len());
        for track in tracks {
            // The first entry with a key wins, as in a scan from the start.
            by_key.entry(track.key()).or_insert(track);
        }
        Self(by_key)
    }

    fn get(&self, key: &str) -> Option<&'m rbl_export::ManifestTrack> {
        self.0.get(key).copied()
    }
}

fn elapsed_ms(since: Instant) -> u64 {
    duration_ms(since.elapsed())
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn prepare(ctx: &Context<'_>, index: usize) -> Prepared {
    let track = &ctx.request.tracks[index];
    let options = &ctx.request.options;
    let mut out = Prepared {
        source: absolute(&track.path),
        ..Prepared::default()
    };
    let stamp = match SourceStamp::read(&out.source) {
        Ok(stamp) => stamp,
        // A missing file is reported as skipped; anything else also says why.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            out.warnings.push(format!("source unreadable: {e}"));
            return out;
        }
    };
    let key = track_key(track, &out.source);
    if options.read_tags && !ctx.dry_run {
        let source = &out.source;
        out.tags = timed(&mut out.times.tags, || {
            rbl_db::import::read_tags(source)
                .map_err(|e| tracing::debug!(path = %source.display(), error = %e, "no tags read"))
                .ok()
        });
    }

    // Analysis, cheapest source first.
    let supplied = track
        .analysis_path
        .as_ref()
        .filter(|_| options.analyze != AnalyzeMode::Always);
    if let Some(dat) = supplied {
        if ctx.dry_run {
            out.from = Some(AnalysisSource::Supplied);
        } else {
            match analyze::read_supplied(dat) {
                Ok(files) => {
                    out.analysis = files;
                    out.from = Some(AnalysisSource::Supplied);
                }
                Err(e) => {
                    out.warnings.push(format!("analysisPath: {e}"));
                    out.from = Some(AnalysisSource::Failed);
                }
            }
        }
    } else if options.analyze == AnalyzeMode::Never {
        out.from = Some(AnalysisSource::None);
    } else {
        let cache_key = cache::key(&stamp, &ctx.fingerprint);
        out.cache_key = Some(cache_key.clone());
        let reuse_device = options.reuse_device_analysis && options.analyze == AnalyzeMode::Missing;
        // The device's analysis is read only on a cache miss: a cache hit
        // never uses it.
        let device = |times: &mut PrepareTimes| {
            if reuse_device {
                timed(&mut times.device, || {
                    device_analysis(ctx, track, &key, &stamp, &cache_key)
                })
            } else {
                None
            }
        };
        if ctx.dry_run {
            let cached = timed(&mut out.times.cache, || ctx.cache.contains(&cache_key));
            out.from = Some(if cached {
                AnalysisSource::Cache
            } else if device(&mut out.times).is_some() {
                AnalysisSource::Device
            } else {
                AnalysisSource::Generate
            });
        } else if let Some(hit) = timed(&mut out.times.cache, || ctx.cache.get(&cache_key)) {
            out.analysis = hit.files;
            out.meta = Some(hit.meta);
            out.from = Some(AnalysisSource::Cache);
        } else if let Some((entry, mut files)) = device(&mut out.times) {
            // Kept for `build_tracks` only where it reads the device's files
            // for this track: no `cues` (carry the device's cue lists) or
            // `keepDevice` (the device's cues and grid may be kept).
            if track.cues.is_none() || options.on_device_changes == OnDeviceChanges::KeepDevice {
                out.device_files = Some(files.clone());
            }
            match anlz::strip_cues(&mut files) {
                Ok(()) => {
                    if !entry.grid_override {
                        let generated = analyze::Generated {
                            files: files.clone(),
                            meta: entry.meta.clone(),
                        };
                        if let Err(e) = timed(&mut out.times.cache, || {
                            ctx.cache.put(&cache_key, &generated)
                        }) {
                            tracing::warn!(error = %e, "could not store analysis in the cache");
                        }
                    }
                    out.analysis = files;
                    out.meta = Some(entry.meta);
                    out.from = Some(AnalysisSource::Device);
                }
                Err(e) => out.warnings.push(format!("device analysis unusable: {e}")),
            }
        }
        if out.from.is_none() {
            let started = Instant::now();
            let generated = analyze::generate(&out.source, &options.analysis);
            out.times.generate += started.elapsed();
            match generated {
                Ok(generated) => {
                    out.analysis_ms = Some(elapsed_ms(started));
                    if let Err(e) = timed(&mut out.times.cache, || {
                        ctx.cache.put(&cache_key, &generated)
                    }) {
                        tracing::warn!(error = %e, "could not store analysis in the cache");
                    }
                    out.analysis = generated.files;
                    out.meta = Some(generated.meta);
                    out.from = Some(AnalysisSource::Generated);
                }
                Err(e) => {
                    out.warnings.push(format!("analysis failed: {e}"));
                    out.from = Some(AnalysisSource::Failed);
                }
            }
        }
    }

    if let Some(store) = ctx.artwork {
        let source = &out.source;
        let artwork = timed(&mut out.times.artwork, || match &track.artwork {
            Some(image) => store.for_file(image).map(Some),
            None if options.embedded_artwork => store.embedded(source, Some(&stamp)),
            None => Ok(None),
        });
        match artwork {
            Ok(path) => out.artwork = path,
            Err(e) => out.warnings.push(format!("artwork: {e}")),
        }
    }
    out.stamp = Some(stamp);
    out
}

/// Analysis an earlier rbx-cli export left on the device for this exact
/// source content and settings.
fn device_analysis(
    ctx: &Context<'_>,
    track: &TrackInput,
    key: &str,
    stamp: &SourceStamp,
    cache_key: &str,
) -> Option<(IndexedAnalysis, Vec<AnalysisFile>)> {
    let entry = ctx.entries.get(key)?;
    let indexed = ctx.index.tracks.get(key)?;
    // The files on the device are what rbl-export rendered from the
    // analysis (cue lists, waveform fields, seek index); another transform
    // version renders differently, so they are not this analysis any more.
    let same_transform = ctx
        .manifest
        .and_then(|m| m.generation.as_ref())
        .is_some_and(|g| g.transform_version == rbl_export::incremental::TRANSFORM_VERSION);
    let usable = same_transform
        && indexed.cache_key == cache_key
        && entry.size == stamp.size
        && entry.modified == stamp.modified_ns
        && !entry.anlz_dir.is_empty()
        // A caller grid on the device hides the analysed one; usable only
        // when this request brings its own grid again.
        && (!indexed.grid_override || track.beat_grid.is_some());
    if !usable {
        return None;
    }
    let files = device::read_analysis(ctx.destination, &entry.anlz_dir);
    files
        .iter()
        .any(|(e, _)| e == "DAT")
        .then(|| (indexed.clone(), files))
}

/// Runs `prepare` over every track on `jobs` threads, reporting progress
/// from this thread as tracks finish.
fn prepare_all(ctx: &Context<'_>, jobs: usize) -> CliResult<Vec<Prepared>> {
    let total = ctx.request.tracks.len();
    let next = AtomicUsize::new(0);
    let mut prepared: Vec<Option<Prepared>> = (0..total).map(|_| None).collect();
    let (send, receive) = std::sync::mpsc::channel::<(usize, Prepared)>();
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(total).max(1) {
            let send = send.clone();
            let next = &next;
            scope.spawn(move || loop {
                if crate::cancel::requested() {
                    break;
                }
                let index = next.fetch_add(1, Ordering::SeqCst);
                if index >= total {
                    break;
                }
                if send.send((index, prepare(ctx, index))).is_err() {
                    break;
                }
            });
        }
        drop(send);
        let mut done = 0_u64;
        for (index, item) in receive {
            done += 1;
            let track = &ctx.request.tracks[index];
            output::progress(
                "analyze",
                done,
                total as u64,
                Some(progress_item(index, track, &item.source)),
            );
            prepared[index] = Some(item);
        }
    });
    if crate::cancel::requested() {
        return Err(CliError::cancelled());
    }
    prepared
        .into_iter()
        .map(|p| p.ok_or_else(|| CliError::internal("a track was not prepared")))
        .collect()
}

fn progress_item(index: usize, track: &TrackInput, source: &Path) -> ProgressItem {
    ProgressItem {
        index: Some(index),
        reference: track.reference.clone(),
        title: track.title.clone().unwrap_or_else(|| file_stem(source)),
    }
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- source tracks

fn non_empty(value: Option<&String>, fallback: Option<&str>) -> String {
    value
        .filter(|v| !v.is_empty())
        .cloned()
        .or_else(|| fallback.filter(|v| !v.is_empty()).map(str::to_owned))
        .unwrap_or_default()
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "validated 0..=999 BPM"
)]
fn bpm_x100(bpm: f64) -> u32 {
    (bpm * 100.0).round().clamp(0.0, 99_900.0) as u32
}

/// The key as rekordbox spells it when recognised (`F#m`, `Eb`; Camelot
/// codes are converted), otherwise as given.
fn normalize_key(key: &str) -> String {
    rbl_core::musickey::parse(key)
        .map_or_else(|| key.trim().to_owned(), rbl_core::musickey::Key::name)
}

struct Built {
    tracks: Vec<rbl_export::SourceTrack>,
    grid_override: Vec<bool>,
    /// The device's cues and grid were kept (`onDeviceChanges: keepDevice`).
    device_kept: Vec<bool>,
    warnings: Vec<Vec<String>>,
}

#[allow(clippy::too_many_lines, reason = "one field mapping per request field")]
fn build_tracks(
    request: &ExportRequest,
    prepared: &mut [Prepared],
    destination: &Path,
    entries: &ManifestIndex<'_>,
    previous_dates: &BTreeMap<u32, String>,
) -> CliResult<Built> {
    let options = &request.options;
    let today = rbl_core::time::local_date();
    let mut built = Built {
        tracks: Vec::new(),
        grid_override: Vec::new(),
        device_kept: Vec::new(),
        warnings: Vec::new(),
    };
    for (index, (track, prep)) in request.tracks.iter().zip(prepared.iter_mut()).enumerate() {
        let mut warnings = std::mem::take(&mut prep.warnings);
        let tags = prep.tags.clone().unwrap_or_default();
        let meta = prep.meta.clone();
        let key = track_key(track, &prep.source);
        let previous = entries.get(&key);
        let keep_device = keeps_device_changes(options.on_device_changes, destination, previous);

        let mut analysis = std::mem::take(&mut prep.analysis);
        let duration_ms = track
            .duration_sec
            .map(|s| u64::from(s) * 1000)
            .or_else(|| {
                meta.as_ref()
                    .filter(|m| m.full_length)
                    .map(|m| m.duration_ms)
            })
            .or_else(|| (tags.duration_sec > 0).then(|| u64::from(tags.duration_sec) * 1000));

        // The caller's grid replaces the analysed one; waveforms stay.
        let mut grid_override = false;
        let mut grid_bpm = None;
        if track.beat_grid.is_some() && keep_device {
            warnings.push(KEPT_GRID.into());
        } else if let Some(grid) = &track.beat_grid {
            if analysis.iter().any(|(e, _)| e == "DAT") {
                match crate::grid::expand(grid, duration_ms) {
                    Ok(beats) if !beats.is_empty() => {
                        anlz::replace_grid(&mut analysis, &beats)
                            .map_err(|e| CliError::internal(format!("tracks[{index}]: {e}")))?;
                        grid_bpm = beats.first().map(|b| f64::from(b.tempo_x100) / 100.0);
                        grid_override = true;
                    }
                    Ok(_) => warnings.push("beatGrid: no beats fall inside the track".into()),
                    Err(e) => {
                        return Err(CliError::invalid(format!("tracks[{index}].beatGrid: {e}")))
                    }
                }
            } else {
                warnings.push("beatGrid ignored: the track has no analysis to put it in".into());
            }
        }

        // Cues: given → rbl-export writes them; absent → keep what the
        // device holds for this track, in the analysis files as in
        // exportLibrary.db (which rbl-export preserves on its own).
        let cues = match &track.cues {
            _ if keep_device => {
                // The device's cue lists and grid, into the new files.
                let anlz_dir = previous.map(|p| p.anlz_dir.as_str()).unwrap_or_default();
                let on_device = prep
                    .device_files
                    .take()
                    .unwrap_or_else(|| device::read_analysis(destination, anlz_dir));
                if analysis.is_empty() {
                    analysis = on_device;
                } else {
                    anlz::carry_device_edits(&mut analysis, &on_device)
                        .map_err(|e| CliError::internal(format!("tracks[{index}]: {e}")))?;
                }
                if track.cues.is_some() {
                    warnings.push(KEPT_CUES.into());
                }
                None
            }
            Some(cues) => Some(
                anlz::export_cues(cues)
                    .map_err(|e| CliError::invalid(format!("tracks[{index}].cues: {e}")))?,
            ),
            None => {
                if let Some(previous) = previous {
                    // Read in `prepare` when the analysis came from the
                    // device (same manifest entry, same directory).
                    let on_device = prep
                        .device_files
                        .take()
                        .unwrap_or_else(|| device::read_analysis(destination, &previous.anlz_dir));
                    if !on_device.is_empty() {
                        anlz::carry_cues(&mut analysis, &on_device)
                            .map_err(|e| CliError::internal(format!("tracks[{index}]: {e}")))?;
                    }
                }
                None
            }
        };

        let title = non_empty(track.title.as_ref(), Some(&tags.title));
        let title = if title.is_empty() {
            file_stem(&prep.source)
        } else {
            title
        };
        let bpm = track
            .bpm
            .or(grid_bpm)
            .or_else(|| meta.as_ref().map(|m| m.bpm))
            .unwrap_or(0.0);
        let key_name = match &track.key {
            Some(k) if !k.trim().is_empty() => normalize_key(k),
            _ if options.analysis.detect_key => meta
                .as_ref()
                .and_then(|m| m.key.clone())
                .unwrap_or_default(),
            _ => String::new(),
        };
        let date_added = track
            .date_added
            .clone()
            .or_else(|| previous.and_then(|p| previous_dates.get(&p.export_id).cloned()))
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| today.clone());
        let duration_sec = track
            .duration_sec
            .or_else(|| (tags.duration_sec > 0).then_some(tags.duration_sec))
            .or_else(|| {
                meta.as_ref()
                    .filter(|m| m.full_length)
                    .and_then(|m| u32::try_from(m.duration_ms.div_ceil(1000)).ok())
            })
            .unwrap_or(0);
        let has_analysis = !analysis.is_empty();
        built.tracks.push(rbl_export::SourceTrack {
            metadata: rbl_core::ExportMetadata {
                track_number: track.track_number.unwrap_or(u32::from(tags.track_no)),
                disc_number: track.disc_number.unwrap_or(0),
                bit_depth: track.bit_depth.unwrap_or(u16::from(tags.bit_depth)),
                play_count: track.play_count.unwrap_or(0),
                analysed: if has_analysis {
                    u32::try_from(rbl_db::write::ANALYSED_FULL).unwrap_or(105)
                } else {
                    0
                },
                hot_cue_auto_load: track.hot_cue_auto_load.unwrap_or(false),
                date_created: track.date_created.clone().unwrap_or_default(),
                isrc: track.isrc.clone().unwrap_or_default(),
                // Requests carry no library ContentLink: 0 is "unknown".
                content_link: 0,
                // Not known from the request: rbxport derives the code from
                // the output extension and probes `.m4a` sources itself, so
                // ALAC in M4A is written as type 6 (and `.aac` as type 2).
                audio_file_type: None,
            },
            cues,
            device: None,
            id: track.id.unwrap_or(0),
            source_path: prep.source.clone(),
            title,
            artist: non_empty(track.artist.as_ref(), Some(&tags.artist)),
            album: non_empty(track.album.as_ref(), Some(&tags.album)),
            genre: non_empty(track.genre.as_ref(), Some(&tags.genre)),
            label: non_empty(track.label.as_ref(), Some(&tags.label)),
            key: key_name,
            comment: non_empty(track.comment.as_ref(), Some(&tags.comment)),
            date_added,
            release_date: track.release_date.clone().unwrap_or_default(),
            bpm_x100: bpm_x100(bpm),
            duration_sec: u16::try_from(duration_sec).unwrap_or(u16::MAX),
            rating: track.rating.unwrap_or(0),
            color_id: track.color.unwrap_or(0),
            year: track.year.unwrap_or(tags.year),
            bitrate: track.bitrate.unwrap_or(tags.bitrate),
            sample_rate: track.sample_rate.unwrap_or(tags.sample_rate),
            file_size: track.file_size.unwrap_or(0),
            analysis,
            artwork: prep.artwork.clone(),
            my_tags: Vec::new(),
            ..Default::default()
        });
        built.grid_override.push(grid_override);
        built.device_kept.push(keep_device);
        built.warnings.push(warnings);
    }
    Ok(built)
}

const KEPT_CUES: &str =
    "cues ignored: the device's cues or grid changed since the last sync and were kept (onDeviceChanges: keepDevice)";
const KEPT_GRID: &str =
    "beatGrid ignored: the device's cues or grid changed since the last sync and were kept (onDeviceChanges: keepDevice)";

/// Whether this track keeps the device's cues and grid: `keepDevice`, and
/// its analysis files on the device changed since the last sync.
fn keeps_device_changes(
    mode: OnDeviceChanges,
    destination: &Path,
    previous: Option<&rbl_export::ManifestTrack>,
) -> bool {
    mode == OnDeviceChanges::KeepDevice
        && previous.is_some_and(|p| analysis_changed_on_device(destination, p))
}

/// `prune: false`: the tracks an earlier export wrote that this request
/// does not list, rebuilt from the device so they stay, outside playlists.
fn kept_tracks(
    destination: &Path,
    manifest: &rbl_export::Manifest,
    requested: &BTreeSet<String>,
    previous_dates: &BTreeMap<u32, String>,
    store: Option<&ArtworkStore>,
) -> CliResult<Vec<rbl_export::SourceTrack>> {
    let snapshot = rbl_export::snapshot::Snapshot::read(destination).map_err(CliError::from)?;
    let library = snapshot.merged_library().unwrap_or_default();
    let rows = device::pdb_tracks(destination);
    let mut out = Vec::new();
    for entry in manifest
        .tracks
        .iter()
        .filter(|t| !requested.contains(&t.key()))
    {
        let Some(device) = library.tracks.iter().find(|t| t.id == entry.export_id) else {
            continue;
        };
        let row = rows.get(&entry.export_id);
        let source = PathBuf::from(&entry.source);
        let analysis = device::read_analysis(destination, &entry.anlz_dir);
        // A source on the device itself is an earlier kept copy.
        let on_device = source.starts_with(destination);
        let (source_path, preserve) =
            if source.is_file() && entry.conversion.is_empty() && !on_device {
                (source, None)
            } else {
                // The source is gone (or was converted): keep the device copy as it is.
                let analysis_dir = Path::new(&device.analysis)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (
                    destination.join(device.path.trim_start_matches('/')),
                    Some(rbl_export::DeviceTrack {
                        id: entry.export_id,
                        master_db_id: manifest.db_id,
                        master_content_id: entry.library_id,
                        audio: device.path.clone(),
                        analysis_dir,
                        preserve: true,
                        exported: false,
                    }),
                )
            };
        let artwork = match (store, entry.artwork.is_empty()) {
            (Some(store), false) => {
                let small = destination.join(entry.artwork.trim_start_matches('/'));
                let medium = small.with_file_name(format!(
                    "{}_m.jpg",
                    small
                        .file_stem()
                        .map(|s| s.to_string_lossy())
                        .unwrap_or_default()
                ));
                store.for_device(&small, &medium).ok()
            }
            _ => None,
        };
        out.push(rbl_export::SourceTrack {
            metadata: rbl_core::ExportMetadata {
                track_number: row.map_or(0, |r| r.track_number),
                disc_number: row.map_or(0, |r| r.disc_number),
                bit_depth: row.map_or(0, |r| r.sample_depth),
                play_count: row.map_or(0, |r| u32::from(r.play_count)),
                analysed: if analysis.is_empty() {
                    0
                } else {
                    u32::try_from(rbl_db::write::ANALYSED_FULL).unwrap_or(105)
                },
                hot_cue_auto_load: row.is_some_and(|r| r.hot_cue_auto_load),
                // The stick's own value, as a track read back from it keeps it.
                content_link: row.map_or(0, |r| r.content_link),
                ..rbl_core::ExportMetadata::default()
            },
            cues: None,
            device: preserve,
            id: entry.library_id,
            source_path,
            title: device.title.clone(),
            artist: device.artist.clone(),
            album: device.album.clone(),
            genre: device.genre.clone(),
            label: device.label.clone(),
            key: device.key.clone(),
            comment: device.comment.clone(),
            date_added: previous_dates
                .get(&entry.export_id)
                .cloned()
                .unwrap_or_default(),
            release_date: row.map(|r| r.release_date.clone()).unwrap_or_default(),
            bpm_x100: device.bpm,
            duration_sec: row.map_or(0, |r| r.duration_sec),
            rating: u8::try_from(device.rating).unwrap_or(0),
            color_id: u8::try_from(device.color).unwrap_or(0),
            year: row.map_or(0, |r| r.year),
            bitrate: row.map_or(0, |r| r.bitrate),
            sample_rate: row.map_or(0, |r| r.sample_rate),
            file_size: 0,
            analysis,
            artwork,
            my_tags: Vec::new(),
            ..Default::default()
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------- the command

fn stage_phase(stage: &str) -> &'static str {
    match stage {
        "checking" => "check",
        // The `copy` phase copies or converts a track's audio.
        "copying" | "converting" => "copy",
        "database" => "database",
        "verifying" => "verify",
        // `finalizing` (rbxport 1.13): the read-back of the published
        // databases and the sync receipt, part of publishing before.
        "publishing" | "finalizing" => "publish",
        _ => "export",
    }
}

/// Where an rbl-export progress report puts the export: the phase, the
/// track it concerns (its position in rbl-export's list), and the
/// `current`/`total` of the progress line.
fn progress_position(p: &rbl_export::ExportProgress) -> (&'static str, usize, usize, usize) {
    // A per-file report (bytes, milliseconds) carries the track's position
    // in `tracks_done`/`tracks_total`; `done`/`total` then count that
    // file's bytes or milliseconds (or are 0).
    let (track, total) = if p.tracks_total > 0 {
        (p.tracks_done, p.tracks_total)
    } else {
        (p.done, p.total)
    };
    // Per-track stages count tracks; whole-export ones report their total.
    let current = if matches!(p.stage, "checking" | "planning" | "copying" | "converting") {
        track
    } else {
        total
    };
    (stage_phase(p.stage), track, current, total)
}

#[allow(
    clippy::too_many_lines,
    reason = "the export's steps in the order they run"
)]
pub fn run(args: &ExportArgs) -> CliResult<ExportResult> {
    let started = Instant::now();
    let (request, rest) = crate::request::read(&args.input)?;
    if let Some(rest) = rest {
        crate::cancel::watch_stdin(rest, args.cancel_on_stdin_eof);
    } else if args.stdin_control {
        crate::cancel::watch_stdin(
            std::io::BufReader::new(std::io::stdin()),
            args.cancel_on_stdin_eof,
        );
    }
    let playlists_flat = request.validate()?;
    let destination = args
        .to
        .clone()
        .or_else(|| request.destination.clone())
        .ok_or_else(|| {
            CliError::new(
                ErrorCode::Usage,
                "no destination: give --to <usb-root> or `destination` in the request",
            )
        })?;
    if !destination.is_dir() {
        return Err(CliError::not_found(format!(
            "the destination is not a directory: {}",
            destination.display()
        )));
    }
    let destination = absolute(&destination);
    let options = &request.options;
    if !args.dry_run && !options.allow_rekordbox_running && rbl_db::is_rekordbox_running() {
        return Err(CliError::new(
            ErrorCode::RekordboxRunning,
            "rekordbox is running. Quit it so only one application writes the device's libraries (or set options.allowRekordboxRunning).",
        ));
    }
    output::progress("plan", 0, request.tracks.len() as u64, None);
    if !args.dry_run {
        // Finish an interrupted publication before reading the device.
        rbl_export::recover(&destination)
            .map_err(|e| CliError::io("could not recover the device", &e))?;
    }
    let preferred_root = match options.root {
        RootPreference::Standard => Some(rbl_export::ExportRoot::Standard),
        RootPreference::Hidden => Some(rbl_export::ExportRoot::Hidden),
        RootPreference::Auto => device::file_system_at(&destination)
            .and_then(|fs| rbl_export::ExportRoot::for_file_system(&fs)),
    };
    let root_name =
        rbl_export::export_root_name_with(&destination, preferred_root).map_err(CliError::from)?;
    let manifest = rbl_export::Manifest::load(&destination);
    let entries = ManifestIndex::new(manifest.as_ref());
    let index = AnalysisIndex::load(&destination, root_name);
    let previous_dates: BTreeMap<u32, String> = device::pdb_tracks(&destination)
        .into_iter()
        .map(|(id, row)| (id, row.date_added))
        .collect();
    let store = if args.dry_run {
        None
    } else {
        Some(
            ArtworkStore::new(args.cache.artwork_dir())
                .map_err(|e| CliError::io("could not prepare artwork", &e))?,
        )
    };
    let plan_ms = elapsed_ms(started);

    // Analysis, artwork and tags, in parallel.
    let analyze_started = Instant::now();
    let ctx = Context {
        request: &request,
        destination: &destination,
        cache: &args.cache,
        fingerprint: analyze::fingerprint(&options.analysis),
        manifest: manifest.as_ref(),
        entries: &entries,
        index: &index,
        artwork: store.as_ref(),
        dry_run: args.dry_run,
    };
    let mut prepared = prepare_all(&ctx, args.jobs)?;
    let analyze_ms = elapsed_ms(analyze_started);
    let mut prepare_times = PrepareTimes::default();
    for prep in &prepared {
        prepare_times.add(&prep.times);
    }

    // What the plan says about the audio, and the free-space check.
    let mut to_copy = 0_u64;
    let mut audio_plan = Vec::with_capacity(prepared.len());
    for (track, prep) in request.tracks.iter().zip(&prepared) {
        let plan = prep.stamp.as_ref().map(|stamp| {
            let key = track_key(track, &prep.source);
            let reusable = entries.get(&key).is_some_and(|entry| {
                entry.size == stamp.size
                    && entry.modified == stamp.modified_ns
                    && (options.convert.is_none() == entry.conversion.is_empty())
                    && destination
                        .join(entry.audio.trim_start_matches('/'))
                        .is_file()
            });
            if !reusable {
                to_copy += stamp.size;
            }
            if reusable {
                AudioPlan::Reuse
            } else {
                AudioPlan::Copy
            }
        });
        audio_plan.push(plan);
    }
    let free = device::free_bytes(&destination);
    if let Some(free) = free {
        if !args.dry_run && options.convert.is_none() && to_copy > free {
            return Err(CliError::new(
                ErrorCode::InsufficientSpace,
                format!("the device has {free} bytes free; this export copies about {to_copy}"),
            )
            .with_details(serde_json::json!({ "freeBytes": free, "bytesToCopy": to_copy })));
        }
    }

    let mut result = ExportResult {
        destination: destination.to_string_lossy().into_owned(),
        root: root_name.to_owned(),
        dry_run: args.dry_run,
        tracks: TrackCounts {
            requested: request.tracks.len(),
            ..TrackCounts::default()
        },
        playlists: PlaylistCounts::default(),
        analysis: AnalysisCounts::default(),
        bytes: ByteCounts {
            to_copy,
            free,
            ..ByteCounts::default()
        },
        analysis_files: 0,
        artwork_files: 0,
        pdb_bytes: 0,
        verified: None,
        cache_dir: args.cache.dir().map(|d| d.to_string_lossy().into_owned()),
        jobs: args.jobs,
        timings: Timings {
            plan_ms,
            analyze_ms,
            prepare: Some(prepare_times.to_ms()),
            ..Timings::default()
        },
        metrics: None,
        items: Vec::with_capacity(request.tracks.len()),
    };

    for (index, (track, prep)) in request.tracks.iter().zip(&prepared).enumerate() {
        let missing = prep.stamp.is_none();
        let held = entries.get(&track_key(track, &prep.source)).is_some();
        if missing && held {
            output::event(
                "track.warning",
                serde_json::json!({ "index": index, "ref": track.reference, "message": KEPT_MISSING }),
                &format!(
                    "warning: tracks[{index}]: {KEPT_MISSING}: {}",
                    prep.source.display()
                ),
            );
        } else if missing {
            output::event(
                "track.skipped",
                serde_json::json!({ "index": index, "ref": track.reference, "path": prep.source, "reason": "missing" }),
                &format!("skipped (missing): {}", prep.source.display()),
            );
        }
        for warning in &prep.warnings {
            output::event(
                "track.warning",
                serde_json::json!({ "index": index, "ref": track.reference, "message": warning }),
                &format!("warning: tracks[{index}]: {warning}"),
            );
        }
    }

    if args.dry_run {
        for (index, (track, prep)) in request.tracks.iter().zip(&prepared).enumerate() {
            let from = prep.from.unwrap_or(AnalysisSource::None);
            let kept = prep.stamp.is_some()
                && keeps_device_changes(
                    options.on_device_changes,
                    &destination,
                    entries.get(&track_key(track, &prep.source)),
                );
            result.tracks.device_changes_kept += usize::from(kept);
            count_analysis(&mut result.analysis, from);
            let held = entries.get(&track_key(track, &prep.source)).is_some();
            let keeps_copy = prep.stamp.is_none() && held;
            result.tracks.kept_existing += usize::from(keeps_copy);
            result.tracks.skipped += usize::from(prep.stamp.is_none() && !held);
            let mut warnings = prep.warnings.clone();
            if keeps_copy {
                warnings.push(KEPT_MISSING.into());
            }
            result.items.push(TrackResult {
                index,
                reference: track.reference.clone(),
                title: track
                    .title
                    .clone()
                    .unwrap_or_else(|| file_stem(&prep.source)),
                status: if prep.stamp.is_some() {
                    TrackStatus::Planned
                } else if held {
                    TrackStatus::Kept
                } else {
                    TrackStatus::Skipped
                },
                analysis: from,
                analysis_ms: None,
                audio: audio_plan[index],
                grid_override: track.beat_grid.is_some() && !kept,
                cues_override: track.cues.is_some() && !kept,
                device_changes_kept: kept,
                artwork: track.artwork.is_some(),
                device_id: None,
                device_path: None,
                analysis_dir: None,
                warnings,
            });
        }
        result.tracks.copied = audio_plan
            .iter()
            .filter(|p| **p == Some(AudioPlan::Copy))
            .count();
        result.tracks.reused = audio_plan
            .iter()
            .filter(|p| **p == Some(AudioPlan::Reuse))
            .count();
        result.playlists.written = playlists_flat.len();
        result.timings.total_ms = elapsed_ms(started);
        log_timings(&result);
        return Ok(result);
    }

    // The export itself.
    let build_started = Instant::now();
    let built = build_tracks(
        &request,
        &mut prepared,
        &destination,
        &entries,
        &previous_dates,
    )?;
    let mut tracks = built.tracks;
    let requested_keys: BTreeSet<String> = request
        .tracks
        .iter()
        .zip(&prepared)
        .map(|(t, p)| track_key(t, &p.source))
        .collect();
    if !options.prune {
        if let Some(manifest) = &manifest {
            let kept = kept_tracks(
                &destination,
                manifest,
                &requested_keys,
                &previous_dates,
                store.as_ref(),
            )?;
            result.tracks.kept = kept.len();
            tracks.extend(kept);
        }
    }
    result.timings.build_ms = Some(elapsed_ms(build_started));
    let playlists: Vec<rbl_export::SourcePlaylist> = playlists_flat
        .iter()
        .map(|p| rbl_export::SourcePlaylist {
            device_id: 0,
            device_only: false,
            id: p.id,
            // Requests carry playlists, not History sessions.
            history_id: 0,
            name: p.name.clone(),
            parent_id: p.parent_id,
            folder: p.folder,
            track_indices: p.track_indices.clone(),
            entries_changed_ms: None,
        })
        .collect();
    let defaults =
        options
            .device_name
            .as_ref()
            .map(|name| rbl_onelibrary::settings::StickSettings {
                device_name: name.clone(),
                ..rbl_onelibrary::settings::StickSettings::default()
            });
    let export_started = Instant::now();
    let mut clock = StageClock::new(export_started);
    let requested = request.tracks.len();
    let report = rbl_export::export_cancellable(
        &destination,
        &tracks,
        &playlists,
        &[],
        &rbl_export::ExportOptions {
            defaults: defaults.as_ref(),
            sync: None,
            compatibility: options.convert.map(|c| match c {
                crate::request::ConvertFormat::Wav => rbl_export::CompatibilityFormat::Wav,
                crate::request::ConvertFormat::Aiff => rbl_export::CompatibilityFormat::Aiff,
                crate::request::ConvertFormat::Mp3 => rbl_export::CompatibilityFormat::Mp3,
            }),
            root: preferred_root,
            ..Default::default()
        },
        &mut |p| {
            clock.observe(p.stage);
            let (phase, track, current, total) = progress_position(p);
            let item = (track < requested && !p.title.is_empty()).then(|| ProgressItem {
                index: Some(track),
                reference: request.tracks[track].reference.clone(),
                title: p.title.clone(),
            });
            output::progress(phase, current as u64, total as u64, item);
        },
        &crate::cancel::requested,
    )
    .map_err(|e| {
        conflict_error(
            e,
            &ConflictContext {
                request: &request,
                prepared: &prepared,
                titles: &tracks,
                entries: &entries,
                staged: clock.reached(STAGED_STAGES),
            },
        )
    })?;
    result.timings.export_ms = elapsed_ms(export_started);
    let (setup_ms, stages) = clock.finish();
    result.timings.export_setup_ms = Some(setup_ms);
    result.timings.export_stages = Some(stages);
    result.metrics = Some(ExportMetrics::from(&report.metrics));

    // The device name, on a device that already had a library.
    let mut settings_written = false;
    if let Some(name) = &options.device_name {
        let current = rbl_devices::settings::read(&destination);
        if let Some(library) = current.library.as_ref().filter(|l| l.device_name != *name) {
            let mut next = current.clone();
            next.library = Some(rbl_onelibrary::settings::StickSettings {
                device_name: name.clone(),
                ..library.clone()
            });
            rbl_devices::settings::write_changes(&destination, &current, &next).map_err(|e| {
                CliError::new(ErrorCode::Io, format!("could not set the device name: {e}"))
            })?;
            settings_written = true;
        }
    }

    // Both databases read back and agree. rbl-export does this itself after
    // publishing a new generation (and fails the export otherwise), so they
    // are read again here only where it did not: a device it found already
    // up to date (nothing published), or a library rewritten since by the
    // device-name change above.
    output::progress("verify", 0, 1, None);
    let verified = if report.up_to_date || settings_written {
        let verify_started = Instant::now();
        let check = rbl_export::verify_databases(&destination).map_err(CliError::from)?;
        result.timings.verify_ms = elapsed_ms(verify_started);
        let verified = check.is_ok() && check.tracks == report.tracks;
        output::progress("verify", 1, 1, None);
        if !verified {
            return Err(CliError::new(
                ErrorCode::VerificationFailed,
                format!(
                    "the written export did not read back: {} of {} tracks; missing audio {:?}; {}",
                    check.tracks,
                    report.tracks,
                    check.missing_audio,
                    check.errors.join("; ")
                ),
            )
            .with_details(crate::usb::verify_details(&check)));
        }
        verified
    } else {
        if !report.verified {
            return Err(CliError::new(
                ErrorCode::VerificationFailed,
                "rbl-export did not report the published export as verified",
            ));
        }
        output::progress("verify", 1, 1, None);
        true
    };

    // Record where each track's analysis came from, for the next export.
    let after = rbl_export::Manifest::load(&destination);
    let after_entries = ManifestIndex::new(after.as_ref());
    let mut next_index = AnalysisIndex::default();
    for ((track, prep), (grid, kept)) in request
        .tracks
        .iter()
        .zip(&prepared)
        .zip(built.grid_override.iter().zip(&built.device_kept))
    {
        let (Some(cache_key), Some(meta)) = (&prep.cache_key, &prep.meta) else {
            continue;
        };
        if matches!(
            prep.from,
            Some(AnalysisSource::Cache | AnalysisSource::Generated | AnalysisSource::Device)
        ) {
            next_index.tracks.insert(
                track_key(track, &prep.source),
                IndexedAnalysis {
                    cache_key: cache_key.clone(),
                    // A grid kept from the device is not the analysed one either.
                    grid_override: *grid || *kept,
                    meta: meta.clone(),
                },
            );
        }
    }
    if let Err(e) = next_index.save(&destination, root_name) {
        tracing::warn!(error = %e, "could not record analysis provenance on the device");
    }

    let (mut kept_items, mut failed_items) = (0_usize, 0_usize);
    let reported = Reported::new(&request, &tracks, &report);
    for (index, (track, prep)) in request.tracks.iter().zip(&prepared).enumerate() {
        let key = track_key(track, &prep.source);
        // A track whose device copy was kept is recorded under the device's
        // own path rather than the request's source, so it is found again by
        // the id and audio path the previous sync gave it.
        let earlier = entries.get(&key);
        let written = after_entries.get(&key).or_else(|| {
            let (after, earlier) = (after.as_ref()?, earlier?);
            after
                .tracks
                .iter()
                .find(|t| t.export_id == earlier.export_id && t.audio == earlier.audio)
        });
        let from = if prep.stamp.is_none() {
            AnalysisSource::None
        } else {
            prep.from.unwrap_or(AnalysisSource::None)
        };
        if prep.stamp.is_some() {
            count_analysis(&mut result.analysis, from);
        }
        let (status, mut warnings) =
            reported.outcome(index, prep.stamp.is_none(), written.is_some());
        let mut item_warnings = built.warnings[index].clone();
        item_warnings.append(&mut warnings);
        let item = TrackResult {
            index,
            reference: track.reference.clone(),
            title: tracks[index].title.clone(),
            status,
            analysis: from,
            analysis_ms: prep.analysis_ms,
            audio: None,
            grid_override: built.grid_override[index],
            cues_override: track.cues.is_some() && !built.device_kept[index],
            device_changes_kept: built.device_kept[index],
            artwork: tracks[index].artwork.is_some(),
            device_id: written.map(|w| w.export_id),
            device_path: written.map(|w| w.audio.clone()),
            analysis_dir: written
                .map(|w| w.anlz_dir.clone())
                .filter(|d| !d.is_empty()),
            warnings: item_warnings,
        };
        result.analysis.grid_overrides += usize::from(item.grid_override);
        result.analysis.cue_overrides +=
            usize::from(item.cues_override && item.status == TrackStatus::Exported);
        result.tracks.skipped += usize::from(item.status == TrackStatus::Skipped);
        kept_items += usize::from(item.status == TrackStatus::Kept);
        failed_items += usize::from(item.status == TrackStatus::Failed);
        result.tracks.device_changes_kept +=
            usize::from(item.device_changes_kept && item.status == TrackStatus::Exported);
        result.items.push(item);
    }
    // rbxport's own counts are the authority; the items say which tracks.
    result.tracks.kept_existing = report.kept_existing;
    result.tracks.failed = report.failed.len();
    if kept_items != report.kept_existing || failed_items != report.failed.len() {
        tracing::warn!(
            kept_items,
            kept = report.kept_existing,
            failed_items,
            failed = report.failed.len(),
            "rbxport's report could not be matched to every request track"
        );
    }
    result.tracks.exported = report.tracks;
    result.tracks.copied = report.tracks.saturating_sub(report.reused);
    result.tracks.reused = report.reused;
    result.tracks.removed = report.removed;
    result.playlists = PlaylistCounts {
        written: report.playlists,
        added: report.playlists_added,
        removed: report.playlists_removed,
    };
    result.bytes.copied = report.bytes_copied;
    result.bytes.reused = report.bytes_reused;
    result.analysis_files = report.analysis_files;
    result.artwork_files = report.artwork_files;
    result.pdb_bytes = report.pdb_bytes;
    result.verified = Some(verified);
    result.timings.total_ms = elapsed_ms(started);
    log_timings(&result);
    Ok(result)
}

/// The timing breakdown and rbl-export's counters, at info level.
fn log_timings(result: &ExportResult) {
    let t = &result.timings;
    let p = t.prepare.clone().unwrap_or_default();
    tracing::info!(
        plan_ms = t.plan_ms,
        analyze_ms = t.analyze_ms,
        tags_ms = p.tags_ms,
        cache_ms = p.cache_ms,
        device_analysis_ms = p.device_analysis_ms,
        generate_ms = p.generate_ms,
        artwork_ms = p.artwork_ms,
        build_ms = ?t.build_ms,
        export_ms = t.export_ms,
        export_setup_ms = ?t.export_setup_ms,
        export_stages = ?t.export_stages,
        verify_ms = t.verify_ms,
        total_ms = t.total_ms,
        "usb export timings"
    );
    if let Some(m) = &result.metrics {
        tracing::info!(
            audio_bytes_read = m.audio_bytes_read,
            analysis_bytes_read = m.analysis_bytes_read,
            database_bytes_read = m.database_bytes_read,
            metadata_lookups = m.metadata_lookups,
            database_builds = m.database_builds,
            conversions = m.conversions,
            probes = m.probes,
            "usb export metrics"
        );
    }
}

/// Splits the rbl-export call's time by the progress stage it reported:
/// a stage lasts from its first event until the next stage starts.
struct StageClock {
    started: Instant,
    setup: Option<Duration>,
    current: Option<(&'static str, Instant)>,
    stages: BTreeMap<&'static str, Duration>,
}

impl StageClock {
    fn new(started: Instant) -> Self {
        Self {
            started,
            setup: None,
            current: None,
            stages: BTreeMap::new(),
        }
    }

    /// Whether any of `stages` was reported.
    fn reached(&self, stages: &[&str]) -> bool {
        stages
            .iter()
            .any(|s| self.stages.contains_key(s) || self.current.is_some_and(|(c, _)| c == *s))
    }

    fn observe(&mut self, stage: &'static str) {
        self.observe_at(stage, Instant::now());
    }

    fn observe_at(&mut self, stage: &'static str, now: Instant) {
        match self.current {
            Some((current, _)) if current == stage => {}
            Some((current, since)) => {
                *self.stages.entry(current).or_default() += now.saturating_duration_since(since);
                self.current = Some((stage, now));
            }
            None => {
                self.setup = Some(now.saturating_duration_since(self.started));
                self.current = Some((stage, now));
            }
        }
    }

    /// The time before the first stage, and each stage's total, in ms.
    fn finish(self) -> (u64, BTreeMap<String, u64>) {
        self.finish_at(Instant::now())
    }

    fn finish_at(mut self, now: Instant) -> (u64, BTreeMap<String, u64>) {
        if let Some((current, since)) = self.current {
            *self.stages.entry(current).or_default() += now.saturating_duration_since(since);
        }
        let setup = self
            .setup
            .unwrap_or_else(|| now.saturating_duration_since(self.started));
        (
            duration_ms(setup),
            self.stages
                .into_iter()
                .map(|(stage, d)| (stage.to_owned(), duration_ms(d)))
                .collect(),
        )
    }
}

const KEPT_MISSING: &str = "source unavailable: the device's copy was kept as it is";

/// rbl-export's report, matched back to the request's tracks.
///
/// The report names tracks by title (and the request's `id`, 0 when none),
/// not by position, so a name is only matched to an item when exactly one
/// request track carries it. A source rbx-cli found missing for a track the
/// device holds needs no matching: the device copy was kept.
struct Reported {
    /// Per request track, why rbxport kept the device copy although the
    /// source was there (`update-failed`).
    update_failed: Vec<Option<String>>,
    /// Per request track, whether rbxport kept the device copy because the
    /// source was unavailable (`source-unavailable`).
    unavailable: Vec<bool>,
    /// Per request track, why rbxport left it out.
    failed: Vec<Option<String>>,
}

impl Reported {
    fn new(
        request: &ExportRequest,
        tracks: &[rbl_export::SourceTrack],
        report: &rbl_export::ExportReport,
    ) -> Self {
        let only = |title: &str, id: Option<u64>| {
            let mut found = request
                .tracks
                .iter()
                .enumerate()
                .filter(|(i, t)| {
                    tracks[*i].title == title && id.is_none_or(|id| t.id.unwrap_or(0) == id)
                })
                .map(|(i, _)| i);
            match (found.next(), found.next()) {
                (Some(index), None) => Some(index),
                _ => None,
            }
        };
        let mut update_failed = vec![None; request.tracks.len()];
        let mut failed = vec![None; request.tracks.len()];
        let mut unavailable = vec![false; request.tracks.len()];
        for warning in &report.warnings {
            if warning.reason == "source-unavailable" {
                if let Some(index) = only(&warning.title, Some(warning.track_id)) {
                    unavailable[index] = true;
                }
            } else if warning.reason == "update-failed" {
                if let Some(index) = only(&warning.title, Some(warning.track_id)) {
                    update_failed[index] =
                        Some(warning.detail.clone().unwrap_or_else(|| "unknown".into()));
                }
            }
        }
        for entry in &report.failed {
            // "title: reason"; the title may itself contain ": ".
            for (at, _) in entry.match_indices(": ") {
                if let Some(index) = only(&entry[..at], None) {
                    failed[index] = Some(entry[at + 2..].to_owned());
                    break;
                }
            }
        }
        Self {
            update_failed,
            unavailable,
            failed,
        }
    }

    /// The item's status and the warnings that explain it.
    fn outcome(&self, index: usize, missing: bool, written: bool) -> (TrackStatus, Vec<String>) {
        if written && missing {
            (TrackStatus::Kept, vec![KEPT_MISSING.into()])
        } else if written {
            match &self.update_failed[index] {
                Some(why) => (
                    TrackStatus::Kept,
                    vec![format!(
                        "update failed ({why}): the device's copy was kept as it is"
                    )],
                ),
                None => (TrackStatus::Exported, Vec::new()),
            }
        } else if missing && self.unavailable[index] {
            // Found only through rbxport's report: a device copy kept on an
            // earlier sync is recorded under the device's own path.
            (TrackStatus::Kept, vec![KEPT_MISSING.into()])
        } else if missing {
            (TrackStatus::Skipped, Vec::new())
        } else {
            let why = self.failed[index]
                .as_deref()
                .unwrap_or("reason not reported");
            (
                TrackStatus::Failed,
                vec![format!("left out of the export: {why}")],
            )
        }
    }
}

/// What a failed export knows about the request, to name the tracks a
/// conflict concerns.
struct ConflictContext<'a> {
    request: &'a ExportRequest,
    prepared: &'a [Prepared],
    /// The tracks handed to rbl-export (request tracks first).
    titles: &'a [rbl_export::SourceTrack],
    entries: &'a ManifestIndex<'a>,
    /// rbl-export had started building the new generation in its staging
    /// area, so what it read last was that, not the device's library.
    staged: bool,
}

/// rbl-export's stages from building the staged generation on: reads from
/// then on are of the staged databases.
const STAGED_STAGES: &[&str] = &["database", "verifying", "publishing", "finalizing"];

/// An rbl-export error, with the request tracks a conflict concerns added
/// to its `details` when rbx-cli can tell which they are.
fn conflict_error(error: rbl_export::ExportError, ctx: &ConflictContext<'_>) -> CliError {
    use crate::conflict::{ConflictDetails, ConflictReason as R, ConflictTrack};
    let mut details = match &error {
        rbl_export::ExportError::Conflict(message) => crate::conflict::classify(message),
        // Before staging: the device's own `exportLibrary.db` cannot be
        // read, and the sync is refused before anything is written. Once
        // staging: the staged one did not read back, and the device was
        // left as it was.
        rbl_export::ExportError::OneLibraryRead(_) => ConflictDetails::one_library_read(ctx.staged),
        _ => return CliError::from(error),
    };
    let entry = |index: usize| {
        let track = &ctx.request.tracks[index];
        ctx.entries
            .get(&track_key(track, &ctx.prepared[index].source))
    };
    let concerned = |index: usize| ConflictTrack {
        index,
        reference: ctx.request.tracks[index].reference.clone(),
        device_id: entry(index).map(|e| e.export_id),
    };
    let listed = 0..ctx.request.tracks.len().min(ctx.prepared.len());
    let by_name = |name: &Option<String>| -> Vec<ConflictTrack> {
        name.as_ref().map_or_else(Vec::new, |name| {
            listed
                .clone()
                .filter(|i| ctx.titles.get(*i).is_some_and(|t| t.title == *name))
                .map(concerned)
                .collect()
        })
    };
    details.tracks = match details.reason {
        R::TrackChangedOnDevice
        | R::DeviceCuesOnRemovedTrack
        | R::FileTooLargeForFat32
        | R::DeviceAnalysisUnusable => by_name(&details.name),
        _ => Vec::new(),
    };
    let text = error.to_string();
    CliError::new(ErrorCode::Conflict, text).with_details(details.to_value())
}

/// Whether any of a track's analysis files on the device differs from what
/// the last sync wrote (rbl-export records a hash of each).
fn analysis_changed_on_device(destination: &Path, entry: &rbl_export::ManifestTrack) -> bool {
    !entry.anlz_dir.is_empty()
        && entry.analysis_hashes.iter().any(|(extension, recorded)| {
            let path = destination
                .join(entry.anlz_dir.trim_start_matches('/'))
                .join(format!("ANLZ0000.{extension}"));
            std::fs::read(path).is_ok_and(|bytes| rbl_export::manifest::hash(&bytes) != *recorded)
        })
}

fn count_analysis(counts: &mut AnalysisCounts, from: AnalysisSource) {
    match from {
        AnalysisSource::Cache => counts.cache_hits += 1,
        AnalysisSource::Generated | AnalysisSource::Generate => {
            counts.generated += 1;
            counts.cache_misses += 1;
        }
        AnalysisSource::Device => {
            counts.device_reuse += 1;
            counts.cache_misses += 1;
        }
        AnalysisSource::Supplied => counts.supplied += 1,
        AnalysisSource::None => counts.none += 1,
        AnalysisSource::Failed => {
            counts.failed += 1;
            counts.cache_misses += 1;
        }
    }
}

/// The human rendering of a result.
pub fn human(result: &ExportResult) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let mb = |b: u64| {
        #[allow(clippy::cast_precision_loss, reason = "display only")]
        let v = b as f64 / 1_048_576.0;
        format!("{v:.1} MB")
    };
    let a = &result.analysis;
    let t = &result.tracks;
    if result.dry_run {
        let _ = writeln!(s, "Dry run for {} ({})", result.destination, result.root);
        let _ = writeln!(
            s,
            "  tracks:   {} requested, {} to copy, {} to reuse, {} missing",
            t.requested, t.copied, t.reused, t.skipped
        );
        let _ = writeln!(
            s,
            "  analysis: {} cached, {} from device, {} to generate, {} supplied, {} none",
            a.cache_hits, a.device_reuse, a.generated, a.supplied, a.none
        );
        let free = result.bytes.free.map_or_else(|| "unknown".to_owned(), mb);
        let _ = writeln!(
            s,
            "  bytes:    {} to copy, {free} free",
            mb(result.bytes.to_copy)
        );
        if t.device_changes_kept > 0 {
            let _ = writeln!(
                s,
                "  {} track(s) keep the cues and grid changed on the device",
                t.device_changes_kept
            );
        }
        let _ = writeln!(s, "  playlists: {}", result.playlists.written);
    } else {
        let _ = writeln!(s, "Exported to {} ({})", result.destination, result.root);
        let _ = writeln!(
            s,
            "  tracks:    {} on device, {} copied, {} reused, {} removed, {} skipped, {} kept",
            t.exported, t.copied, t.reused, t.removed, t.skipped, t.kept
        );
        if t.device_changes_kept > 0 {
            let _ = writeln!(
                s,
                "  {} track(s) keep the cues and grid changed on the device",
                t.device_changes_kept
            );
        }
        let _ = writeln!(
            s,
            "  playlists: {} ({} added, {} removed)",
            result.playlists.written, result.playlists.added, result.playlists.removed
        );
        let _ = writeln!(s, "  analysis:  {} cache hits, {} generated, {} from device, {} supplied, {} none, {} failed", a.cache_hits, a.generated, a.device_reuse, a.supplied, a.none, a.failed);
        let _ = writeln!(
            s,
            "  bytes:     {} copied, {} reused",
            mb(result.bytes.copied),
            mb(result.bytes.reused)
        );
        let _ = writeln!(
            s,
            "  verified:  {}",
            if result.verified == Some(true) {
                "yes"
            } else {
                "NO"
            }
        );
    }
    let tm = &result.timings;
    let read_back = if tm.verify_ms > 0 {
        format!(", read-back {} ms", tm.verify_ms)
    } else {
        String::new()
    };
    let _ = writeln!(
        s,
        "  time:      {} ms (analyze {} ms, export {} ms{read_back})",
        tm.total_ms, tm.analyze_ms, tm.export_ms
    );
    if let Some(stages) = tm.export_stages.as_ref().filter(|s| !s.is_empty()) {
        let parts: Vec<String> = stages.iter().map(|(k, v)| format!("{k} {v} ms")).collect();
        let _ = writeln!(s, "  stages:    {}", parts.join(", "));
    }
    for item in result
        .items
        .iter()
        .filter(|i| !i.warnings.is_empty() || i.status == TrackStatus::Skipped)
    {
        let _ = writeln!(
            s,
            "  ! [{}] {}: {}",
            item.index,
            item.title,
            if item.warnings.is_empty() {
                "skipped".to_owned()
            } else {
                item.warnings.join("; ")
            }
        );
    }
    s
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn manifest_index_finds_what_a_scan_finds() {
        let track = |library_id: u64, source: &str, export_id: u32| {
            serde_json::json!({
                "export_id": export_id, "library_id": library_id, "source": source,
                "audio": "", "anlz_dir": "", "size": 0, "modified": 0, "analysis": 0,
            })
        };
        let manifest: rbl_export::Manifest = serde_json::from_value(serde_json::json!({
            "version": 1,
            "written": "",
            "tracks": [track(7, "/a.mp3", 1), track(0, "/b.mp3", 2), track(7, "/c.mp3", 3)],
        }))
        .unwrap();
        let entries = ManifestIndex::new(Some(&manifest));
        let id = |key: &str| entries.get(key).map(|t| t.export_id);
        assert_eq!(id("#7"), Some(1), "the first of two entries with one key");
        assert_eq!(id("/b.mp3"), Some(2));
        assert_eq!(
            id("/a.mp3"),
            None,
            "a track with an id is not found by path"
        );
        assert!(ManifestIndex::new(None).get("#7").is_none());
    }

    #[test]
    fn stage_clock_splits_time_by_stage() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut clock = StageClock::new(start);
        clock.observe_at("checking", at(50));
        clock.observe_at("checking", at(80));
        clock.observe_at("copying", at(100));
        clock.observe_at("checking", at(300));
        clock.observe_at("publishing", at(320));
        let (setup, stages) = clock.finish_at(at(400));
        assert_eq!(setup, 50);
        assert_eq!(stages["checking"], 70);
        assert_eq!(stages["copying"], 200);
        assert_eq!(stages["publishing"], 80);
    }

    #[test]
    fn upstream_stages_map_to_phases_and_track_positions() {
        let report = |stage: &'static str, done, total, tracks_done, tracks_total| {
            progress_position(&rbl_export::ExportProgress {
                stage,
                done,
                total,
                tracks_done,
                tracks_total,
                ..Default::default()
            })
        };
        // Per track.
        assert_eq!(report("checking", 2, 5, 0, 0), ("check", 2, 2, 5));
        assert_eq!(report("copying", 3, 5, 0, 0), ("copy", 3, 3, 5));
        // Per file: bytes or milliseconds in done/total, the track in tracks_*.
        assert_eq!(report("checking", 2, 5, 2, 5), ("check", 2, 2, 5));
        assert_eq!(report("copying", 0, 0, 3, 5), ("copy", 3, 3, 5));
        assert_eq!(report("converting", 4000, 8000, 1, 5), ("copy", 1, 1, 5));
        // Whole-export stages.
        assert_eq!(report("database", 0, 0, 0, 0), ("database", 0, 0, 0));
        assert_eq!(report("verifying", 0, 0, 0, 0), ("verify", 0, 0, 0));
        assert_eq!(report("publishing", 0, 0, 0, 0), ("publish", 0, 0, 0));
        assert_eq!(report("finalizing", 0, 0, 0, 0), ("publish", 0, 0, 0));
        assert_eq!(report("planning", 1, 5, 0, 0), ("export", 1, 1, 5));
    }

    #[test]
    fn stage_clock_knows_when_staging_began() {
        let start = Instant::now();
        let mut clock = StageClock::new(start);
        clock.observe_at("checking", start);
        clock.observe_at("copying", start + Duration::from_millis(1));
        assert!(!clock.reached(STAGED_STAGES));
        clock.observe_at("database", start + Duration::from_millis(2));
        assert!(clock.reached(STAGED_STAGES));
        clock.observe_at("verifying", start + Duration::from_millis(3));
        assert!(clock.reached(STAGED_STAGES));
    }

    #[test]
    fn stage_clock_without_stages_is_all_setup() {
        let start = Instant::now();
        let (setup, stages) = StageClock::new(start).finish_at(start + Duration::from_millis(30));
        assert_eq!(setup, 30);
        assert!(stages.is_empty());
    }
}
