//! Everything off the UI thread: sources, lookups, image loading, clips.
//! The UI only ever reads the latest [`Scene`].

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use mv_audio::{Capture, Input};
use mv_core::{Device, NowPlaying, PlaybackState, Registry, SourceId, Track};
use mv_enrich::{Enricher, Enrichment, ImageKind, matching};
use mv_sources::bluos;
use mv_video::{Clip, Outcome, VideoFetcher};
use tokio::sync::mpsc;

use crate::art::{self, Art};
use crate::settings::{AudioMode, SharedSettings};

const TICK: Duration = Duration::from_millis(100);
/// A track must stay active this long before we look it up, so skipping
/// through a playlist doesn't fire a burst of API requests.
const LOOKUP_DEBOUNCE: Duration = Duration::from_millis(1500);
/// After LRCLIB failed (busy, offline), ask again while the song still plays.
const LYRICS_RETRY: Duration = Duration::from_secs(45);
/// YouTube is only asked about tracks that have really been played for a while.
const VIDEO_MIN_PLAYED: Duration = Duration::from_secs(20);
/// After a capture fails to open (no mic, permission denied), wait before retrying.
const AUDIO_RETRY: Duration = Duration::from_secs(30);
/// Když se interpreta písničky z ESPDeck rádia nepovedlo dohledat (offline),
/// zkusí se to znovu až po této době.
const IDENTIFY_RETRY: Duration = Duration::from_secs(60);

pub struct Options {
    pub bluos_hosts: Vec<String>,
    pub discover: bool,
    pub smtc: bool,
}

/// What the UI draws. Enrichment and art always belong to `now_playing`.
#[derive(Default)]
pub struct Scene {
    pub source: Option<SourceId>,
    pub now_playing: Option<NowPlaying>,
    pub enrichment: Option<Arc<Enrichment>>,
    pub art: Option<Arc<Art>>,
    pub video: Option<String>,
    /// The downloaded clip of the song playing, when clips are on.
    pub clip: Option<Clip>,
    /// The capture matching the active source; the UI polls it every frame.
    pub audio: Option<Capture>,
    /// Every device seen, enabled or not, for the setup screen.
    pub devices: Vec<Device>,
}

pub type SharedScene = Arc<Mutex<Scene>>;

/// Where sources outside the pipeline (Spotify's web API) report to.
static REPORTS: std::sync::OnceLock<mpsc::UnboundedSender<mv_core::SourceEvent>> = std::sync::OnceLock::new();

/// Reports what a source outside the pipeline plays.
pub fn report(event: mv_core::SourceEvent) {
    if let Some(tx) = REPORTS.get() {
        let _ = tx.send(event);
    }
}

pub async fn run(opts: Options, scene: SharedScene, settings: SharedSettings) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    #[cfg(windows)]
    if opts.smtc {
        mv_sources::smtc::spawn(tx.clone());
    }
    for host in &opts.bluos_hosts {
        bluos::spawn(host.clone(), tx.clone());
    }
    if opts.discover {
        let known: HashSet<String> = opts.bluos_hosts.iter().cloned().collect();
        if let Err(e) = bluos::discover(tx.clone(), known) {
            eprintln!("mdns discovery disabled: {e}");
        }
    }
    let _ = REPORTS.set(tx.clone());
    drop(tx);
    tokio::spawn(crate::wled::run(Arc::clone(&scene), Arc::clone(&settings)));

    let enricher = Arc::new(Enricher::new(mv_enrich::Config::from_env()));
    let (enriched_tx, mut enriched_rx) = mpsc::unbounded_channel::<(String, Arc<Enrichment>)>();
    let (art_tx, mut art_rx) = mpsc::unbounded_channel::<(u64, ArtFor)>();
    let mut lookups = Lookups::default();
    let mut art: Option<ArtFor> = None;
    let mut art_plan = ArtPlan::default();
    let mut art_shown = 0;

    let mut fetcher: Option<Arc<VideoFetcher>> = None;
    let (video_tx, mut video_rx) = mpsc::unbounded_channel::<VideoFound>();
    let mut videos = Videos::default();

    let mut audio = AudioInputs::default();

    let (artist_tx, mut artist_rx) = mpsc::unbounded_channel::<(String, Result<Option<String>, ()>)>();
    let mut radio_artists = RadioArtists::default();

    let mut registry = Registry::default();
    let mut tick = tokio::time::interval(TICK);
    loop {
        tokio::select! {
            event = rx.recv() => match event {
                Some(event) => registry.apply(event, SystemTime::now()),
                None => {
                    eprintln!("no sources left");
                    return;
                }
            },
            Some((key, enrichment)) = enriched_rx.recv() => {
                // A song we have since moved on from.
                if lookups.requested.as_ref() != Some(&key) {
                    continue;
                }
                art_plan.track(&key);
                art_plan.found(&enrichment);
                art_plan.build(&enricher, &art_tx);
                lookups.lyrics_retry = enrichment
                    .lyrics_failed
                    .then(|| Instant::now() + LYRICS_RETRY);
                lookups.done = Some((key, enrichment));
            }
            Some((seq, loaded)) = art_rx.recv() => {
                if seq > art_shown {
                    art_shown = seq;
                    art = Some(loaded);
                }
            }
            Some(found) = video_rx.recv() => videos.found(found),
            Some((key, artist)) = artist_rx.recv() => radio_artists.found(key, artist),
            _ = tick.tick() => {
                // Settings can change any time from the setup screen.
                let mut settings = settings.lock().unwrap().clone();
                // The Microsoft Store doesn't allow downloading the YouTube
                // tool (code the Store hasn't checked), so its copy has no videos.
                settings.youtube &= !crate::update::packaged();
                // ESPDeck rádio zná u písniček jen název: interpreta doplníme
                // sami, ať obal, texty i klipy fungují jako u jiných zdrojů.
                let active = registry
                    .active_where(|d| settings.allows(d))
                    .map(|(id, np)| {
                        let lookup = |key, title| spawn_identify(&enricher, &artist_tx, key, title);
                        (id, radio_artists.fill(np, lookup))
                    });
                let active = active.as_ref().map(|(id, np)| (*id, np));
                if settings.youtube && fetcher.is_none() {
                    fetcher = Some(Arc::new(VideoFetcher::from_env()));
                }
                let youtube = fetcher.as_ref().filter(|_| settings.youtube);

                if let Some((_, np)) = active {
                    art_plan.track(&track_key(&np.track));
                    art_plan.player = np.track.art_url.clone();
                    art_plan.logo = np.radio.as_ref().and_then(|r| r.logo_url.clone());
                    art_plan.build(&enricher, &art_tx);
                    // DJ, reklama, jingl a herní hudba z ESPDeck rádia: nic nehledat.
                    if wants_lookups(np) {
                        lookups.request(np, &enricher, &enriched_tx);
                        if let Some(fetcher) = youtube {
                            videos.request(np, fetcher, &video_tx);
                        }
                    }
                }
                let capture = audio.for_source(settings.audio, active.map(|(id, _)| id));
                publish(&scene, active, &lookups, art.as_ref(), youtube.map(|_| &videos));
                let mut scene = scene.lock().unwrap();
                scene.audio = capture;
                scene.devices = registry.devices();
            }
        }
    }
}

fn publish(
    scene: &SharedScene,
    active: Option<(&SourceId, &NowPlaying)>,
    lookups: &Lookups,
    art: Option<&(String, Arc<Art>)>,
    videos: Option<&Videos>,
) {
    let key = active.map(|(_, np)| track_key(&np.track));
    let for_track = |k: &String| key.as_ref() == Some(k);

    let mut scene = scene.lock().unwrap();
    scene.source = active.map(|(id, _)| id.clone());
    scene.now_playing = active.map(|(_, np)| np.clone());
    scene.enrichment = lookups
        .done
        .as_ref()
        .filter(|(k, _)| for_track(k))
        .map(|(_, e)| Arc::clone(e));
    scene.art = art
        .filter(|(k, _)| for_track(k))
        .map(|(_, a)| Arc::clone(a));
    scene.video = videos.zip(active).map(|(v, (_, np))| v.status(&np.track));
    scene.clip = videos
        .zip(key.as_ref())
        .and_then(|(v, k)| v.ready.get(k).cloned());
}

/// Opens captures lazily (the mic only once a speaker is actually playing) and keeps them.
#[derive(Default)]
struct AudioInputs {
    loopback: Option<Capture>,
    mic: Option<Capture>,
    failed: Vec<(Input, Instant)>,
}

impl AudioInputs {
    fn for_source(&mut self, mode: AudioMode, source: Option<&SourceId>) -> Option<Capture> {
        match mode {
            AudioMode::Off => None,
            AudioMode::Loopback => self.get(Input::Loopback),
            AudioMode::Mic => self.get(Input::Microphone),
            // Music from this computer can be tapped directly; a network
            // speaker's sound never passes through it, so listen instead.
            AudioMode::Auto => match source?.kind {
                "smtc" => {
                    // Spotify also shows a session while it only remote-controls
                    // another device; then the computer is silent and the room
                    // mic is the better bet.
                    let loopback = self.get(Input::Loopback);
                    if loopback.as_ref().is_some_and(|c| c.levels().signal) {
                        return loopback;
                    }
                    self.get(Input::Microphone)
                        .filter(|c| c.levels().signal)
                        .or(loopback)
                }
                _ => self.get(Input::Microphone),
            },
        }
    }

    /// The capture for `input`, opening it on first use.
    fn get(&mut self, input: Input) -> Option<Capture> {
        let slot = match input {
            Input::Loopback => &mut self.loopback,
            Input::Microphone => &mut self.mic,
        };
        if slot.is_none() {
            self.failed.retain(|(_, at)| at.elapsed() < AUDIO_RETRY);
            if self.failed.iter().any(|(i, _)| *i == input) {
                return None;
            }
            match Capture::start(input) {
                Ok(capture) => *slot = Some(capture),
                Err(e) => {
                    eprintln!("audio {input:?} unavailable: {e}");
                    self.failed.push((input, Instant::now()));
                }
            }
        }
        slot.clone()
    }
}

/// The images one [`Art`] is built from.
#[derive(Clone, Default, PartialEq)]
struct ArtUrls {
    cover: Option<String>,
    photo: Option<String>,
    background: Option<String>,
    /// Logo stanice ESPDeck rádia, malé u titulku.
    logo: Option<String>,
}

impl ArtUrls {
    fn of(enrichment: &Enrichment) -> Self {
        let url = |kind| enrichment.best(kind).map(|i| i.url.clone());
        Self {
            cover: url(ImageKind::Cover),
            photo: url(ImageKind::ArtistPhoto),
            background: url(ImageKind::Background),
            logo: None,
        }
    }

    /// Keeps the images found first: a better match that arrives later only
    /// fills the gaps instead of swapping a picture mid-song.
    fn keeping(self, shown: &Self) -> Self {
        Self {
            cover: shown.cover.clone().or(self.cover),
            photo: shown.photo.clone().or(self.photo),
            background: shown.background.clone().or(self.background),
            logo: None,
        }
    }
}

/// Picks the images for the current song and rebuilds the art when they change.
#[derive(Default)]
struct ArtPlan {
    key: String,
    /// The player's own cover. Shown at once, but it is often small, so a
    /// cover found by the lookups replaces it.
    player: Option<String>,
    /// Logo stanice, když hraje ESPDeck rádio.
    logo: Option<String>,
    found: ArtUrls,
    built: Option<ArtUrls>,
    /// Numbers the builds, so a slow early one can't replace a later one.
    seq: u64,
}

impl ArtPlan {
    fn track(&mut self, key: &str) {
        if self.key != key {
            *self = Self {
                key: key.to_owned(),
                seq: self.seq,
                ..Self::default()
            };
        }
    }

    fn found(&mut self, enrichment: &Enrichment) {
        self.found = ArtUrls::of(enrichment).keeping(&self.found);
    }

    fn build(&mut self, enricher: &Arc<Enricher>, tx: &mpsc::UnboundedSender<(u64, ArtFor)>) {
        let mut want = self.found.clone();
        want.cover = want.cover.or_else(|| self.player.clone());
        want.logo = self.logo.clone();
        if want == ArtUrls::default() || self.built.as_ref() == Some(&want) {
            return;
        }
        self.seq += 1;
        spawn_art(
            self.seq,
            self.key.clone(),
            want.clone(),
            Arc::clone(enricher),
            tx.clone(),
        );
        self.built = Some(want);
    }
}

/// Art and the track key it belongs to.
type ArtFor = (String, Arc<Art>);

/// Downloads the cover, photo and background, then decodes them off the async threads.
fn spawn_art(
    seq: u64,
    key: String,
    urls: ArtUrls,
    enricher: Arc<Enricher>,
    tx: mpsc::UnboundedSender<(u64, ArtFor)>,
) {
    tokio::spawn(async move {
        let fetch = |url: Option<String>| {
            let enricher = &enricher;
            async move {
                match enricher.image(&url?).await {
                    Ok(path) => Some(path),
                    Err(e) => {
                        eprintln!("image download failed: {e}");
                        None
                    }
                }
            }
        };
        let (cover, photo, background, logo) = tokio::join!(
            fetch(urls.cover),
            fetch(urls.photo),
            fetch(urls.background),
            fetch(urls.logo)
        );
        if let Ok(art) =
            tokio::task::spawn_blocking(move || art::build(cover, photo, background, logo)).await
        {
            let _ = tx.send((seq, (key, Arc::new(art))));
        }
    });
}

/// Interpreti písniček z ESPDeck GTA rádia, dohledaní podle přesného názvu.
/// Jen v paměti; disková cache Deezeru má pro tohle hledání vlastní klíč.
#[derive(Default)]
struct RadioArtists {
    /// Název (normalizovaný) -> interpret; `None` = nic přesně nesedí.
    known: HashMap<String, Option<String>>,
    pending: HashSet<String>,
    /// Hledání, která selhala (offline), a kdy to zkusit znovu.
    failed: HashMap<String, Instant>,
}

impl RadioArtists {
    /// `np` s doplněným interpretem, pokud je to písnička z GTA rádia bez
    /// interpreta; jinak beze změny. Herní hudba (Minecraft), DJ a reklamy se
    /// nehledají nikdy. Neznámý název předá `lookup(klíč, název)`, ať ho
    /// dohledá na pozadí a výsledek vrátí přes [`RadioArtists::found`].
    fn fill(&mut self, np: &NowPlaying, lookup: impl FnOnce(String, String)) -> NowPlaying {
        let mut np = np.clone();
        if !np.radio.as_ref().is_some_and(|r| r.wants_lookups()) {
            return np;
        }
        if np.track.artist.is_some() || np.track.title.trim().is_empty() {
            return np;
        }
        let key = format!("v2|{}", matching::strict_title(&np.track.title));
        if let Some(artist) = self.known.get(&key) {
            np.track.artist = artist.clone();
            return np;
        }
        if self.pending.contains(&key)
            || self.failed.get(&key).is_some_and(|at| Instant::now() < *at)
        {
            return np;
        }
        self.pending.insert(key.clone());
        lookup(key, np.track.title.clone());
        np
    }

    fn found(&mut self, key: String, artist: Result<Option<String>, ()>) {
        self.pending.remove(&key);
        match artist {
            Ok(artist) => {
                self.failed.remove(&key);
                self.known.insert(key, artist);
            }
            Err(()) => {
                self.failed.insert(key, Instant::now() + IDENTIFY_RETRY);
            }
        }
    }
}

/// Spustí hledání interpreta pro [`RadioArtists::fill`] na pozadí.
fn spawn_identify(
    enricher: &Arc<Enricher>,
    tx: &mpsc::UnboundedSender<(String, Result<Option<String>, ()>)>,
    key: String,
    title: String,
) {
    let (enricher, tx) = (Arc::clone(enricher), tx.clone());
    tokio::spawn(async move {
        let found = enricher.identify(&title).await.map_err(|e| {
            eprintln!("espdeck radio: interpret pro {title:?} nedohledán: {e}");
        });
        let _ = tx.send((key, found));
    });
}

/// Hledat k písničce obal, texty a klipy? U DJ/reklam a herní hudby z
/// ESPDeck rádia ne; u všeho ostatního ano.
fn wants_lookups(np: &NowPlaying) -> bool {
    np.radio.as_ref().is_none_or(|r| r.wants_lookups())
}

/// Tracks which song we want enriched, which one is in flight and the last result.
#[derive(Default)]
struct Lookups {
    candidate: Option<(String, Instant)>,
    requested: Option<String>,
    done: Option<(String, Arc<Enrichment>)>,
    /// When to ask LRCLIB again for the requested track, after it failed.
    lyrics_retry: Option<Instant>,
}

impl Lookups {
    fn request(
        &mut self,
        np: &NowPlaying,
        enricher: &Arc<Enricher>,
        tx: &mpsc::UnboundedSender<(String, Arc<Enrichment>)>,
    ) {
        let key = track_key(&np.track);
        if self.candidate.as_ref().is_none_or(|(k, _)| *k != key) {
            self.candidate = Some((key, Instant::now()));
            self.lyrics_retry = None;
            return;
        }
        if self.requested.as_ref() == Some(&key) {
            self.retry_lyrics(np, enricher, tx);
            return;
        }
        let Some((key, since)) = &self.candidate else {
            return;
        };
        if since.elapsed() < LOOKUP_DEBOUNCE || self.requested.as_ref() == Some(key) {
            return;
        }
        self.requested = Some(key.clone());

        let (key, track, duration) = (key.clone(), np.track.clone(), np.duration);
        let (enricher, tx) = (Arc::clone(enricher), tx.clone());
        tokio::spawn(async move {
            let progress = |so_far| {
                let _ = tx.send((key.clone(), Arc::new(so_far)));
            };
            let enrichment = enricher.enrich(&track, duration, progress).await;
            let _ = tx.send((key, Arc::new(enrichment)));
        });
    }

    /// Asks LRCLIB again for the finished lookup's lyrics, keeping the rest.
    fn retry_lyrics(
        &mut self,
        np: &NowPlaying,
        enricher: &Arc<Enricher>,
        tx: &mpsc::UnboundedSender<(String, Arc<Enrichment>)>,
    ) {
        let (Some(at), Some((key, done))) = (self.lyrics_retry, &self.done) else {
            return;
        };
        if Instant::now() < at || self.requested.as_ref() != Some(key) {
            return;
        }
        self.lyrics_retry = None;
        let (key, mut enrichment) = (key.clone(), Enrichment::clone(done));
        let (track, duration) = (np.track.clone(), np.duration);
        let (enricher, tx) = (Arc::clone(enricher), tx.clone());
        tokio::spawn(async move {
            let lyrics = enricher.lyrics(&track, duration).await;
            enrichment.lyrics_failed = lyrics.is_err();
            enrichment.lyrics = lyrics.ok().flatten();
            let _ = tx.send((key, Arc::new(enrichment)));
        });
    }
}

/// A song's clip lookup finished: from the cache only, or a YouTube round.
struct VideoFound {
    key: String,
    outcome: Outcome,
    cached: bool,
}

/// One YouTube round at a time; when it finishes, whatever plays then is next.
/// Clips downloaded before show right away, from the cache.
#[derive(Default)]
struct Videos {
    in_flight: Option<String>,
    requested: HashSet<String>,
    looked_up: HashSet<String>,
    ready: HashMap<String, Clip>,
    done: Option<(String, Outcome)>,
}

impl Videos {
    fn found(&mut self, found: VideoFound) {
        if let Outcome::Ready(clip) = &found.outcome {
            self.ready.insert(found.key.clone(), clip.clone());
        }
        if !found.cached {
            self.in_flight = None;
            self.done = Some((found.key, found.outcome));
        }
    }

    fn request(
        &mut self,
        np: &NowPlaying,
        fetcher: &Arc<VideoFetcher>,
        tx: &mpsc::UnboundedSender<VideoFound>,
    ) {
        let played_enough = np.state == PlaybackState::Playing
            && np
                .position_now(SystemTime::now())
                .is_some_and(|p| p >= VIDEO_MIN_PLAYED);
        let key = track_key(&np.track);
        let Some(artist) = np.track.artist.clone() else {
            return;
        };
        if self.looked_up.insert(key.clone()) {
            let (fetcher, tx, key) = (Arc::clone(fetcher), tx.clone(), key.clone());
            let (artist, title) = (artist.clone(), np.track.title.clone());
            tokio::spawn(async move {
                if let Some(clip) = fetcher.cached(&artist, &title).await {
                    let outcome = Outcome::Ready(clip);
                    let _ = tx.send(VideoFound { key, outcome, cached: true });
                }
            });
        }
        if self.ready.contains_key(&key) {
            return;
        }
        if !played_enough || self.in_flight.is_some() || self.requested.contains(&key) {
            return;
        }
        self.requested.insert(key.clone());
        self.in_flight = Some(key.clone());

        let (title, duration) = (np.track.title.clone(), np.duration);
        let (fetcher, tx) = (Arc::clone(fetcher), tx.clone());
        tokio::spawn(async move {
            let outcome = fetcher.fetch(&artist, &title, duration).await;
            let _ = tx.send(VideoFound { key, outcome, cached: false });
        });
    }

    fn status(&self, track: &Track) -> String {
        let key = track_key(track);
        if self.in_flight.as_ref() == Some(&key) {
            return "searching / downloading (spaced out on purpose)".into();
        }
        match self.done.as_ref().filter(|(k, _)| *k == key) {
            Some((_, Outcome::Ready(clip))) => match clip.end {
                Some(end) => format!(
                    "ready: {} ({}-{} s)",
                    clip.path.display(),
                    clip.start.as_secs(),
                    end.as_secs()
                ),
                None => format!("ready: {}", clip.path.display()),
            },
            Some((_, Outcome::NotFound)) => "no matching clip".into(),
            Some((_, Outcome::BackingOff { until })) => {
                let mins = until
                    .duration_since(SystemTime::now())
                    .unwrap_or_default()
                    .as_secs()
                    / 60;
                format!("youtube pushed back, pausing for {mins} more min")
            }
            Some((_, Outcome::Failed(reason))) => format!("failed: {reason}"),
            None if self.in_flight.is_some() => "queued behind another clip".into(),
            None => format!("waits until {}s played", VIDEO_MIN_PLAYED.as_secs()),
        }
    }
}

/// The same song reported by two sources (e.g. Spotify Connect to a BluOS
/// speaker) maps to the same key, so it is looked up once.
fn track_key(track: &Track) -> String {
    let artist = track
        .artist
        .as_deref()
        .map(matching::primary_artist)
        .unwrap_or_default();
    // The album too: an album and a mixtape share a song's name, not its cover.
    format!(
        "{}\u{1f}{}\u{1f}{}",
        matching::norm(artist),
        matching::norm(&track.title),
        matching::norm(track.album.as_deref().unwrap_or_default())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_core::Radio;

    fn radio_np(title: &str, station: &str, game_music: bool) -> NowPlaying {
        NowPlaying {
            track: Track {
                title: title.into(),
                artist: game_music.then(|| station.to_owned()),
                album: None,
                art_url: Some("http://esp:8080/logo/20.png".into()),
            },
            state: PlaybackState::Playing,
            duration: None,
            position: None,
            position_at: SystemTime::now(),
            device: None,
            volume: None,
            muted: false,
            shuffle: None,
            repeat: None,
            radio: Some(Radio {
                station: station.into(),
                logo_url: None,
                segment: None,
                game_music,
            }),
        }
    }

    #[test]
    fn game_music_is_never_looked_up() {
        let mut artists = RadioArtists::default();
        let np = radio_np("Far", "Minecraft", true);
        let filled = artists.fill(&np, |_, _| panic!("herní hudba se nesmí hledat"));
        assert_eq!(filled.track.artist.as_deref(), Some("Minecraft"));
        assert!(!wants_lookups(&filled));
        // Ani bez interpreta (kdyby ho ESP neposlalo).
        let mut bare = np.clone();
        bare.track.artist = None;
        artists.fill(&bare, |_, _| panic!("herní hudba se nesmí hledat"));
        assert!(artists.pending.is_empty());
    }

    #[test]
    fn gta_without_exact_match_gets_no_artist() {
        let mut artists = RadioArtists::default();
        let np = radio_np("Far", "Non-Stop-Pop FM", false);
        assert!(wants_lookups(&np));
        let mut asked = None;
        let filled = artists.fill(&np, |key, title| asked = Some((key, title)));
        assert_eq!(filled.track.artist, None);
        let (key, title) = asked.expect("GTA písnička se hledá");
        assert_eq!(title, "Far");
        // Deezer nic přesně stejného nenašel -> interpret zůstane prázdný.
        artists.found(key, Ok(None));
        let filled = artists.fill(&np, |_, _| panic!("výsledek už je v paměti"));
        assert_eq!(filled.track.artist, None);
        // Bez interpreta enrich nic nehledá (žádné cizí texty ani obal).
        assert!(filled.track.artist.is_none());
    }

    #[test]
    fn ordinary_sources_are_untouched() {
        let mut np = radio_np("One More Time", "x", false);
        np.radio = None;
        let mut artists = RadioArtists::default();
        let filled = artists.fill(&np, |_, _| panic!("jen rádio"));
        assert_eq!(filled, np);
        assert!(wants_lookups(&np));
    }
}
