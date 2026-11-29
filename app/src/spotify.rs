//! Spotify's Web API, signed in with the user's own app (Client ID in the
//! settings, made on developer.spotify.com): each user owns their app, so
//! its development-mode limits are theirs alone. Used by the library style
//! for what SMTC and BluOS can't do: the artist's albums, search, playing
//! an album or song, liking it, the volume and Spotify Connect devices.
//!
//! Sign-in is OAuth with PKCE (no secret): the browser opens Spotify's
//! page and comes back to a one-shot server on 127.0.0.1:8898. The tokens
//! are kept in `%APPDATA%\OZBEAT\spotify.json`. All requests run on one
//! thread of their own; the UI reads [`Shared`] and sends [`Cmd`]s.

#[path = "spotify/radio.rs"]
mod radio;

use mv_core::{NowPlaying, PlaybackState, SourceEvent, SourceId, Track};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::ColorImage;
use serde_json::{Value, json};

/// Has to be listed under the app's Redirect URIs on Spotify's dashboard.
pub const REDIRECT: &str = "http://127.0.0.1:8898/callback";
const PORT: u16 = 8898;
const SCOPES: &str = "user-read-playback-state user-modify-playback-state \
user-read-currently-playing user-library-read user-library-modify \
playlist-read-private playlist-read-collaborative \
user-top-read user-follow-read user-read-recently-played";
/// Without it a sign-in from before the playlists lists only public ones:
/// the playlists ask to sign in again.
const PLAYLIST_SCOPE: &str = "playlist-read-private";
/// What the home page needs beyond the rest: the history, the followed
/// artists and the most played ones (for the mixes).
const HOME_SCOPES: [&str; 3] = ["user-top-read", "user-follow-read", "user-read-recently-played"];
/// At most this many playlists, and songs of one playlist, are listed.
const MAX_PLAYLISTS: usize = 200;
const MAX_PLAYLIST_ROWS: usize = 500;
const API: &str = "https://api.spotify.com/v1";
/// How long the browser has to come back from Spotify's sign-in page.
const LOGIN_WAIT: Duration = Duration::from_secs(180);
/// Covers are fetched at about this size, in pixels.
const COVER_PX: u32 = 640;
/// Grid cards take this size of picture, rows in a list a small one.
const CARD_PX: i64 = 300;
const THUMB_PX: i64 = 64;

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// No Client ID in the settings yet.
    NoClient,
    SignedOut,
    /// The browser is on Spotify's sign-in page.
    Waiting,
    Ready,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Album,
    Track,
    Artist,
    /// A playlist, or the liked songs (`spotify:user:…:collection`).
    Playlist,
    /// A podcast, and one of its episodes.
    Show,
    Episode,
    /// Endless songs like an artist's (`artist_id`), made here: Spotify
    /// no longer gives apps its own radio.
    Mix,
}

impl Kind {
    /// Opens as a list of songs (on the left) rather than just playing.
    pub fn has_songs(self) -> bool {
        matches!(self, Self::Album | Self::Playlist)
    }
}

/// One cover on the carousel: an album, a song or an artist.
#[derive(Clone, Debug)]
pub struct Card {
    pub kind: Kind,
    pub uri: String,
    pub title: String,
    pub subtitle: String,
    pub image: Option<String>,
    /// Its (first) artist, for an album or a song.
    pub artist_id: String,
    pub artist: String,
}

/// A song on an album's track list, a playlist or the queue.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub uri: String,
    pub title: String,
    pub artists: String,
    pub length: Duration,
    /// Its album's cover, small (none on an album's own list).
    pub image: Option<String>,
    pub artist_ids: Vec<String>,
}

/// What a search found, sorted by kind, and the one it most likely meant.
#[derive(Clone, Debug, Default)]
pub struct Found {
    pub query: String,
    pub top: Option<Card>,
    pub tracks: Vec<Card>,
    pub artists: Vec<Card>,
    pub albums: Vec<Card>,
    pub playlists: Vec<Card>,
    pub shows: Vec<Card>,
    pub episodes: Vec<Card>,
}

impl Found {
    pub fn is_empty(&self) -> bool {
        self.top.is_none()
            && self.tracks.is_empty()
            && self.artists.is_empty()
            && self.albums.is_empty()
            && self.playlists.is_empty()
            && self.shows.is_empty()
            && self.episodes.is_empty()
    }
}

/// The home page's shelves; each `None` until it came.
#[derive(Clone, Debug, Default)]
pub struct Home {
    pub recent: Option<Vec<Card>>,
    pub mixes: Option<Vec<Card>>,
    pub artists: Option<Vec<Card>>,
    pub albums: Option<Vec<Card>>,
    pub new: Option<Vec<Card>>,
    /// Signed in before the home page: the history, followed artists and
    /// mixes need a new sign-in.
    pub needs_login: bool,
}

/// What plays and what comes after it.
#[derive(Clone, Debug, Default)]
pub struct Queue {
    pub now: Option<Row>,
    pub next: Vec<Row>,
}

/// An album with its songs in order.
#[derive(Clone, Debug)]
pub struct Album {
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub year: String,
    pub image: Option<String>,
    pub rows: Vec<Row>,
    /// A playlist of someone else's: Spotify shows its songs only to its
    /// owner and collaborators, it can only be played.
    pub closed: bool,
}

#[derive(Clone, Debug)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub active: bool,
}

/// What Spotify says plays.
#[derive(Clone, Debug)]
pub struct Player {
    pub track_uri: String,
    pub title: String,
    pub artists: String,
    pub album: String,
    pub image: Option<String>,
    pub playing: bool,
    pub shuffle: bool,
    pub repeat: mv_core::Repeat,
    /// Where the song was when Spotify said so, and when that was.
    pub progress: Duration,
    pub progress_at: Instant,
    pub length: Duration,
    /// The device playing, by name.
    pub device: String,
    pub album_uri: String,
    pub artist: String,
    pub volume: Option<u8>,
    /// What it plays from: an album, a playlist, the liked songs.
    pub context_uri: String,
}

impl Player {
    /// Where the song is now, running on from what Spotify said.
    pub fn position(&self) -> Duration {
        let run = if self.playing { self.progress_at.elapsed() } else { Duration::ZERO };
        (self.progress + run).min(self.length.max(self.progress))
    }
}

pub struct Shared {
    pub status: Status,
    pub player: Option<Player>,
    /// An artist's albums and singles, newest first: the playing one's,
    /// or (`pinned`) the one picked from the search.
    pub albums: Vec<Card>,
    /// Whose albums they are: (id, name).
    pub albums_of: (String, String),
    pub pinned: bool,
    /// The album asked for last, with its songs.
    pub album: Option<Album>,
    /// What the last search found.
    pub results: Option<Found>,
    pub home: Home,
    /// What comes next, asked for while the library is open.
    pub queue: Option<Queue>,
    /// Whose songs the mix playing is like, while one plays.
    pub radio: Option<String>,
    /// The user's playlists, own and saved, the liked songs first; `None`
    /// until asked for.
    pub playlists: Option<Vec<Card>>,
    /// Signed in before playlists were asked for: they need a new sign-in.
    pub needs_login: bool,
    pub devices: Vec<Device>,
    /// Covers fetched since the UI last took them.
    pub images: Vec<(String, ColorImage)>,
    /// The last thing that went wrong, and when, to show for a moment.
    pub error: Option<(String, Instant)>,
    /// Bumped on every change, so the UI knows to look.
    pub version: u64,
}

pub enum Cmd {
    SetClient(String),
    Login,
    Logout,
    Poll,
    Search(String),
    Play(String, Kind),
    /// The album (`context`) from this song on.
    PlayFrom(String, String),
    /// The albums of this artist (id, name) on the carousel, until `Follow`.
    Artist(String, String),
    /// The albums of whoever plays on the carousel again.
    Follow,
    /// An album's or a playlist's track list.
    Album(String),
    /// The user's playlists, again from Spotify.
    Playlists,
    /// The home page's shelves, again from Spotify.
    Home,
    /// What comes next.
    Queue,
    /// A mix: the song (uri, title) if any, and after it songs like the
    /// artist's (id, name).
    Radio(Option<(String, String)>, String, String),
    /// Skips this many songs ahead in the queue.
    SkipTo(usize),
    Volume(u8),
    Transfer(String),
    Devices,
    /// Resume (true) or pause, on whatever device plays.
    Playing(bool),
    Next,
    Previous,
    Shuffle(bool),
    Repeat(mv_core::Repeat),
    Seek(Duration),
    /// Pause if it plays, else resume.
    Toggle,
}

/// The worker of the one [`Spotify`], for the playback keys and buttons
/// while it is the source.
static REMOTE: std::sync::OnceLock<Mutex<Sender<Cmd>>> = std::sync::OnceLock::new();

/// Sends `cmd` to Spotify; for controlling it as the source.
pub fn remote(cmd: Cmd) {
    if let Some(tx) = REMOTE.get() {
        let _ = tx.lock().unwrap().send(cmd);
    }
}

/// How often Spotify is asked what plays, to be a source like a player in
/// reach (the library asks more often while it's up).
const SOURCE_POLL: Duration = Duration::from_secs(2);

pub struct Spotify {
    tx: Sender<Cmd>,
    pub shared: Arc<Mutex<Shared>>,
    covers: Covers,
}

/// Fetches covers on threads of their own, so a page full of them doesn't
/// hold up the buttons: the last asked for first (what's on screen now).
#[derive(Clone)]
struct Covers {
    wanted: Arc<(Mutex<(Vec<String>, HashSet<String>)>, std::sync::Condvar)>,
}

impl Covers {
    fn new(shared: Arc<Mutex<Shared>>) -> Self {
        let covers = Self { wanted: Arc::new((Mutex::new((Vec::new(), HashSet::new())), std::sync::Condvar::new())) };
        let http = reqwest::blocking::Client::builder().timeout(Duration::from_secs(12)).build().expect("http client");
        for n in 0..3 {
            let covers = covers.clone();
            let shared = shared.clone();
            let http = http.clone();
            std::thread::Builder::new()
                .name(format!("spotify-covers-{n}"))
                .spawn(move || covers.run(&shared, &http))
                .expect("failed to spawn cover thread");
        }
        covers
    }

    /// Asks for `url` once; asked again only if it failed.
    fn want(&self, url: &str) {
        let (lock, ready) = &*self.wanted;
        let mut w = lock.lock().unwrap();
        if w.1.insert(url.to_owned()) {
            w.0.push(url.to_owned());
            ready.notify_one();
        }
    }

    fn run(&self, shared: &Mutex<Shared>, http: &reqwest::blocking::Client) {
        let (lock, ready) = &*self.wanted;
        loop {
            let url = {
                let mut w = lock.lock().unwrap();
                loop {
                    if let Some(url) = w.0.pop() {
                        break url;
                    }
                    w = ready.wait(w).unwrap();
                }
            };
            let picture = http
                .get(&url)
                .send()
                .and_then(|r| r.bytes())
                .ok()
                .and_then(|bytes| image::load_from_memory(&bytes).ok());
            let Some(picture) = picture else {
                lock.lock().unwrap().1.remove(&url);
                std::thread::sleep(Duration::from_millis(500));
                continue;
            };
            let picture = picture.thumbnail(COVER_PX, COVER_PX).to_rgba8();
            let size = [picture.width() as usize, picture.height() as usize];
            let pixels = ColorImage::from_rgba_unmultiplied(size, picture.as_raw());
            let mut sh = shared.lock().unwrap();
            sh.images.push((url, pixels));
            sh.version += 1;
        }
    }
}

impl Spotify {
    pub fn new(client_id: &str) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            status: Status::NoClient,
            player: None,
            albums: Vec::new(),
            albums_of: (String::new(), String::new()),
            pinned: false,
            album: None,
            results: None,
            home: Home::default(),
            queue: None,
            radio: None,
            playlists: None,
            needs_login: false,
            devices: Vec::new(),
            images: Vec::new(),
            error: None,
            version: 0,
        }));
        let (tx, rx) = mpsc::channel();
        let _ = REMOTE.set(Mutex::new(tx.clone()));
        let covers = Covers::new(shared.clone());
        let worker = Worker::new(shared.clone(), client_id.trim().to_owned(), covers.clone());
        std::thread::Builder::new()
            .name("spotify".into())
            .spawn(move || worker.run(&rx))
            .expect("failed to spawn spotify thread");
        Self { tx, shared, covers }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// Asks for a cover the UI wants to draw and doesn't have yet.
    pub fn want_cover(&self, url: &str) {
        self.covers.want(url);
    }

    pub fn status(&self) -> Status {
        self.shared.lock().unwrap().status.clone()
    }
}

struct Tokens {
    access: String,
    refresh: String,
    /// Unix seconds.
    expires: u64,
    /// What the user allowed, space-separated.
    scope: String,
}

struct Worker {
    shared: Arc<Mutex<Shared>>,
    client_id: String,
    tokens: Option<Tokens>,
    http: reqwest::blocking::Client,
    covers: Covers,
    /// The mix playing, if one does.
    radio: Option<radio::Radio>,
    /// The user's own songs in their lists, for what goes with what.
    corpus: radio::Corpus,
    /// Artists' best songs, asked once.
    top_tracks: std::collections::HashMap<String, Vec<Row>>,
    albums_of: String,
    pinned: bool,
    album_cache: std::collections::HashMap<String, Album>,
    /// The device that played last, for when none is active any more.
    last_device: String,
    /// When Spotify was last asked what plays.
    polled: Option<Instant>,
    /// The user's id, for the liked songs' context.
    user_id: String,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn token_path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("OZBEAT").join("spotify.json"))
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn enc(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn b64url(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

pub fn open_url(url: &str) {
    #[cfg(windows)]
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    // The Android build (`android/`) compiles this file too.
    #[cfg(target_os = "android")]
    crate::platform::open_url(url);
}

fn artists(v: &Value) -> String {
    v.as_array()
        .map(|a| a.iter().map(|x| s(&x["name"])).collect::<Vec<_>>().join(", "))
        .unwrap_or_default()
}

/// Spotify as a source.
fn source_id() -> SourceId {
    SourceId::new(SourceId::WEB, "account")
}

/// What Spotify plays, the way a player in reach would tell it.
fn now_playing(p: &Player) -> NowPlaying {
    NowPlaying {
        track: Track {
            title: p.title.clone(),
            artist: Some(p.artists.clone()).filter(|a| !a.is_empty()),
            album: Some(p.album.clone()).filter(|a| !a.is_empty()),
            art_url: p.image.clone(),
        },
        state: if p.playing { PlaybackState::Playing } else { PlaybackState::Paused },
        duration: Some(p.length).filter(|d| !d.is_zero()),
        position: Some(p.progress),
        position_at: std::time::SystemTime::now(),
        device: Some(if p.device.is_empty() { "Spotify".to_owned() } else { format!("Spotify · {}", p.device) }),
        volume: p.volume.map(|v| f32::from(v) / 100.0),
        muted: false,
        shuffle: Some(p.shuffle),
        repeat: Some(p.repeat),
        radio: None,
    }
}

/// The picture closest to [`COVER_PX`] wide.
fn image(v: &Value) -> Option<String> {
    image_near(v, COVER_PX as i64)
}

/// Of Spotify's sizes of a picture, the one closest to `px` wide.
fn image_near(v: &Value, px: i64) -> Option<String> {
    let images = v.as_array()?;
    images
        .iter()
        .min_by_key(|i| (i["width"].as_i64().unwrap_or(640) - px).abs())
        .map(|i| s(&i["url"]).to_owned())
        .filter(|u| !u.is_empty())
}

/// The 640 px version of an album cover at 300 px, for the carousel's
/// big middle card: Spotify names the sizes by a part of the address.
pub fn big_cover(url: &str) -> String {
    url.replace("ab67616d00001e02", "ab67616d0000b273")
}

/// A song (or an episode) as a row of a list, its cover small.
fn row(t: &Value) -> Row {
    let episode = !t["artists"].is_array();
    Row {
        uri: s(&t["uri"]).to_owned(),
        title: s(&t["name"]).to_owned(),
        artists: if episode { s(&t["show"]["name"]).to_owned() } else { artists(&t["artists"]) },
        length: Duration::from_millis(t["duration_ms"].as_u64().unwrap_or(0)),
        image: image_near(if episode { &t["images"] } else { &t["album"]["images"] }, THUMB_PX),
        artist_ids: t["artists"].as_array().map(|a| a.iter().map(|x| s(&x["id"]).to_owned()).filter(|x| !x.is_empty()).collect()).unwrap_or_default(),
    }
}

fn playlist_card(p: &Value) -> Option<Card> {
    let uri = s(&p["uri"]);
    (!uri.is_empty()).then(|| Card {
        kind: Kind::Playlist,
        uri: uri.to_owned(),
        title: s(&p["name"]).to_owned(),
        subtitle: s(&p["owner"]["display_name"]).to_owned(),
        image: image_near(&p["images"], CARD_PX),
        artist_id: s(&p["owner"]["id"]).to_owned(),
        artist: s(&p["owner"]["display_name"]).to_owned(),
    })
}

fn show_card(v: &Value) -> Option<Card> {
    let uri = s(&v["uri"]);
    (!uri.is_empty()).then(|| Card {
        kind: Kind::Show,
        uri: uri.to_owned(),
        title: s(&v["name"]).to_owned(),
        subtitle: s(&v["publisher"]).to_owned(),
        image: image_near(&v["images"], CARD_PX),
        artist_id: String::new(),
        artist: s(&v["publisher"]).to_owned(),
    })
}

fn episode_card(v: &Value) -> Option<Card> {
    let uri = s(&v["uri"]);
    (!uri.is_empty()).then(|| {
        let date = s(&v["release_date"]);
        Card {
            kind: Kind::Episode,
            uri: uri.to_owned(),
            title: s(&v["name"]).to_owned(),
            subtitle: date.to_owned(),
            image: image_near(&v["images"], CARD_PX),
            artist_id: String::new(),
            artist: String::new(),
        }
    })
}

/// A mix of songs like `artist`'s, with its picture.
fn mix_card(a: &Value) -> Option<Card> {
    let id = s(&a["id"]);
    (!id.is_empty()).then(|| Card {
        kind: Kind::Mix,
        uri: format!("ozbeat:mix:{id}"),
        title: format!("Mix · {}", s(&a["name"])),
        subtitle: "Podobné skladby, bez konce".to_owned(),
        image: image_near(&a["images"], CARD_PX),
        artist_id: id.to_owned(),
        artist: s(&a["name"]).to_owned(),
    })
}

fn album_card(a: &Value) -> Option<Card> {
    let uri = s(&a["uri"]);
    (!uri.is_empty()).then(|| {
        let year = s(&a["release_date"]).get(..4).unwrap_or("");
        let kind = match s(&a["album_type"]) {
            "single" => "Singl",
            "compilation" => "Kompilace",
            _ => "Album",
        };
        Card {
            kind: Kind::Album,
            uri: uri.to_owned(),
            title: s(&a["name"]).to_owned(),
            subtitle: if year.is_empty() { kind.to_owned() } else { format!("{year} · {kind}") },
            image: image_near(&a["images"], CARD_PX),
            artist_id: s(&a["artists"][0]["id"]).to_owned(),
            artist: artists(&a["artists"]),
        }
    })
}

fn track_card(t: &Value) -> Option<Card> {
    let uri = s(&t["uri"]);
    (!uri.is_empty()).then(|| Card {
        kind: Kind::Track,
        uri: uri.to_owned(),
        title: s(&t["name"]).to_owned(),
        subtitle: artists(&t["artists"]),
        image: image_near(&t["album"]["images"], CARD_PX),
        artist_id: s(&t["artists"][0]["id"]).to_owned(),
        artist: artists(&t["artists"]),
    })
}

fn artist_card(a: &Value) -> Option<Card> {
    let uri = s(&a["uri"]);
    (!uri.is_empty()).then(|| Card {
        kind: Kind::Artist,
        uri: uri.to_owned(),
        title: s(&a["name"]).to_owned(),
        subtitle: "Interpret".to_owned(),
        image: image_near(&a["images"], CARD_PX),
        artist_id: s(&a["id"]).to_owned(),
        artist: s(&a["name"]).to_owned(),
    })
}

impl Worker {
    fn new(shared: Arc<Mutex<Shared>>, client_id: String, covers: Covers) -> Self {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
            .expect("http client");
        let mut w = Self {
            shared,
            client_id,
            tokens: None,
            http,
            covers,
            radio: None,
            corpus: radio::Corpus::default(),
            top_tracks: std::collections::HashMap::new(),
            albums_of: String::new(),
            pinned: false,
            album_cache: std::collections::HashMap::new(),
            last_device: String::new(),
            polled: None,
            user_id: String::new(),
        };
        w.load_tokens();
        w.set_status(w.idle_status());
        w.note_scope();
        w
    }

    fn idle_status(&self) -> Status {
        match (self.client_id.is_empty(), &self.tokens) {
            (true, _) => Status::NoClient,
            (false, None) => Status::SignedOut,
            (false, Some(_)) => Status::Ready,
        }
    }

    fn change(&self, f: impl FnOnce(&mut Shared)) {
        let mut sh = self.shared.lock().unwrap();
        f(&mut sh);
        sh.version += 1;
    }

    fn set_status(&self, status: Status) {
        self.change(|sh| sh.status = status);
    }

    /// Whether the sign-in lets the private playlists be read.
    fn note_scope(&self) {
        let lacks = |scope: &str| self.tokens.as_ref().is_some_and(|t| !t.scope.split(' ').any(|x| x == scope));
        let missing = lacks(PLAYLIST_SCOPE);
        let home = HOME_SCOPES.iter().any(|s| lacks(s));
        self.change(|sh| {
            sh.needs_login = missing;
            sh.home.needs_login = home;
        });
    }

    fn load_tokens(&mut self) {
        let saved = token_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok());
        self.tokens = saved
            .filter(|v| s(&v["client_id"]) == self.client_id && !self.client_id.is_empty())
            .map(|v| Tokens {
                access: s(&v["access"]).to_owned(),
                refresh: s(&v["refresh"]).to_owned(),
                expires: v["expires"].as_u64().unwrap_or(0),
                scope: s(&v["scope"]).to_owned(),
            })
            .filter(|t| !t.refresh.is_empty());
    }

    fn save_tokens(&self) {
        let Some(path) = token_path() else { return };
        let body = match &self.tokens {
            Some(t) => json!({"client_id": self.client_id, "access": t.access, "refresh": t.refresh, "expires": t.expires, "scope": t.scope}).to_string(),
            None => {
                let _ = std::fs::remove_file(path);
                return;
            }
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, body);
    }

    fn run(mut self, rx: &Receiver<Cmd>) {
        loop {
            // Signed in, it keeps asking what plays, so the lyrics follow
            // Spotify on any device, with no player app on this computer.
            let cmd = match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self.tokens.is_some() && self.polled.is_none_or(|t| t.elapsed() >= SOURCE_POLL) {
                        self.poll();
                    } else if self.tokens.is_some() {
                        // Between the polls, a page at a time, the user's
                        // lists for the mixes.
                        self.corpus_step();
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            // Polls pile up while a slow request runs; one is enough.
            let mut cmds = vec![cmd];
            while let Ok(next) = rx.try_recv() {
                if !(matches!(next, Cmd::Poll) && cmds.iter().any(|c| matches!(c, Cmd::Poll))) {
                    cmds.push(next);
                }
            }
            for cmd in cmds {
                self.handle(cmd);
            }
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::SetClient(id) => {
                let id = id.trim().to_owned();
                if id != self.client_id {
                    self.client_id = id;
                    self.load_tokens();
                    self.set_status(self.idle_status());
                }
            }
            Cmd::Login => {
                if self.client_id.is_empty() {
                    return;
                }
                self.set_status(Status::Waiting);
                match self.login() {
                    Ok(()) => {
                        self.set_status(Status::Ready);
                        self.note_scope();
                        // Asked for before the new sign-in, they'd be the public ones only.
                        let asked = self.shared.lock().unwrap().playlists.is_some();
                        if asked {
                            self.playlists();
                        }
                        self.home();
                        self.poll();
                    }
                    Err(e) => self.set_status(Status::Failed(e)),
                }
            }
            Cmd::Logout => {
                crate::pipeline::report(SourceEvent::Gone(source_id()));
                self.tokens = None;
                self.save_tokens();
                self.albums_of.clear();
                self.user_id.clear();
                self.album_cache.clear();
                self.radio = None;
                self.corpus = radio::Corpus::default();
                self.change(|sh| {
                    sh.player = None;
                    sh.albums.clear();
                    sh.results = None;
                    sh.playlists = None;
                    sh.needs_login = false;
                    sh.devices.clear();
                    sh.home = Home::default();
                    sh.queue = None;
                    sh.radio = None;
                });
                self.set_status(self.idle_status());
            }
            _ if self.tokens.is_none() => {}
            Cmd::Poll => self.poll(),
            Cmd::Search(q) => self.search(&q),
            Cmd::Play(uri, kind) => {
                let body = match kind {
                    Kind::Track | Kind::Episode => json!({ "uris": [uri] }),
                    Kind::Album | Kind::Artist | Kind::Playlist | Kind::Show => json!({ "context_uri": uri }),
                    Kind::Mix => {
                        let id = uri.rsplit(':').next().unwrap_or("").to_owned();
                        let name = self.artist_name(&id);
                        self.start_radio(None, &id, &name);
                        return;
                    }
                };
                self.stop_radio();
                self.player_cmd("PUT", "/me/player/play", Some(&body));
                std::thread::sleep(Duration::from_millis(400));
                self.poll();
            }
            Cmd::Radio(track, id, name) => self.start_radio(track, &id, &name),
            Cmd::Home => self.home(),
            Cmd::Queue => self.queue(),
            Cmd::SkipTo(n) => {
                for _ in 0..n.clamp(1, 20) {
                    self.player_cmd("POST", "/me/player/next", None);
                }
                self.settle();
                self.queue();
            }
            Cmd::Volume(level) => {
                self.player_cmd("PUT", &format!("/me/player/volume?volume_percent={}", level.min(100)), None);
                self.change(|sh| {
                    if let Some(p) = &mut sh.player {
                        p.volume = Some(level);
                    }
                });
            }
            Cmd::Transfer(id) => {
                self.player_cmd("PUT", "/me/player", Some(&json!({ "device_ids": [id], "play": true })));
                std::thread::sleep(Duration::from_millis(600));
                self.devices();
                self.poll();
            }
            Cmd::Devices => self.devices(),
            Cmd::Toggle => {
                let playing = self.shared.lock().unwrap().player.as_ref().is_some_and(|p| p.playing);
                self.handle(Cmd::Playing(!playing));
            }
            Cmd::Playing(on) => {
                self.player_cmd("PUT", if on { "/me/player/play" } else { "/me/player/pause" }, None);
                self.change(|sh| {
                    if let Some(p) = &mut sh.player {
                        p.progress = p.position();
                        p.progress_at = Instant::now();
                        p.playing = on;
                    }
                });
                self.settle();
            }
            Cmd::Next => {
                self.player_cmd("POST", "/me/player/next", None);
                self.settle();
            }
            Cmd::Previous => {
                self.player_cmd("POST", "/me/player/previous", None);
                self.settle();
            }
            Cmd::Shuffle(on) => {
                self.player_cmd("PUT", &format!("/me/player/shuffle?state={on}"), None);
                self.change(|sh| {
                    if let Some(p) = &mut sh.player {
                        p.shuffle = on;
                    }
                });
                self.settle();
            }
            Cmd::Repeat(repeat) => {
                let state = match repeat {
                    mv_core::Repeat::Off => "off",
                    mv_core::Repeat::All => "context",
                    mv_core::Repeat::One => "track",
                };
                self.player_cmd("PUT", &format!("/me/player/repeat?state={state}"), None);
                self.change(|sh| {
                    if let Some(p) = &mut sh.player {
                        p.repeat = repeat;
                    }
                });
                self.settle();
            }
            Cmd::Seek(at) => {
                self.player_cmd("PUT", &format!("/me/player/seek?position_ms={}", at.as_millis()), None);
                self.change(|sh| {
                    if let Some(p) = &mut sh.player {
                        p.progress = at;
                        p.progress_at = Instant::now();
                    }
                });
                self.settle();
            }
            Cmd::PlayFrom(context, track) => {
                self.stop_radio();
                let body = json!({ "context_uri": context, "offset": { "uri": track } });
                self.player_cmd("PUT", "/me/player/play", Some(&body));
                std::thread::sleep(Duration::from_millis(400));
                self.poll();
            }
            Cmd::Artist(id, name) => {
                self.pinned = true;
                self.albums_of = id.clone();
                self.albums(&id, &name);
            }
            Cmd::Follow => {
                self.pinned = false;
                self.albums_of.clear();
                self.poll();
            }
            Cmd::Album(uri) => self.album(&uri),
            Cmd::Playlists => self.playlists(),
        }
    }

    fn player_cmd(&mut self, method: &str, path: &str, body: Option<&Value>) {
        let mut result = self.api(method, path, body);
        // Nothing active (paused a while, or the app closed): the device
        // that played last, or else any that's there.
        if result.as_ref().is_err_and(|e| e.contains("aktivní zařízení")) {
            if self.last_device.is_empty() {
                self.devices();
                self.last_device = self.shared.lock().unwrap().devices.first().map(|d| d.id.clone()).unwrap_or_default();
            }
            if !self.last_device.is_empty() {
                let sep = if path.contains('?') { '&' } else { '?' };
                result = self.api(method, &format!("{path}{sep}device_id={}", self.last_device), body);
            }
        }
        if let Err(e) = result {
            eprintln!("spotify {path}: {e}");
            self.change(|sh| sh.error = Some((e, Instant::now())));
        }
    }

    fn login(&mut self) -> Result<(), String> {
        let mut random = [0u8; 64];
        aws_lc_rs::rand::fill(&mut random).map_err(|_| "no randomness")?;
        let verifier = b64url(&random);
        let challenge = b64url(aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, verifier.as_bytes()).as_ref());
        let state = b64url(&random[..12]);
        let url = format!(
            "https://accounts.spotify.com/authorize?client_id={}&response_type=code&redirect_uri={}&code_challenge_method=S256&code_challenge={}&scope={}&state={}",
            enc(&self.client_id),
            enc(REDIRECT),
            challenge,
            enc(SCOPES),
            state
        );
        let listener = TcpListener::bind(("127.0.0.1", PORT)).map_err(|e| format!("port {PORT}: {e}"))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        open_url(&url);
        let started = Instant::now();
        let code = loop {
            if started.elapsed() > LOGIN_WAIT {
                return Err("Přihlášení vypršelo".into());
            }
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let path = request.split(' ').nth(1).unwrap_or("").to_owned();
            if !path.starts_with("/callback") {
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                continue;
            }
            let query = path.split_once('?').map_or("", |x| x.1);
            let get = |k: &str| query.split('&').find_map(|p| p.strip_prefix(&format!("{k}="))).map(String::from);
            let ok = get("code").is_some() && get("state").as_deref() == Some(state.as_str());
            let body = if ok {
                "<meta charset=utf-8><body style='background:#0b0b10;color:#fff;font:20px system-ui;display:grid;place-items:center;height:100vh;margin:0'>OZBEAT je propojený se Spotify. Okno můžeš zavřít.</body>"
            } else {
                "<meta charset=utf-8><body style='background:#0b0b10;color:#fff;font:20px system-ui;display:grid;place-items:center;height:100vh;margin:0'>Přihlášení se nepovedlo.</body>"
            };
            let _ = stream.write_all(
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes(),
            );
            if get("state").as_deref() != Some(state.as_str()) {
                return Err("Nesedí state".into());
            }
            match get("code") {
                Some(code) => break code,
                None => return Err(format!("Zrušeno: {}", get("error").unwrap_or_default())),
            }
        };
        let form = format!(
            "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
            enc(&code),
            enc(REDIRECT),
            enc(&self.client_id),
            enc(&verifier)
        );
        self.token_request(&form)
    }

    fn token_request(&mut self, form: &str) -> Result<(), String> {
        let response = self
            .http
            .post("https://accounts.spotify.com/api/token")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form.to_owned())
            .send()
            .map_err(|e| e.to_string())?;
        let status = response.status();
        let v: Value = serde_json::from_str(&response.text().unwrap_or_default()).unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(format!("Spotify ({}): {}", status.as_u16(), s(&v["error_description"])));
        }
        let refresh = v["refresh_token"]
            .as_str()
            .map(String::from)
            .or_else(|| self.tokens.as_ref().map(|t| t.refresh.clone()))
            .unwrap_or_default();
        // A refresh may leave the scope out: it stays what it was.
        let scope = v["scope"]
            .as_str()
            .map(String::from)
            .or_else(|| self.tokens.as_ref().map(|t| t.scope.clone()))
            .unwrap_or_default();
        self.tokens = Some(Tokens {
            access: s(&v["access_token"]).to_owned(),
            refresh,
            expires: now() + v["expires_in"].as_u64().unwrap_or(3600),
            scope,
        });
        self.save_tokens();
        Ok(())
    }

    fn refresh(&mut self) -> Result<(), String> {
        let Some(refresh) = self.tokens.as_ref().map(|t| t.refresh.clone()) else {
            return Err("Nepřihlášeno".into());
        };
        let form = format!("grant_type=refresh_token&refresh_token={}&client_id={}", enc(&refresh), enc(&self.client_id));
        self.token_request(&form).inspect_err(|_| {
            // The grant was revoked: sign in again.
            self.tokens = None;
            self.save_tokens();
            self.set_status(Status::SignedOut);
        })
    }

    fn api(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, String> {
        let url = if path.starts_with("http") { path.to_owned() } else { format!("{API}{path}") };
        for attempt in 0..2 {
            if self.tokens.as_ref().is_none_or(|t| now() + 30 >= t.expires) {
                self.refresh()?;
            }
            let access = self.tokens.as_ref().map(|t| t.access.clone()).unwrap_or_default();
            let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
            let mut request = self.http.request(method, &url).bearer_auth(access);
            request = match body {
                Some(b) => request.header("Content-Type", "application/json").body(b.to_string()),
                None => request.header("Content-Length", "0"),
            };
            let response = request.send().map_err(|e| e.to_string())?;
            let status = response.status().as_u16();
            let text = response.text().unwrap_or_default();
            match status {
                200..=299 => return Ok(serde_json::from_str(&text).ok()),
                401 if attempt == 0 => {
                    if let Some(t) = &mut self.tokens {
                        t.expires = 0;
                    }
                }
                _ => {
                    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    let message = v["error"]["message"].as_str().map(String::from).unwrap_or(text);
                    return Err(match (status, s(&v["error"]["reason"])) {
                        (404, "NO_ACTIVE_DEVICE") | (404, _) if path.starts_with("/me/player") => {
                            "Spotify nemá aktivní zařízení".to_owned()
                        }
                        (403, "PREMIUM_REQUIRED") => "Ovládání potřebuje Spotify Premium".to_owned(),
                        (429, _) => "Spotify: moc požadavků, chvíli počkej".to_owned(),
                        _ => format!("Spotify {status}: {message}"),
                    });
                }
            }
        }
        Err("Spotify 401".into())
    }

    /// After a command, Spotify takes a moment to say what plays now.
    fn settle(&mut self) {
        std::thread::sleep(Duration::from_millis(350));
        self.poll();
    }

    fn poll(&mut self) {
        self.polled = Some(Instant::now());
        let v = match self.api("GET", "/me/player?additional_types=track,episode", None) {
            Ok(v) => v.unwrap_or(Value::Null),
            Err(e) => {
                eprintln!("spotify poll: {e}");
                self.change(|sh| sh.error = Some((e, Instant::now())));
                return;
            }
        };
        let item = &v["item"];
        if v.is_null() || item.is_null() {
            self.change(|sh| sh.player = None);
            crate::pipeline::report(SourceEvent::Gone(source_id()));
            return;
        }
        if !s(&v["device"]["id"]).is_empty() {
            self.last_device = s(&v["device"]["id"]).to_owned();
        }
        let artist_id = s(&item["artists"][0]["id"]).to_owned();
        let episode = !item["artists"].is_array();
        let player = Player {
            track_uri: s(&item["uri"]).to_owned(),
            title: s(&item["name"]).to_owned(),
            artists: if episode { s(&item["show"]["publisher"]).to_owned() } else { artists(&item["artists"]) },
            album: if episode { s(&item["show"]["name"]).to_owned() } else { s(&item["album"]["name"]).to_owned() },
            image: image(if episode { &item["images"] } else { &item["album"]["images"] }),
            playing: v["is_playing"].as_bool() == Some(true),
            shuffle: v["shuffle_state"].as_bool() == Some(true),
            repeat: match s(&v["repeat_state"]) {
                "context" => mv_core::Repeat::All,
                "track" => mv_core::Repeat::One,
                _ => mv_core::Repeat::Off,
            },
            progress: Duration::from_millis(v["progress_ms"].as_u64().unwrap_or(0)),
            progress_at: Instant::now(),
            length: Duration::from_millis(item["duration_ms"].as_u64().unwrap_or(0)),
            device: s(&v["device"]["name"]).to_owned(),
            album_uri: s(&item["album"]["uri"]).to_owned(),
            artist: s(&item["artists"][0]["name"]).to_owned(),
            volume: v["device"]["volume_percent"].as_u64().map(|x| x as u8),
            context_uri: s(&v["context"]["uri"]).to_owned(),
        };
        let artist = player.artist.clone();
        let track = player.track_uri.clone();
        let changed = self.shared.lock().unwrap().player.as_ref().is_none_or(|p| p.track_uri != track);
        crate::pipeline::report(SourceEvent::Updated(source_id(), now_playing(&player)));
        self.change(|sh| sh.player = Some(player));
        self.follow_radio(&track);
        // A new song: what comes next has moved on too.
        if changed && self.shared.lock().unwrap().queue.is_some() {
            self.queue();
        }
        let image = self.shared.lock().unwrap().player.as_ref().and_then(|p| p.image.clone());
        if let Some(url) = image {
            self.covers(&[Card { kind: Kind::Album, uri: String::new(), title: String::new(), subtitle: String::new(), image: Some(url), artist_id: String::new(), artist: String::new() }]);
        }
        if !self.pinned && artist_id != self.albums_of && !artist_id.is_empty() {
            self.albums_of = artist_id.clone();
            self.albums(&artist_id, &artist);
        }
    }

    fn albums(&mut self, artist_id: &str, artist: &str) {
        let mut cards: Vec<Card> = self
            .api("GET", &format!("/artists/{artist_id}/albums?include_groups=album,single&limit=20"), None)
            .ok()
            .flatten()
            .and_then(|v| v["items"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(album_card)
            .collect();
        if cards.is_empty() {
            // Not every app may list an artist's albums; search finds them too.
            let q = enc(&format!("artist:\"{artist}\""));
            cards = self
                .api("GET", &format!("/search?type=album&limit=10&q={q}"), None)
                .ok()
                .flatten()
                .and_then(|v| v["albums"]["items"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(album_card)
                .collect();
        }
        // The same album is often listed again for other markets.
        let mut seen = HashSet::new();
        cards.retain(|c| seen.insert(c.title.to_lowercase()));
        let pinned = self.pinned;
        self.change(|sh| {
            sh.albums = cards.clone();
            sh.albums_of = (artist_id.to_owned(), artist.to_owned());
            sh.pinned = pinned;
        });
        self.covers(&cards);
    }

    fn album(&mut self, uri: &str) {
        if uri.contains(":playlist:") || uri.ends_with(":collection") {
            self.playlist(uri);
            return;
        }
        let id = uri.rsplit(':').next().unwrap_or(uri).to_owned();
        let album = match self.album_cache.get(uri) {
            Some(a) => a.clone(),
            None => {
                let v = match self.api("GET", &format!("/albums/{id}"), None) {
                    Ok(v) => v.unwrap_or(Value::Null),
                    Err(e) => {
                        eprintln!("spotify album: {e}");
                        return;
                    }
                };
                let rows = v["tracks"]["items"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|t| Row { image: None, ..row(t) })
                    .collect();
                let album = Album {
                    uri: uri.to_owned(),
                    title: s(&v["name"]).to_owned(),
                    artist: artists(&v["artists"]),
                    year: s(&v["release_date"]).get(..4).unwrap_or("").to_owned(),
                    image: image(&v["images"]),
                    rows,
                    closed: false,
                };
                self.album_cache.insert(uri.to_owned(), album.clone());
                album
            }
        };
        let image = album.image.clone();
        self.change(|sh| sh.album = Some(album));
        if let Some(url) = image {
            self.covers(&[Card { kind: Kind::Album, uri: String::new(), title: String::new(), subtitle: String::new(), image: Some(url), artist_id: String::new(), artist: String::new() }]);
        }
    }

    /// The user's id, asked once.
    fn user_id(&mut self) -> String {
        if self.user_id.is_empty()
            && let Ok(Some(v)) = self.api("GET", "/me", None)
        {
            self.user_id = s(&v["id"]).to_owned();
        }
        self.user_id.clone()
    }

    /// The liked songs first, then the playlists as Spotify orders them
    /// (the way its own app lists them).
    fn playlists(&mut self) {
        let me = self.user_id();
        let mut cards = Vec::new();
        if !me.is_empty() {
            let liked = self.api("GET", "/me/tracks?limit=1", None).ok().flatten().unwrap_or(Value::Null);
            cards.push(Card {
                kind: Kind::Playlist,
                uri: format!("spotify:user:{me}:collection"),
                title: "Oblíbené skladby".to_owned(),
                subtitle: match liked["total"].as_u64() {
                    Some(n) => format!("Tvoje · {}", songs(n)),
                    None => "Tvoje".to_owned(),
                },
                // Its cover is drawn in the library: a heart.
                image: None,
                artist_id: me.clone(),
                artist: String::new(),
            });
        }
        let mut next = Some("/me/playlists?limit=50".to_owned());
        while let Some(path) = next.take() {
            let v = match self.api("GET", &path, None) {
                Ok(v) => v.unwrap_or(Value::Null),
                Err(e) => {
                    eprintln!("spotify playlists: {e}");
                    self.change(|sh| sh.error = Some((e, Instant::now())));
                    break;
                }
            };
            for p in v["items"].as_array().cloned().unwrap_or_default() {
                let uri = s(&p["uri"]);
                if uri.is_empty() {
                    continue;
                }
                let owner = &p["owner"];
                let mine = !me.is_empty() && s(&owner["id"]) == me;
                // Renamed from `tracks` in 2026; either may come.
                let count = p["items"]["total"].as_u64().or_else(|| p["tracks"]["total"].as_u64());
                let by = if mine || p["collaborative"].as_bool() == Some(true) {
                    "Tvůj".to_owned()
                } else {
                    match s(&owner["display_name"]) {
                        "" => "Uložený".to_owned(),
                        name => name.to_owned(),
                    }
                };
                cards.push(Card {
                    kind: Kind::Playlist,
                    uri: uri.to_owned(),
                    title: s(&p["name"]).to_owned(),
                    subtitle: match count {
                        Some(n) => format!("{by} · {}", songs(n)),
                        None => by,
                    },
                    image: image(&p["images"]),
                    artist_id: s(&owner["id"]).to_owned(),
                    artist: s(&owner["display_name"]).to_owned(),
                });
            }
            if cards.len() < MAX_PLAYLISTS {
                next = v["next"].as_str().map(String::from);
            }
        }
        cards.truncate(MAX_PLAYLISTS);
        self.change(|sh| sh.playlists = Some(cards.clone()));
        self.covers(&cards);
    }

    /// A playlist's songs (or the liked ones), in [`Album`]'s shape. Of
    /// someone else's playlist Spotify gives only its name and cover.
    fn playlist(&mut self, uri: &str) {
        if let Some(a) = self.album_cache.get(uri).cloned() {
            self.change(|sh| sh.album = Some(a));
            return;
        }
        let liked = uri.ends_with(":collection");
        let (title, owner, picture, first) = if liked {
            ("Oblíbené skladby".to_owned(), String::new(), None, "/me/tracks?limit=50".to_owned())
        } else {
            let id = uri.rsplit(':').next().unwrap_or(uri);
            let v = match self.api("GET", &format!("/playlists/{id}?fields=name,owner(display_name),images"), None) {
                Ok(v) => v.unwrap_or(Value::Null),
                Err(e) => {
                    eprintln!("spotify playlist: {e}");
                    return;
                }
            };
            (s(&v["name"]).to_owned(), s(&v["owner"]["display_name"]).to_owned(), image(&v["images"]), format!("/playlists/{id}/items?limit=50"))
        };
        let mut rows = Vec::new();
        let mut closed = false;
        let mut next = Some(first);
        while let Some(path) = next.take() {
            let v = match self.api("GET", &path, None) {
                Ok(v) => v.unwrap_or(Value::Null),
                Err(e) => {
                    // 403 or 404: not the user's playlist.
                    eprintln!("spotify playlist items: {e}");
                    closed = rows.is_empty();
                    break;
                }
            };
            for entry in v["items"].as_array().cloned().unwrap_or_default() {
                // The song is `item` since 2026, `track` before (and in the liked songs).
                let t = if entry["item"].is_object() { &entry["item"] } else { &entry["track"] };
                let uri = s(&t["uri"]);
                // Local files can't be played from here.
                if uri.is_empty() || uri.starts_with("spotify:local:") {
                    continue;
                }
                rows.push(row(t));
            }
            if rows.len() < MAX_PLAYLIST_ROWS {
                next = v["next"].as_str().map(String::from);
            }
        }
        rows.truncate(MAX_PLAYLIST_ROWS);
        let album = Album {
            uri: uri.to_owned(),
            title,
            artist: owner,
            year: String::new(),
            image: picture.clone(),
            rows,
            closed,
        };
        if !closed {
            self.album_cache.insert(uri.to_owned(), album.clone());
        }
        self.change(|sh| sh.album = Some(album));
        if let Some(url) = picture {
            self.covers(&[Card { kind: Kind::Playlist, uri: String::new(), title: String::new(), subtitle: String::new(), image: Some(url), artist_id: String::new(), artist: String::new() }]);
        }
    }

    fn search(&mut self, q: &str) {
        let q = q.trim();
        if q.is_empty() {
            self.change(|sh| sh.results = None);
            return;
        }
        let path = format!("/search?type=artist,track,album,playlist,show,episode&limit=10&q={}", enc(q));
        let v = match self.api("GET", &path, None) {
            Ok(v) => v.unwrap_or(Value::Null),
            Err(e) => {
                eprintln!("spotify search: {e}");
                self.change(|sh| sh.error = Some((e, Instant::now())));
                return;
            }
        };
        // Spotify lists a null for what it took down.
        let list = |k: &str| v[k]["items"].as_array().cloned().unwrap_or_default().into_iter().filter(|x| x.is_object()).collect::<Vec<_>>();
        let mut found = Found {
            query: q.to_owned(),
            top: None,
            tracks: list("tracks").iter().filter_map(track_card).collect(),
            artists: list("artists").iter().filter_map(artist_card).collect(),
            albums: list("albums").iter().filter_map(album_card).collect(),
            playlists: list("playlists").iter().filter_map(playlist_card).collect(),
            shows: list("shows").iter().filter_map(show_card).collect(),
            episodes: list("episodes").iter().filter_map(episode_card).collect(),
        };
        found.top = best_match(q, &found);
        self.change(|sh| sh.results = Some(found));
    }

    /// An artist's name, by id.
    fn artist_name(&mut self, id: &str) -> String {
        self.api("GET", &format!("/artists/{id}"), None).ok().flatten().map(|v| s(&v["name"]).to_owned()).unwrap_or_default()
    }

    /// An artist's best songs, asked once.
    fn top_tracks_of(&mut self, id: &str) -> Vec<Row> {
        if let Some(rows) = self.top_tracks.get(id) {
            return rows.clone();
        }
        let rows: Vec<Row> = self
            .api("GET", &format!("/artists/{id}/top-tracks?market=from_token"), None)
            .ok()
            .flatten()
            .and_then(|v| v["tracks"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .map(row)
            .filter(|r| !r.uri.is_empty())
            .collect();
        self.top_tracks.insert(id.to_owned(), rows.clone());
        rows
    }

    /// Songs for a mix like `seeds`: theirs, and of the artists near them
    /// in the user's lists or singing with them.
    fn radio_picks(&mut self, seeds: &[String], skip: &HashSet<String>, n: usize, rng: &mut radio::Rng) -> Vec<Row> {
        let mut tops = Vec::new();
        let mut others: Vec<String> = Vec::new();
        for seed in seeds {
            let rows = self.top_tracks_of(seed);
            // Who sings with them.
            for r in &rows {
                for a in r.artist_ids.iter().skip(1) {
                    if !seeds.contains(a) && !others.contains(a) {
                        others.push(a.clone());
                    }
                }
            }
            tops.push((rows, 1.2 / seeds.len() as f32 + 0.4));
        }
        let near: Vec<String> = self.corpus.neighbors(seeds).into_iter().take(4).map(|(a, _)| a).collect();
        let mut related: Vec<String> = near.into_iter().filter(|a| !others.contains(a)).collect();
        // Some of each, the near ones first.
        related.truncate(3);
        let room = 5 - related.len();
        related.extend(others.into_iter().take(room));
        for a in related {
            let rows = self.top_tracks_of(&a);
            tops.push((rows, 0.7));
        }
        radio::pick(seeds, &self.corpus, &tops, skip, n, rng)
    }

    fn start_radio(&mut self, track: Option<(String, String)>, id: &str, name: &str) {
        if id.is_empty() {
            if let Some((uri, _)) = track {
                self.handle(Cmd::Play(uri, Kind::Track));
            }
            return;
        }
        let name = if name.is_empty() { self.artist_name(id) } else { name.to_owned() };
        let mut rng = radio::Rng::new();
        let mut mix = radio::Radio::new(vec![id.to_owned()]);
        let first: Vec<Row> = track
            .map(|(uri, title)| vec![Row { uri, title, artist_ids: vec![id.to_owned()], ..Row::default() }])
            .unwrap_or_default();
        mix.note(&first);
        let seeds = mix.seeds.clone();
        let skip = mix.played.clone();
        let picks = self.radio_picks(&seeds, &skip, 25, &mut rng);
        mix.note(&picks);
        if mix.list.is_empty() {
            self.change(|sh| sh.error = Some(("Na mix se nic nenašlo".to_owned(), Instant::now())));
            return;
        }
        let uris: Vec<&str> = mix.list.iter().map(|r| r.uri.as_str()).collect();
        self.player_cmd("PUT", "/me/player/play", Some(&json!({ "uris": uris })));
        self.radio = Some(mix);
        self.change(|sh| sh.radio = Some(name));
        std::thread::sleep(Duration::from_millis(400));
        self.poll();
    }

    fn stop_radio(&mut self) {
        if self.radio.take().is_some() {
            self.change(|sh| sh.radio = None);
        }
    }

    /// With the mix near its end, more songs go after it in the queue; a
    /// song not of it means the user moved on.
    fn follow_radio(&mut self, track: &str) {
        let Some(mix) = &self.radio else { return };
        if track.is_empty() {
            return;
        }
        let Some(i) = mix.list.iter().position(|r| r.uri == track) else {
            if mix.started.elapsed() > Duration::from_secs(8) {
                self.stop_radio();
            }
            return;
        };
        if mix.list.len() - i > 3 || mix.extended_at == track {
            return;
        }
        let mut rng = radio::Rng::new();
        let seeds = mix.next_seeds(&mut rng);
        let skip = mix.played.clone();
        let picks = self.radio_picks(&seeds, &skip, 10, &mut rng);
        for r in &picks {
            self.player_cmd("POST", &format!("/me/player/queue?uri={}", enc(&r.uri)), None);
        }
        if let Some(mix) = &mut self.radio {
            mix.note(&picks);
            mix.extended_at = track.to_owned();
        }
    }

    /// A page of the user's own lists for the mixes: the liked songs and
    /// their own playlists, a little at a time.
    fn corpus_step(&mut self) {
        if self.shared.lock().unwrap().status != Status::Ready {
            return;
        }
        if !self.corpus.started {
            let me = self.user_id();
            if me.is_empty() {
                return;
            }
            self.corpus.started = true;
            self.corpus.lists.push(Vec::new());
            self.corpus.pending.push_back((0, "/me/tracks?limit=50".to_owned()));
            let Ok(Some(v)) = self.api("GET", "/me/playlists?limit=50", None) else { return };
            let own: Vec<String> = v["items"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter(|p| s(&p["owner"]["id"]) == me)
                .map(|p| s(&p["id"]).to_owned())
                .filter(|id| !id.is_empty())
                .take(25)
                .collect();
            for id in own {
                let list = self.corpus.lists.len();
                self.corpus.lists.push(Vec::new());
                self.corpus.pending.push_back((list, format!("/playlists/{id}/items?limit=50")));
            }
            return;
        }
        let Some((list, path)) = self.corpus.pending.pop_front() else { return };
        let Ok(Some(v)) = self.api("GET", &path, None) else { return };
        for entry in v["items"].as_array().cloned().unwrap_or_default() {
            let t = if entry["item"].is_object() { &entry["item"] } else { &entry["track"] };
            if s(&t["uri"]).starts_with("spotify:track:") {
                self.corpus.lists[list].push(row(t));
            }
        }
        let cap = if list == 0 { 500 } else { 300 };
        if self.corpus.lists[list].len() < cap
            && let Some(next) = v["next"].as_str()
        {
            self.corpus.pending.push_back((list, next.to_owned()));
        }
        // All read: the mixes, if they waited for it.
        let waiting = self.shared.lock().unwrap().home.needs_login;
        if self.corpus.pending.is_empty() && waiting {
            self.fallback_mixes();
        }
    }

    /// What plays and what comes next.
    fn queue(&mut self) {
        let Ok(Some(v)) = self.api("GET", "/me/player/queue", None) else { return };
        let now = Some(&v["currently_playing"]).filter(|t| t.is_object()).map(row);
        let mut next: Vec<Row> = v["queue"].as_array().cloned().unwrap_or_default().iter().filter(|t| t.is_object()).map(row).collect();
        // Spotify fills the end of a short queue with the same song again.
        let mut seen = HashSet::new();
        next.retain(|r| seen.insert(r.uri.clone()));
        self.change(|sh| sh.queue = Some(Queue { now, next }));
    }

    /// The home page, each shelf shown as it comes.
    fn home(&mut self) {
        let needs_login = self.shared.lock().unwrap().home.needs_login;
        if !needs_login {
            let recent = self.recent();
            self.change(|sh| sh.home.recent = Some(recent));
            let mut mixes: Vec<Card> = Vec::new();
            for range in ["short_term", "medium_term"] {
                if mixes.len() >= 4 {
                    break;
                }
                let v = self.api("GET", &format!("/me/top/artists?limit=10&time_range={range}"), None).ok().flatten().unwrap_or(Value::Null);
                for a in v["items"].as_array().cloned().unwrap_or_default() {
                    if let Some(card) = mix_card(&a).filter(|c| !mixes.iter().any(|m| m.uri == c.uri)) {
                        mixes.push(card);
                    }
                }
            }
            mixes.truncate(10);
            self.change(|sh| sh.home.mixes = Some(mixes));
            let mut artists = Vec::new();
            let mut next = Some("/me/following?type=artist&limit=50".to_owned());
            while let Some(path) = next.take() {
                let Ok(Some(v)) = self.api("GET", &path, None) else { break };
                artists.extend(v["artists"]["items"].as_array().cloned().unwrap_or_default().iter().filter_map(artist_card));
                if artists.len() < 300 {
                    next = v["artists"]["next"].as_str().map(String::from);
                }
            }
            artists.sort_by_key(|a| a.title.to_lowercase());
            self.change(|sh| sh.home.artists = Some(artists));
        } else {
            // Without the history and the followed artists, those shelves
            // aren't there; the mixes come once the user's lists are read.
            self.change(|sh| {
                sh.home.recent = Some(Vec::new());
                sh.home.artists = Some(Vec::new());
            });
            self.fallback_mixes();
        }
        let mut albums = Vec::new();
        let mut next = Some("/me/albums?limit=50".to_owned());
        while let Some(path) = next.take() {
            let Ok(Some(v)) = self.api("GET", &path, None) else { break };
            albums.extend(v["items"].as_array().cloned().unwrap_or_default().iter().filter_map(|i| album_card(&i["album"])));
            if albums.len() < 200 {
                next = v["next"].as_str().map(String::from);
            }
        }
        self.change(|sh| sh.home.albums = Some(albums));
        let new: Vec<Card> = self
            .api("GET", "/browse/new-releases?limit=20", None)
            .ok()
            .flatten()
            .and_then(|v| v["albums"]["items"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(album_card)
            .collect();
        self.change(|sh| sh.home.new = Some(new));
    }

    /// Mixes of whoever is most in the user's lists, for a sign-in without
    /// the most played artists.
    fn fallback_mixes(&mut self) {
        if self.corpus.lists.iter().all(Vec::is_empty) {
            return;
        }
        let favorites = self.corpus.favorite_artists(8);
        let mut mixes = Vec::new();
        for id in favorites {
            if let Ok(Some(a)) = self.api("GET", &format!("/artists/{id}"), None)
                && let Some(card) = mix_card(&a)
            {
                mixes.push(card);
            }
        }
        self.change(|sh| sh.home.mixes = Some(mixes));
    }

    /// What was played lately: albums, playlists and artists, each once.
    fn recent(&mut self) -> Vec<Card> {
        let Ok(Some(v)) = self.api("GET", "/me/player/recently-played?limit=50", None) else { return Vec::new() };
        let playlists = self.shared.lock().unwrap().playlists.clone().unwrap_or_default();
        let mut cards: Vec<Card> = Vec::new();
        let mut fetches = 0;
        for item in v["items"].as_array().cloned().unwrap_or_default() {
            if cards.len() >= 12 {
                break;
            }
            let track = &item["track"];
            let context = s(&item["context"]["uri"]).to_owned();
            let kind = s(&item["context"]["type"]);
            let key = if context.is_empty() || kind == "album" { s(&track["album"]["uri"]).to_owned() } else { context.clone() };
            if key.is_empty() || cards.iter().any(|c| c.uri == key) {
                continue;
            }
            let id = key.rsplit(':').next().unwrap_or("").to_owned();
            let card = match kind {
                "playlist" => match playlists.iter().find(|p| p.uri == key) {
                    Some(p) => Some(p.clone()),
                    None if fetches < 6 => {
                        fetches += 1;
                        self.api("GET", &format!("/playlists/{id}?fields=uri,name,images,owner(id,display_name)"), None)
                            .ok()
                            .flatten()
                            .and_then(|p| playlist_card(&p))
                    }
                    None => None,
                },
                "artist" if fetches < 6 => {
                    fetches += 1;
                    self.api("GET", &format!("/artists/{id}"), None).ok().flatten().and_then(|a| artist_card(&a))
                }
                "artist" => None,
                "collection" => Some(Card {
                    kind: Kind::Playlist,
                    uri: key.clone(),
                    title: "Oblíbené skladby".to_owned(),
                    subtitle: "Tvoje".to_owned(),
                    image: None,
                    artist_id: String::new(),
                    artist: String::new(),
                }),
                _ => album_card(&track["album"]),
            };
            if let Some(card) = card {
                cards.push(card);
            }
        }
        cards
    }

    fn devices(&mut self) {
        let list: Vec<Device> = self
            .api("GET", "/me/player/devices", None)
            .ok()
            .flatten()
            .and_then(|v| v["devices"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter(|d| !s(&d["id"]).is_empty())
            .map(|d| Device {
                id: s(&d["id"]).to_owned(),
                name: s(&d["name"]).to_owned(),
                kind: s(&d["type"]).to_owned(),
                active: d["is_active"].as_bool() == Some(true),
            })
            .collect();
        self.change(|sh| sh.devices = list);
    }

    fn covers(&mut self, cards: &[Card]) {
        for url in cards.iter().filter_map(|c| c.image.as_deref()) {
            self.covers.want(url);
        }
    }
}

/// "12 skladeb", in Czech.
fn songs(n: u64) -> String {
    let word = match n {
        1 => "skladba",
        2..=4 => "skladby",
        _ => "skladeb",
    };
    format!("{n} {word}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_matches_rfc() {
        assert_eq!(b64url(b"f"), "Zg");
        assert_eq!(b64url(b"fo"), "Zm8");
        assert_eq!(b64url(b"foo"), "Zm9v");
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
    }
}

/// Lowercase and without the accents, for comparing names.
fn fold(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => 'a',
            'č' | 'ç' | 'ć' => 'c',
            'ď' => 'd',
            'é' | 'ě' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ň' | 'ñ' => 'n',
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' => 'o',
            'ř' => 'r',
            'š' | 'ś' => 's',
            'ť' => 't',
            'ú' | 'ů' | 'ù' | 'û' | 'ü' => 'u',
            'ý' | 'ÿ' => 'y',
            'ž' | 'ź' | 'ż' => 'z',
            c => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// How well `name` answers `query`: 3 the same, 2 starting with it, 1
/// having it, 0 not.
fn match_score(query: &str, name: &str) -> u8 {
    let name = fold(name);
    if name == query {
        3
    } else if name.starts_with(query) {
        2
    } else if name.contains(query) {
        1
    } else {
        0
    }
}

/// What the search most likely meant: the artist named, or else the song
/// (by its name, or the artist's and the song's together), or an album or
/// a playlist named so; failing all, Spotify's first artist or song.
fn best_match(query: &str, found: &Found) -> Option<Card> {
    let q = fold(query);
    let mut best: Option<(u8, u8, &Card)> = None;
    let mut candidates: Vec<(u8, u8, &Card)> = Vec::new();
    // On a tie the artist wins, then the song, then the rest.
    for a in found.artists.iter().take(3) {
        candidates.push((match_score(&q, &a.title), 4, a));
    }
    for t in found.tracks.iter().take(5) {
        let together = [format!("{} {}", t.artist, t.title), format!("{} {}", t.title, t.artist)];
        let score = match_score(&q, &t.title).max(together.iter().map(|x| match_score(&q, x)).max().unwrap_or(0));
        candidates.push((score, 3, t));
    }
    for a in found.albums.iter().take(3) {
        candidates.push((match_score(&q, &a.title), 2, a));
    }
    for p in found.playlists.iter().take(3).chain(found.shows.iter().take(2)) {
        candidates.push((match_score(&q, &p.title), 1, p));
    }
    for c in candidates {
        if best.is_none_or(|b| (c.0, c.1) > (b.0, b.1)) {
            best = Some(c);
        }
    }
    match best {
        Some((score, _, card)) if score > 0 => Some(card.clone()),
        _ => found.artists.first().or(found.tracks.first()).cloned(),
    }
}
