// SPDX-License-Identifier: GPL-2.0-or-later
//! `link serve`: the request's tracks and playlists served to players on
//! the DJ Link network the way rekordbox's LINK Export serves a library,
//! with rbxport's `rbl-link` (join and beacon, the database server a
//! player browses, the NFS server it reads audio from).
//!
//! Steps: read and validate the request → analyse (cache first, as
//! `usb export`) → stage the audio so only the request's files are
//! reachable over NFS → build a throwaway rekordbox-format library
//! (`link_library`) → `LinkExport::start` → report players until stdin
//! `cancel`, the end of stdin (`--cancel-on-stdin-eof`) or a signal.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::analyze::{self, AnalysisMeta};
use crate::anlz::{self, AnalysisFile};
use crate::artwork::ArtworkStore;
use crate::cache::{self, Cache, SourceStamp};
use crate::error::{CliError, CliResult};
use crate::export::AnalysisSource;
use crate::link_library::{LibraryCue, LibraryPlaylist, LibraryTrack, RequestSource};
use crate::output;
use crate::protocol::{ErrorCode, ProgressItem};
use crate::request::{
    AnalysisSettings, AnalyzeMode, CueKind, ExportOptions, ExportRequest, PlaylistInput, TrackInput,
};

// ---------------------------------------------------------------- request

/// What to serve. Tracks and playlists have the `usb export` shapes.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LinkServeRequest {
    /// The protocol version the caller was written against. Refused when it
    /// is newer than this CLI's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u32>,
    #[serde(default)]
    pub options: LinkServeOptions,
    /// Every track players can browse, in or out of playlists. Their
    /// `cues` (absent = none) and `beatGrid` are served; `id` is not used
    /// (players see ids numbered from 1 in request order).
    pub tracks: Vec<TrackInput>,
    /// The playlist tree, in display order.
    #[serde(default)]
    pub playlists: Vec<PlaylistInput>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct LinkServeOptions {
    /// When to generate analysis (beat grid, waveforms, key), as `usb export`.
    pub analyze: AnalyzeMode,
    /// Analyser settings, as `usb export`.
    pub analysis: AnalysisSettings,
    /// Fill metadata the request leaves out from the file's own tags.
    pub read_tags: bool,
    /// Use the file's embedded cover when `artwork` is not given.
    pub embedded_artwork: bool,
    /// Start even while rekordbox is running (it normally holds the LINK
    /// ports, so starting then fails with `port_unavailable`).
    pub allow_rekordbox_running: bool,
}

impl Default for LinkServeOptions {
    fn default() -> Self {
        Self {
            analyze: AnalyzeMode::Missing,
            analysis: AnalysisSettings::default(),
            read_tags: true,
            embedded_artwork: true,
            allow_rekordbox_running: false,
        }
    }
}

impl LinkServeRequest {
    /// The same request as a `usb export` one, for its validation.
    fn as_export(&self) -> ExportRequest {
        ExportRequest {
            protocol: self.protocol,
            destination: None,
            options: ExportOptions {
                analyze: self.options.analyze,
                analysis: self.options.analysis,
                read_tags: self.options.read_tags,
                embedded_artwork: self.options.embedded_artwork,
                allow_rekordbox_running: self.options.allow_rekordbox_running,
                ..ExportOptions::default()
            },
            tracks: self.tracks.clone(),
            playlists: self.playlists.clone(),
        }
    }
}

// ---------------------------------------------------------------- result

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum LinkTrackStatus {
    /// In the served library.
    Served,
    /// Left out: the source file is missing or unreadable.
    Skipped,
}

/// One requested track's outcome.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LinkTrackResult {
    /// Index in the request's `tracks`.
    pub index: usize,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub title: String,
    pub status: LinkTrackStatus,
    /// The id players see for this track (in `player.loaded` events).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_id: Option<u32>,
    pub analysis: AnalysisSource,
    /// The caller's grid replaced the analysed one.
    pub grid_override: bool,
    pub artwork: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// The network interface served on.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InterfaceInfo {
    pub name: String,
    pub address: String,
    pub netmask: String,
}

impl From<&rbl_link::Interface> for InterfaceInfo {
    fn from(i: &rbl_link::Interface) -> Self {
        Self {
            name: i.name.clone(),
            address: i.address.to_string(),
            netmask: i.netmask.to_string(),
        }
    }
}

/// `link serve`'s result, once it has stopped.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LinkServeResult {
    pub interface: InterfaceInfo,
    /// Tracks in the served library.
    pub served: usize,
    /// Tracks left out (missing or unreadable source).
    pub skipped: usize,
    /// Playlists and folders served.
    pub playlists: usize,
    /// Players seen while serving, by device number.
    pub players_seen: Vec<u8>,
    /// How long the server ran, in milliseconds.
    pub uptime_ms: u64,
    pub items: Vec<LinkTrackResult>,
}

// ---------------------------------------------------------------- run

pub struct LinkArgs {
    pub input: String,
    /// Interface name or IPv4 address; `loopback` for tests.
    pub interface: Option<String>,
    pub cache: Cache,
    pub jobs: usize,
    pub stdin_control: bool,
    pub cancel_on_stdin_eof: bool,
    /// Every port ephemeral instead of rekordbox's (tests on loopback).
    pub ephemeral_ports: bool,
}

/// How often the session is looked at for changes to report.
const POLL: Duration = Duration::from_millis(200);

pub fn run(args: &LinkArgs) -> CliResult<LinkServeResult> {
    let (request, rest) = crate::request::read_as::<LinkServeRequest>(&args.input)?;
    if let Some(rest) = rest {
        crate::cancel::watch_stdin(rest, args.cancel_on_stdin_eof);
    } else if args.stdin_control || args.cancel_on_stdin_eof {
        crate::cancel::watch_stdin(
            std::io::BufReader::new(std::io::stdin()),
            args.cancel_on_stdin_eof,
        );
    }
    let flat = request.as_export().validate()?;
    if request.tracks.len() >= u32::MAX as usize {
        return Err(CliError::invalid("too many tracks"));
    }
    if !request.options.allow_rekordbox_running && rbl_db::is_rekordbox_running() {
        return Err(CliError::new(
            ErrorCode::RekordboxRunning,
            "rekordbox is running and holds the LINK ports. Quit it (or set options.allowRekordboxRunning).",
        ));
    }
    let interface = choose_interface(args.interface.as_deref())?;

    // Analysis and artwork, in parallel.
    let artwork = ArtworkStore::new(args.cache.artwork_dir())
        .map_err(|e| CliError::io("cannot prepare the artwork folder", &e))?;
    let ctx = Context {
        request: &request,
        cache: &args.cache,
        fingerprint: analyze::fingerprint(&request.options.analysis),
        artwork: &artwork,
    };
    let mut prepared = prepare_all(&ctx, args.jobs)?;

    // Stage the audio, then build the library.
    output::progress("library", 0, 0, None);
    let staging = Staging::new();
    let mut items = Vec::with_capacity(request.tracks.len());
    let mut tracks = Vec::new();
    let mut ids: Vec<Option<u32>> = vec![None; request.tracks.len()];
    for (index, (track, prep)) in request.tracks.iter().zip(prepared.iter_mut()).enumerate() {
        let id = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let built = match prep.stamp.clone() {
            Some(stamp) => Some(library_track(
                id,
                track,
                prep,
                &stamp,
                &staging,
                &request.options,
            )?),
            None => None,
        };
        let title = built.as_ref().map_or_else(
            || {
                track
                    .title
                    .clone()
                    .unwrap_or_else(|| file_stem(&prep.source))
            },
            |(t, _)| t.title.clone(),
        );
        let (status, grid_override) = match built {
            Some((t, grid_override)) => {
                ids[index] = Some(id);
                tracks.push(t);
                (LinkTrackStatus::Served, grid_override)
            }
            None => {
                output::event(
                    "track.skipped",
                    serde_json::json!({ "index": index, "ref": track.reference, "path": prep.source, "reason": "missing" }),
                    &format!("skipped (missing): {}", prep.source.display()),
                );
                (LinkTrackStatus::Skipped, false)
            }
        };
        for warning in &prep.warnings {
            output::event(
                "track.warning",
                serde_json::json!({ "index": index, "ref": track.reference, "message": warning }),
                &format!("warning: tracks[{index}]: {warning}"),
            );
        }
        items.push(LinkTrackResult {
            index,
            reference: track.reference.clone(),
            title,
            status,
            track_id: ids[index],
            analysis: prep.from.unwrap_or(AnalysisSource::None),
            grid_override,
            artwork: prep.artwork.is_some() && ids[index].is_some(),
            warnings: std::mem::take(&mut prep.warnings),
        });
    }
    if staging.exposed() {
        output::event(
            "link.warning",
            serde_json::json!({
                "reason": "foldersExposed",
                "message": "some tracks are served from their own folders: players can read other files under each such track's first three path components",
            }),
            "warning: some tracks are served from their own folders (no private link could be made for them)",
        );
    }
    let playlists = library_playlists(&flat, &ids);
    let built = crate::link_library::build(&tracks, &playlists).map_err(CliError::internal)?;
    let (source, _library_dir) = RequestSource::new(built);
    let source: Arc<dyn rbl_link::Source> = Arc::new(source);

    // Serve.
    let by_id: BTreeMap<u32, (usize, Option<String>)> = ids
        .iter()
        .enumerate()
        .filter_map(|(index, id)| Some(((*id)?, (index, request.tracks[index].reference.clone()))))
        .collect();
    let reporter: rbl_link::UnsupportedCommandReporter = Arc::new(|transaction, kind, player| {
        output::event(
            "link.unsupportedCommand",
            serde_json::json!({ "transaction": transaction, "kind": format!("0x{kind:04x}"), "player": player }),
            &format!("player {player} asked for something not served (0x{kind:04x})"),
        );
    });
    let ports = if args.ephemeral_ports {
        rbl_link::Ports::EPHEMERAL
    } else {
        rbl_link::Ports::REKORDBOX
    };
    let export = rbl_link::LinkExport::start_with_unsupported_command_reporter(
        source,
        interface.clone(),
        ports,
        Some(reporter),
        rbl_link::catalog::Played::default(),
    )
    .map_err(|e| match e {
        rbl_link::LinkError::Bind(message) => CliError::new(ErrorCode::PortUnavailable, message),
        rbl_link::LinkError::NoLibrary => CliError::internal(e.to_string()),
    })?;
    let started = Instant::now();
    let (announce, status) = export.beacon_ports();
    output::event(
        "link.started",
        serde_json::json!({
            "interface": InterfaceInfo::from(&interface),
            "ports": {
                "announce": announce,
                "status": status,
                "query": export.query_address().port(),
                "database": export.database_address().port(),
                "portmap": export.portmap_address().port(),
            },
            "tracks": tracks.len(),
            "playlists": playlists.len(),
        }),
        &format!(
            "Serving {} tracks and {} playlists on {} ({}); waiting for a player. Ctrl+C stops.",
            tracks.len(),
            playlists.len(),
            interface.name,
            interface.address
        ),
    );

    let outcome = watch(&export, &by_id);
    export.stop();
    drop(staging);
    let players_seen = outcome?;
    output::event("link.stopped", serde_json::json!({}), "Stopped.");
    let served = items
        .iter()
        .filter(|i| i.status == LinkTrackStatus::Served)
        .count();
    Ok(LinkServeResult {
        interface: InterfaceInfo::from(&interface),
        served,
        skipped: items.len() - served,
        playlists: playlists.len(),
        players_seen: players_seen.into_iter().collect(),
        uptime_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        items,
    })
}

fn device_kind(kind: rbl_link::DeviceType) -> String {
    match kind {
        rbl_link::DeviceType::Cdj => "player".into(),
        rbl_link::DeviceType::Mixer => "mixer".into(),
        rbl_link::DeviceType::Rekordbox => "rekordbox".into(),
        rbl_link::DeviceType::AllInOne => "allInOne".into(),
        rbl_link::DeviceType::Other(n) => format!("other:{n}"),
    }
}

/// Reports what changes until cancelled; the players seen.
fn watch(
    export: &rbl_link::LinkExport,
    by_id: &BTreeMap<u32, (usize, Option<String>)>,
) -> CliResult<BTreeSet<u8>> {
    let mut state: Option<rbl_link::LinkState> = None;
    let mut players: BTreeMap<u8, rbl_link::Player> = BTreeMap::new();
    let mut mounted: BTreeSet<Ipv4Addr> = BTreeSet::new();
    let mut seen = BTreeSet::new();
    while !crate::cancel::requested() {
        let snapshot = export.snapshot();
        if state.as_ref() != Some(&snapshot.link) {
            let (name, data, human) = match &snapshot.link {
                rbl_link::LinkState::Waiting => (
                    "waiting",
                    serde_json::json!({ "state": "waiting" }),
                    "Waiting for a player or mixer.".to_owned(),
                ),
                rbl_link::LinkState::Joining => (
                    "joining",
                    serde_json::json!({ "state": "joining" }),
                    "Joining the link.".to_owned(),
                ),
                rbl_link::LinkState::Up { number } => (
                    "up",
                    serde_json::json!({ "state": "up", "number": number }),
                    format!("On the link as device {number}."),
                ),
                rbl_link::LinkState::Down(problem) => (
                    "down",
                    serde_json::json!({ "state": "down", "problem": problem }),
                    format!("The link went down: {problem}"),
                ),
            };
            tracing::debug!(state = name, "link state");
            output::event("link.state", data, &human);
            if let rbl_link::LinkState::Down(problem) = &snapshot.link {
                return Err(CliError::new(
                    ErrorCode::LinkDown,
                    format!("the link went down: {problem}"),
                ));
            }
            state = Some(snapshot.link.clone());
        }
        let now: BTreeMap<u8, rbl_link::Player> = snapshot
            .players
            .into_iter()
            .map(|p| (p.number, p))
            .collect();
        for (number, player) in &now {
            let before = players.get(number);
            if before.is_none() {
                seen.insert(*number);
                output::event(
                    "player.found",
                    serde_json::json!({
                        "number": number,
                        "name": player.name,
                        "address": player.address.to_string(),
                        "kind": device_kind(player.kind),
                    }),
                    &format!(
                        "{} {} found ({}, device {number})",
                        device_kind(player.kind),
                        player.name,
                        player.address
                    ),
                );
            }
            if player.loaded != before.and_then(|b| b.loaded) {
                if let Some(id) = player.loaded {
                    let (index, reference) = by_id.get(&id).cloned().unzip();
                    output::event(
                        "player.loaded",
                        serde_json::json!({
                            "number": number,
                            "trackId": id,
                            "index": index,
                            "ref": reference.flatten(),
                        }),
                        &format!("device {number} loaded track {id}"),
                    );
                }
            }
        }
        for number in players.keys() {
            if !now.contains_key(number) {
                output::event(
                    "player.lost",
                    serde_json::json!({ "number": number }),
                    &format!("device {number} left"),
                );
            }
        }
        players = now;
        let now_mounted: BTreeSet<Ipv4Addr> = snapshot.mounted.into_iter().collect();
        for address in now_mounted.difference(&mounted) {
            output::event(
                "player.mounted",
                serde_json::json!({ "address": address.to_string() }),
                &format!("{address} mounted the library"),
            );
        }
        mounted = now_mounted;
        std::thread::sleep(POLL);
    }
    Ok(seen)
}

/// The interface to serve on: by name or IPv4 address, `loopback` (tests),
/// or the only (else the first) one the OS lists.
fn choose_interface(wanted: Option<&str>) -> CliResult<rbl_link::Interface> {
    if matches!(wanted, Some("loopback" | "lo" | "lo0" | "127.0.0.1")) {
        return Ok(rbl_link::Interface::loopback());
    }
    let available = rbl_link::interfaces();
    let listed = || {
        serde_json::json!({
            "interfaces": available.iter().map(InterfaceInfo::from).collect::<Vec<_>>()
        })
    };
    match wanted {
        Some(wanted) => available
            .iter()
            .find(|i| i.name == wanted || i.address.to_string() == wanted)
            .cloned()
            .ok_or_else(|| {
                CliError::not_found(format!("no network interface called {wanted}"))
                    .with_details(listed())
            }),
        None => {
            if available.len() > 1 {
                tracing::warn!(
                    chosen = %available[0].name,
                    "several network interfaces; serving on the first (choose with --interface)"
                );
            }
            available.first().cloned().ok_or_else(|| {
                CliError::not_found("no network interface to serve on").with_details(listed())
            })
        }
    }
}

// ---------------------------------------------------------------- staging

/// Where players read the audio from. rbl-link exports each track's
/// folder down to three path components as a whole (as rekordbox exports
/// the whole disk), but a path of three components or fewer only as
/// itself. So each track gets a link of two components, and nothing else
/// is reachable: on Unix a symlink at `/tmp/rbx-cli-link-XXXX/<id>.<ext>`;
/// on Windows a hard link (same volume, no privilege needed on NTFS), else
/// a symlink, at `<drive>:\rbx-cli-link-XXXX\<id>.<ext>` on the track's own
/// volume. Where no link can be made the track is served from where it is,
/// and [`Staging::exposed`] says so.
struct Staging {
    /// The staging folder made at each root (`/tmp`, `C:\`, …), or `None`
    /// where it could not be made.
    dirs: std::cell::RefCell<Vec<(PathBuf, Option<tempfile::TempDir>)>>,
    exposed: std::cell::Cell<bool>,
}

impl Staging {
    fn new() -> Self {
        Self {
            dirs: std::cell::RefCell::new(Vec::new()),
            exposed: std::cell::Cell::new(false),
        }
    }

    /// Whether some track is served from its own folder.
    fn exposed(&self) -> bool {
        self.exposed.get()
    }

    /// The path players are given for `source`.
    fn serve(&self, id: u32, source: &Path, canonical: &Path) -> String {
        match self.link(id, source, canonical) {
            Ok(link) => link.to_string_lossy().into_owned(),
            Err(why) => {
                tracing::warn!(path = %source.display(), %why, "track served from its own folder");
                self.exposed.set(true);
                source.to_string_lossy().into_owned()
            }
        }
    }

    fn link(&self, id: u32, source: &Path, canonical: &Path) -> Result<PathBuf, String> {
        let root = staging_root(canonical).ok_or("no staging root for this path")?;
        let mut dirs = self.dirs.borrow_mut();
        let at = match dirs.iter().position(|(r, _)| *r == root) {
            Some(at) => at,
            None => {
                let dir = tempfile::Builder::new()
                    .prefix("rbx-cli-link-")
                    .tempdir_in(&root)
                    .map_err(|e| {
                        tracing::warn!(root = %root.display(), error = %e, "no staging folder");
                    })
                    .ok();
                dirs.push((root, dir));
                dirs.len() - 1
            }
        };
        let dir = dirs[at]
            .1
            .as_ref()
            .ok_or("no staging folder")?
            .path()
            .to_path_buf();
        let extension = source
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let link = dir.join(format!("{id}{extension}"));
        make_link(canonical, &link).map_err(|e| e.to_string())?;
        Ok(link)
    }
}

/// The folder a track's staging folder goes in: `/tmp` on Unix; on Windows
/// the root of the volume the file is on, as a hard link must be.
#[cfg(unix)]
fn staging_root(_canonical: &Path) -> Option<PathBuf> {
    Some(PathBuf::from("/tmp"))
}

#[cfg(windows)]
fn staging_root(canonical: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = canonical.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
            Some(PathBuf::from(format!("{}:\\", char::from(drive))))
        }
        _ => None,
    }
}

#[cfg(not(any(unix, windows)))]
fn staging_root(_canonical: &Path) -> Option<PathBuf> {
    None
}

#[cfg(unix)]
fn make_link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn make_link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::fs::hard_link(target, link).or_else(|hard| {
        tracing::debug!(error = %hard, "no hard link; trying a symlink");
        std::os::windows::fs::symlink_file(target, link)
    })
}

#[cfg(not(any(unix, windows)))]
fn make_link(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

// ---------------------------------------------------------------- preparation

#[derive(Default)]
struct Prepared {
    source: PathBuf,
    stamp: Option<SourceStamp>,
    tags: Option<rbl_db::import::TrackTags>,
    analysis: Vec<AnalysisFile>,
    from: Option<AnalysisSource>,
    meta: Option<AnalysisMeta>,
    artwork: Option<PathBuf>,
    warnings: Vec<String>,
}

struct Context<'a> {
    request: &'a LinkServeRequest,
    cache: &'a Cache,
    fingerprint: String,
    artwork: &'a ArtworkStore,
}

/// As `usb export` prepares a track: the caller's analysis, else the
/// cache, else generated (and cached); then artwork.
fn prepare(ctx: &Context<'_>, index: usize) -> Prepared {
    let track = &ctx.request.tracks[index];
    let options = &ctx.request.options;
    let mut out = Prepared {
        source: std::path::absolute(&track.path).unwrap_or_else(|_| track.path.clone()),
        ..Prepared::default()
    };
    let stamp = match SourceStamp::read(&out.source) {
        Ok(stamp) => stamp,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            out.warnings.push(format!("source unreadable: {e}"));
            return out;
        }
    };
    if options.read_tags {
        out.tags = rbl_db::import::read_tags(&out.source)
            .map_err(|e| tracing::debug!(path = %out.source.display(), error = %e, "no tags read"))
            .ok();
    }
    let supplied = track
        .analysis_path
        .as_ref()
        .filter(|_| options.analyze != AnalyzeMode::Always);
    if let Some(dat) = supplied {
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
    } else if options.analyze == AnalyzeMode::Never {
        out.from = Some(AnalysisSource::None);
    } else {
        let key = cache::key(&stamp, &ctx.fingerprint);
        if let Some(hit) = ctx.cache.get(&key) {
            out.analysis = hit.files;
            out.meta = Some(hit.meta);
            out.from = Some(AnalysisSource::Cache);
        } else {
            match analyze::generate(&out.source, &options.analysis) {
                Ok(generated) => {
                    if let Err(e) = ctx.cache.put(&key, &generated) {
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
    let artwork = match &track.artwork {
        Some(image) => ctx.artwork.for_file(image).map(Some),
        None if options.embedded_artwork => ctx.artwork.embedded(&out.source, Some(&stamp)),
        None => Ok(None),
    };
    match artwork {
        Ok(path) => out.artwork = path,
        Err(e) => out.warnings.push(format!("artwork: {e}")),
    }
    out.stamp = Some(stamp);
    out
}

/// `prepare` over every track on `jobs` threads, reporting `analyze`
/// progress as tracks finish.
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
                Some(ProgressItem {
                    index: Some(index),
                    reference: track.reference.clone(),
                    title: track
                        .title
                        .clone()
                        .unwrap_or_else(|| file_stem(&item.source)),
                }),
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

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn non_empty(value: Option<&String>, fallback: &str) -> String {
    value
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| fallback.to_owned())
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "validated 0..=999 BPM"
)]
fn bpm_x100(bpm: f64) -> u32 {
    (bpm * 100.0).round().clamp(0.0, 99_900.0) as u32
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "validated: finite, 0 ≤ ms < 2^32"
)]
fn ms(value: f64) -> u32 {
    value.round().clamp(0.0, f64::from(u32::MAX)) as u32
}

/// One served track's row, and whether the caller's grid replaced the
/// analysed one.
fn library_track(
    id: u32,
    track: &TrackInput,
    prep: &mut Prepared,
    stamp: &SourceStamp,
    staging: &Staging,
    options: &LinkServeOptions,
) -> CliResult<(LibraryTrack, bool)> {
    let tags = prep.tags.clone().unwrap_or_default();
    let meta = prep.meta.clone();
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
    let mut grid_override = false;
    let mut grid_bpm = None;
    if let Some(grid) = &track.beat_grid {
        if analysis.iter().any(|(e, _)| e == "DAT") {
            let beats = crate::grid::expand(grid, duration_ms)
                .map_err(|e| CliError::invalid(format!("tracks[{}].beatGrid: {e}", id - 1)))?;
            if beats.is_empty() {
                prep.warnings
                    .push("beatGrid: no beats fall inside the track".into());
            } else {
                anlz::replace_grid(&mut analysis, &beats).map_err(CliError::internal)?;
                grid_bpm = beats.first().map(|b| f64::from(b.tempo_x100) / 100.0);
                grid_override = true;
            }
        } else {
            prep.warnings
                .push("beatGrid ignored: the track has no analysis to put it in".into());
        }
    }
    let cues = track
        .cues
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|cue| {
            let kind = crate::request::cue_kind(cue).map_err(CliError::invalid)?;
            Ok(LibraryCue {
                kind,
                in_ms: ms(cue.time_ms),
                out_ms: cue.loop_end_ms.map(ms),
                memory_colour: match cue.kind {
                    CueKind::Memory => cue.color.filter(|c| *c > 0).map(|c| c - 1),
                    CueKind::Hot => None,
                },
                colour_index: cue.color_index.unwrap_or(0),
                active_loop: cue.active_loop,
                comment: cue.comment.clone().unwrap_or_default(),
            })
        })
        .collect::<CliResult<Vec<_>>>()?;
    let title = non_empty(track.title.as_ref(), &tags.title);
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
    let key = match &track.key {
        Some(k) if !k.trim().is_empty() => rbl_core::musickey::parse(k)
            .map_or_else(|| k.trim().to_owned(), rbl_core::musickey::Key::name),
        _ if options.analysis.detect_key => meta
            .as_ref()
            .and_then(|m| m.key.clone())
            .unwrap_or_default(),
        _ => String::new(),
    };
    let length_sec = track
        .duration_sec
        .or_else(|| (tags.duration_sec > 0).then_some(tags.duration_sec))
        .or_else(|| {
            meta.as_ref()
                .filter(|m| m.full_length)
                .and_then(|m| u32::try_from(m.duration_ms.div_ceil(1000)).ok())
        })
        .unwrap_or(0);
    let served_path = staging.serve(id, &prep.source, &stamp.canonical);
    Ok((
        LibraryTrack {
            id,
            file_name: prep
                .source
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            served_path,
            title,
            artist: non_empty(track.artist.as_ref(), &tags.artist),
            album: non_empty(track.album.as_ref(), &tags.album),
            genre: non_empty(track.genre.as_ref(), &tags.genre),
            label: non_empty(track.label.as_ref(), &tags.label),
            key,
            comment: non_empty(track.comment.as_ref(), &tags.comment),
            bpm_x100: bpm_x100(bpm),
            length_sec,
            rating: track.rating.unwrap_or(0),
            color: track.color.unwrap_or(0),
            date_added: track
                .date_added
                .clone()
                .unwrap_or_else(rbl_core::time::local_date),
            release_date: track.release_date.clone().unwrap_or_default(),
            date_created: track.date_created.clone().unwrap_or_default(),
            year: track.year.unwrap_or(tags.year),
            bitrate: track.bitrate.unwrap_or(tags.bitrate),
            sample_rate: track.sample_rate.unwrap_or(tags.sample_rate),
            bit_depth: track.bit_depth.unwrap_or(u16::from(tags.bit_depth)),
            file_size: track.file_size.unwrap_or(stamp.size),
            track_number: track.track_number.unwrap_or(u32::from(tags.track_no)),
            disc_number: track.disc_number.unwrap_or(0),
            play_count: track.play_count.unwrap_or(0),
            file_type: rbl_db::import::file_type(&prep.source).unwrap_or(0),
            analysis,
            artwork: prep.artwork.clone(),
            cues,
        },
        grid_override,
    ))
}

/// The flattened tree with ids players see (from 1, in display order) and
/// only the tracks being served.
fn library_playlists(
    flat: &[crate::request::FlatPlaylist],
    ids: &[Option<u32>],
) -> Vec<LibraryPlaylist> {
    let mut own: BTreeMap<u64, u32> = BTreeMap::new();
    let mut seq: BTreeMap<u32, u32> = BTreeMap::new();
    let mut out = Vec::with_capacity(flat.len());
    for (n, node) in flat.iter().enumerate() {
        let id = u32::try_from(n + 1).unwrap_or(u32::MAX);
        own.insert(node.id, id);
        let parent = own.get(&node.parent_id).copied().unwrap_or(0);
        let position = seq.entry(parent).or_insert(0);
        out.push(LibraryPlaylist {
            id,
            parent,
            seq: *position,
            name: node.name.clone(),
            folder: node.folder,
            tracks: node
                .track_indices
                .iter()
                .filter_map(|&i| ids.get(i).copied().flatten())
                .collect(),
        });
        *position += 1;
    }
    out
}

#[must_use]
pub fn human(result: &LinkServeResult) -> String {
    format!(
        "Served {} tracks ({} skipped) and {} playlists on {} for {:.0} s; {} players seen.",
        result.served,
        result.skipped,
        result.playlists,
        result.interface.name,
        result.uptime_ms as f64 / 1000.0,
        result.players_seen.len()
    )
}
