// SPDX-License-Identifier: GPL-2.0-or-later
//! The library `link serve` hands rbl-link: the request's tracks and
//! playlists as a throwaway rekordbox-format library.
//!
//! rbl-link serves an `rbl_index::Library`, which rbxport only builds by
//! loading a rekordbox `master.db` (`rbl_index::load`). So the request is
//! written into one: rbl-db's fixture builder makes an empty, encrypted
//! database with the real schema in a temporary folder, the rows go in with
//! plain SQL, and the index is loaded from it exactly as rbxport loads a
//! user's library. The analysis files and artwork go into that library's
//! `share/` tree, where rbl-link's catalog looks for them.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::params;

use crate::anlz::AnalysisFile;

/// One track, as it goes into the library.
#[derive(Debug, Clone, Default)]
pub struct LibraryTrack {
    /// The id players see (`djmdContent.ID`).
    pub id: u32,
    /// The absolute path players open over NFS (`FolderPath`).
    pub served_path: String,
    /// The name shown for the file (`FileNameL`).
    pub file_name: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
    pub label: String,
    pub key: String,
    pub comment: String,
    pub bpm_x100: u32,
    pub length_sec: u32,
    pub rating: u8,
    pub color: u8,
    /// `YYYY-MM-DD`.
    pub date_added: String,
    pub release_date: String,
    pub date_created: String,
    pub year: u16,
    pub bitrate: u32,
    pub sample_rate: u32,
    pub bit_depth: u16,
    pub file_size: u64,
    pub track_number: u32,
    pub disc_number: u16,
    pub play_count: u32,
    /// rekordbox's file type code (`rbl_db::import::file_type`).
    pub file_type: i64,
    /// `DAT` / `EXT` / `2EX`, with their `PPTH` naming the served path.
    pub analysis: Vec<AnalysisFile>,
    /// A derived `artwork.jpg` with its `artwork_s.jpg` / `artwork_m.jpg`
    /// siblings (`crate::artwork::ArtworkStore`).
    pub artwork: Option<PathBuf>,
    pub cues: Vec<LibraryCue>,
}

/// One `djmdCue` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryCue {
    /// 0 memory, 1–3 hot A–C, 5–17 hot D–P.
    pub kind: u8,
    pub in_ms: u32,
    pub out_ms: Option<u32>,
    /// A memory cue's colour, 0 (pink) – 7 (purple).
    pub memory_colour: Option<u8>,
    /// A hot cue's palette index (`ColorTableIndex`).
    pub colour_index: u8,
    pub active_loop: bool,
    pub comment: String,
}

/// One playlist or folder.
#[derive(Debug, Clone, Default)]
pub struct LibraryPlaylist {
    pub id: u32,
    /// 0 for the top level.
    pub parent: u32,
    /// Position among its siblings.
    pub seq: u32,
    pub name: String,
    pub folder: bool,
    /// Track ids, in order.
    pub tracks: Vec<u32>,
}

/// The built library: its folder (removed on drop), the open database and
/// the index loaded from it.
pub struct Built {
    _dir: tempfile::TempDir,
    pub share_root: PathBuf,
    pub db: rbl_db::Library,
    pub index: rbl_index::Library,
}

fn db_error(e: impl std::fmt::Display) -> String {
    format!("could not build the served library: {e}")
}

/// Writes the library and loads its index.
pub fn build(tracks: &[LibraryTrack], playlists: &[LibraryPlaylist]) -> Result<Built, String> {
    let dir = tempfile::Builder::new()
        .prefix("rbx-cli-link-library-")
        .tempdir()
        .map_err(db_error)?;
    let location = rbl_db::fixture::build(
        dir.path(),
        rbl_db::fixture::Shape {
            tracks: 0,
            playlists: 0,
            tracks_per_playlist: 0,
            history_sessions: 0,
            start_usn: 1,
        },
    )
    .map_err(db_error)?;
    let share_root = location.share_root.clone();
    for track in tracks {
        write_track_files(&share_root, track)?;
    }
    let db = rbl_db::Library::open(location, rbl_db::OpenMode::ReadWrite).map_err(db_error)?;
    fill(db.connection(), tracks, playlists).map_err(db_error)?;
    let (index, _) = rbl_index::load(&db).map_err(db_error)?;
    Ok(Built {
        _dir: dir,
        share_root,
        db,
        index,
    })
}

/// `share/`-relative path of a track's `.DAT`, as `AnalysisDataPath` holds it.
fn analysis_path(id: u32) -> String {
    format!("/PIONEER/USBANLZ/P{:03X}/{id:08X}/ANLZ0000.DAT", id >> 20)
}

/// `share/`-relative path of a track's artwork, as `ImagePath` holds it.
fn artwork_path(id: u32) -> String {
    format!("/PIONEER/Artwork/{:05}/a{id}.jpg", id / 1000)
}

fn write_track_files(share_root: &Path, track: &LibraryTrack) -> Result<(), String> {
    if track.analysis.iter().any(|(e, _)| e == "DAT") {
        let dat = rbl_anlz::resolve(share_root, &analysis_path(track.id)).map_err(db_error)?;
        if let Some(parent) = dat.parent() {
            std::fs::create_dir_all(parent).map_err(db_error)?;
        }
        for (extension, bytes) in &track.analysis {
            // The player is told the served path; the files say the same.
            let bytes = rbl_anlz::parse(bytes)
                .map(|anlz| anlz.with_path(&track.served_path))
                .unwrap_or_else(|_| bytes.clone());
            std::fs::write(rbl_anlz::sibling(&dat, extension), bytes).map_err(db_error)?;
        }
    }
    if let Some(image) = &track.artwork {
        let target = rbl_anlz::resolve(share_root, &artwork_path(track.id)).map_err(db_error)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(db_error)?;
        }
        let from = image.parent().unwrap_or(Path::new(""));
        let stem = target
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        for (source, suffix) in [
            ("artwork.jpg", ""),
            ("artwork_s.jpg", "_s"),
            ("artwork_m.jpg", "_m"),
        ] {
            let source = from.join(source);
            if source.is_file() {
                std::fs::copy(
                    &source,
                    target.with_file_name(format!("{stem}{suffix}.jpg")),
                )
                .map_err(db_error)?;
            }
        }
    }
    Ok(())
}

/// Lookup rows (`djmdArtist`, …): one id per distinct non-empty name.
struct Lookup {
    table: &'static str,
    column: &'static str,
    ids: std::collections::BTreeMap<String, String>,
}

impl Lookup {
    fn new(table: &'static str, column: &'static str) -> Self {
        Self {
            table,
            column,
            ids: std::collections::BTreeMap::new(),
        }
    }

    fn id(&mut self, name: &str) -> Option<String> {
        if name.trim().is_empty() {
            return None;
        }
        let next = (self.ids.len() + 1).to_string();
        Some(self.ids.entry(name.to_owned()).or_insert(next).clone())
    }

    fn write(&self, conn: &rusqlite::Connection, stamp: &str) -> rusqlite::Result<()> {
        // Identifiers are the constants above, never request input.
        let sql = format!(
            "INSERT INTO {} (ID, {}, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
            self.table, self.column
        );
        let mut statement = conn.prepare(&sql)?;
        for (name, id) in &self.ids {
            statement.execute(params![id, name, stamp])?;
        }
        Ok(())
    }
}

fn opt_text(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

#[allow(clippy::too_many_lines, reason = "one column per field")]
fn fill(
    conn: &rusqlite::Connection,
    tracks: &[LibraryTrack],
    playlists: &[LibraryPlaylist],
) -> rusqlite::Result<()> {
    let stamp = rbl_core::time::now();
    conn.execute_batch("BEGIN")?;
    // The fixture's sample My Tag category is not the caller's.
    conn.execute("DELETE FROM djmdMyTag", [])?;
    let mut artists = Lookup::new("djmdArtist", "Name");
    let mut albums = Lookup::new("djmdAlbum", "Name");
    let mut genres = Lookup::new("djmdGenre", "Name");
    let mut labels = Lookup::new("djmdLabel", "Name");
    let mut keys = Lookup::new("djmdKey", "ScaleName");
    {
        let mut content = conn.prepare(
            "INSERT INTO djmdContent
                (ID, FolderPath, FileNameL, Title, ArtistID, AlbumID, GenreID, LabelID, KeyID,
                 BPM, Length, Rating, ColorID, AnalysisDataPath, DJPlayCount, StockDate,
                 ReleaseDate, Commnt, Analysed, ImagePath, BitRate, SampleRate, FileSize,
                 ReleaseYear, TrackNo, DiscNo, FileType, BitDepth, DateCreated, UUID,
                 rb_data_status, rb_local_data_status, rb_local_deleted, rb_local_synced,
                 usn, rb_local_usn, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30,
                     0, 0, 0, 0, 1, 1, ?31, ?31)",
        )?;
        let mut cue = conn.prepare(
            "INSERT INTO djmdCue
                (ID, ContentID, InMsec, OutMsec, Kind, Color, ColorTableIndex, ActiveLoop,
                 Comment, BeatLoopSize, rb_local_deleted, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, ?10, ?10)",
        )?;
        let mut cue_id = 0_u64;
        for track in tracks {
            let has_analysis = track.analysis.iter().any(|(e, _)| e == "DAT");
            content.execute(params![
                track.id.to_string(),
                track.served_path,
                track.file_name,
                track.title,
                artists.id(&track.artist),
                albums.id(&track.album),
                genres.id(&track.genre),
                labels.id(&track.label),
                keys.id(&track.key),
                track.bpm_x100,
                track.length_sec,
                track.rating,
                (track.color > 0).then(|| track.color.to_string()),
                has_analysis.then(|| analysis_path(track.id)),
                track.play_count,
                opt_text(&track.date_added),
                opt_text(&track.release_date),
                track.comment,
                if has_analysis {
                    rbl_db::write::ANALYSED_FULL
                } else {
                    0
                },
                track.artwork.as_ref().map(|_| artwork_path(track.id)),
                track.bitrate,
                track.sample_rate,
                i64::try_from(track.file_size).unwrap_or(i64::MAX),
                track.year,
                track.track_number,
                track.disc_number,
                track.file_type,
                track.bit_depth,
                opt_text(&track.date_created),
                format!("rbx-cli-link-{:08x}-0000-4000-8000-000000000000", track.id),
                stamp,
            ])?;
            for c in &track.cues {
                cue_id += 1;
                cue.execute(params![
                    cue_id.to_string(),
                    track.id.to_string(),
                    c.in_ms,
                    c.out_ms.map_or(-1, i64::from),
                    c.kind,
                    c.memory_colour.map_or(-1, i64::from),
                    c.colour_index,
                    i64::from(c.active_loop),
                    c.comment,
                    stamp,
                ])?;
            }
        }
    }
    for lookup in [&artists, &albums, &genres, &labels, &keys] {
        lookup.write(conn, &stamp)?;
    }
    {
        let mut playlist = conn.prepare(
            "INSERT INTO djmdPlaylist
                (ID, Seq, Name, Attribute, ParentID, UUID,
                 rb_data_status, rb_local_data_status, rb_local_deleted, rb_local_synced,
                 usn, rb_local_usn, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0, 1, 1, ?7, ?7)",
        )?;
        let mut member = conn.prepare(
            "INSERT INTO djmdSongPlaylist
                (ID, PlaylistID, ContentID, TrackNo, UUID,
                 rb_data_status, rb_local_data_status, rb_local_deleted, rb_local_synced,
                 usn, rb_local_usn, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 0, 0, 1, 1, ?6, ?6)",
        )?;
        let mut member_id = 0_u64;
        for p in playlists {
            let parent = if p.parent == 0 {
                "root".to_owned()
            } else {
                p.parent.to_string()
            };
            playlist.execute(params![
                p.id.to_string(),
                p.seq,
                p.name,
                i64::from(p.folder),
                parent,
                format!("rbx-cli-link-pl-{:08x}-4000-8000-000000000000", p.id),
                stamp,
            ])?;
            for (position, track) in p.tracks.iter().enumerate() {
                member_id += 1;
                member.execute(params![
                    member_id.to_string(),
                    p.id.to_string(),
                    track.to_string(),
                    i64::try_from(position + 1).unwrap_or(i64::MAX),
                    format!("rbx-cli-link-sp-{member_id:016x}-4000-8000"),
                    stamp,
                ])?;
            }
        }
    }
    conn.execute_batch("COMMIT")?;
    Ok(())
}

/// What rbl-link reads the library through.
pub struct RequestSource {
    library: Arc<rbl_index::Library>,
    share_root: PathBuf,
    /// For the fields the index does not hold (track number, remixer, …).
    db: Mutex<rbl_db::Library>,
}

impl RequestSource {
    #[must_use]
    pub fn new(built: Built) -> (Self, tempfile::TempDir) {
        let Built {
            _dir: dir,
            share_root,
            db,
            index,
        } = built;
        (
            Self {
                library: Arc::new(index),
                share_root,
                db: Mutex::new(db),
            },
            dir,
        )
    }
}

impl rbl_link::Source for RequestSource {
    fn library(&self) -> Option<Arc<rbl_index::Library>> {
        Some(Arc::clone(&self.library))
    }

    fn share_root(&self) -> PathBuf {
        self.share_root.clone()
    }

    fn details(&self, id: &str) -> Option<rbl_db::details::TrackDetails> {
        self.db.lock().ok()?.track_details(id).ok().flatten()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn a_request_library_loads_back_with_its_rows() {
        let tracks = vec![
            LibraryTrack {
                id: 1,
                served_path: "/tmp/x/1.wav".into(),
                file_name: "one.wav".into(),
                title: "One".into(),
                artist: "Someone".into(),
                key: "Am".into(),
                bpm_x100: 12_800,
                length_sec: 30,
                cues: vec![LibraryCue {
                    kind: 1,
                    in_ms: 1000,
                    out_ms: None,
                    memory_colour: None,
                    colour_index: 5,
                    active_loop: false,
                    comment: "drop".into(),
                }],
                ..LibraryTrack::default()
            },
            LibraryTrack {
                id: 2,
                served_path: "/tmp/x/2.wav".into(),
                file_name: "two.wav".into(),
                title: "Two".into(),
                artist: "Someone".into(),
                ..LibraryTrack::default()
            },
        ];
        let playlists = vec![
            LibraryPlaylist {
                id: 1,
                parent: 0,
                seq: 0,
                name: "Crate".into(),
                folder: true,
                tracks: vec![],
            },
            LibraryPlaylist {
                id: 2,
                parent: 1,
                seq: 0,
                name: "Peak".into(),
                folder: false,
                tracks: vec![2, 1],
            },
        ];
        let built = build(&tracks, &playlists).unwrap();
        let index = &built.index;
        assert_eq!(index.len(), 2);
        let row = index.row_of("1").unwrap();
        assert_eq!(index.title.get(row as usize), "One");
        assert_eq!(index.artist_name(row), "Someone");
        assert_eq!(index.key_name(row), "Am");
        assert_eq!(index.folder_path.get(row as usize), "/tmp/x/1.wav");
        let cues = index.cues_of(row);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].position_ms, 1000);
        assert_eq!(cues[0].hot_letter(), Some('A'));
        let lists = index.playlists();
        assert_eq!(lists.len(), 2);
        assert!(lists.is_folder(0));
        assert_eq!(lists.name(1), "Peak");
        assert_eq!(lists.members[1].len(), 2);
    }
}
