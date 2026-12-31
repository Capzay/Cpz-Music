//! Discord status: "Listening to …" while a song plays.
//!
//! Discord's local IPC is length-prefixed JSON over a Unix socket (a named pipe
//! on Windows): an op code and a length, both little-endian u32, then the JSON.
//! Small enough that a crate for it would be more to audit than the protocol.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

/// The Discord application whose name and icons the status shows.
const CLIENT_ID: &str = "1493213988664774796";
/// Discord may simply not be running; look again this often.
const RETRY: Duration = Duration::from_secs(15);
/// Discord's frames are a few kilobytes; anything near this is not Discord.
const MAX_FRAME: usize = 1 << 20;
/// A jump bigger than this is a seek, not the clock moving on.
const SEEK: f64 = 2.0;

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

#[derive(Clone, Debug, PartialEq)]
pub struct Presence {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// The cover's URL. Discord only fetches https, so anything else shows the
    /// app's own icon instead.
    pub artwork: String,
    /// Playback position in seconds when this snapshot was taken.
    pub position: f64,
    pub duration: Option<f64>,
    pub playing: bool,
    /// When `position` was sampled, so a delayed SET_ACTIVITY can catch up.
    pub sampled_at: Instant,
}

/// Discord RPC timestamps, in Unix seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timestamps {
    pub start: i64,
    pub end: Option<i64>,
}

trait Pipe: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Pipe for T {}

/// Keeps Discord showing whatever the returned sender last held. `None`
/// clears the status. Stops when the sender is dropped.
pub fn spawn() -> watch::Sender<Option<Presence>> {
    let client_id = std::env::var("CPZ_DISCORD_CLIENT_ID").unwrap_or_else(|_| CLIENT_ID.into());
    let (sender, receiver) = watch::channel(None);
    tokio::spawn(run(client_id, receiver));
    sender
}

async fn run(client_id: String, mut wanted: watch::Receiver<Option<Presence>>) {
    loop {
        // No point holding a connection open with nothing to show.
        while wanted.borrow_and_update().is_none() {
            if wanted.changed().await.is_err() {
                return;
            }
        }
        match connect().await {
            Some(pipe) => {
                if let Err(err) = session(pipe, &client_id, &mut wanted).await {
                    tracing::debug!("discord: {err}");
                }
            }
            None => tracing::debug!("discord isn't running"),
        }
        if wanted.has_changed().is_err() {
            return;
        }
        tokio::time::sleep(RETRY).await;
    }
}

#[cfg(unix)]
async fn connect() -> Option<Box<dyn Pipe>> {
    let base = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .unwrap_or_else(|| "/tmp".into());
    // Discord numbers its sockets when several clients run side by side, and
    // the Flatpak and Snap builds keep theirs in a folder of their own.
    for dir in ["", "app/com.discordapp.Discord/", "snap.discord/"] {
        for i in 0..10 {
            let path = format!("{base}/{dir}discord-ipc-{i}");
            if let Ok(stream) = tokio::net::UnixStream::connect(&path).await {
                return Some(Box::new(stream));
            }
        }
    }
    None
}

#[cfg(windows)]
async fn connect() -> Option<Box<dyn Pipe>> {
    use tokio::net::windows::named_pipe::ClientOptions;
    for i in 0..10 {
        if let Ok(pipe) = ClientOptions::new().open(format!(r"\\?\pipe\discord-ipc-{i}")) {
            return Some(Box::new(pipe));
        }
    }
    None
}

fn encode(op: u32, payload: &Value) -> Vec<u8> {
    let data = payload.to_string().into_bytes();
    let mut frame = Vec::with_capacity(8 + data.len());
    frame.extend_from_slice(&op.to_le_bytes());
    frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
    frame.extend_from_slice(&data);
    frame
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> std::io::Result<(u32, Value)> {
    let mut header = [0u8; 8];
    reader.read_exact(&mut header).await?;
    let op = u32::from_le_bytes(header[..4].try_into().expect("four bytes"));
    let len = u32::from_le_bytes(header[4..].try_into().expect("four bytes")) as usize;
    if len > MAX_FRAME {
        return Err(std::io::Error::other("frame too large"));
    }
    let mut data = vec![0u8; len];
    reader.read_exact(&mut data).await?;
    Ok((op, serde_json::from_slice(&data).unwrap_or(Value::Null)))
}

fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// Where playback is now, given a snapshot from `sampled_at`.
fn live_position(presence: &Presence, now: Instant) -> f64 {
    let mut position = presence.position.max(0.0);
    if presence.playing {
        position += now
            .saturating_duration_since(presence.sampled_at)
            .as_secs_f64();
    }
    match presence.duration {
        Some(duration) if duration.is_finite() && duration > 0.0 => position.min(duration),
        _ => position,
    }
}

/// Start (and end) so Discord's elapsed clock reads `position`.
///
/// RPC timestamps are Unix seconds. While playing, `end` is the track end so a
/// Listening activity can draw a time bar. While paused, `end` is now: Discord
/// shows `min(end, now) - start`, which stays at the paused position.
fn timestamps(now_secs: i64, position: f64, duration: Option<f64>, playing: bool) -> Timestamps {
    let elapsed = position.max(0.0).floor() as i64;
    let start = now_secs.saturating_sub(elapsed);
    let end = if playing {
        duration
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| start.saturating_add(d.floor() as i64))
            .filter(|end| *end > start)
    } else {
        Some(now_secs.max(start))
    };
    Timestamps { start, end }
}

/// Whether Discord needs a new activity. Ordinary playback is left to Discord's
/// clock; only a new song, pause, resume, seek, or newly known duration is sent.
fn should_publish(
    last: Option<&Presence>,
    last_at: Instant,
    next: &Option<Presence>,
    now: Instant,
) -> bool {
    match (last, next) {
        (None, None) => false,
        (None, Some(_)) | (Some(_), None) => true,
        (Some(prev), Some(next)) => {
            prev.title != next.title
                || prev.artist != next.artist
                || prev.album != next.album
                || prev.artwork != next.artwork
                || prev.playing != next.playing
                || prev.duration != next.duration
                || (live_position(next, now) - extrapolated(prev, last_at, now)).abs() > SEEK
        }
    }
}

fn extrapolated(prev: &Presence, last_at: Instant, now: Instant) -> f64 {
    let mut position = live_position(prev, last_at);
    if prev.playing {
        position += now.saturating_duration_since(last_at).as_secs_f64();
    }
    match prev.duration {
        Some(duration) if duration.is_finite() && duration > 0.0 => position.min(duration),
        _ => position,
    }
}

fn activity(presence: Option<&Presence>) -> Value {
    activity_at(presence, unix_secs(), Instant::now())
}

fn activity_at(presence: Option<&Presence>, now_secs: i64, now: Instant) -> Value {
    let Some(p) = presence else {
        return Value::Null;
    };
    let cap = |text: &str| text.chars().take(128).collect::<String>();
    let times = timestamps(now_secs, live_position(p, now), p.duration, p.playing);
    let mut stamps = json!({ "start": times.start });
    if let Some(end) = times.end {
        stamps["end"] = json!(end);
    }
    let mut activity = json!({
        // 2 is "Listening to".
        "type": 2,
        "name": cap(if p.artist.is_empty() { "Cpz Music" } else { &p.artist }),
        "details": cap(&p.title),
        "assets": {
            "large_image": if p.artwork.starts_with("https://") { p.artwork.as_str() } else { "icon" },
            "large_text": cap(if p.album.is_empty() { &p.title } else { &p.album }),
            "small_image": "play",
            "small_text": if p.playing { "Playing" } else { "Paused" },
        },
        "timestamps": stamps,
        "instance": false,
    });
    if !p.artist.is_empty() {
        activity["state"] = json!(cap(&format!("by {}", p.artist)));
    }
    activity
}

/// One connection, from the handshake until Discord goes away or nothing is
/// wanted any more.
async fn session(
    pipe: Box<dyn Pipe>,
    client_id: &str,
    wanted: &mut watch::Receiver<Option<Presence>>,
) -> std::io::Result<()> {
    let (mut reader, mut writer) = tokio::io::split(pipe);
    writer
        .write_all(&encode(
            OP_HANDSHAKE,
            &json!({ "v": 1, "client_id": client_id }),
        ))
        .await?;

    // Reading a frame is not safe to cancel halfway, so it gets a task of its
    // own instead of a branch in the `select!` below.
    let (frames, mut incoming) = mpsc::channel(8);
    let reading = tokio::spawn(async move {
        while let Ok(frame) = read_frame(&mut reader).await {
            if frames.send(frame).await.is_err() {
                break;
            }
        }
    });
    let _stop_reading = AbortOnDrop(reading);

    let mut ready = false;
    let mut nonce = 0u64;
    let mut last_sent: Option<Presence> = None;
    let mut last_at = Instant::now();
    loop {
        let send = tokio::select! {
            frame = incoming.recv() => match frame {
                None => return Err(std::io::Error::other("discord closed the connection")),
                Some((OP_CLOSE, _)) => return Ok(()),
                Some((OP_PING, payload)) => {
                    writer.write_all(&encode(OP_PONG, &payload)).await?;
                    false
                }
                Some((OP_FRAME, message)) if message["evt"] == "READY" => {
                    ready = true;
                    true
                }
                Some(_) => false,
            },
            changed = wanted.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                ready && should_publish(
                    last_sent.as_ref(),
                    last_at,
                    &wanted.borrow(),
                    Instant::now(),
                )
            }
        };
        if send {
            nonce += 1;
            let presence = wanted.borrow_and_update().clone();
            let message = json!({
                "cmd": "SET_ACTIVITY",
                "args": { "pid": std::process::id(), "activity": activity(presence.as_ref()) },
                "nonce": nonce.to_string(),
            });
            writer.write_all(&encode(OP_FRAME, &message)).await?;
            last_sent = presence;
            last_at = Instant::now();
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(position: f64, playing: bool) -> Presence {
        Presence {
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            artwork: "https://music.example/cover.jpg".into(),
            position,
            duration: Some(180.0),
            playing,
            sampled_at: Instant::now(),
        }
    }

    #[tokio::test]
    async fn frames_round_trip() {
        let payload = json!({ "cmd": "DISPATCH", "evt": "READY" });
        let mut bytes = encode(OP_FRAME, &payload);
        bytes.extend(encode(OP_PING, &json!({ "n": 1 })));
        let mut reader = bytes.as_slice();
        assert_eq!(read_frame(&mut reader).await.unwrap(), (OP_FRAME, payload));
        assert_eq!(read_frame(&mut reader).await.unwrap().0, OP_PING);
        assert!(read_frame(&mut reader).await.is_err());
    }

    #[test]
    fn falls_back_to_the_app_icon_off_https() {
        let presence = Presence {
            title: "Song".into(),
            artist: "".into(),
            album: "".into(),
            artwork: "http://pi:3006/api/artwork/1".into(),
            position: 0.0,
            duration: Some(180.0),
            playing: true,
            sampled_at: Instant::now(),
        };
        let activity = activity_at(Some(&presence), 1_700_000_000, Instant::now());
        assert_eq!(activity["assets"]["large_image"], "icon");
        assert_eq!(activity["name"], "Cpz Music");
        assert_eq!(activity["assets"]["large_text"], "Song");
        assert!(activity.get("state").is_none());
        assert_eq!(super::activity(None), Value::Null);
    }

    #[test]
    fn playing_from_the_start_puts_discord_at_zero() {
        let times = timestamps(1_700_000_000, 0.0, Some(180.0), true);
        assert_eq!(times.start, 1_700_000_000);
        assert_eq!(times.end, Some(1_700_000_180));
        let activity = activity_at(Some(&song(0.0, true)), 1_700_000_000, Instant::now());
        assert_eq!(activity["timestamps"]["start"], 1_700_000_000);
        assert_eq!(activity["timestamps"]["end"], 1_700_000_180);
        // Seconds, not milliseconds: Discord RPC multiplies 10-digit values.
        assert!(activity["timestamps"]["start"].as_i64().unwrap() < 10_000_000_000);
    }

    #[test]
    fn elapsed_matches_the_playback_position() {
        // The reported bug: every song opened at about 1:30. At 90s the start
        // must sit 90 seconds in the past, not at the session's created_at.
        let times = timestamps(1_700_000_090, 90.0, Some(200.0), true);
        assert_eq!(times.start, 1_700_000_000);
        assert_eq!(times.end, Some(1_700_000_200));
        assert_eq!(1_700_000_090 - times.start, 90);
    }

    #[test]
    fn seeking_moves_the_start_to_the_new_position() {
        let before = timestamps(1_700_000_040, 40.0, Some(180.0), true);
        let after = timestamps(1_700_000_040, 12.0, Some(180.0), true);
        assert_eq!(before.start, 1_700_000_000);
        assert_eq!(after.start, 1_700_000_028);
        assert_eq!(after.end, Some(1_700_000_208));
    }

    #[test]
    fn pausing_freezes_the_elapsed_time_at_the_current_position() {
        let times = timestamps(1_700_000_045, 45.0, Some(180.0), false);
        assert_eq!(times.start, 1_700_000_000);
        // Discord clamps elapsed to end, so the clock stays at 45s.
        assert_eq!(times.end, Some(1_700_000_045));
        let activity = activity_at(Some(&song(45.0, false)), 1_700_000_045, Instant::now());
        assert_eq!(activity["assets"]["small_text"], "Paused");
        assert_eq!(activity["timestamps"]["end"], 1_700_000_045);
    }

    #[test]
    fn resuming_restarts_the_clock_from_the_paused_position() {
        let paused = timestamps(1_700_000_045, 45.0, Some(180.0), false);
        let resumed = timestamps(1_700_000_050, 45.0, Some(180.0), true);
        assert_eq!(paused.end, Some(1_700_000_045));
        assert_eq!(resumed.start, 1_700_000_005);
        assert_eq!(resumed.end, Some(1_700_000_185));
        assert_eq!(1_700_000_050 - resumed.start, 45);
    }

    #[test]
    fn a_new_track_does_not_keep_the_previous_start() {
        let first = timestamps(1_700_000_090, 90.0, Some(200.0), true);
        let next = timestamps(1_700_000_090, 0.0, Some(240.0), true);
        assert_eq!(first.start, 1_700_000_000);
        assert_eq!(next.start, 1_700_000_090);
        assert_eq!(next.end, Some(1_700_000_330));
    }

    #[test]
    fn ordinary_playback_does_not_republish() {
        let start = Instant::now();
        let mut last = song(10.0, true);
        last.sampled_at = start;
        let mut next = song(12.0, true);
        next.sampled_at = start + Duration::from_secs(2);
        assert!(!should_publish(
            Some(&last),
            start,
            &Some(next),
            start + Duration::from_secs(2)
        ));
    }

    #[test]
    fn a_seek_pause_or_track_change_does_republish() {
        let start = Instant::now();
        let mut last = song(10.0, true);
        last.sampled_at = start;

        let mut seek = song(40.0, true);
        seek.sampled_at = start + Duration::from_secs(1);
        assert!(should_publish(
            Some(&last),
            start,
            &Some(seek),
            start + Duration::from_secs(1)
        ));

        let mut paused = song(11.0, false);
        paused.sampled_at = start + Duration::from_secs(1);
        assert!(should_publish(
            Some(&last),
            start,
            &Some(paused),
            start + Duration::from_secs(1)
        ));

        let mut next_track = song(0.0, true);
        next_track.title = "Other".into();
        next_track.sampled_at = start + Duration::from_secs(1);
        assert!(should_publish(
            Some(&last),
            start,
            &Some(next_track),
            start + Duration::from_secs(1)
        ));

        assert!(should_publish(Some(&last), start, &None, start));
        assert!(should_publish(None, start, &Some(last.clone()), start));
    }

    #[test]
    fn live_position_advances_only_while_playing() {
        let start = Instant::now();
        let mut playing = song(10.0, true);
        playing.sampled_at = start;
        let later = start + Duration::from_secs(5);
        assert!((live_position(&playing, later) - 15.0).abs() < 0.01);

        let mut paused = song(10.0, false);
        paused.sampled_at = start;
        assert_eq!(live_position(&paused, later), 10.0);
    }
}
