// SPDX-License-Identifier: GPL-2.0-or-later
//! Machine-readable reasons for `conflict` errors.
//!
//! rbl-export reports every conflict as `ExportError::Conflict(String)`, an
//! English sentence with no structured kind. This module is the one place
//! that turns that text into a stable [`ConflictReason`] (plus the names
//! rbxport put in the sentence), so callers never parse messages. The
//! patterns follow rbl-export at the pinned `RBXPORT_REV`; the tests below
//! pin each one, and anything unrecognised is [`ConflictReason::Other`].

use schemars::JsonSchema;
use serde::Serialize;

/// Why the device's library conflicts with the request. Stable snake_case
/// strings; new reasons may be added, so treat unknown ones as `other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConflictReason {
    /// A player added or changed cue points on a track that this sync would
    /// take off the device (`name` = its title). Keep a playlist that holds
    /// it in the request, or delete the track on the device in rekordbox.
    /// (Cues a player changed on a track that stays are not a conflict: see
    /// `options.onDeviceChanges`.)
    DeviceCuesOnRemovedTrack,
    /// A track's metadata changed on the device since the last sync.
    TrackChangedOnDevice,
    /// A playlist changed on the device since the last sync.
    PlaylistChangedOnDevice,
    /// My Tags (or a track's My Tags) changed on the device.
    MyTagsChangedOnDevice,
    /// Tracks or playlists were deleted on the device since the last sync.
    DeletedOnDevice,
    /// A track only the device has (not from an earlier sync) would be lost.
    DeviceOnlyTrack,
    /// A playlist only the device has would be lost.
    DeviceOnlyPlaylist,
    /// A track being removed is still referenced by the device's history.
    HistoryReferencesTrack,
    /// The device belongs to a different (or older, unverified) library.
    Ownership,
    /// rekordbox changed the device's track identities since the last sync.
    IdentitiesChanged,
    /// The device's two existing libraries (`export.pdb`,
    /// `exportLibrary.db`) disagree.
    LibrariesDisagree,
    /// Both `PIONEER` and `.PIONEER` hold a library.
    BothRoots,
    /// The device's existing database (or its settings) cannot be read, is
    /// incomplete or fails its integrity check; nothing was written.
    UnreadableLibrary,
    /// `exportLibrary.db` has a schema version rbxport does not support.
    UnsupportedOnelibrary,
    /// Another program changed the device while the export was staging.
    DeviceChangedDuringSync,
    /// The new generation did not verify or read back: before publication
    /// (the device was left as it was) or just after it (the previous
    /// library was restored).
    StagedVerificationFailed,
    /// A device library path is invalid or points outside the device.
    InvalidDevicePath,
    /// The device library is internally inconsistent (a playlist or the
    /// history references a track or folder it does not have).
    InconsistentDeviceLibrary,
    /// The tracks/playlists handed to rbl-export are inconsistent
    /// (duplicate ids or paths, a missing parent folder).
    InconsistentRequest,
    /// A name or text is longer than the device's databases can hold (a
    /// track's tags, a playlist, color or My Tag name). Shorten it and sync
    /// again; nothing was written.
    TextTooLong,
    /// A track's audio (or its conversion) is 4 GiB or more and the device
    /// is FAT32 (`name` = its title, when rbxport named one). Format the
    /// device as exFAT or leave the track out; nothing was written.
    FileTooLargeForFat32,
    /// A track already on the device has analysis files that are missing or
    /// cannot be read safely. Restore them or re-analyze the track in
    /// rekordbox; nothing was changed.
    DeviceAnalysisUnusable,
    /// The device holds an interrupted export that has to be recovered
    /// first, or a published generation failed and restoring the previous
    /// library failed too. The next sync (or `usb verify`) recovers it.
    RecoveryRequired,
    /// Anything not recognised above.
    Other,
}

/// Which of the device's databases a conflict is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Database {
    /// `export.pdb`.
    DeviceLibrary,
    /// `exportLibrary.db`.
    OneLibrary,
}

/// A request track a conflict concerns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConflictTrack {
    /// Zero-based index into the request's `tracks`.
    pub index: usize,
    /// The track's `ref` from the request, when it had one.
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    /// The track's id on the device (from the last sync), when known.
    pub device_id: Option<u32>,
}

/// `details` of a `conflict` error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConflictDetails {
    pub reason: ConflictReason,
    /// The database rbxport named, when it named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<Database>,
    /// The track title, playlist or My Tag name rbxport named, when it
    /// named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The device track id rbxport named, when it named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_track_id: Option<u32>,
    /// Request tracks concerned, when rbx-cli can tell (`usb export` only):
    /// for `device_cues_on_removed_track`, `track_changed_on_device`,
    /// `file_too_large_for_fat32` and `device_analysis_unusable`, the listed
    /// tracks with the title rbxport named.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<ConflictTrack>,
}

impl ConflictDetails {
    /// `exportLibrary.db` could not be read (`ExportError::OneLibraryRead`):
    /// the device's own before anything was written (`staged: false`,
    /// `unreadable_library`), or the staged generation rbl-export was
    /// checking before publishing it (`staged: true`,
    /// `staged_verification_failed`; the device was left as it was).
    #[must_use]
    pub fn one_library_read(staged: bool) -> Self {
        Self {
            reason: if staged {
                ConflictReason::StagedVerificationFailed
            } else {
                ConflictReason::UnreadableLibrary
            },
            database: Some(Database::OneLibrary),
            name: None,
            device_track_id: None,
            tracks: Vec::new(),
        }
    }

    #[must_use]
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

/// The text between the first `open` and the last `close` after it.
fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].rfind(close)? + start;
    Some(&text[start..end])
}

/// `Device Library: …` / `OneLibrary …` at the start of a message.
fn database_prefix(message: &str) -> Option<Database> {
    if message.starts_with("Device Library") {
        Some(Database::DeviceLibrary)
    } else if message.starts_with("OneLibrary") {
        Some(Database::OneLibrary)
    } else {
        None
    }
}

/// Classifies an `ExportError::Publication`: the new generation was
/// published but did not check out afterwards. The device's previous
/// library was put back (`staged_verification_failed`, or what the cause
/// says when it is a more specific conflict), or putting it back failed too
/// and the device needs recovery (`recovery_required`; the next sync or
/// `usb verify` recovers it). Never a reason about the library the device
/// held before.
#[must_use]
pub fn classify_publication(error: &rbl_export::PublicationError) -> ConflictDetails {
    use rbl_export::PublicationError as P;
    use ConflictReason as R;
    let mut details = ConflictDetails {
        reason: R::RecoveryRequired,
        database: None,
        name: None,
        device_track_id: None,
        tracks: Vec::new(),
    };
    match error {
        P::CommitRecoveryRequired { .. } | P::VerificationRecoveryRequired { .. } => {}
        P::PreviousLibraryRestored(cause) => {
            if let rbl_export::ExportError::Conflict(message) = cause.as_ref() {
                details = classify(message);
            }
            if matches!(
                details.reason,
                R::UnreadableLibrary | R::UnsupportedOnelibrary | R::RecoveryRequired | R::Other
            ) {
                details.reason = R::StagedVerificationFailed;
            }
            if matches!(cause.as_ref(), rbl_export::ExportError::OneLibraryRead(_)) {
                details.database = Some(Database::OneLibrary);
            }
        }
    }
    details
}

/// Classifies the text of an `ExportError::Conflict` (without the
/// `USB sync conflict: ` prefix of its `Display`).
#[must_use]
#[allow(clippy::too_many_lines, reason = "one arm per rbl-export message")]
pub fn classify(message: &str) -> ConflictDetails {
    use ConflictReason as R;
    let mut details = ConflictDetails {
        reason: R::Other,
        database: None,
        name: None,
        device_track_id: None,
        tracks: Vec::new(),
    };
    let quoted = |open: &str, close: &str| between(message, open, close).map(str::to_owned);
    let has = |needle: &str| message.contains(needle);

    // Wraps the reason the stick could not be read; checked first so that
    // reason's own words do not classify it.
    if message.starts_with("This USB's library could not be checked for My Tag names") {
        details.reason = R::UnreadableLibrary;
        details.database = if has("exportLibrary.db") {
            Some(Database::OneLibrary)
        } else if has("export.pdb") || has("exportExt.pdb") {
            Some(Database::DeviceLibrary)
        } else {
            None
        };
    } else if has("FAT32 stick holds no file of") {
        details.reason = R::FileTooLargeForFat32;
        details.name = message
            .strip_prefix('\'')
            .and_then(|rest| {
                rest.split_once("' is ")
                    .or_else(|| rest.split_once("' would be "))
            })
            .map(|(title, _)| title.to_owned());
    } else if has("than export.pdb can hold") || has("has a name too long for exportExt.pdb") {
        details.reason = R::TextTooLong;
        details.database = Some(Database::DeviceLibrary);
    } else if message.starts_with("USB track '")
        && has("Restore its analysis files or re-analyze the track")
    {
        details.reason = R::DeviceAnalysisUnusable;
        details.name = message.strip_prefix("USB track '").and_then(|rest| {
            rest.split_once("' has analysis files")
                .or_else(|| rest.split_once("' is missing its analysis"))
                .map(|(title, _)| title.to_owned())
        });
    } else if has("an interrupted export that must be recovered before")
        || message.starts_with("This USB requires recovery before")
    {
        details.reason = R::RecoveryRequired;
    } else if has("has cue points added or changed on a player, and this sync would take it off") {
        details.reason = R::DeviceCuesOnRemovedTrack;
        details.name = message
            .strip_prefix('\'')
            .and_then(|rest| rest.split_once("' has cue points"))
            .map(|(title, _)| title.to_owned());
    } else if has(": playlist '") && has("' changed on the USB") {
        details.reason = R::PlaylistChangedOnDevice;
        details.database = database_prefix(message);
        details.name = quoted(": playlist '", "' changed on the USB");
    } else if has(": device-only track '") && has("' would be lost") {
        details.reason = R::DeviceOnlyTrack;
        details.database = database_prefix(message);
        details.name = quoted(": device-only track '", "' would be lost");
    } else if message.starts_with("Device-only playlist '") {
        details.reason = R::DeviceOnlyPlaylist;
        details.name = quoted("Device-only playlist '", "' would be lost");
    } else if message.starts_with("My Tag '") {
        details.reason = R::MyTagsChangedOnDevice;
        details.name = quoted("My Tag '", "' changed on the USB");
    } else if let Some(id) = message.strip_prefix("My Tags changed on USB track ") {
        details.reason = R::MyTagsChangedOnDevice;
        details.device_track_id = id.trim().parse().ok();
    } else if database_prefix(message).is_some() && has(": '") && has("' changed on the USB") {
        details.reason = R::TrackChangedOnDevice;
        details.database = database_prefix(message);
        details.name = quoted(": '", "' changed on the USB");
    } else if has("contains device-side deletions") {
        details.reason = R::DeletedOnDevice;
        details.database = database_prefix(message);
    } else if has("still referenced by USB history") {
        details.reason = R::HistoryReferencesTrack;
    } else if has("belongs to a different or older unverified master library")
        || has("sync owner differs from its last export")
    {
        details.reason = R::Ownership;
    } else if has("changed the device track identities") {
        details.reason = R::IdentitiesChanged;
    } else if has("two existing device libraries disagree")
        || has("two libraries differ")
        || message.starts_with("The USB's two libraries")
    {
        details.reason = R::LibrariesDisagree;
        details.device_track_id = ["Device Library track ", "for track ID "]
            .iter()
            .find_map(|marker| message.split_once(marker))
            .and_then(|(_, rest)| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            });
    } else if has("Both PIONEER and .PIONEER") {
        details.reason = R::BothRoots;
    } else if message.starts_with("Cannot read Device Library")
        || message.starts_with("Invalid Device Library")
        || message.starts_with("The Device Library's category, sort or column settings")
        || message.starts_with("The Device Library's color settings")
    {
        details.reason = R::UnreadableLibrary;
        details.database = Some(Database::DeviceLibrary);
    } else if message.starts_with("OneLibrary integrity check failed")
        || message.starts_with("The device's OneLibrary catalog is incomplete")
    {
        details.reason = R::UnreadableLibrary;
        details.database = Some(Database::OneLibrary);
    } else if message.starts_with("Unsupported OneLibrary schema") {
        details.reason = R::UnsupportedOnelibrary;
        details.database = Some(Database::OneLibrary);
    } else if has("The device changed during sync") {
        details.reason = R::DeviceChangedDuringSync;
    } else if message.starts_with("Staged export did not verify")
        || has("export did not verify")
        || has("generation did not verify")
    {
        details.reason = R::StagedVerificationFailed;
    } else if message.starts_with("Invalid device-relative path") || has("points outside the USB") {
        details.reason = R::InvalidDevicePath;
    } else if let Some(id) =
        message.strip_prefix("Device playlist/history references missing track ")
    {
        details.reason = R::InconsistentDeviceLibrary;
        details.device_track_id = id.trim().parse().ok();
    } else if [
        "Missing device playlist ancestor",
        "Unresolved device playlist track",
        "Missing USB track metadata",
        "Missing track in existing playlist",
        "A USB catalog contains duplicate track IDs",
        "A USB playlist or history refers to a missing track",
        "USB track IDs exceed the database range",
        "USB history IDs exceed the database range",
    ]
    .iter()
    .any(|m| message.starts_with(m))
    {
        details.reason = R::InconsistentDeviceLibrary;
    } else if message.starts_with("Missing parent folder for '") {
        details.reason = R::InconsistentRequest;
        details.name = quoted("Missing parent folder for '", "'");
    } else if [
        "Duplicate source playlist ID",
        "Ambiguous playlist identity",
        "Duplicate tracks or invalid playlist membership",
        "Conversion would create duplicate audio path",
        "Two exported audio paths point to the same file",
    ]
    .iter()
    .any(|m| message.starts_with(m))
    {
        details.reason = R::InconsistentRequest;
    }
    details
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::{classify, ConflictReason as R, Database as D};

    /// Message, reason, database, name, device track id.
    type Case = (
        &'static str,
        R,
        Option<D>,
        Option<&'static str>,
        Option<u32>,
    );

    /// rbl-export's `ExportError::Conflict` texts at the pinned revision,
    /// formatted as it formats them (placeholders filled with sample
    /// values), with what each must classify as. A few older texts stay
    /// as regression cases; texts not matched classify as `other`.
    #[test]
    fn rbl_export_messages_are_classified() {
        let cases: &[Case] = &[
            ("'It's A' has cue points added or changed on a player, and this sync would take it off the USB. Keep a playlist that holds it in the sync, or delete the track from the USB in rekordbox, then sync again.", R::DeviceCuesOnRemovedTrack, None, Some("It's A"), None),
            ("The export did not verify, so the USB was left as it was: bad", R::StagedVerificationFailed, None, None, None),
            ("This device's two libraries differ; a full export would overwrite a device-only edit. Nothing was changed.", R::LibrariesDisagree, None, None, None),
            ("The device's sync owner differs from its last export. Nothing was changed.", R::Ownership, None, None, None),
            ("Device Library: 'It's On' changed on the USB. Import its changes before syncing.", R::TrackChangedOnDevice, Some(D::DeviceLibrary), Some("It's On"), None),
            ("OneLibrary: 'Track' changed on the USB. Import its changes before syncing.", R::TrackChangedOnDevice, Some(D::OneLibrary), Some("Track"), None),
            ("OneLibrary: device-only track 'Solo' would be lost", R::DeviceOnlyTrack, Some(D::OneLibrary), Some("Solo"), None),
            ("Device Library: playlist 'Peak' changed on the USB. Import or reconcile it before syncing.", R::PlaylistChangedOnDevice, Some(D::DeviceLibrary), Some("Peak"), None),
            ("Device-only playlist 'Gig' would be lost", R::DeviceOnlyPlaylist, None, Some("Gig"), None),
            ("OneLibrary contains device-side deletions. Reconcile them before syncing.", R::DeletedOnDevice, Some(D::OneLibrary), None, None),
            ("My Tag 'Warm up' changed on the USB", R::MyTagsChangedOnDevice, None, Some("Warm up"), None),
            ("My Tags changed on USB track 12", R::MyTagsChangedOnDevice, None, None, Some(12)),
            ("A track being removed is still referenced by USB history. Import and clear that history in rekordbox first.", R::HistoryReferencesTrack, None, None, None),
            ("This USB belongs to a different or older unverified master library. Import its contents in rekordbox before changing its ownership.", R::Ownership, None, None, None),
            ("rekordbox changed the device track identities. Reconcile this device before reusing its previous selection.", R::IdentitiesChanged, None, None, None),
            ("The two existing device libraries disagree. Reconcile them in rekordbox before their first sync here.", R::LibrariesDisagree, None, None, None),
            ("Both PIONEER and .PIONEER contain libraries. Reconcile them before syncing.", R::BothRoots, None, None, None),
            ("Cannot read Device Library: bad page", R::UnreadableLibrary, Some(D::DeviceLibrary), None, None),
            ("Invalid Device Library: bad page", R::UnreadableLibrary, Some(D::DeviceLibrary), None, None),
            ("OneLibrary integrity check failed: row 3 missing", R::UnreadableLibrary, Some(D::OneLibrary), None, None),
            ("Unsupported OneLibrary schema 9.9.9; the device was left unchanged.", R::UnsupportedOnelibrary, Some(D::OneLibrary), None, None),
            ("The device changed during sync. Close other writers and retry.", R::DeviceChangedDuringSync, None, None, None),
            ("Staged export did not verify: []; bad", R::StagedVerificationFailed, None, None, None),
            ("Invalid device-relative path", R::InvalidDevicePath, None, None, None),
            ("A device file points outside the USB", R::InvalidDevicePath, None, None, None),
            ("Device playlist/history references missing track 7", R::InconsistentDeviceLibrary, None, None, Some(7)),
            ("Missing device playlist ancestor", R::InconsistentDeviceLibrary, None, None, None),
            ("Unresolved device playlist track", R::InconsistentDeviceLibrary, None, None, None),
            ("Missing USB track metadata", R::InconsistentDeviceLibrary, None, None, None),
            ("Missing track in existing playlist", R::InconsistentDeviceLibrary, None, None, None),
            ("Duplicate source playlist ID", R::InconsistentRequest, None, None, None),
            ("Ambiguous playlist identity", R::InconsistentRequest, None, None, None),
            ("Missing parent folder for 'Crates'", R::InconsistentRequest, None, Some("Crates"), None),
            ("Duplicate tracks or invalid playlist membership", R::InconsistentRequest, None, None, None),
            ("Conversion would create duplicate audio path: /Contents/a.wav", R::InconsistentRequest, None, None, None),
            ("'Long Mix' is 4294967296 bytes once converted, and a FAT32 stick holds no file of 4294967296 bytes or more (4 GiB). Nothing more was written. Format the stick as exFAT or leave the track out of the sync.", R::FileTooLargeForFat32, None, Some("Long Mix"), None),
            ("'Long Mix' would be 4294967296 bytes or more once converted, and a FAT32 stick holds no file of 4294967296 bytes or more (4 GiB). Nothing more was written. Format the stick as exFAT or leave the track out of the sync.", R::FileTooLargeForFat32, None, Some("Long Mix"), None),
            ("'Long Mix' is 5000000000 bytes, and a FAT32 stick holds no file of 4294967296 bytes or more (4 GiB). Nothing was written. Format the stick as exFAT or leave the track out of the sync. One more track is over it too.", R::FileTooLargeForFat32, None, Some("Long Mix"), None),
            ("'Track' has more text in its title, comment and other tags than export.pdb can hold for one track (9000 bytes; at most 8000). Shorten them and sync again; the USB was left as it was.", R::TextTooLong, Some(D::DeviceLibrary), None, None),
            ("The playlist name 'Very long…' is longer than export.pdb can hold (900 bytes; at most 800). Shorten it and sync again; the USB was left as it was.", R::TextTooLong, Some(D::DeviceLibrary), None, None),
            ("Color 3's name is longer than export.pdb can hold (90 bytes; at most 80). Shorten it and sync again; no database was published.", R::TextTooLong, Some(D::DeviceLibrary), None, None),
            ("The My Tag 'Long…' has a name too long for exportExt.pdb (300 UTF-16 units; at most 216 for plain ASCII, 108 otherwise). Shorten it in rekordbox or RBXport and sync again; this sync changed nothing on the USB.", R::TextTooLong, Some(D::DeviceLibrary), None, None),
            ("USB track 'Kept' has analysis files that could not be read safely. Restore its analysis files or re-analyze the track in rekordbox before retrying. The USB was left unchanged.", R::DeviceAnalysisUnusable, None, Some("Kept"), None),
            ("USB track 'Kept' is missing its analysis DAT but still has companion files. Restore its analysis files or re-analyze the track in rekordbox before retrying. The USB was left unchanged.", R::DeviceAnalysisUnusable, None, Some("Kept"), None),
            ("The device has an interrupted export that must be recovered before its cues can be read.", R::RecoveryRequired, None, None, None),
            ("The device has an interrupted export that must be recovered before its colour names can be read.", R::RecoveryRequired, None, None, None),
            ("This USB requires recovery before its space can be estimated. Sync it to recover.", R::RecoveryRequired, None, None, None),
            ("The USB's two libraries, export.pdb and exportLibrary.db, differ on the file path of track 'X', so this first sync stopped before changing anything. Include that track in this sync if it is in your library, or delete it from the USB in rekordbox, then sync again.", R::LibrariesDisagree, None, None, None),
            ("The USB's two libraries, export.pdb and exportLibrary.db, point to different audio paths for track ID 12, so this first sync stopped before changing anything. Reconcile the two device libraries in rekordbox before syncing again.", R::LibrariesDisagree, None, None, Some(12)),
            ("The USB's two libraries cannot uniquely identify Device Library track 4. Reconcile the two device libraries in rekordbox before syncing again.", R::LibrariesDisagree, None, None, Some(4)),
            ("The USB's two libraries record conflicting master IDs for the same audio path (Device Library track 4). Reconcile the two device libraries in rekordbox before syncing again.", R::LibrariesDisagree, None, None, Some(4)),
            ("The Device Library's color settings are malformed or unsupported; its settings were left unchanged.", R::UnreadableLibrary, Some(D::DeviceLibrary), None, None),
            ("The Device Library's category, sort or column settings are malformed or unsupported; its settings were left unchanged.", R::UnreadableLibrary, Some(D::DeviceLibrary), None, None),
            ("The device's OneLibrary catalog is incomplete: the property table in PIONEER/rekordbox/exportLibrary.db has no row, so its schema version cannot be read.", R::UnreadableLibrary, Some(D::OneLibrary), None, None),
            ("This USB's library could not be checked for My Tag names that fit before anything was changed (Cannot read Device Library: bad page). Nothing on the USB was changed.", R::UnreadableLibrary, None, None, None),
            ("This USB's library could not be checked for My Tag names that fit before anything was changed (could not read exportLibrary.db: file is not a database). Nothing on the USB was changed; its interrupted sync was not settled.", R::UnreadableLibrary, Some(D::OneLibrary), None, None),
            ("Unsupported OneLibrary schema: dbVersion is \"20000\" (expected \"10000\"); the device was left unchanged. RBXport only rewrites a catalog whose version and every table and column it knows.", R::UnsupportedOnelibrary, Some(D::OneLibrary), None, None),
            ("A USB catalog contains duplicate track IDs. Reconcile the device in rekordbox before syncing.", R::InconsistentDeviceLibrary, None, None, None),
            ("A USB playlist or history refers to a missing track in its catalog. Reconcile the device in rekordbox before syncing.", R::InconsistentDeviceLibrary, None, None, None),
            ("USB track IDs exceed the database range.", R::InconsistentDeviceLibrary, None, None, None),
            ("USB history IDs exceed the database range.", R::InconsistentDeviceLibrary, None, None, None),
            ("Two exported audio paths point to the same file. The device was left unchanged.", R::InconsistentRequest, None, None, None),
            ("This USB belongs to a different or older unverified master library.", R::Ownership, None, None, None),
            ("No free name for converted audio", R::Other, None, None, None),
            ("No free name for ordinary audio", R::Other, None, None, None),
            ("Missing relocation copy receipt", R::Other, None, None, None),
            ("'Track' (/music/track.m4a): Source changed during inspection", R::Other, None, None, None),
            ("Missing OneLibrary output", R::Other, None, None, None),
            ("Analysis directory space exhausted", R::Other, None, None, None),
            ("something new", R::Other, None, None, None),
        ];
        for (message, reason, database, name, id) in cases {
            let details = classify(message);
            assert_eq!(details.reason, *reason, "{message}");
            assert_eq!(details.database, *database, "{message}");
            assert_eq!(details.name.as_deref(), *name, "{message}");
            assert_eq!(details.device_track_id, *id, "{message}");
        }
    }

    /// rbl-export's `PublicationError`s, as it builds them after a
    /// published generation fails its read-back.
    #[test]
    fn publication_failures_are_not_about_the_old_library() {
        use rbl_export::{ExportError as E, PublicationError as P};
        let restored =
            |cause: E| super::classify_publication(&P::PreviousLibraryRestored(Box::new(cause)));
        let unreadable = restored(E::OneLibraryRead("file is not a database".into()));
        assert_eq!(unreadable.reason, R::StagedVerificationFailed);
        assert_eq!(unreadable.database, Some(D::OneLibrary));
        let text = P::PreviousLibraryRestored(Box::new(E::OneLibraryRead(
            "file is not a database".into(),
        )))
        .to_string();
        assert_eq!(text, "could not read exportLibrary.db: file is not a database; the previous library was restored");
        let unverified = restored(E::Conflict(
            "Published generation did not verify: tracks 3 != 4".into(),
        ));
        assert_eq!(unverified.reason, R::StagedVerificationFailed);
        let changed = restored(E::Conflict(
            "The device changed during sync. Close other writers and retry.".into(),
        ));
        assert_eq!(changed.reason, R::DeviceChangedDuringSync);
        let io = restored(E::Io(std::io::Error::other("short write")));
        assert_eq!(io.reason, R::StagedVerificationFailed);
        let rollback = || std::io::Error::other("rename failed");
        let pending = super::classify_publication(&P::VerificationRecoveryRequired {
            cause: Box::new(E::OneLibraryRead("disk I/O error".into())),
            rollback: rollback(),
        });
        assert_eq!(pending.reason, R::RecoveryRequired);
        assert_eq!(pending.database, None);
        let commit = super::classify_publication(&P::CommitRecoveryRequired {
            cause: std::io::Error::other("rename failed"),
            rollback: rollback(),
        });
        assert_eq!(commit.reason, R::RecoveryRequired);
    }

    #[test]
    fn one_library_reads_before_and_after_staging() {
        assert_eq!(
            super::ConflictDetails::one_library_read(false).reason,
            R::UnreadableLibrary
        );
        assert_eq!(
            super::ConflictDetails::one_library_read(true).reason,
            R::StagedVerificationFailed
        );
    }

    #[test]
    fn reasons_serialise_as_snake_case() {
        let value = classify("Both PIONEER and .PIONEER contain libraries.").to_value();
        assert_eq!(value, serde_json::json!({ "reason": "both_roots" }));
        let value = classify("Device Library: 'X' changed on the USB.").to_value();
        assert_eq!(
            value,
            serde_json::json!({ "reason": "track_changed_on_device", "database": "deviceLibrary", "name": "X" })
        );
    }
}
