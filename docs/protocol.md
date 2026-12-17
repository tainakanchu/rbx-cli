# rbx-cli protocol (version 1)

This is the contract between `rbx-cli` and programs that run it: the request
document `usb export` reads, the JSON lines every command writes with
`--json`, the exit codes, and what the export does with caches, cues and beat
grids. JSON Schemas generated from the implementation are in
[`schema/`](../schema) (`rbx-cli schema` prints them too).

- [Running a command](#running-a-command)
- [Output envelope](#output-envelope)
- [Exit codes and error codes](#exit-codes-and-error-codes)
- [Cancellation](#cancellation)
- [`usb export`](#usb-export)
- [Analysis, caching and performance](#analysis-caching-and-performance)
- [Cues](#cues)
- [Beat grids](#beat-grids)
- [`link serve`](#link-serve)
- [`usb inspect`](#usb-inspect), [`usb verify`](#usb-verify),
  [`devices list` / `devices eject`](#devices), [`version`](#version)
- [Versioning policy](#versioning-policy)

## Running a command

```
rbx-cli [--json] [--quiet] [--log-level LEVEL] <command> [args]
```

| Command | Purpose | Result schema |
| --- | --- | --- |
| `usb export [--input FILE\|-] [--to DIR] [--dry-run] [--cache-dir DIR \| --no-cache] [--jobs N] [--stdin-control] [--cancel-on-stdin-eof]` | Export / incrementally sync tracks and playlists to a USB root | `result.usb-export.json` |
| `link serve [--input FILE\|-] [--interface NAME\|IP] [--cache-dir DIR \| --no-cache] [--jobs N] [--stdin-control] [--cancel-on-stdin-eof]` | Serve tracks and playlists to players on the DJ Link network (LINK Export) until stopped | `result.link-serve.json` |
| `usb inspect ROOT [--summary] [--cues]` | What an export holds | `result.usb-inspect.json` |
| `usb verify ROOT` | Read an export back and check it | `result.usb-verify.json` |
| `devices list` | External USB/SD volumes and their libraries | `result.devices-list.json` |
| `devices eject MOUNT_POINT` | Eject a listed volume (never forced) | `result.devices-eject.json` |
| `version` | CLI version, pinned rbxport revision, protocol, capabilities | `result.version.json` |

Without `--json` the result is printed for a person on stdout and progress,
warnings and errors go to stderr.

## Output envelope

With `--json`, stdout carries **NDJSON**: one JSON object per line, UTF-8,
flushed per line. Nothing else is written to stdout. Every line has:

| Field | |
| --- | --- |
| `type` | `progress`, `event`, `log`, `result` or `error` |
| `protocol` | `1` |

Every run ends with **exactly one** terminal line, `result` or `error`, and
it is the last line. Readers must ignore unknown `type`s and unknown fields.

```jsonc
{"type":"progress","protocol":2,"command":"usb.export","phase":"analyze","current":3,"total":12,"item":{"index":2,"ref":"t3","title":"Track Three"}}
{"type":"event","protocol":2,"command":"usb.export","event":"track.skipped","data":{"index":5,"ref":null,"path":"/music/gone.mp3","reason":"missing"}}
{"type":"log","protocol":2,"level":"warn","message":"could not store analysis in the cache","target":"rbx_cli::export"}
{"type":"result","protocol":2,"command":"usb.export","data":{ ... }}
{"type":"error","protocol":2,"command":"usb.export","code":"conflict","message":"USB sync conflict: ...","exitCode":1,"details":{ ... }}
```

**progress** — `command`, `phase`, `current`, `total` (0 when unknown),
optional `item` (`index` into the request's `tracks`, `ref`, `title`).
`usb export` phases, in order:

| Phase | `current`/`total` | |
| --- | --- | --- |
| `plan` | 0 / tracks | Reading the request and the device |
| `analyze` | tracks done / tracks | Tags, analysis (cache, device, or generated) and artwork, in parallel; one line per finished track |
| `check` | track index / tracks | rbl-export checks each track (unchanged?) |
| `copy` | track index / tracks | rbl-export copies (or converts) a track's audio |
| `export` | varies | Other rbl-export steps: recovering an interrupted publication (`0/0`), planning (hashing sources whose stamps changed; track index / tracks) |
| `database` | tracks / tracks | Building `export.pdb` and `exportLibrary.db` |
| `verify` | — | Staged verification inside rbl-export; then `0/1` and `1/1` once the published databases are known to read back (see [Result](#result-data)) |
| `publish` | tracks / tracks | Atomic publication of the staged generation, and rbl-export's read-back of it (its `publishing` and `finalizing` stages) |

Progress lines are throttled: a line identical to the previous one (same
`phase`, `current`, `total` and `item`) is written at most every 100 ms —
rbl-export reports every 64 KiB checked and every MiB copied, which
otherwise floods the pipe with repeats. A line that differs in any of those
(the first of a phase, a phase change, the next track) and every line with
`current == total` where `total > 0` is written at once, so no state is lost: a dropped line
is a repeat of one already written. For `check`/`copy`, `current` and
`item.index` are the track's position also on rbl-export's per-file
(byte-level) reports.

**event** — `command`, `event` (dotted name), `data`. Current events:

| Event | `data` |
| --- | --- |
| `track.skipped` | `index`, `ref`, `path`, `reason` (`missing`) |
| `track.warning` | `index`, `ref`, `message` (analysis failed, unreadable artwork, grid ignored…) |

`link serve` adds its own events; see [`link serve`](#link-serve).

**log** — diagnostics (`level`: `error`/`warn`/`info`/`debug`/`trace`,
`message`, `target`). Never needed to interpret a result. The level is
`--log-level`, else `RBX_CLI_LOG` (an `EnvFilter` directive), else `warn`.

**result** — `command` and `data`, the command's result (schemas above).

**error** — `command` (absent when the command line itself was invalid),
`code`, `message`, `exitCode` (the process exit code that follows) and
optional `details`.

## Exit codes and error codes

| Exit | Meaning |
| --- | --- |
| 0 | Success (`result` line) |
| 1 | Failure (`error` line) |
| 2 | Usage error or invalid request (`usage`, `invalid_request`, `unsupported`) |
| 3 | Verification failed (`verification_failed`) |
| 130 | Cancelled (`cancelled`) |

| `code` | |
| --- | --- |
| `usage` | Bad command-line arguments (`details.usage` holds clap's text) |
| `invalid_request` | The request is malformed or inconsistent (message names the field) |
| `unsupported` | The request's `protocol` is newer than this CLI's, or rbxport cannot read a source as audio |
| `not_found` | A path or device does not exist |
| `conflict` | The device's library conflicts with the request; nothing was changed. `details.reason` says why (see [Conflict reasons](#usb.export.conflictReasons)) |
| `device_gone` | The device disappeared while being written |
| `rekordbox_running` | rekordbox is running (it may write the same device); set `options.allowRekordboxRunning` to override |
| `insufficient_space` | The filesystem holding the destination has less free space than the audio to copy (`details.freeBytes`, `details.bytesToCopy`) |
| `verification_failed` | The export did not read back correctly (`details` has the report) |
| `cancelled` | SIGINT/SIGTERM/SIGHUP, Ctrl+C/Ctrl+Break, or a `cancel` line |
| `io` | Other I/O errors |
| `port_unavailable` | `link serve`: a LINK port could not be bound (usually rekordbox, or another LINK application, holds it; the message names the port) |
| `link_down` | `link serve`: the link went down (the interface lost its address, or no device number could be had) |
| `internal` | Anything else, including failures writing `exportLibrary.db`, and an `exportLibrary.db` that `usb inspect`, `usb verify` or rbx-cli's own read-back after an export cannot read. Within `usb export`'s rbl-export step it is a `conflict` instead: `unreadable_library` when the device's existing library cannot be read (nothing was written), `staged_verification_failed` when the new generation did not read back (the device was left as it was, or its previous library restored), `recovery_required` when restoring failed too |

### Conflict reasons

A `conflict` error's `details` (schema `details.conflict.json`; capability
`usb.export.conflictReasons`) tells conflicts apart without reading `message`:

| Field | |
| --- | --- |
| `reason` | Always present; one of the strings below. New reasons may be added: treat an unknown one as `other`. |
| `database` | `deviceLibrary` (`export.pdb`) or `oneLibrary` (`exportLibrary.db`), when the conflict is about one |
| `name` | The track title, playlist or My Tag name rbxport named, when it named one |
| `deviceTrackId` | The device track id rbxport named, when it named one |
| `tracks` | `usb export` only, when rbx-cli can tell: request tracks concerned, each `{ index, ref, deviceId }` (`ref`/`deviceId` null when unknown) |

| `reason` | Meaning | `tracks` |
| --- | --- | --- |
| `device_cues_on_removed_track` | A player added or changed cue points on a track this sync would take off the device (`name` = its title). Keep a playlist that holds it in the request, or delete the track on the device in rekordbox. Cues changed on a track that stays are not a conflict: see [Cues](#cues) and `options.onDeviceChanges`. | — |
| `track_changed_on_device` | A track's metadata changed on the device (`database`, `name` = title) | Listed tracks with that title |
| `playlist_changed_on_device` | A playlist changed on the device (`database`, `name`) | — |
| `my_tags_changed_on_device` | A My Tag (`name`) or a track's My Tags (`deviceTrackId`) changed on the device | — |
| `deleted_on_device` | Tracks or playlists were deleted on the device since the last sync (`database`) | — |
| `device_only_track` | A track only the device has would be lost (`database`, `name`) | — |
| `device_only_playlist` | A playlist only the device has would be lost (`name`) | — |
| `history_references_track` | A track being removed is still in the device's history | — |
| `ownership` | The device belongs to a different (or older, unverified) library | — |
| `identities_changed` | rekordbox changed the device's track identities | — |
| `libraries_disagree` | The device's two existing libraries (`export.pdb`, `exportLibrary.db`) disagree, or cannot tell a track apart (`deviceTrackId` when named) | — |
| `both_roots` | Both `PIONEER` and `.PIONEER` hold a library | — |
| `unreadable_library` | The device's existing database (or its settings) cannot be read, is incomplete or fails its integrity check (`database`); nothing was written | — |
| `unsupported_onelibrary` | `exportLibrary.db` has a schema version rbxport does not support | — |
| `device_changed_during_sync` | Another program changed the device while the export was staging | — |
| `staged_verification_failed` | The new generation did not verify or read back (`database` when rbxport named one): before publication (the device was left as it was), or just after it (the device's previous library was restored) | — |
| `invalid_device_path` | A device library path is invalid or points outside the device | — |
| `inconsistent_device_library` | A device playlist or the history references a track or folder the device library lacks, or its track ids are duplicated or out of range (`deviceTrackId` when named) | — |
| `inconsistent_request` | The tracks/playlists given to rbl-export are inconsistent (duplicate ids or audio paths, two audio paths that are the same file, a missing parent folder) | — |
| `text_too_long` | A track's tags, a playlist name, a color name or a My Tag name is longer than the device's databases can hold (`database`: `deviceLibrary`). Shorten it; nothing was written | — |
| `file_too_large_for_fat32` | A track's audio, or its conversion, is 4 GiB or more and the device is FAT32 (`name` = its title, when named). Format the device as exFAT or leave the track out; nothing was written | Listed tracks with that title |
| `device_analysis_unusable` | A track already on the device has analysis files that are missing or cannot be read safely (`name` = its title). Restore them or re-analyze it in rekordbox; nothing was changed | Listed tracks with that title |
| `recovery_required` | The device holds an interrupted export that must be recovered first, or a published generation failed and restoring the previous library failed too; the next sync (or `usb verify`) recovers it | — |
| `other` | Anything else | — |

rbl-export reports conflicts as text only, so rbx-cli derives `reason`,
`database`, `name` and `deviceTrackId` by matching rbxport's messages (at
the pinned revision) in one place (`src/conflict.rs`, with a test per
message); `tracks` is worked out by rbx-cli from the request, the device's
sync manifest and the files. `message` keeps rbxport's text.

## Cancellation

- **Signals**: SIGINT, SIGTERM and SIGHUP on Unix; Ctrl+C and Ctrl+Break on
  Windows. A second signal exits at once with 130.
- **stdin**: when the request is read from stdin, the rest of stdin is
  watched for control lines (with `--input FILE`, pass `--stdin-control`).
  A line `cancel` or `{"type":"cancel"}` cancels. End of input is not a
  cancellation (a request piped in ends with it). This is the portable way
  for a parent process to cancel on Windows.
- **stdin closing**: with `--cancel-on-stdin-eof` (which implies
  `--stdin-control`), the end of stdin (or a read error) also cancels. When
  the parent process dies, the OS closes its end of the pipe, so the export
  stops instead of running on unattended. The parent must keep stdin open
  for as long as the export runs (with the request on stdin: write it, then
  keep the pipe open). Capability `usb.export.stdinEofCancel`. It is a
  separate flag, rather than the behaviour of `--stdin-control`, because
  "end of input is not a cancellation" is what `--stdin-control` promises.

Cancellation is checked between tracks during analysis, between tracks while
rbl-export copies, and once more before publication. rbl-export stages the
whole new generation (audio, analysis, databases) beside the live one and
publishes it with a journalled, atomic commit: **a cancelled or interrupted
export leaves the previous library on the device intact**. Staged files are
discarded or completed (`rbl_export::recover`) by the next `usb export` or
`usb verify`. The terminal line is an `error` with code `cancelled`; exit 130.

## `usb export`

The request is a JSON document (`--input FILE`, or stdin). It describes the
**whole** desired state of the device: an export is a sync. Unknown fields
are ignored; check `version` capabilities for features.

```jsonc
{
  "protocol": 2,                     // optional; refused if newer than the CLI's
  "destination": "/Volumes/DJ STICK", // optional; `--to` overrides
  "options": {
    "analyze": "missing",            // missing | always | never
    "analysis": { "minBpm": 70, "maxBpm": 180, "highPrecision": true, "detectKey": true },
    "readTags": true,                // fill absent metadata from the file's tags
    "embeddedArtwork": true,         // use the embedded cover when `artwork` is absent
    "convert": "aiff",               // optional: wav | aiff | mp3 (rbxport compatibility conversion)
    "root": "auto",                  // auto | standard (PIONEER) | hidden (.PIONEER); fresh devices only
    "allowRekordboxRunning": false,
    "reuseDeviceAnalysis": true,
    "prune": true,
    "deviceName": "DJ STICK",        // optional
    "onDeviceChanges": "overwrite"   // overwrite | keepDevice
  },
  "tracks": [
    {
      "path": "/music/a.flac",       // required
      "ref": "a",                    // request-local name for playlists
      "id": 1234,                    // optional stable id (1..2^63-1)
      "title": "…", "artist": "…", "album": "…", "genre": "…", "label": "…",
      "key": "Am",                   // rekordbox spelling or Camelot (8A); normalised
      "comment": "…", "bpm": 128.0, "rating": 4, "color": 3,
      "year": 2024, "releaseDate": "2024-05-01", "dateAdded": "2026-10-01", "dateCreated": "…",
      "durationSec": 360, "bitrate": 320, "sampleRate": 44100, "bitDepth": 16, "fileSize": 1234,
      "trackNumber": 2, "discNumber": 1, "playCount": 0, "isrc": "…", "hotCueAutoLoad": true,
      "artwork": "/covers/a.jpg",    // JPEG/PNG; else the embedded cover
      "analysisPath": "/rb/share/…/ANLZ0000.DAT", // existing rekordbox analysis (EXT/2EX beside it)
      "beatGrid": { "anchors": [ { "timeMs": 120.5, "bpm": 128 } ] },
      "cues": [ { "type": "hot", "slot": "A", "timeMs": 120.5, "colorIndex": 3, "comment": "Drop" } ]
    }
  ],
  "playlists": [
    { "name": "Crates", "folder": true, "children": [
      { "name": "Peak", "id": 77, "tracks": ["a", 1] } ] }
  ]
}
```

### Tracks

Only `path` is required. Absent metadata is taken from the file's tags
(`readTags`), then from analysis (`bpm`: the caller grid's first tempo, else
the analysed tempo; `key`: the detected key when `detectKey`;
`durationSec`: the decoded length), else left empty. `dateAdded` defaults to
the date the device already has for the track, else today. `rating` 0–5;
`color` 0 none, 1 pink, 2 red, 3 orange, 4 yellow, 5 green, 6 aqua, 7 blue,
8 purple.

**Identity.** With `id`, a track is the same track across exports wherever
its file moves; without it, its absolute `path` is its identity. The device
id players see (`deviceId` in the result) is kept stable across syncs, as
rbxport does (decks cache artwork and waveforms by it).

**Missing files.** A track whose source is missing and that no earlier export
put on the device is skipped (`track.skipped` event, `status: "skipped"`). A
track the device already holds is **kept as it is**: the sync succeeds (exit
code 0, as rbxport treats it), the device copy, its analysis and its
playlist entries are untouched, and the item has `status: "kept"` with a
`warnings` entry (`tracks.keptExisting` counts them). The same happens when
the source is there but updating the device copy from it failed. A track
whose audio cannot be read, converted or copied while writing is left out of
the export and the rest carries on: `status: "failed"`, a `warnings` entry
with rbxport's reason (`tracks.failed`), exit code 0. Check `status` (or the
counts) rather than the exit code to tell whether every track is current.

### Playlists

A tree in display order. A node is a playlist (`tracks`: `ref` strings or
zero-based indexes into `tracks`) or a folder (`folder: true`, `children`).
`id` (optional, 1..2^63-1) keeps a playlist's device identity across
renames; without it the path of names is the identity (a stable id is
derived from it). A track may be in several playlists or none.

### Options

| Option | Default | |
| --- | --- | --- |
| `analyze` | `missing` | `missing`: `analysisPath` if given, else cache, else device, else generate. `always`: ignore `analysisPath` and device analysis (the cache still applies: same input, same output). `never`: only `analysisPath`; other tracks go without analysis (no waveform/grid on players). |
| `analysis` | 70–180, true, true | rbxport's Analysis Setting dialog: BPM range (40–300), `highPrecision` (beats on kick attacks vs. the onset envelope), `detectKey`. |
| `readTags` | true | |
| `embeddedArtwork` | true | |
| `convert` | — | Convert audio a CDJ cannot play natively (rbxport's compatibility conversion) to WAV/AIFF/MP3 on the device. Sources are never changed. |
| `root` | `auto` | Library root on a device that has none yet; `auto` uses `.PIONEER` when the destination is the mount point of an HFS+ volume (any mounted volume, listed by `devices list` or not), like rekordbox. An existing library keeps its root; both present is a `conflict`. |
| `allowRekordboxRunning` | false | |
| `reuseDeviceAnalysis` | true | See caching. |
| `prune` | true | `false` keeps tracks an earlier export wrote that the request no longer lists (outside any playlist; metadata as on the device). Playlists absent from the request are always removed. |
| `deviceName` | — | The name players show (in `exportLibrary.db`). |
| `onDeviceChanges` | `overwrite` | A track whose cues or beat grid changed on the device since the last sync (e.g. cues saved on a player). `overwrite`: the request's `cues`/`beatGrid` replace the device's, as rbxport's sync does (a track without `cues` keeps the device's cue lists). `keepDevice`: for each such track, the device's cue lists and grid are kept and its `cues`/`beatGrid` ignored (a `warnings` entry says so); everything else is applied. `fail` (protocol 1) was removed: a request that sends it is refused with `invalid_request`. See [Cues](#cues). Capability `usb.export.keepDeviceChanges`. |

**Formats.** Every export writes both the Device Library (`export.pdb`, for
older players) and Device Library Plus / OneLibrary (`exportLibrary.db`), as
rbxport does; rbl-export has no option to write only one, and verification
requires both to agree. A device's own settings, history, My Tags and
content written by other software (e.g. rekordbox) are preserved.

### Result (`data`)

```jsonc
{
  "destination": "/Volumes/DJ STICK", "root": "PIONEER", "dryRun": false,
  "tracks":   { "requested": 12, "exported": 12, "copied": 2, "reused": 10, "skipped": 0, "removed": 1, "kept": 0, "keptExisting": 0, "failed": 0, "deviceChangesKept": 0 },
  "playlists":{ "written": 4, "added": 1, "removed": 0 },
  "analysis": { "generated": 2, "cacheHits": 10, "deviceReuse": 0, "supplied": 0, "none": 0, "failed": 0,
                "cacheMisses": 2, "gridOverrides": 1, "cueOverrides": 12 },
  "bytes":    { "copied": 24000000, "reused": 120000000, "toCopy": 24000000, "free": 3000000000 },
  "analysisFiles": 6, "artworkFiles": 4, "pdbBytes": 172032,
  "verified": true, "cacheDir": "…", "jobs": 3,
  "timings": { "planMs": 20, "analyzeMs": 1400, "exportMs": 2100, "verifyMs": 0, "totalMs": 3800,
               "prepare": { "tagsMs": 90, "cacheMs": 40, "deviceAnalysisMs": 0, "generateMs": 1300, "artworkMs": 60 },
               "buildMs": 30, "exportSetupMs": 400,
               "exportStages": { "checking": 300, "copying": 900, "database": 200, "verifying": 100, "publishing": 200 } },
  "metrics": { "audioBytesRead": 24000000, "analysisBytesRead": 900000, "databaseBytesRead": 350000,
               "metadataLookups": 12, "databaseBuilds": 1, "conversions": 0, "probes": 0 },
  "items": [
    { "index": 0, "ref": "a", "title": "…", "status": "exported", "analysis": "cache",
      "gridOverride": false, "cuesOverride": true, "deviceChangesKept": false, "artwork": true,
      "deviceId": 1, "devicePath": "/Contents/Artist/Album/a.flac",
      "analysisDir": "/PIONEER/USBANLZ/P051/0001470B", "analysisMs": 640, "warnings": [] }
  ]
}
```

`items[].analysis`: `cache`, `generated`, `device`, `supplied`, `none`,
`failed` (exported without analysis; see `warnings`), and with `--dry-run`
`generate`. `status`: `exported`, `skipped` (source missing, not on the device), `kept`
(the device copy was kept because the source was unavailable or the update
failed; `warnings` says which), `failed` (left out: the audio could not be
read, converted or copied; `warnings` has the reason) or `planned`
(`--dry-run`, which also reports `kept` for a missing source the device
holds). `tracks.keptExisting` and `tracks.failed` count them (rbxport's own
counts; `tracks.kept` is unrelated: tracks kept by `prune: false`). Items are
matched to rbxport's report by title and `id`; a `kept` track found only
through that report (a copy kept on an earlier sync) has no `deviceId`,
`devicePath` or `analysisDir`. Capability `usb.export.keptAndFailedItems`.
`items[].deviceChangesKept` (count: `tracks.deviceChangesKept`): with
`onDeviceChanges: keepDevice`, the track's device cues and grid were kept
(with `--dry-run`: would be); `gridOverride`/`cuesOverride` are then false.
After the export both databases are read back and must agree. rbl-export
does this itself after publishing a new generation (inside the export step:
a mismatch rolls the publication back and is a `conflict` error), so rbx-cli
reads them back again only where rbl-export did not — a device rbl-export
found already up to date (nothing published), or a library rewritten
afterwards by `options.deviceName` — and a mismatch there is a
`verification_failed` error. `verified` is `true` either way.

`timings` (all milliseconds): `planMs` (reading the request and the device),
`analyzeMs` (the `analyze` phase), `exportMs` (the rbl-export call: check,
copy, databases, staged verification, publication and its read-back),
`verifyMs` (rbx-cli's own read-back described above; `0` when rbl-export's
covered it — that time is in `exportMs`), `totalMs`. Added, optional
(capability `usb.export.timingBreakdown`):

- `prepare` — the `analyze` phase's per-track work summed over tracks (they
  run in parallel, so sums can exceed `analyzeMs`): `tagsMs`, `cacheMs`
  (analysis cache lookups and stores), `deviceAnalysisMs` (reading analysis
  an earlier export left on the device; only on a cache miss), `generateMs`,
  `artworkMs`.
- `buildMs` — building the track list handed to rbl-export (with
  `prune: false`, including the tracks kept from the device).
- `exportSetupMs` — part of `exportMs` before rbl-export's first progress
  stage (reading the device's databases and analysis, planning). When the
  device was already up to date and no stage was reported, all of
  `exportMs`.
- `exportStages` — part of `exportMs` by rbl-export's own stage name
  (`recovering`, `verifying`, `checking`, `planning`, `copying`,
  `converting`, `database`, `publishing`, `finalizing`): a stage lasts until
  the next one starts. `finalizing` (since rbx-cli 1.13.0 / rbxport 1.13) is
  rbl-export's read-back of the published databases and its sync receipt;
  before, that time was part of `publishing`. Stage names are rbxport's and
  new ones may appear with a new rbxport.

`metrics` (absent for `--dry-run`) are rbl-export's counters for the export
call: `audioBytesRead`, `analysisBytesRead`, `databaseBytesRead`,
`metadataLookups`, `databaseBuilds`, `conversions`, `probes`. `--dry-run`
reports `prepare` only. The same figures are logged at `info` level.

### `--dry-run`

Plans without writing anything (not even recovery of an interrupted export,
nor the cache): per track whether the audio would be copied or reused
(`items[].audio`: `copy`/`reuse`, an estimate from the device's sync
manifest by size and modification time — rbl-export confirms by content),
where analysis would come from (`cache`, `device`, `supplied`, `generate`,
`none`), the bytes to copy and the free space (`bytes.free`). A real export refuses
to start with `insufficient_space` when the estimate exceeds the free space
(not checked with `convert`, whose output size is unknown in advance).

`bytes.free` is the space available on the filesystem holding the
destination, whether the destination is a volume root or any folder: the
volume's figure when the OS lists it (as `devices list` does), else the
filesystem's own (`statvfs` on Unix, the volume's free space on Windows,
asked of the nearest existing ancestor). It is absent only when neither
can be read; the free-space check is then skipped.

## Analysis, caching and performance

Analysis is generated exactly as rbxport's Analyze command does it: decode
to mono (first 30 minutes at most) with rbl-audio, run rbl-analysis with the
`Rbxport` preset adjusted by `options.analysis`, and author `.DAT`, `.EXT`
and `.2EX` with rbl-anlz (grid, PWAV/PWV2–PWV7 waveforms, the measured PWV6
overview, empty cue lists). rbl-export then rewrites each file's `PPTH` for
the device path and adds the cue lists.

**Cache.** Default directory `<platform cache dir>/rbx-cli/analysis`
(`~/.cache` on Linux, `~/Library/Caches` on macOS, `%LOCALAPPDATA%` on
Windows); `--cache-dir` changes it, `--no-cache` disables it. The key is a
SHA-256 over: the canonical source path, size, modification time (ns), a
SHA-256 sample of the file (first, middle and last 64 KiB), the analysis
revision (which rbxport release last changed analysis output; it is not the
rbxport revision, so a bump that leaves analysis alone keeps the cache and
the device's analysis), the analysis settings that change the output (BPM range,
high precision, decode cap) and the cache format version. The value is the
three files **as generated** — never with caller cues or a caller grid — and
the analysed tempo, key and length. A changed file, a moved file, other
settings or another analysis revision is a miss. Entries are written
atomically; there is no eviction (delete the directory to reclaim space).
Derived artwork (80×80 and 240×240 JPEGs) is cached beside it under
`v1/artwork`.

**Device reuse.** On a cache miss (`analyze: missing`,
`reuseDeviceAnalysis`), analysis an earlier rbx-cli export left on the
device is used when the device's sync manifest says the track's source had
the same size and modification time, and rbx-cli's record on the device
(`PIONEER/rbx-cli/analysis.json`) says it was made under the same cache key,
and the sync manifest says rbl-export rendered it with the current transform
version (another rbxport may render analysis files differently).
Its cue lists are stripped and it is put into the cache. Analysis that
carried a caller grid is only reused when the request brings a grid again.

**Parallelism.** Tracks are prepared (tags, cache lookup or analysis,
artwork) on `--jobs` threads (default 3, rbxport's default number of
concurrent analyses; rbl-analysis also runs its own stages in parallel per
track). rbl-export needs every track's analysis bytes before it starts, so
analysis cannot overlap the copy; it runs first, then one rbl-export pass
copies audio (its reader and writer overlap), writes the databases, verifies
the staged generation and publishes it.

**Unchanged audio** is not copied again: rbl-export compares the source's
size and modification time with its manifest and then hashes the source and
the device copy, so a re-export still reads every file once on each side.

## Cues

`cues` absent (field missing) and `cues: []` mean different things:

| Request | Effect on the device |
| --- | --- |
| field absent | **Keep** the cues the device holds for the track: the cue lists in its analysis files are carried into the new files, and `exportLibrary.db`'s cue rows are preserved by rbl-export. A first export has none. |
| `[]` | Clear all cues. |
| `[ … ]` | Replace with exactly these. |

A cue: `type` `hot` (with `slot` `A`–`P`; players show A–H, newer ones up
to P) or `memory` (no `slot`); `timeMs` (fractions are rounded; the format
holds whole milliseconds); `loopEndMs` makes it a loop (optionally
`loopNumerator`/`loopDenominator` for a beat loop's length, `activeLoop`);
`comment` is the name; colour: `color` 0–8 for memory cues (as track
colours), `colorIndex` 0–64 for hot cues (the players' hot cue palette; 0 is
the slot's default). Hot cues A–C and memory cues go to the `.DAT` lists
too; all go to the `.EXT` extended lists and `exportLibrary.db`.

Cues never affect the analysis cache: they are applied at export time.

**Cues saved on a player.** When a DJ stores memory (or hot) cues on the
stick, the player changes the track's analysis files on the device. On the
next export:

- with `cues` **absent**, those cues are kept (the device's cue lists are
  carried over), so a routine sync does not lose them;
- with `cues` **given** and `options.onDeviceChanges: "overwrite"` (the
  default), the request's cues replace the device's: the library wins, as
  in rbxport's sync. Read what a player saved with `usb inspect --cues`
  and merge it into the caller's data first if it must survive;
- with `options.onDeviceChanges: "keepDevice"`, a track whose analysis
  files on the device changed since the last sync keeps the device's cue
  lists **and** beat grid (`PCOB`/`PCO2`, `PQTZ`/`PQT2`; waveforms and
  everything else come from the cache as usual) and its `cues`/`beatGrid`
  are ignored; `exportLibrary.db`'s cue rows for it are preserved too.
  Other tracks get the request's cues, and the export succeeds. "Changed"
  means a file differs from what the last sync wrote (rbl-export records a
  hash of each), so the device wins only for this sync: once written, the
  next sync applies the request's `cues`/`beatGrid` (or the analysed grid)
  again unless the device changes again. Import what you want to keep
  (`usb inspect --cues`) before then.

One case still refuses: a player added cues to a track the sync would take
off the device (`conflict`, `device_cues_on_removed_track`).

## Beat grids

`beatGrid` replaces the analysed grid. Exactly one of:

- `beats`: every beat, in time order: `{ "timeMs": 10.5, "bpm": 128.0, "beatNumber": 1 }`.
  `beatNumber` (1–4, 1 = downbeat) defaults to one after the previous beat's.
- `anchors`: tempo anchors in time order, each `{ "timeMs", "bpm", "beatNumber" = 1 }`.
  Each anchor starts a constant-tempo stretch up to the next anchor (or the
  end of the track); beats are also extended back from the first anchor to
  0 ms. Variable tempo is a list of anchors. Needs the track's length
  (`durationSec`, or analysis).

Only the grid section is replaced (`PQTZ` in the `.DAT`; an `.EXT`'s
extended grid `PQT2`, which describes the old beats, is emptied, as
rbxport's grid editor does). Waveforms stay from the cache; nothing is
decoded again. `bpm` ≤ 655.35 (the format's limit). A track without
analysis (`analyze: never` and no `analysisPath`) gets no grid
(`track.warning`).

## `link serve`

Serves a library to CDJ/XDJ players on the same network the way rekordbox's
**LINK Export** does: players browse it from their own screens (the
database server), load tracks, and read the audio over NFS. Built on
rbxport's `rbl-link`, which joins the link as `rekordbox` (keep-alive and
status packets, device number negotiation), answers the remote-database
protocol and serves a read-only NFSv2 tree (portmap on UDP 50111, NFS on
2049, the port-query service on TCP 12523). Runs until stopped.

```
rbx-cli --json link serve --input library.json [--interface en0|192.168.1.10] [--cancel-on-stdin-eof]
```

**Request** (`schema/request.link-serve.json`): `protocol`, `options`,
`tracks` and `playlists`. Tracks and playlists have the `usb export` shapes
and validation. Differences from `usb export`:

- `tracks[].cues`: absent means no cues (there is no device to keep cues
  from); `beatGrid` replaces the analysed grid as in `usb export`.
- `tracks[].id` and `playlists[].id` are accepted but not used: players see
  track ids 1, 2, … in request order (reported as `items[].trackId` and in
  `player.loaded`) and playlist ids in display order.
- A track whose file is missing is left out (`track.skipped`) and dropped
  from its playlists.
- `options`: `analyze`, `analysis`, `readTags`, `embeddedArtwork` as in
  `usb export`, and `allowRekordboxRunning` (default false: a running
  rekordbox is refused with `rekordbox_running`, since it holds the LINK
  ports).

Analysis uses the same cache as `usb export` (same key: file content and
analyser settings), so tracks exported or served before are not analysed
again. It is done up front, before the server starts.

**Interface**: `--interface` names the network interface the players are on
(its OS name or its IPv4 address; USB-cable all-in-one units appear as an
interface of their own, often with a 169.254.x.x address). Without it, the
only interface is used, else the first the OS lists (with a `warn` log). An
unknown name is `not_found`, with `details.interfaces` listing the
candidates. Capability `link.serve.interface`.

**What players can read**: only the request's audio files. Each track is
linked under a private folder of two path components and that path is what
players are given, so nothing else on the computer resolves over NFS: on
Unix a symlink at `/tmp/rbx-cli-link-XXXX/<trackId>.<ext>`; on Windows a
hard link (else a symlink) at `<drive>:\rbx-cli-link-XXXX\<trackId>.<ext>`
on the track's own volume. The folder is removed when the server stops.
Where no link can be made for a track (on Windows: a volume root that is not
writable, a filesystem without hard links such as FAT32/exFAT, or a network
path), that track is served from where it is, and rbl-link (like rekordbox,
which exports the whole disk) then lets players read anything under its
first three path components (e.g. `C:/Users/me/Music`); one `link.warning`
event with `reason: "foldersExposed"`, before `link.started`, says so.

**Stopping**: SIGINT/SIGTERM/SIGHUP or Ctrl+C, a `cancel` line on stdin
(request on stdin, or `--stdin-control`), or the end of stdin with
`--cancel-on-stdin-eof`. Stopping is the normal end: the server unbinds
and the command ends with a `result` (exit 0). A cancellation while
analysing still ends with `cancelled` (exit 130).

Progress phases: `analyze` (as `usb export`), `library` (building the
served library). Events:

| Event | `data` |
| --- | --- |
| `track.skipped`, `track.warning` | As `usb export` |
| `link.warning` | `reason` (`foldersExposed`), `message` |
| `link.started` | `interface` (`name`, `address`, `netmask`), `ports` (`announce`, `status`, `query`, `database`, `portmap`), `tracks`, `playlists`. The server is bound; nothing is announced until a player or mixer is heard |
| `link.state` | `state`: `waiting` (for a player), `joining`, `up` (with `number`, our device number), `down` (with `problem`; the command then ends with `link_down`) |
| `player.found` | `number`, `name` (model), `address`, `kind` (`player`, `mixer`, `allInOne`, `rekordbox`, `other:N`) |
| `player.lost` | `number` |
| `player.mounted` | `address`: a player mounted the library (it can now load tracks) |
| `player.loaded` | `number`, `trackId`, `index`, `ref`: a player loaded one of our tracks |
| `link.unsupportedCommand` | `transaction`, `kind` (`0x....`), `player`: a database request rbl-link does not answer |
| `link.stopped` | `{}` |

**Result** (`schema/result.link-serve.json`): `interface`, `served`,
`skipped`, `playlists`, `playersSeen` (device numbers), `uptimeMs`, `items`
(per requested track: `index`, `ref`, `title`, `status` `served`/`skipped`,
`trackId`, `analysis` (as `usb export`), `gridOverride`, `artwork`,
`warnings`).

Not (yet) supported: live updates of the library while serving, and
converting formats a player cannot read (FLAC/ALAC on older players) — the
file is served as it is.

Capabilities: `link.serve`, `link.serve.interface`, `link.serve.analysis`,
`link.serve.cues`, `link.serve.artwork`, `link.serve.stdinCancel`,
`link.serve.stdinEofCancel`.

## `usb inspect`

`usb inspect ROOT [--summary] [--cues]` reads both databases (never writes)
and returns `destination`, `root`, `databases` (`deviceLibrary`,
`oneLibrary`), `ours` (written by rbx-cli/rbxport) and `written`,
`deviceName`, counts (`trackCount`, `playlistCount`, `historyCount`), and
unless `--summary`, `tracks` (device `id`, metadata, `bpm`, `path`,
`analysisPath`, `durationSec`, `dateAdded`, `source`/`sourceId` from the sync
manifest) and `playlists` (`id`, `parentId`, `name`, `folder`, `trackIds`).
`--cues` adds each track's `cues` (in the request's cue shape, read from the
`.EXT` extended list — including cues a player saved) and `beats` (grid size).
A device without a library is not an error: `root` is absent and counts are 0.

## `usb verify`

`usb verify ROOT` completes or discards an interrupted export first (the
only write it may make), then reads both databases and every referenced
audio and analysis file with rbxport's independent parser. `data`: `ok`,
`parsed`, `tracks`, `playlists`, `playlistEntries`, `audioPresent`,
`analysisPresent`, `overviewWaveforms`, `detailWaveforms`, `beatGrids`,
`hotCues`, `memoryCues`, `missingAudio`, `errors`. Problems are an `error`
with code `verification_failed` (exit 3) whose `details` is the same object.

## Devices

`devices list` → `{ "devices": [ { name, mountPoint, totalBytes, freeBytes,
fileSystem, removable, volumeId, export?: { tracks, playlists, ours, written } } ] }`.

Only volumes the OS confirms as physical external storage are listed (since
1.13.0, rbxport 1.13): USB and SD/MMC media, and on macOS also Thunderbolt
and FireWire. Internal drives, network shares (NAS, SMB/NFS) and WSL `drvfs`
mounts such as `/mnt/c` are not listed, nor ejectable here; `usb export --to
<path>` still works for them. `export` is absent when the volume holds no
library, when an interrupted export on it still has to be recovered, and
also when it cannot be read right now: busy (another process, such as an
export in progress, holds its lease), access denied, or unreadable.

`devices eject MOUNT_POINT` asks the OS to eject a volume that `devices
list` shows (never forced; any other path is `not_found`) →
`{ mountPoint, ejected: true }`.

## `version`

`{ name, version, protocol, rbxportRev, rbxportVersion, rbxportRepository, capabilities: [..], target }`.
`rbxportRev` is the exact rbxport commit the `rbl-*` crates are built from;
`rbxportVersion` (added in 1.13.0) is the rbxport release that commit is
tagged as (e.g. `1.13.0`).
Capabilities are stable strings (`usb.export`, `usb.export.cues`,
`usb.export.beatGrid.anchors`, `usb.export.analysisCache`, …); test for them
rather than comparing versions. Added in 0.1.1: `usb.export.conflictReasons`
(`details.reason` on `conflict` errors), `usb.export.stdinEofCancel`
(`--cancel-on-stdin-eof`) and `usb.export.keepDeviceChanges`
(`options.onDeviceChanges`). Added in protocol 2: `usb.export.keptAndFailedItems`,
and the `link.serve*` capabilities with the `link serve` command; later
`usb.export.timingBreakdown` (`timings.prepare`, `buildMs`,
`exportSetupMs`, `exportStages`, and `metrics`).

## Versioning policy

- rbx-cli's own version follows rbxport's: rbx-cli X.Y.Z is built on
  rbxport vX.Y; Z counts rbx-cli's own releases on that base and resets to 0
  when moving to a new rbxport minor (0.3.0 was followed by 1.13.0, built on
  rbxport v1.13.0). Compatibility for callers is signalled by `protocol` and
  the capabilities, not by the version number. The exact upstream commit is
  `rbxportRev` in `version`.
- `protocol` (envelope and request/result shapes) is an integer, currently
  **2**, carried on every line and in `version`.
- **Additive** changes keep the number: new optional request fields, new
  result fields, new event names, new progress phases, new error codes, new
  commands, new capabilities. Readers must ignore what they do not know.
- **Breaking** changes bump it: removing or renaming a field, changing a
  type or a meaning, removing a command, changing an exit code.
- A request with a `protocol` newer than the CLI's is refused
  (`unsupported`); an older one is served.
- Later phases add a long-running `serve` mode (JSON-RPC over stdio) whose
  notifications reuse these envelopes (`progress`, `event`, `log`) and whose
  responses carry the same `result`/`error` payloads.

## Changes in protocol 2

Built on rbxport 1.10, whose sync no longer refuses where protocol 1 did.
Callers that sent protocol 1 requests must review these:

- `options.onDeviceChanges`: `fail` (the old default) is **removed** and
  refused with `invalid_request`; the default is now `overwrite`, so cues and
  grids a player saved are replaced by the request's instead of refusing.
  `keepDevice` is unchanged.
- `conflict` reasons `cues_or_grid_changed_on_device` and
  `onelibrary_cues_changed_on_device` are **removed** (rbxport no longer
  raises them); `device_cues_on_removed_track` covers the one remaining
  cue guard.
- `conflict` reason `source_unavailable` is **removed**: a missing source for
  a track the device holds no longer fails the sync; the device copy is kept
  (`items[].status: "kept"`, exit code 0).
- `items[].status` gains `kept` and `failed`; `tracks` gains `keptExisting`
  and `failed`. A sync with `failed` tracks still exits 0.
- Every envelope carries `"protocol": 2`.
