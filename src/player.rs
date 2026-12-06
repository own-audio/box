//! The play queue. mpv holds at most two entries: the track playing and the one after it, so
//! the next one is already open when the first ends (gapless) while every stream address is
//! fetched only shortly before it is needed (they are signed and expire).
//!
//! An audiobook is a queue too, one entry per file. For books the player also keeps the
//! listening position on the server (every 30 s, on pause, between files, at the end), so
//! the phone continues where the box stopped; and for everything it reports listening
//! sessions, so the account's statistics include the box.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Context;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{books, library::Track, mpv::Mpv, podcasts, prefs::PrefsStore, session::Auth};

const TICK: Duration = Duration::from_millis(500);
/// The place in a book or episode goes to the server this often while it plays.
const SAVE_EVERY: Duration = Duration::from_secs(30);
/// …and to the SD card only this often: pause, skip and stop save at once anyway, and a
/// cheap card wears with every write. A power cut loses at most this much of a song.
const PERSIST_EVERY: Duration = Duration::from_secs(120);
/// Shorter listens are not worth a session in the statistics…
const MIN_SESSION_SECS: f64 = 5.0;
/// …but a skip is: a song skipped after two seconds is the clearest "not this one". The
/// server tells an early skip from a late one by the seconds against the song's length.
const MIN_SKIP_SECS: f64 = 1.0;
/// "Shuffle my music" never ends: it starts with a draw this big, draws again when this few
/// are left, and keeps this many played ones behind for "previous". The older ones are let
/// go, so the queue stays short however long it plays.
const SHUFFLE_DRAW: u32 = 50;
const SHUFFLE_REFILL_AT: usize = 10;
const SHUFFLE_KEEP_PLAYED: usize = 20;

/// When to stop for the night.
#[derive(Debug, Clone, Copy)]
enum Sleep {
    At(Instant),
    /// At the end of the file playing (a part of a book, a song).
    EndOfPart,
}

/// One stretch of listening to one entry, reported to the server when it ends.
struct Listening {
    track: Track,
    started_at: String,
    listened_secs: f64,
    id: String,
}

#[derive(Default)]
struct Queue {
    tracks: Vec<Track>,
    index: usize,
    /// Whether mpv is working through this queue (false once it ran out or was stopped).
    active: bool,
    paused: bool,
    last_saved: Option<Instant>,
    last_persisted: Option<Instant>,
    listening: Option<Listening>,
    sleep: Option<Sleep>,
    /// A queue read back from disk after a restart: shown as paused at this second, and
    /// loaded into mpv only when played (so starting needs no network).
    restored: Option<f64>,
    /// The mpv the queue was loaded into, and the last position it reported: if mpv is
    /// restarted (a crash), the queue stops there instead of counting as finished.
    mpv_generation: u64,
    last_position: f64,
    /// When the current pause began (see `release_if_paused_for`).
    paused_since: Option<Instant>,
    /// The entry after the playing one is not in mpv yet (the server did not answer when it
    /// was asked): tried again every tick until it is.
    next_missing: bool,
    next_tried: Option<Instant>,
    /// Whose queue this is (the account listening when it was loaded): their places and
    /// listening sessions are saved as them, even just after a switch to someone else.
    owner: Option<String>,
    /// The playlist the queue was started from, whose place is kept as it plays.
    source: Option<String>,
    /// "Shuffle my music": the queue draws more as it nears its end.
    shuffle: bool,
    /// The last draw asked for, so a server out of reach is asked again only now and then.
    shuffle_tried: Option<Instant>,
    /// Where in its file the entry playing began (0, or the place a book resumed at): an
    /// entry that ends without getting past it never played.
    entry_start: f64,
    /// Why the queue stopped by itself, for the screen: the sound output could not be opened.
    fault: Option<&'static str>,
    /// The owner's place in each playlist they have left unfinished.
    places: HashMap<String, Place>,
    /// When the owner last played each playlist here, unix seconds: the server keeps no
    /// such history, and the home page shows the latest first.
    played: HashMap<String, i64>,
}

/// What survives a restart of ownbox or the Pi: the queue and where in it.
#[derive(Serialize, Deserialize)]
struct SavedQueue {
    tracks: Vec<Track>,
    index: usize,
    position_secs: f64,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    shuffle: bool,
}

/// One person's player on this box, `users/<id>.json`: their queue, and their places in
/// the playlists they have not finished.
#[derive(Default, Serialize, Deserialize)]
struct Listener {
    #[serde(default)]
    queue: Option<SavedQueue>,
    #[serde(default)]
    places: HashMap<String, Place>,
    #[serde(default)]
    playlists_played: HashMap<String, i64>,
}

/// Where a playlist was left: the entry (by place and by id, since the playlist may have
/// changed in an app meanwhile) and the second in it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Place {
    pub index: usize,
    pub track_id: String,
    pub secs: f64,
    /// When, unix seconds; only the latest places are kept.
    pub at: i64,
}

/// Places kept per person; the oldest go beyond this.
const MAX_PLACES: usize = 50;

pub struct Player {
    mpv: Arc<Mpv>,
    auth: Arc<Auth>,
    prefs: Arc<PrefsStore>,
    queue: Mutex<Queue>,
    sessions: AtomicU64,
    /// Each person's `Listener` file.
    dir: PathBuf,
}

#[derive(Debug, Serialize)]
pub struct NowPlaying {
    pub state: &'static str,
    /// `music`, `book`, `podcast` or `radio`: spoken word gets ±30 s, speed and the sleep
    /// timer; a station has no length, no seeking and no next.
    pub kind: &'static str,
    /// What a station says it plays now (its stream's title), when it says anything.
    pub stream_title: Option<String>,
    pub track: Option<Track>,
    pub index: usize,
    pub queue_length: usize,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub volume: f64,
    pub speed: f64,
    /// Seconds until the sleep timer stops playback, when one is set for a time.
    pub sleep_in_secs: Option<f64>,
    /// The sleep timer waits for the end of the file playing.
    pub sleep_end_of_part: bool,
    /// Why playing stopped by itself: `speaker_missing` (its card is unplugged) or
    /// `output_failed` (the card would not open).
    pub fault: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct QueueView {
    pub index: usize,
    pub active: bool,
    pub tracks: Vec<Track>,
}

#[derive(Deserialize)]
pub struct SleepRequest {
    /// Minutes from now; `None` with `end_of_part` false turns the timer off.
    pub minutes: Option<u64>,
    #[serde(default)]
    pub end_of_part: bool,
}

#[derive(Deserialize)]
struct StreamUrl {
    url: String,
}

impl Player {
    /// `legacy` is the one queue file from before several people could sign in; it becomes
    /// the listening person's.
    pub fn new(mpv: Arc<Mpv>, auth: Arc<Auth>, prefs: Arc<PrefsStore>, dir: PathBuf, legacy: &Path, owner: Option<String>) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&dir);
        let player = Arc::new(Self { mpv, auth, prefs, queue: Mutex::new(Queue::default()), sessions: AtomicU64::new(0), dir });
        if let Some(id) = &owner {
            player.adopt_legacy(id, legacy);
        }
        {
            let mut q = player.queue.try_lock().expect("a new player's queue is free");
            player.load_owner(&mut q, owner);
        }
        tokio::spawn(Arc::clone(&player).follow());
        player
    }

    fn user_file(&self, id: &str) -> PathBuf {
        let safe: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
        self.dir.join(format!("{safe}.json"))
    }

    /// The queue file and the playlists' dates from a box with one account move into that
    /// account's own file.
    fn adopt_legacy(&self, id: &str, legacy: &Path) {
        let played = std::mem::take(&mut self.prefs.get().playlists_played);
        let queue = std::fs::read_to_string(legacy).ok().and_then(|t| serde_json::from_str::<SavedQueue>(&t).ok());
        if queue.is_none() && played.is_empty() {
            let _ = std::fs::remove_file(legacy);
            return;
        }
        let path = self.user_file(id);
        let mut listener = read_listener(&path);
        if listener.queue.is_none() {
            listener.queue = queue;
        }
        listener.playlists_played.extend(played);
        if write_json(&path, &listener).is_ok() {
            let _ = std::fs::remove_file(legacy);
            self.prefs.update(|p| p.playlists_played.clear());
            tracing::info!(user = id, "the saved queue is now this person's");
        }
    }

    /// Empties the queue and reads `owner`'s back: theirs waits, paused, where they left it.
    fn load_owner(&self, q: &mut Queue, owner: Option<String>) {
        *q = Queue::default();
        let Some(id) = owner else { return };
        let listener = read_listener(&self.user_file(&id));
        q.owner = Some(id);
        q.places = listener.places;
        q.played = listener.playlists_played;
        if let Some(saved) = listener.queue.filter(|s| s.index < s.tracks.len()) {
            tracing::info!(tracks = saved.tracks.len(), index = saved.index, "restored the queue");
            q.tracks = saved.tracks;
            q.index = saved.index;
            q.source = saved.source;
            q.shuffle = saved.shuffle;
            q.restored = Some(saved.position_secs);
        }
    }

    /// The player follows the account: when someone else listens now, the place in what
    /// played is saved as its owner, it stops, and the new person's queue waits instead.
    pub async fn follow_account(&self) {
        let mut q = self.queue.lock().await;
        self.follow_account_locked(&mut q).await;
    }

    async fn follow_account_locked(&self, q: &mut Queue) {
        let now = self.auth.active_id().await;
        if now == q.owner {
            return;
        }
        if q.active {
            let position = self.property_f64("time-pos").await.unwrap_or(q.last_position);
            self.save_position(q, position, false);
            self.persist(q, position);
            self.end_listening(q, "stopped").await;
            let _ = self.mpv.command(json!(["stop"])).await;
        }
        tracing::info!(from = ?q.owner, to = ?now, "the player follows the account");
        self.load_owner(q, now);
    }

    /// A person signed out of the box: their queue and places go too.
    pub async fn forget_user(&self, id: &str) {
        let mut q = self.queue.lock().await;
        if q.owner.as_deref() == Some(id) {
            if q.active {
                let _ = self.mpv.command(json!(["stop"])).await;
            }
            *q = Queue::default();
        }
        let _ = std::fs::remove_file(self.user_file(id));
    }

    /// Where the listening person left a playlist; the queue's own place when it is the
    /// one in the queue now.
    pub async fn place(&self, playlist_id: &str) -> Option<Place> {
        let q = self.queue.lock().await;
        if q.source.as_deref() == Some(playlist_id) && (q.active || q.restored.is_some()) {
            let secs = match q.restored.filter(|_| !q.active) {
                Some(secs) => secs,
                None => self.property_f64("time-pos").await.unwrap_or(q.last_position),
            };
            let track = q.tracks.get(q.index)?;
            return Some(Place { index: q.index, track_id: track.id.clone(), secs, at: chrono::Utc::now().timestamp() });
        }
        q.places.get(playlist_id).cloned()
    }

    /// When the listening person last played each playlist on this box.
    /// The entry each unfinished playlist was left at, the one playing now included.
    pub async fn places(&self) -> HashMap<String, usize> {
        let q = self.queue.lock().await;
        let mut out: HashMap<String, usize> = q.places.iter().map(|(id, p)| (id.clone(), p.index)).collect();
        if let Some(id) = q.source.clone().filter(|_| q.active || q.restored.is_some()) {
            out.insert(id, q.index);
        }
        out
    }

    pub async fn played(&self) -> HashMap<String, i64> {
        self.queue.lock().await.played.clone()
    }

    pub async fn mark_played(&self, playlist_id: String) {
        let mut q = self.queue.lock().await;
        q.played.insert(playlist_id, chrono::Utc::now().timestamp());
        // Only the latest matter; the oldest go, so the file stays small.
        if q.played.len() > 50 {
            let mut by_age: Vec<(String, i64)> = q.played.drain().collect();
            by_age.sort_by_key(|(_, at)| -*at);
            by_age.truncate(30);
            q.played = by_age.into_iter().collect();
        }
        let position = q.restored.unwrap_or(q.last_position);
        if q.active || q.restored.is_some() {
            self.persist(&mut q, position);
        } else {
            self.write_listener(&q, None);
        }
    }

    /// Writes the queue and the place in it, for the next start, and the place in the
    /// playlist it came from. Small and local, so done in line.
    fn persist(&self, q: &mut Queue, position: f64) {
        let position = position.max(0.0);
        if let (Some(id), Some(track)) = (q.source.clone(), q.tracks.get(q.index)) {
            let place = Place { index: q.index, track_id: track.id.clone(), secs: position, at: chrono::Utc::now().timestamp() };
            q.places.insert(id, place);
            if q.places.len() > MAX_PLACES {
                let mut by_age: Vec<(String, Place)> = q.places.drain().collect();
                by_age.sort_by_key(|(_, p)| -p.at);
                by_age.truncate(MAX_PLACES);
                q.places = by_age.into_iter().collect();
            }
        }
        let saved =
            SavedQueue { tracks: q.tracks.clone(), index: q.index, position_secs: position, source: q.source.clone(), shuffle: q.shuffle };
        self.write_listener(q, Some(saved));
    }

    fn write_listener(&self, q: &Queue, queue: Option<SavedQueue>) {
        let Some(id) = &q.owner else { return };
        let listener = Listener { queue, places: q.places.clone(), playlists_played: q.played.clone() };
        if let Err(err) = write_json(&self.user_file(id), &listener) {
            tracing::warn!(%err, "saving the queue");
        }
    }

    /// The queue ran out: nothing to come back to, and a playlist played to its end
    /// starts from the top next time.
    fn forget_persisted(&self, q: &mut Queue) {
        if let Some(id) = &q.source {
            q.places.remove(id);
        }
        self.write_listener(q, None);
    }

    /// Lets the sound card go for an outside source (AirPlay, Music Assistant): the place is
    /// saved and kept, as after a restart, and mpv stops, which closes the card.
    pub async fn release(&self) {
        let mut q = self.queue.lock().await;
        if q.active {
            let position = self.property_f64("time-pos").await;
            if let Some(p) = position {
                self.save_position(&q, p, false);
                self.persist(&mut q, p);
            }
            self.end_listening(&mut q, "stopped").await;
            let at = position.unwrap_or(q.last_position);
            q.active = false;
            q.paused = true;
            q.restored = Some(at);
        }
        let _ = self.mpv.command(json!(["stop"])).await;
    }

    /// A pause that has lasted lets the sound card go: the card is one opener at a time,
    /// and a paused mpv keeps it, so Music Assistant's squeezelite (which has no hook to
    /// ask for it) could not play. Play picks up at the same second, as after a restart.
    pub async fn release_if_paused_for(&self, after: Duration) {
        let since = {
            let q = self.queue.lock().await;
            if !q.active || !q.paused {
                return;
            }
            q.paused_since
        };
        if since.is_some_and(|t| t.elapsed() >= after) {
            tracing::info!("paused a while: letting the sound card go");
            self.release().await;
        }
    }

    /// Empties the queue and stops mpv: the box is moving to another server, whose library
    /// the old queue does not belong to.
    pub async fn clear(&self) {
        let mut q = self.queue.lock().await;
        let _ = self.mpv.command(json!(["stop"])).await;
        *q = Queue::default();
        // Everyone's queues and places: they were all in the old server's library.
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::create_dir_all(&self.dir);
    }

    /// At shutdown (the power button, a deploy): the place goes to the server and to disk,
    /// waited for this time, since the process is about to end.
    pub async fn shutdown(&self) {
        let mut q = self.queue.lock().await;
        if !q.active {
            return;
        }
        // No answer from mpv means no position: better keep the last saved one than write 0.
        let Some(position) = self.property_f64("time-pos").await else {
            tracing::warn!("mpv gave no position at shutdown; keeping the last saved one");
            return;
        };
        self.persist(&mut q, position);
        if let Some(track) = q.tracks.get(q.index).cloned()
            && let Some((path, body)) = Self::progress_request(&track, position, false, false)
            && let Err(err) = self.auth.send_json_as(q.owner.as_deref(), Method::PUT, &path, &body).await
        {
            tracing::warn!(%err, "saving the listening position at shutdown");
        }
        if let Some(body) = self.listening_report(&mut q, "stopped").await
            && let Err(err) = self.auth.send_json_as(q.owner.as_deref(), Method::POST, "/api/v1/playback/sessions", &body).await
        {
            tracing::warn!(%err, "reporting the listening session at shutdown");
        }
        tracing::info!(position, "saved the place for the next start");
    }

    async fn stream_url(&self, track: &Track) -> anyhow::Result<String> {
        if let Some(stream) = &track.stream {
            anyhow::ensure!(stream.starts_with("https://") || stream.starts_with("http://"), "not a web address");
            return Ok(stream.clone());
        }
        if let Some(book_id) = &track.book_id {
            return books::stream_url(&self.auth, book_id, &track.id).await;
        }
        if let Some(show_id) = &track.podcast_id {
            return podcasts::stream_url(&self.auth, show_id, &track.id).await;
        }
        let s: StreamUrl = self.auth.get(&format!("/api/v1/music/tracks/{}/stream", crate::library::encode(&track.id))).await?;
        Ok(s.url)
    }

    /// Replaces the queue and starts at `start`, `start_secs` into it.
    pub async fn play(&self, tracks: Vec<Track>, start: usize, start_secs: f64) -> anyhow::Result<()> {
        self.play_from(tracks, start, start_secs, None).await
    }

    /// `play`, for a queue that is a playlist (`source`): its place is kept as it plays.
    pub async fn play_from(&self, tracks: Vec<Track>, start: usize, start_secs: f64, source: Option<String>) -> anyhow::Result<()> {
        anyhow::ensure!(start < tracks.len(), "nothing to play");
        let mut q = self.queue.lock().await;
        self.leave(&mut q, "replaced").await;
        q.tracks = tracks;
        q.index = start;
        q.source = source;
        q.shuffle = false;
        q.sleep = None;
        self.load_from(&mut q, start_secs).await
    }

    /// "Shuffle my music": the whole library at random, without end (see `refill_shuffle`).
    pub async fn shuffle_all(&self) -> anyhow::Result<()> {
        let tracks = crate::library::random_tracks(&self.auth, SHUFFLE_DRAW).await?;
        anyhow::ensure!(!tracks.is_empty(), "no music in the library");
        let mut q = self.queue.lock().await;
        self.leave(&mut q, "replaced").await;
        q.tracks = tracks;
        q.index = 0;
        q.source = None;
        q.shuffle = true;
        q.shuffle_tried = None;
        q.sleep = None;
        self.load_from(&mut q, 0.0).await
    }

    /// Near the end of a shuffled queue, a new draw goes on its end and the played tracks
    /// but the last few are let go. Asked outside the queue's lock, like the next entry.
    async fn refill_shuffle(&self) {
        let (have, owner) = {
            let mut q = self.queue.lock().await;
            let left = q.tracks.len().saturating_sub(q.index + 1);
            if !q.shuffle || !(q.active || q.restored.is_some()) || left > SHUFFLE_REFILL_AT {
                return;
            }
            if q.shuffle_tried.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
                return;
            }
            q.shuffle_tried = Some(Instant::now());
            (q.tracks.iter().map(|t| t.id.clone()).collect::<std::collections::HashSet<_>>(), q.owner.clone())
        };
        let drawn = match crate::library::random_tracks(&self.auth, SHUFFLE_DRAW).await {
            Ok(drawn) => drawn,
            Err(err) => {
                tracing::warn!(%err, "drawing more for the shuffle; trying again");
                return;
            }
        };
        // Not what the queue holds already; a small library repeats itself, though, and a
        // song heard again beats the music stopping.
        let (fresh, again): (Vec<Track>, Vec<Track>) = drawn.into_iter().partition(|t| !have.contains(&t.id));
        let more = if fresh.is_empty() { again } else { fresh };
        let mut q = self.queue.lock().await;
        if !q.shuffle || q.owner != owner || more.is_empty() {
            return;
        }
        extend_shuffle(&mut q, more);
        let position = if q.active { q.last_position } else { q.restored.unwrap_or(0.0) };
        self.persist(&mut q, position);
    }

    /// Loads the current entry and the one after it into mpv, replacing what was there.
    async fn load_from(&self, q: &mut Queue, start_secs: f64) -> anyhow::Result<()> {
        let track = q.tracks[q.index].clone();
        let url = self.stream_url(&track).await?;
        // A station is live: no place to start from.
        let start_secs = if track.stream.is_some() { 0.0 } else { start_secs };
        if start_secs > 0.0 {
            // loadfile <url> <flags> <index> <options>: start inside the file, not at 0.
            self.mpv.command(json!(["loadfile", url, "replace", -1, format!("start={start_secs:.1}")])).await?;
        } else {
            self.mpv.command(json!(["loadfile", url, "replace"])).await?;
        }
        self.mpv.command(json!(["set_property", "speed", self.speed_for(&track)])).await?;
        self.mpv.command(json!(["set_property", "pause", false])).await?;
        // The first entry already plays; a failure here is tried again each tick.
        q.next_missing = q.index + 1 < q.tracks.len();
        self.prepare_next(q).await;
        q.active = true;
        q.paused = false;
        q.restored = None;
        q.mpv_generation = self.mpv.generation();
        q.last_position = start_secs;
        q.entry_start = start_secs;
        q.fault = None;
        self.start_listening(q);
        self.save_position(q, start_secs, false);
        self.persist(q, start_secs);
        Ok(())
    }

    /// Puts the entry after the playing one into mpv, for a gapless join; on a failure it
    /// stays missing and the next tick tries again.
    async fn prepare_next(&self, q: &mut Queue) {
        if !q.next_missing {
            return;
        }
        let Some(next) = q.tracks.get(q.index + 1).cloned() else {
            q.next_missing = false;
            return;
        };
        q.next_tried = Some(Instant::now());
        match self.stream_url(&next).await {
            Ok(url) => {
                if self.mpv.command(json!(["loadfile", url, "append"])).await.is_ok() {
                    q.next_missing = false;
                }
            }
            Err(err) => tracing::warn!(%err, "preparing the next entry; trying again"),
        }
    }

    /// `prepare_next` without holding the queue while the server is asked: the entry is
    /// read, the lock let go, the address fetched, and it goes into mpv only if the queue is
    /// still where it was (no skip, no new album, no restarted mpv meanwhile).
    async fn prepare_next_unlocked(&self) {
        let (index, next, generation) = {
            let mut q = self.queue.lock().await;
            if !q.active || !q.next_missing {
                return;
            }
            let Some(next) = q.tracks.get(q.index + 1).cloned() else {
                q.next_missing = false;
                return;
            };
            q.next_tried = Some(Instant::now());
            (q.index, next, q.mpv_generation)
        };
        let url = match self.stream_url(&next).await {
            Ok(url) => url,
            Err(err) => {
                tracing::warn!(%err, "preparing the next entry; trying again");
                return;
            }
        };
        let mut q = self.queue.lock().await;
        let same = q.active
            && q.next_missing
            && q.index == index
            && q.mpv_generation == generation
            && q.tracks.get(index + 1).is_some_and(|t| t.id == next.id);
        if same && self.mpv.command(json!(["loadfile", url, "append"])).await.is_ok() {
            q.next_missing = false;
        }
    }

    /// Before playing something else: keep the place in what was playing, close its session.
    async fn leave(&self, q: &mut Queue, reason: &str) {
        if q.active
            && let Some(position) = self.property_f64("time-pos").await
        {
            self.save_position(q, position, false);
            if q.source.is_some() {
                self.persist(q, position);
            }
        }
        self.end_listening(q, reason).await;
    }

    /// Spoken word keeps a speed per book or per show; music always plays at 1×.
    fn speed_key(track: &Track) -> Option<String> {
        track.book_id.clone().or_else(|| track.podcast_id.clone())
    }

    fn speed_for(&self, track: &Track) -> f64 {
        Self::speed_key(track).and_then(|k| self.prefs.get().book_speeds.get(&k).copied()).unwrap_or(1.0)
    }

    /// Pause or play, as asked: unlike `toggle`, sending it twice changes nothing.
    pub async fn set_paused(&self, paused: bool) -> anyhow::Result<()> {
        let mut q = self.queue.lock().await;
        if let Some(secs) = q.restored {
            return if paused { Ok(()) } else { self.load_from(&mut q, secs).await };
        }
        if !q.active {
            return Ok(());
        }
        self.mpv.command(json!(["set_property", "pause", paused])).await?;
        self.paused_changed(&mut q, paused).await;
        Ok(())
    }

    pub async fn toggle(&self) -> anyhow::Result<()> {
        let mut q = self.queue.lock().await;
        if let Some(secs) = q.restored {
            return self.load_from(&mut q, secs).await;
        }
        self.mpv.command(json!(["cycle", "pause"])).await?;
        let paused = self.property_bool("pause").await.unwrap_or(false);
        self.paused_changed(&mut q, paused).await;
        Ok(())
    }

    /// Pausing saves the place and closes the listening session; resuming opens a new one.
    async fn paused_changed(&self, q: &mut Queue, paused: bool) {
        if paused == q.paused || !q.active {
            return;
        }
        q.paused = paused;
        q.paused_since = paused.then(Instant::now);
        if paused {
            if let Some(position) = self.property_f64("time-pos").await {
                self.save_position(q, position, false);
                self.persist(q, position);
            }
            self.end_listening(q, "stopped").await;
        } else {
            self.start_listening(q);
        }
    }

    pub async fn next(&self) -> anyhow::Result<()> {
        let mut q = self.queue.lock().await;
        anyhow::ensure!(q.index + 1 < q.tracks.len(), "this is the last track");
        self.leave(&mut q, "skipped").await;
        q.index += 1;
        self.load_from(&mut q, 0.0).await
    }

    /// Back to the start of the track, or to the previous one when near the start already.
    pub async fn previous(&self) -> anyhow::Result<()> {
        let position = self.property_f64("time-pos").await.unwrap_or(0.0);
        let mut q = self.queue.lock().await;
        if position > 3.0 || q.index == 0 {
            return self.mpv.command(json!(["seek", 0, "absolute"])).await.map(drop);
        }
        self.leave(&mut q, "skipped").await;
        q.index -= 1;
        self.load_from(&mut q, 0.0).await
    }

    pub async fn seek(&self, secs: f64) -> anyhow::Result<()> {
        {
            let mut q = self.queue.lock().await;
            if q.restored.is_some() {
                q.restored = Some(secs.max(0.0));
                return Ok(());
            }
        }
        self.mpv.command(json!(["seek", secs.max(0.0), "absolute"])).await.map(drop)
    }

    /// Back or forward by `delta` seconds within the file (books: −30 / +30).
    pub async fn skip(&self, delta: f64) -> anyhow::Result<()> {
        {
            let mut q = self.queue.lock().await;
            if let Some(secs) = q.restored {
                q.restored = Some((secs + delta).max(0.0));
                return Ok(());
            }
        }
        self.mpv.command(json!(["seek", delta, "relative"])).await.map(drop)
    }

    /// Plays the queue's entry at `index`, `secs` into it.
    pub async fn jump(&self, index: usize, secs: f64) -> anyhow::Result<()> {
        let mut q = self.queue.lock().await;
        anyhow::ensure!(index < q.tracks.len(), "no such track in the queue");
        if index == q.index && q.active {
            return self.seek(secs).await;
        }
        self.leave(&mut q, "skipped").await;
        q.index = index;
        self.load_from(&mut q, secs).await
    }

    /// Whether there is a queue to add to (playing, paused, or brought back after a restart).
    pub async fn has_queue(&self) -> bool {
        let q = self.queue.lock().await;
        q.active || q.restored.is_some()
    }

    /// Adds tracks after the current one (`next`) or at the end. mpv holds the current
    /// entry and the one after it; when that one changes, its prepared stream is replaced.
    pub async fn enqueue(&self, tracks: Vec<Track>, next: bool) -> anyhow::Result<()> {
        anyhow::ensure!(!tracks.is_empty(), "nothing to add");
        let mut q = self.queue.lock().await;
        let spoken = |t: &Track| t.book_id.is_some() || t.podcast_id.is_some();
        anyhow::ensure!(!q.tracks.iter().any(spoken), "a book or an episode is playing");
        let following = q.tracks.get(q.index + 1).map(|t| t.id.clone());
        let at = if next { (q.index + 1).min(q.tracks.len()) } else { q.tracks.len() };
        q.tracks.splice(at..at, tracks);
        if q.active && q.tracks.get(q.index + 1).map(|t| t.id.clone()) != following {
            if following.is_some() {
                let _ = self.mpv.command(json!(["playlist-remove", 1])).await;
            }
            if let Some(track) = q.tracks.get(q.index + 1).cloned() {
                match self.stream_url(&track).await {
                    Ok(url) => {
                        let _ = self.mpv.command(json!(["loadfile", url, "append"])).await;
                    }
                    Err(err) => tracing::warn!(%err, "preparing the next track"),
                }
            }
        }
        let position = if q.active { self.property_f64("time-pos").await.unwrap_or(q.last_position) } else { q.restored.unwrap_or(0.0) };
        self.persist(&mut q, position);
        Ok(())
    }

    pub async fn queue(&self) -> QueueView {
        let q = self.queue.lock().await;
        QueueView { index: q.index, active: q.active || q.restored.is_some(), tracks: q.tracks.clone() }
    }

    pub async fn set_volume(&self, volume: f64) -> anyhow::Result<()> {
        let volume = volume.clamp(0.0, 100.0);
        self.mpv.command(json!(["set_property", "volume", volume])).await?;
        self.prefs.update(|p| p.volume = Some(volume));
        Ok(())
    }

    /// Speed for the book playing, kept per book (one is listened to at 1.3×, another at 1×).
    pub async fn set_speed(&self, speed: f64) -> anyhow::Result<()> {
        let speed = speed.clamp(0.5, 3.0);
        let q = self.queue.lock().await;
        self.mpv.command(json!(["set_property", "speed", speed])).await?;
        if let Some(key) = q.tracks.get(q.index).and_then(Self::speed_key) {
            self.prefs.update(|p| {
                p.book_speeds.insert(key, speed);
            });
        }
        Ok(())
    }

    pub async fn set_sleep(&self, req: SleepRequest) {
        let mut q = self.queue.lock().await;
        q.sleep = if req.end_of_part {
            Some(Sleep::EndOfPart)
        } else {
            req.minutes.map(|m| Sleep::At(Instant::now() + Duration::from_secs(m * 60)))
        };
    }

    pub async fn now(&self) -> NowPlaying {
        let q = self.queue.lock().await;
        let restored = q.restored.filter(|_| !q.active);
        let track = (q.active || restored.is_some()).then(|| q.tracks.get(q.index).cloned()).flatten();
        let paused = restored.is_some() || self.property_bool("pause").await.unwrap_or(false);
        let position = match restored {
            Some(secs) => secs,
            None => self.property_f64("time-pos").await.unwrap_or(0.0),
        };
        let duration = if restored.is_some() { None } else { self.property_f64("duration").await }
            .or_else(|| track.as_ref().map(|t| t.duration_secs))
            .unwrap_or(0.0);
        let stream_title = match &track {
            Some(t) if t.stream.is_some() && restored.is_none() => self
                .property("metadata/by-key/icy-title")
                .await
                .and_then(|v| v.as_str().map(|s| s.trim().to_owned()))
                .filter(|s| !s.is_empty()),
            _ => None,
        };
        NowPlaying {
            state: match (&track, paused) {
                (None, _) => "stopped",
                (Some(_), true) => "paused",
                (Some(_), false) => "playing",
            },
            kind: match &track {
                Some(t) if t.stream.is_some() => "radio",
                Some(t) if t.book_id.is_some() => "book",
                Some(t) if t.podcast_id.is_some() => "podcast",
                _ => "music",
            },
            index: q.index,
            queue_length: q.tracks.len(),
            track,
            position_secs: position,
            duration_secs: duration,
            volume: self.property_f64("volume").await.or(self.prefs.get().volume).unwrap_or(100.0),
            speed: self.property_f64("speed").await.unwrap_or(1.0),
            sleep_in_secs: match q.sleep {
                Some(Sleep::At(at)) => Some(at.saturating_duration_since(Instant::now()).as_secs_f64()),
                _ => None,
            },
            sleep_end_of_part: matches!(q.sleep, Some(Sleep::EndOfPart)),
            stream_title,
            fault: q.fault,
        }
    }

    /// Whether mpv's sound card is missing from the system (unplugged), as opposed to there
    /// but not opening (busy).
    async fn output_unplugged(&self) -> bool {
        let Some(device) = self.property("audio-device").await.and_then(|v| v.as_str().map(str::to_owned)) else { return false };
        let found = crate::hardware::outputs();
        device.starts_with("alsa/") && !found.is_empty() && !found.iter().any(|o| o.device == device)
    }

    async fn property(&self, name: &str) -> Option<Value> {
        self.mpv.command(json!(["get_property", name])).await.ok()
    }

    async fn property_f64(&self, name: &str) -> Option<f64> {
        self.property(name).await.and_then(|v| v.as_f64())
    }

    async fn property_bool(&self, name: &str) -> Option<bool> {
        self.property(name).await.and_then(|v| v.as_bool())
    }

    // --- following mpv ----------------------------------------------------------------

    /// Watches mpv move from one entry to the next, keeps the two-entry window filled, and
    /// does the timed work: saving positions, counting listening time, the sleep timer.
    async fn follow(self: Arc<Self>) {
        let mut tick = tokio::time::interval(TICK);
        loop {
            tick.tick().await;
            if let Err(err) = self.step().await {
                tracing::warn!(%err, "following the queue");
            }
        }
    }

    /// One tick. Asking the server for the next entry's address happens after the queue is
    /// let go, so a slow server does not hold up a pause or a skip meanwhile.
    async fn step(&self) -> anyhow::Result<()> {
        if self.step_locked().await? {
            self.prepare_next_unlocked().await;
        }
        self.refill_shuffle().await;
        Ok(())
    }

    /// The tick's work under the queue's lock; true when the next entry is to be fetched.
    async fn step_locked(&self) -> anyhow::Result<bool> {
        let mut fetch_next = false;
        let mut q = self.queue.lock().await;
        self.follow_account_locked(&mut q).await;
        if !q.active {
            return Ok(false);
        }
        if self.mpv.generation() != q.mpv_generation {
            // mpv was restarted under us: what it played is gone, not finished. Stop where it
            // was last heard of; a tap on play loads it again.
            tracing::warn!(position = q.last_position, "mpv restarted; the queue waits at its last position");
            self.end_listening(&mut q, "stopped").await;
            let position = q.last_position;
            q.active = false;
            q.paused = true;
            q.restored = Some(position);
            self.persist(&mut q, position);
            return Ok(false);
        }
        let pos = self.property("playlist-pos").await.and_then(|v| v.as_i64()).context("no playlist-pos")?;
        let idle = self.property_bool("idle-active").await.unwrap_or(false);
        // Where the entry that was playing got to, before this tick reads the next one's.
        let reached = q.last_position;
        if let Some(position) = self.property_f64("time-pos").await {
            q.last_position = position;
        }
        let ended = pos >= 1 || (idle && pos < 0);
        if ended && reached < q.entry_start + 1.0 && self.property("current-ao").await.is_none() {
            // mpv could not open the sound output (the USB speaker unplugged, the card taken
            // by another program): each file then "ends" at once, and the queue would run
            // through to its end in seconds. It waits at this entry instead, for play.
            let fault = if self.output_unplugged().await { "speaker_missing" } else { "output_failed" };
            tracing::warn!(fault, index = q.index, "no sound output; the queue waits");
            self.mpv.command(json!(["stop"])).await?;
            self.end_listening(&mut q, "stopped").await;
            let at = q.entry_start;
            q.active = false;
            q.paused = true;
            q.restored = Some(at);
            q.last_position = at;
            q.fault = Some(fault);
            self.persist(&mut q, at);
            return Ok(false);
        }
        let spoken = q.tracks.get(q.index).is_some_and(|t| t.book_id.is_some() || t.podcast_id.is_some());
        let cut_short = q.tracks.get(q.index).is_some_and(|t| ended_early(t.duration_secs, reached));
        if (pos >= 1 || (idle && pos < 0)) && spoken && cut_short {
            // mpv also "ends" a file when the network drops. A book or an episode that stops
            // well before its length was interrupted, not finished: wait at the last second
            // heard instead of marking it played or moving on.
            tracing::warn!(position = reached, "the stream ended early; waiting there");
            self.mpv.command(json!(["stop"])).await?;
            self.end_listening(&mut q, "stopped").await;
            self.save_position(&q, reached, false);
            q.active = false;
            q.paused = true;
            q.restored = Some(reached);
            q.last_position = reached;
            self.persist(&mut q, reached);
            return Ok(false);
        }
        let paused = self.property_bool("pause").await.unwrap_or(false);
        // A pause from elsewhere (mpv itself, a future hardware button) counts as one too.
        self.paused_changed(&mut q, paused).await;
        if !paused && let Some(l) = q.listening.as_mut() {
            l.listened_secs += TICK.as_secs_f64();
        }

        if pos >= 1 {
            // mpv went on to the prepared entry: that is the queue's next track. An episode
            // that ran to its end is played (a book's file is not the end of the book).
            if let Some(done) = q.tracks.get(q.index).filter(|t| t.podcast_id.is_some()) {
                self.save_track(q.owner.clone(), done, done.duration_secs, true, true);
            }
            self.end_listening(&mut q, "completed").await;
            q.index += 1;
            q.entry_start = 0.0;
            q.last_position = 0.0;
            self.mpv.command(json!(["playlist-remove", 0])).await?;
            q.next_missing = q.index + 1 < q.tracks.len();
            fetch_next = q.next_missing;
            if matches!(q.sleep, Some(Sleep::EndOfPart)) {
                q.sleep = None;
                self.mpv.command(json!(["set_property", "pause", true])).await?;
                q.paused = true;
            } else {
                self.start_listening(&mut q);
            }
            // The new file from its start, so another device resumes here and not in the old one.
            self.save_position(&q, 0.0, false);
            self.persist(&mut q, 0.0);
        } else if idle && pos < 0 && q.index + 1 < q.tracks.len() {
            // Ran out with entries left: the next one never reached mpv (the server was out of
            // reach) or mpv could not open it. Go on to it; if that fails too, the queue waits
            // there, paused, instead of ending and being forgotten.
            if let Some(done) = q.tracks.get(q.index).filter(|t| t.podcast_id.is_some()).cloned() {
                self.save_track(q.owner.clone(), &done, done.duration_secs, true, true);
            }
            self.end_listening(&mut q, "completed").await;
            q.index += 1;
            if let Err(err) = self.load_from(&mut q, 0.0).await {
                tracing::warn!(%err, index = q.index, "going on to the next entry; the queue waits there");
                q.active = false;
                q.paused = true;
                q.restored = Some(0.0);
                q.last_position = 0.0;
                self.persist(&mut q, 0.0);
            }
        } else if idle && pos < 0 {
            // Ran out: the last file ended, so a book is finished.
            if let Some(last) = q.tracks.get(q.index).cloned() {
                self.save_position(&q, last.duration_secs, true);
            }
            self.end_listening(&mut q, "completed").await;
            q.active = false;
            q.sleep = None;
            self.forget_persisted(&mut q);
        } else {
            // Not every tick: a server that does not answer is asked again in 15 s.
            if q.next_missing && q.next_tried.is_none_or(|t| t.elapsed() >= Duration::from_secs(15)) {
                fetch_next = true;
            }
            if let Some(Sleep::At(at)) = q.sleep
                && Instant::now() >= at
            {
                q.sleep = None;
                self.mpv.command(json!(["set_property", "pause", true])).await?;
                self.paused_changed(&mut q, true).await;
            }
            let due = q.last_saved.is_none_or(|t| t.elapsed() >= SAVE_EVERY);
            if !paused
                && due
                && let Some(position) = self.property_f64("time-pos").await
            {
                self.save_position(&q, position, false);
                q.last_saved = Some(Instant::now());
                if q.last_persisted.is_none_or(|t| t.elapsed() >= PERSIST_EVERY) {
                    self.persist(&mut q, position);
                    q.last_persisted = Some(Instant::now());
                }
            }
        }
        Ok(fetch_next)
    }

    // --- the server's record ------------------------------------------------------------


    /// Saves the place in the book playing; does nothing for music. Sent in the background
    /// so a slow server never holds up playback.
    fn save_position(&self, q: &Queue, position: f64, completed: bool) {
        let Some(track) = q.tracks.get(q.index) else { return };
        self.save_track(q.owner.clone(), track, position, completed, q.index + 1 == q.tracks.len());
    }

    /// Book: the place in the file (only the book's last file can finish it). Episode: the
    /// place in the episode, or played. Music: nothing to keep.
    fn save_track(&self, owner: Option<String>, track: &Track, position: f64, completed: bool, last_in_queue: bool) {
        let Some((path, body)) = Self::progress_request(track, position, completed, last_in_queue) else { return };
        let auth = Arc::clone(&self.auth);
        tokio::spawn(async move {
            if let Err(err) = auth.send_json_as(owner.as_deref(), Method::PUT, &path, &body).await {
                tracing::warn!(%err, path, "saving the listening position");
            }
        });
    }

    fn progress_request(track: &Track, position: f64, completed: bool, last_in_queue: bool) -> Option<(String, Value)> {
        Some(if let Some(book_id) = &track.book_id {
            (
                format!("/api/v1/playback/books/{}/progress", crate::library::encode(book_id)),
                json!({
                    "file_id": track.id,
                    "position_secs": position.max(0.0),
                    "completed": completed && last_in_queue,
                    "device_kind": crate::api::DEVICE_KIND,
                }),
            )
        } else if track.podcast_id.is_some() {
            (
                format!("/api/v1/playback/episodes/{}/progress", crate::library::encode(&track.id)),
                json!({
                    // A played episode starts over next time.
                    "position_secs": if completed { 0.0 } else { position.max(0.0) },
                    "completed": completed,
                    "device_kind": crate::api::DEVICE_KIND,
                }),
            )
        } else {
            return None;
        })
    }

    fn start_listening(&self, q: &mut Queue) {
        let Some(track) = q.tracks.get(q.index).cloned() else { return };
        let n = self.sessions.fetch_add(1, Ordering::Relaxed);
        q.listening = Some(Listening {
            track,
            started_at: chrono::Utc::now().to_rfc3339(),
            listened_secs: 0.0,
            id: format!("ownbox-{:x}-{n}", chrono::Utc::now().timestamp_millis()),
        });
    }

    /// Reports the listening that just ended (`completed`, `skipped`, `stopped`, `replaced`).
    async fn end_listening(&self, q: &mut Queue, reason: &str) {
        let Some(body) = self.listening_report(q, reason).await else { return };
        let auth = Arc::clone(&self.auth);
        let owner = q.owner.clone();
        tokio::spawn(async move {
            if let Err(err) = auth.send_json_as(owner.as_deref(), Method::POST, "/api/v1/playback/sessions", &body).await {
                tracing::warn!(%err, "reporting the listening session");
            }
        });
    }

    async fn listening_report(&self, q: &mut Queue, reason: &str) -> Option<Value> {
        let l = q.listening.take()?;
        // The server keeps no stations: radio is listened to, not reported.
        if !worth_reporting(reason, l.listened_secs, l.track.stream.is_some()) {
            return None;
        }
        let speed = self.property_f64("speed").await.unwrap_or(1.0);
        let (kind, item, part) = match (&l.track.book_id, &l.track.podcast_id) {
            (Some(book), _) => ("audiobook", book.clone(), Some(l.track.id.clone())),
            (None, Some(_)) => ("podcast", l.track.id.clone(), None),
            (None, None) => ("music", l.track.id.clone(), None),
        };
        let body = json!({ "sessions": [{
            "media_kind": kind,
            "item_id": item,
            "part_id": part,
            "started_at": l.started_at,
            "ended_at": chrono::Utc::now().to_rfc3339(),
            "seconds_listened": l.listened_secs.round() as i64,
            "playback_speed": speed,
            "device_kind": crate::api::DEVICE_KIND,
            "client_session_id": l.id,
            "ended_reason": reason,
        }]});
        Some(body)
    }
}

/// Whether a stretch of listening goes to the server. Radio never does: the server keeps no
/// stations.
fn worth_reporting(reason: &str, listened_secs: f64, station: bool) -> bool {
    let min = if reason == "skipped" { MIN_SKIP_SECS } else { MIN_SESSION_SECS };
    !station && listened_secs >= min
}

/// Whether a file stopped well before its length: the network dropped, not the end. The
/// position is read twice a second, so a file played to its end is seen within a second
/// of it; ten seconds leaves room for lengths the tags round.
fn ended_early(duration_secs: f64, reached_secs: f64) -> bool {
    duration_secs > 30.0 && reached_secs < duration_secs - 10.0
}

/// A new draw on the end of a shuffled queue; of the played tracks only the last few stay.
fn extend_shuffle(q: &mut Queue, more: Vec<Track>) {
    let had_next = q.index + 1 < q.tracks.len();
    q.tracks.extend(more);
    if q.index > SHUFFLE_KEEP_PLAYED {
        let gone = q.index - SHUFFLE_KEEP_PLAYED;
        q.tracks.drain(..gone);
        q.index -= gone;
    }
    if q.active && !had_next {
        // The tick puts the new next entry into mpv, for a gapless join.
        q.next_missing = true;
        q.next_tried = None;
    }
    q.shuffle_tried = None;
}

/// A temporary file and a rename keep a half-written file from ever being read.
fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn read_listener(path: &Path) -> Listener {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
            tracing::warn!(%err, path = %path.display(), "unreadable saved queue; starting empty");
            Listener::default()
        }),
        Err(_) => Listener::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(n: usize) -> Track {
        serde_json::from_value(json!({
            "id": format!("t{n}"), "title": "", "artist": "", "album": null, "album_id": null,
            "image": null, "duration_secs": 180.0, "disc": null, "number": null,
        }))
        .unwrap()
    }

    #[test]
    fn a_quick_skip_is_reported_and_a_quick_stop_is_not() {
        assert!(worth_reporting("skipped", 2.0, false));
        assert!(!worth_reporting("skipped", 0.5, false), "not heard at all");
        assert!(!worth_reporting("stopped", 2.0, false));
        assert!(worth_reporting("completed", 180.0, false));
        assert!(!worth_reporting("skipped", 60.0, true), "a station is never reported");
    }

    #[test]
    fn a_shuffle_grows_at_its_end_and_lets_old_tracks_go() {
        let mut q = Queue { tracks: (0..50).map(song).collect(), index: 45, active: true, shuffle: true, ..Default::default() };
        extend_shuffle(&mut q, (50..100).map(song).collect());
        // 20 played ones kept behind the one playing; it is still the same track.
        assert_eq!(q.index, SHUFFLE_KEEP_PLAYED);
        assert_eq!(q.tracks[q.index].id, "t45");
        assert_eq!(q.tracks.len(), SHUFFLE_KEEP_PLAYED + 55);
        assert_eq!(q.tracks.last().unwrap().id, "t99");
        assert!(!q.next_missing, "the next entry was in mpv already");
    }

    #[test]
    fn a_shuffle_at_its_last_track_asks_for_the_new_next() {
        let mut q = Queue { tracks: (0..5).map(song).collect(), index: 4, active: true, shuffle: true, ..Default::default() };
        extend_shuffle(&mut q, (5..10).map(song).collect());
        assert_eq!((q.index, q.tracks.len()), (4, 10));
        assert!(q.next_missing);
    }

    #[test]
    fn a_queue_saved_before_the_shuffle_is_not_one() {
        let q: SavedQueue = serde_json::from_str(r#"{"tracks":[],"index":0,"position_secs":0}"#).unwrap();
        assert!(!q.shuffle);
    }

    #[test]
    fn a_queue_saved_before_playlists_had_places_still_reads() {
        let old = r#"{"tracks":[],"index":0,"position_secs":12.5}"#;
        let q: SavedQueue = serde_json::from_str(old).unwrap();
        assert_eq!(q.position_secs, 12.5);
        assert!(q.source.is_none());
        let empty: Listener = serde_json::from_str("{}").unwrap();
        assert!(empty.queue.is_none() && empty.places.is_empty());
    }

    #[test]
    fn a_file_played_to_its_end_is_finished() {
        assert!(!ended_early(1800.0, 1799.6));
        assert!(!ended_early(1800.0, 1792.0));
    }

    #[test]
    fn a_file_cut_off_midway_is_interrupted() {
        assert!(ended_early(1800.0, 412.0));
        assert!(ended_early(1800.0, 0.0));
    }

    #[test]
    fn very_short_files_are_never_called_interrupted() {
        assert!(!ended_early(20.0, 3.0));
    }
}
