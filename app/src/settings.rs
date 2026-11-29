//! User choices, made in the setup screen (Ctrl+S) and kept across restarts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use mv_core::{Device, Track};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioMode {
    /// Loopback when this computer plays, microphone for network speakers.
    #[default]
    Auto,
    Loopback,
    Mic,
    Off,
}

/// How timed lyrics are shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LyricsStyle {
    /// One word at a time, stacking up as each is sung. Settings saved with
    /// the whole-lines style, since dropped, come back as this.
    #[default]
    #[serde(alias = "lines", alias = "wallpaper", alias = "library")]
    Words,
    /// Lines around a turning drum, in perspective, lit word by word.
    Drum,
    /// One word at a time like `Words`, seen through a fisheye lens.
    Lens,
    /// Whole lines under a magnifying glass gliding along the word being sung.
    Loupe,
    /// The line set as a poster that builds up word by word, each word moving
    /// by what it says and how it's sung, shaken by the beat.
    Live,
    /// Typed out letter by letter as it's sung, black on a white page.
    Typing,
    /// Whole words as they're sung, page and type swapping black and white on each.
    Flip,
    /// Three short centered rows, whole words as they're sung, on a white page.
    Block,
    /// Neon words stacked behind a rainy window.
    Neon,
    /// Heavy capitals on a red CRT, bulging under the glass, scanlines over.
    Crt,
    /// The CRT kept black, its words in the colors the live lyrics give them.
    CrtColor,
    /// The red CRT, its red swapped for the color the WLED light is showing.
    CrtLed,
    /// A black silhouette dancing on neon, the words huge across it.
    Dance,
    /// The line on the backlit screen of a little pocket player.
    Pocket,
    /// One huge word at a time on light gray.
    Giant,
    /// The block beside a CD case, the cover spinning on the disc.
    Disc,
    /// The music video under the line and a player like Spotify's, buttons working.
    Player,
}

impl LyricsStyle {
    /// The styles that are a whole picture of their own: they take the
    /// screen right away, with no cover beside them and no video under them.
    pub fn full_screen(self) -> bool {
        !matches!(self, Self::Words | Self::Drum | Self::Lens | Self::Loupe | Self::Live)
    }
}

/// Where the music video plays once Ctrl+D (or the screensaver) puts the
/// lyrics on a second screen. With one screen it plays in the main window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipScreen {
    /// Under the lyrics; the main window shows the cover big instead.
    #[default]
    Lyrics,
    /// In the main window; the lyrics screen has only the lyrics.
    Main,
    /// On every screen.
    Both,
}

/// A size of three, for the library's controls and cards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Size {
    Small,
    #[default]
    Normal,
    Large,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// False until the first-run setup screen was confirmed.
    pub setup_done: bool,
    /// Device keys ("bluos:Ondra Pulse") the user switched off. New devices
    /// default to on, so a newly bought speaker just works.
    pub disabled_sources: BTreeSet<String>,
    pub audio: AudioMode,
    /// 0..1; 0.5 is the default amount of beat-driven motion.
    pub intensity: f32,
    pub lyrics: LyricsStyle,
    /// Download music videos from YouTube and play them with the song.
    pub youtube: bool,
    pub clip_screen: ClipScreen,
    /// IP address or host name of a WLED light to drive; empty = off.
    pub wled: String,
    /// Buttons for the volume and pausing that show while the mouse moves.
    pub buttons: bool,
    /// Ctrl+Up/Down, Ctrl+Left/Right and Ctrl+Space control what plays.
    pub playback_keys: bool,
    /// The lyrics alone over the desktop and every app (Ctrl+Alt+T).
    pub overlay: bool,
    /// Per song (see [`Settings::lyrics_offset`]), how many milliseconds
    /// earlier its lyrics run than their timing says. Set with Alt+Left/Right.
    pub lyrics_offsets: BTreeMap<String, i32>,
    /// The Client ID of the user's own app on developer.spotify.com, for
    /// the library and the player bar; empty = not connected.
    pub spotify_client_id: String,
    /// The library opens with the app (its home page).
    pub library_on_start: bool,
    /// How big the library's buttons, text and the player bar are.
    pub library_scale: Size,
    /// How big the cards in the library's grids are (large: about three
    /// in a row).
    pub library_cards: Size,
    /// Lower song rows, more of them in sight.
    pub compact_lists: bool,
    /// The artist's albums on the turning carousel, else in a grid.
    pub artist_carousel: bool,
    /// The volume at the far end of the bar's slider, in percent: for a
    /// loud speaker the slider then spans what's usable.
    pub volume_max: u8,
    /// The playlists in the user's order, by uri.
    pub playlist_order: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            setup_done: false,
            disabled_sources: BTreeSet::new(),
            audio: AudioMode::Auto,
            intensity: 0.5,
            lyrics: LyricsStyle::Words,
            youtube: false,
            clip_screen: ClipScreen::Lyrics,
            wled: String::new(),
            buttons: true,
            playback_keys: true,
            overlay: false,
            lyrics_offsets: BTreeMap::new(),
            spotify_client_id: String::new(),
            library_on_start: true,
            library_scale: Size::Normal,
            library_cards: Size::Large,
            compact_lists: false,
            artist_carousel: true,
            volume_max: 100,
            playlist_order: Vec::new(),
        }
    }
}

pub type SharedSettings = Arc<Mutex<Settings>>;

impl Settings {
    fn path() -> Option<PathBuf> {
        Some(dirs::config_dir()?.join("OZBEAT").join("settings.json"))
    }

    /// Saved settings, or defaults when there are none (or they are unreadable).
    pub fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| {
                std::fs::write(
                    &path,
                    serde_json::to_string_pretty(self).unwrap_or_default(),
                )
            });
        if let Err(e) = written {
            eprintln!("cannot save settings to {}: {e}", path.display());
        }
    }

    pub fn allows(&self, device: &Device) -> bool {
        !self.disabled_sources.contains(&device.key())
    }

    /// The song's key in `lyrics_offsets`.
    pub fn song_key(track: &Track) -> String {
        format!("{} - {}", track.artist.as_deref().unwrap_or(""), track.title)
    }

    /// How many milliseconds earlier the song's lyrics run, 0 unless shifted.
    pub fn lyrics_offset(&self, track: &Track) -> i32 {
        self.lyrics_offsets.get(&Self::song_key(track)).copied().unwrap_or(0)
    }
}
