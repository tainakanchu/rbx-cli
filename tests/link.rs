// SPDX-License-Identifier: GPL-2.0-or-later
//! `link serve` end to end on loopback: the binary serves a request of
//! WAVs generated here, and rbxport's stand-in player (`rbl-fakecdj`)
//! browses it over the remote-database protocol and reads the audio over
//! NFS, as a CDJ would. No real player is involved.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::io::{BufRead, BufReader, Write as _};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rbl_dbserver::{kind, Argument};
use rbl_fakecdj::{database_port, mount, Database, RpcClient};
use rbl_nfs::xdr::{Reader, Writer};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_rbx-cli");

/// A CDJ-3000's keep-alive (announce port), as captured on a link: what
/// makes the server join and start answering.
const CDJ_KEEP_ALIVE: &str =
    "5173707431576d4a4f4c060043444a2d333030300000000000000000000000000103003601012497ed0b4043c0a80198030000000164";

/// The player's context word for menu requests, as captured.
const CTX: u32 = 0x0101_0301;

/// A 16-bit stereo WAV: a click every beat over a quiet tone.
fn write_wav(path: &Path, seconds: f64, bpm: f64) {
    let rate = 22_050_u32;
    let frames = (f64::from(rate) * seconds) as u32;
    let period = (60.0 / bpm * f64::from(rate)) as u32;
    let mut data = Vec::with_capacity(frames as usize * 4);
    for i in 0..frames {
        let since = i % period.max(1);
        let click = if since < 300 {
            20_000.0 * (1.0 - f64::from(since) / 300.0)
        } else {
            0.0
        };
        let tone =
            2_000.0 * (2.0 * std::f64::consts::PI * 220.0 * f64::from(i) / f64::from(rate)).sin();
        let sample = (click + tone).clamp(-32_768.0, 32_767.0) as i16;
        data.extend_from_slice(&sample.to_le_bytes());
        data.extend_from_slice(&sample.to_le_bytes());
    }
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes());
    out.extend_from_slice(&4_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    std::fs::write(path, out).unwrap();
}

/// Reads a file over NFS in 1 KiB `READ`s. A player asks for up to 32 KB at
/// a time, which arrives as IP fragments; small reads keep each reply in one
/// datagram, since some loopbacks (WSL's mirrored networking) drop larger
/// UDP datagrams. Lookups go through `rbl-fakecdj` as a player's do.
fn read_in_small_chunks(portmap: SocketAddr, handle: &[u8; rbl_nfs::HANDLE_LEN]) -> Vec<u8> {
    let mut client = RpcClient::connect(portmap).unwrap();
    let mut arguments = Writer::new();
    arguments
        .u32(rbl_nfs::PROGRAM_NFS)
        .u32(rbl_nfs::VERSION_NFS)
        .u32(rbl_nfs::IPPROTO_UDP)
        .u32(0);
    let results = client
        .call(
            rbl_nfs::PROGRAM_PORTMAP,
            rbl_nfs::VERSION_PORTMAP,
            rbl_nfs::portmap_proc::GETPORT,
            &arguments.into_bytes(),
        )
        .unwrap();
    let port = Reader::new(&results).u32().unwrap();
    client.retarget(u16::try_from(port).unwrap());
    let mut out = Vec::new();
    loop {
        let mut arguments = Writer::new();
        arguments
            .opaque_fixed(handle)
            .u32(u32::try_from(out.len()).unwrap())
            .u32(1024)
            .u32(0);
        let results = client
            .call(
                rbl_nfs::PROGRAM_NFS,
                rbl_nfs::VERSION_NFS,
                rbl_nfs::nfs_proc::READ,
                &arguments.into_bytes(),
            )
            .unwrap();
        let mut reader = Reader::new(&results);
        assert_eq!(reader.u32().unwrap(), rbl_nfs::nfs_status::OK);
        let mut size = 0;
        for field in 0..17 {
            let value = reader.u32().unwrap();
            if field == 5 {
                size = value as usize;
            }
        }
        let chunk = reader.opaque().unwrap();
        out.extend_from_slice(chunk);
        if chunk.is_empty() || out.len() >= size {
            return out;
        }
    }
}

fn numbers(args: &[u32]) -> Vec<Argument> {
    args.iter().map(|&n| Argument::Number(n)).collect()
}

/// Asks for a menu and renders it whole: each item's arguments.
fn browse(db: &mut Database, request: u16, args: &[u32]) -> Vec<Vec<Argument>> {
    let header = db.request(request, numbers(args)).unwrap();
    assert_eq!(header[0].kind, kind::MENU_HEADER, "{header:?}");
    let Argument::Number(count) = header[0].arguments[1] else {
        panic!("{header:?}")
    };
    if count == 0 {
        return Vec::new();
    }
    let mut items = Vec::new();
    let mut messages = db
        .request(kind::RENDER, numbers(&[CTX, 0, count, 0, count, 0xc, 1, 0]))
        .unwrap();
    loop {
        for message in messages.drain(..) {
            if message.kind == kind::MENU_FOOTER {
                return items;
            }
            if message.kind == kind::MENU_ITEM {
                items.push(message.arguments);
            }
        }
        messages = db.receive().unwrap();
    }
}

fn strings(item: &[Argument]) -> Vec<String> {
    item.iter()
        .filter_map(|a| match a {
            Argument::String(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

fn id_of(item: &[Argument]) -> u32 {
    let Argument::Number(id) = item[1] else {
        panic!("{item:?}")
    };
    id
}

/// Reads stdout lines until one matches, failing on a terminal line or
/// after the deadline.
fn wait_for(lines: &mpsc::Receiver<Value>, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = lines
            .recv_timeout(left)
            .unwrap_or_else(|e| panic!("no {what}: {e}"));
        assert!(
            line["type"] != "error" && line["type"] != "result",
            "ended before {what}: {line:#}"
        );
        if matches(&line) {
            return line;
        }
    }
}

/// Kills the server if the test fails before stopping it.
struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn is_event(line: &Value, name: &str) -> bool {
    line["type"] == "event" && line["event"] == name
}

#[test]
fn a_player_browses_the_request_and_reads_only_its_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).unwrap();
    let alpha = music.join("alpha.wav");
    let beta = music.join("beta.wav");
    let secret = music.join("not-in-the-request.wav");
    write_wav(&alpha, 16.0, 128.0);
    write_wav(&beta, 12.0, 100.0);
    write_wav(&secret, 1.0, 120.0);
    let request = json!({
        "tracks": [
            { "path": alpha, "ref": "a", "title": "Alpha", "artist": "Artist A", "genre": "House",
              "bpm": 128.0, "cues": [ { "type": "hot", "slot": "A", "timeMs": 1000 },
                                       { "type": "memory", "timeMs": 0 } ] },
            { "path": beta, "ref": "b", "title": "Beta", "artist": "Artist B" },
            { "path": music.join("gone.wav"), "ref": "gone" }
        ],
        "playlists": [
            { "name": "Crate", "folder": true, "children": [
                { "name": "Peak", "tracks": ["b", "a", "gone"] } ] }
        ]
    });
    let request_path = dir.path().join("request.json");
    std::fs::write(&request_path, request.to_string()).unwrap();

    let child = Command::new(BIN)
        .args([
            "--json",
            "link",
            "serve",
            "--input",
            request_path.to_str().unwrap(),
            "--interface",
            "loopback",
            "--ephemeral-ports",
            "--cache-dir",
            dir.path().join("cache").to_str().unwrap(),
            "--stdin-control",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut server = Server(child);
    let mut stdin = server.0.stdin.take().unwrap();
    let stdout = server.0.stdout.take().unwrap();
    let (send, lines) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("not an envelope: {line:?}: {e}"));
            if value["type"] == "log" {
                eprintln!("server: {}", value["message"]);
            }
            if send.send(value).is_err() {
                break;
            }
        }
    });

    let skipped = wait_for(&lines, "track.skipped", |l| is_event(l, "track.skipped"));
    assert_eq!(skipped["data"]["ref"], "gone");
    // Where no private link can be made for a track (Windows without a
    // writable volume root, say), it is served from its own folder and a
    // warning says so. Unix always links.
    let exposed = std::cell::Cell::new(false);
    let started = wait_for(&lines, "link.started", |l| {
        if is_event(l, "link.warning") && l["data"]["reason"] == "foldersExposed" {
            exposed.set(true);
        }
        is_event(l, "link.started")
    });
    let exposed = exposed.get();
    if cfg!(unix) {
        assert!(!exposed, "Unix always stages the tracks");
    }
    let ports = &started["data"]["ports"];
    assert_eq!(started["data"]["tracks"], 2);
    assert_eq!(started["data"]["playlists"], 2);
    let port = |name: &str| u16::try_from(ports[name].as_u64().unwrap()).unwrap();
    let at = |port: u16| SocketAddr::from((Ipv4Addr::LOCALHOST, port));

    // Nothing is served until a player is heard; its keep-alive brings the
    // link up.
    let player = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let packet: Vec<u8> = (0..CDJ_KEEP_ALIVE.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&CDJ_KEEP_ALIVE[i..i + 2], 16).unwrap())
        .collect();
    player.send_to(&packet, at(port("announce"))).unwrap();
    wait_for(&lines, "the link up", |l| {
        is_event(l, "link.state") && l["data"]["state"] == "up"
    });

    // The port query names the database server.
    assert_eq!(database_port(at(port("query"))).unwrap(), port("database"));
    let mut db = Database::connect(at(port("database")), 1).unwrap();

    // All tracks: the two that exist, with the request's metadata.
    let tracks = browse(&mut db, kind::TRACK_MENU, &[CTX, 0]);
    assert_eq!(tracks.len(), 2, "{tracks:?}");
    let titled = |title: &str| {
        tracks
            .iter()
            .find(|t| strings(t).iter().any(|s| s == title))
            .map(|t| id_of(t))
            .unwrap_or_else(|| panic!("no {title} in {tracks:?}"))
    };
    let (alpha_id, beta_id) = (titled("Alpha"), titled("Beta"));
    assert_eq!((alpha_id, beta_id), (1, 2), "ids follow the request");

    // The playlist tree: a folder holding a playlist, in the request's order
    // without the missing track.
    let top = browse(&mut db, kind::PLAYLIST_MENU, &[CTX, 0, 0, 1]);
    assert_eq!(top.len(), 1, "{top:?}");
    assert!(strings(&top[0]).contains(&"Crate".to_owned()), "{top:?}");
    let inside = browse(&mut db, kind::PLAYLIST_MENU, &[CTX, 0, id_of(&top[0]), 1]);
    assert_eq!(inside.len(), 1, "{inside:?}");
    assert!(
        strings(&inside[0]).contains(&"Peak".to_owned()),
        "{inside:?}"
    );
    let members = browse(
        &mut db,
        kind::PLAYLIST_MENU,
        &[CTX, 0, id_of(&inside[0]), 0],
    );
    let order: Vec<u32> = members.iter().map(|m| id_of(m)).collect();
    assert_eq!(order, vec![beta_id, alpha_id]);

    // Metadata: the request's fields, the key as analysed or given.
    let metadata = browse(&mut db, kind::METADATA, &[CTX, alpha_id]);
    let all: Vec<String> = metadata.iter().flat_map(|i| strings(i)).collect();
    for expected in ["Alpha", "Artist A", "House"] {
        assert!(all.contains(&expected.to_owned()), "{expected}: {all:?}");
    }

    // Track info: the path the player then opens over NFS.
    let info = browse(&mut db, kind::TRACK_INFO, &[CTX, alpha_id]);
    let served_path = info
        .iter()
        .flat_map(|i| strings(i))
        .find(|s| s.ends_with(".wav"))
        .unwrap_or_else(|| panic!("no path in {info:?}"));

    // Analysis made by this run: a beat grid at the track's tempo.
    let grid = db
        .request(kind::BEAT_GRID, numbers(&[CTX, alpha_id]))
        .unwrap();
    assert_eq!(grid[0].kind, kind::BEAT_GRID_REPLY, "{grid:?}");
    let Argument::Blob(blob) = &grid[0].arguments[3] else {
        panic!("{grid:?}")
    };
    let beats = u32::from_le_bytes(blob[4..8].try_into().unwrap());
    assert!(
        beats >= 25,
        "a 16 s track at 128 BPM has ~34 beats, got {beats}"
    );
    let tempo = u16::from_le_bytes(blob[22..24].try_into().unwrap());
    assert!((12_700..=12_900).contains(&tempo), "tempo {tempo}");
    let preview = db
        .request(kind::WAVEFORM_PREVIEW, numbers(&[CTX, 0, alpha_id, 0]))
        .unwrap();
    assert_eq!(preview[0].kind, kind::WAVEFORM_PREVIEW_REPLY, "{preview:?}");

    // The audio, read the way a player reads it, byte for byte.
    let (export, relative) = rbl_link::files::split(&served_path).unwrap();
    let mut mounted = mount(at(port("portmap")), &export).unwrap();
    let handle = mounted.resolve(&relative).unwrap();
    assert_eq!(
        read_in_small_chunks(at(port("portmap")), &handle),
        std::fs::read(&alpha).unwrap()
    );

    // Staged or not, the player gets the track and nothing outside the
    // allowed scope: not the rest of the disk, not a way up from the file,
    // not a folder beside the exported ones.
    assert_eq!(
        exposed,
        Path::new(&served_path) == alpha,
        "served {served_path}; the warning goes with serving the original path"
    );
    let (top, _) = relative.split_once('/').unwrap();
    let mut outside = vec![
        "etc/passwd".to_owned(),
        format!("{relative}/../3.wav"),
        format!("{top}/rbx-cli-not-exported/3.wav"),
    ];
    let secret_relative = rbl_link::files::split(secret.to_str().unwrap()).unwrap().1;
    if exposed {
        // The track's folder is served as a whole: a file beside it is
        // reachable, which is what the warning is for.
        assert!(
            mounted.resolve(&secret_relative).is_ok(),
            "{secret_relative} is exposed with the folder"
        );
    } else {
        // Only the staged links: not a file beside the request's tracks,
        // not another id in the staging folder.
        outside.push(secret_relative);
        outside.push(relative.replace("1.wav", "3.wav"));
    }
    for path in &outside {
        assert!(mounted.resolve(path).is_err(), "{path} must not resolve");
    }

    // `cancel` stops the server with a result.
    stdin.write_all(b"cancel\n").unwrap();
    let mut last = Value::Null;
    while let Ok(line) = lines.recv_timeout(Duration::from_secs(30)) {
        last = line;
    }
    let status = server.0.wait().unwrap();
    reader.join().unwrap();
    assert!(status.success(), "{status:?} {last:#}");
    assert_eq!(last["type"], "result", "{last:#}");
    let data = &last["data"];
    assert_eq!(data["served"], 2);
    assert_eq!(data["skipped"], 1);
    assert_eq!(data["items"][0]["trackId"], 1);
    assert_eq!(data["items"][0]["analysis"], "generated");
    assert_eq!(data["items"][2]["status"], "skipped");
}

#[test]
fn an_unknown_interface_is_refused_with_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let request_path = dir.path().join("request.json");
    std::fs::write(&request_path, r#"{"tracks":[]}"#).unwrap();
    let out = Command::new(BIN)
        .args([
            "--json",
            "link",
            "serve",
            "--input",
            request_path.to_str().unwrap(),
            "--interface",
            "no-such-interface0",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let last: Value = serde_json::from_str(
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(last["type"], "error", "{last:#}");
    assert_eq!(last["code"], "not_found");
    assert!(last["details"]["interfaces"].is_array());
}
