//! Fiktivní rádio z ESPDecku („rádio jako v GTA“).
//!
//! ESP32 deck hraje ze SD karty stanice (Non-Stop-Pop FM, Los Santos Rock
//! Radio, Minecraft, ...) jako HTTP stream `http://<ESP>:8080/s<N>.mp3` a
//! BluOS přehrávač ho dostane jako obyčejné internetové rádio. V `/Status`
//! je pak jen název stanice; co doopravdy hraje (písnička, DJ, reklama) a kde
//! v ní jsme, říká ESP na `GET /now`:
//!
//! ```json
//! {"espdeck_radio":1,"on":true,"num":2,"station":"Non-Stop-Pop FM","kind":"S",
//!  "title":"California Soul","artist":"","pos_ms":12345,"len_ms":234000,
//!  "logo":"/logo/2.png"}
//! ```

use std::time::{Duration, SystemTime};

use mv_core::{NowPlaying, Radio, Track};
use serde::Deserialize;

/// Stanice od tohoto čísla jsou herní hudba, i kdyby ESP neposlalo
/// `game_music` (starší firmware).
const GAME_MUSIC_FROM: u32 = 20;

impl Now {
    pub(crate) fn is_game_music(&self) -> bool {
        self.game_music
            .unwrap_or_else(|| self.num.is_some_and(|n| n >= GAME_MUSIC_FROM))
    }
}

/// ESP na dotaz odpoví hned; když ne, nečekáme a necháme poslední stav.
pub(crate) const NOW_TIMEOUT: Duration = Duration::from_secs(2);

/// Host (`ip:port`) ESP, pokud `stream_url` je stream ESPDeck rádia:
/// `http://<host>:8080/s<číslo>.mp3` (případně s `?t=...`).
pub(crate) fn stream_host(stream_url: &str) -> Option<String> {
    let rest = stream_url.strip_prefix("http://")?;
    let (host, path) = rest.split_once('/')?;
    let (_, port) = host.rsplit_once(':')?;
    if port != "8080" {
        return None;
    }
    let file = path.split(['?', '#']).next()?;
    let num = file.strip_prefix('s')?.strip_suffix(".mp3")?;
    (!num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())).then(|| host.to_owned())
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Now {
    #[serde(default)]
    pub on: bool,
    /// Číslo stanice; od [`GAME_MUSIC_FROM`] výš jsou herní soundtracky.
    pub num: Option<u32>,
    /// Herní hudba (Minecraft): instrumentálky, které se nemají nikde hledat.
    pub game_music: Option<bool>,
    #[serde(default)]
    pub station: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    pub pos_ms: Option<u64>,
    pub len_ms: Option<u64>,
    pub logo: Option<String>,
}

/// Co hraje na ESP a kdy přesně (uprostřed dotazu) to platilo.
/// `None`, když rádio na ESP neběží.
pub(crate) async fn fetch_now(
    client: &reqwest::Client,
    host: &str,
) -> Result<Option<(Now, SystemTime)>, String> {
    let sent = SystemTime::now();
    let response = client
        .get(format!("http://{host}/now"))
        .timeout(NOW_TIMEOUT)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    let body = response.text().await.map_err(|e| e.to_string())?;
    let answered = SystemTime::now();
    let now: Now = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let at = sent + answered.duration_since(sent).unwrap_or_default() / 2;
    Ok(now.on.then_some((now, at)))
}

/// Popisek pro to, co není písnička.
fn segment_label(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "D" => "DJ",
        "I" => "Jingl stanice",
        "A" => "Reklama",
        "N" => "Zprávy",
        "T" => "Talk show",
        _ => return None,
    })
}

/// `np` z BluOS (stav, hlasitost, zařízení) doplněný o to, co hlásí ESP.
pub(crate) fn apply(mut np: NowPlaying, now: &Now, host: &str, at: SystemTime) -> NowPlaying {
    let station = Some(now.station.trim())
        .filter(|s| !s.is_empty())
        .map_or_else(|| np.track.title.clone(), str::to_owned);
    let logo_url = now
        .logo
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| {
            if l.starts_with("http://") || l.starts_with("https://") {
                l.to_owned()
            } else {
                let sep = if l.starts_with('/') { "" } else { "/" };
                format!("http://{host}{sep}{l}")
            }
        });
    let title = now.title.trim();
    let segment = match segment_label(&now.kind) {
        Some(label) => Some(label.to_owned()),
        // Neznámý druh bez názvu, nebo „písnička“ pojmenovaná jako stanice.
        None if title.is_empty() || title == station => Some("Rádio".to_owned()),
        None => None,
    };
    let game_music = now.is_game_music();
    np.track = if game_music && segment.is_none() {
        // Herní instrumentálka: nic se nehledá, interpret = stanice, obal = logo.
        Track {
            title: title.to_owned(),
            artist: Some(station.clone()),
            album: Some("Instrumentálka".to_owned()),
            art_url: logo_url.clone(),
        }
    } else {
        Track {
            title: segment.clone().unwrap_or_else(|| title.to_owned()),
            artist: Some(now.artist.trim())
                .filter(|a| !a.is_empty() && segment.is_none())
                .map(str::to_owned),
            // Stanice v řádku alba: decentní označení, že hraje rádio, i v
            // zobrazeních, která o rádiu nic nevědí.
            album: Some(station.clone()),
            art_url: logo_url.clone(),
        }
    };
    np.duration = now
        .len_ms
        .filter(|l| *l > 0)
        .map(Duration::from_millis);
    np.position = now.pos_ms.map(Duration::from_millis);
    np.position_at = at;
    np.radio = Some(Radio {
        station,
        logo_url,
        segment,
        game_music,
    });
    np
}

/// Stejné až na polohu, která se od minula posunula jen o šum.
pub(crate) fn same_moment(a: &NowPlaying, b: &NowPlaying) -> bool {
    const DRIFT: Duration = Duration::from_millis(300);
    let rest_same = a.track == b.track
        && a.state == b.state
        && a.duration == b.duration
        && a.device == b.device
        && a.volume == b.volume
        && a.muted == b.muted
        && a.shuffle == b.shuffle
        && a.repeat == b.repeat
        && a.radio == b.radio;
    let now = SystemTime::now();
    let close = match (a.position_now(now), b.position_now(now)) {
        (Some(x), Some(y)) => x.abs_diff(y) <= DRIFT,
        (None, None) => true,
        _ => false,
    };
    rest_same && close
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_espdeck_streams() {
        assert_eq!(
            stream_host("http://192.168.12.124:8080/s15.mp3?t=843604").as_deref(),
            Some("192.168.12.124:8080")
        );
        assert_eq!(
            stream_host("http://10.0.0.9:8080/s2.mp3").as_deref(),
            Some("10.0.0.9:8080")
        );
        assert!(stream_host("http://10.0.0.9:8000/s2.mp3").is_none());
        assert!(stream_host("http://10.0.0.9:8080/stream.mp3").is_none());
        assert!(stream_host("https://radio.example/s2.mp3").is_none());
    }

    fn base() -> NowPlaying {
        NowPlaying {
            track: Track {
                title: "Non-Stop-Pop FM".into(),
                ..Default::default()
            },
            state: mv_core::PlaybackState::Playing,
            duration: None,
            position: Some(Duration::from_secs(500)),
            position_at: SystemTime::now(),
            device: Some("Ondra Pulse".into()),
            volume: Some(0.2),
            muted: false,
            shuffle: None,
            repeat: None,
            radio: None,
        }
    }

    #[test]
    fn song_and_segments() {
        let json = r#"{"espdeck_radio":1,"on":true,"num":2,"station":"Non-Stop-Pop FM","kind":"S",
            "title":"California Soul","artist":"","pos_ms":12345,"len_ms":234000,"logo":"/logo/2.png"}"#;
        let now: Now = serde_json::from_str(json).unwrap();
        let at = SystemTime::now();
        let np = apply(base(), &now, "10.0.0.9:8080", at);
        assert_eq!(np.track.title, "California Soul");
        assert_eq!(np.track.artist, None);
        assert_eq!(np.track.album.as_deref(), Some("Non-Stop-Pop FM"));
        assert_eq!(np.track.art_url.as_deref(), Some("http://10.0.0.9:8080/logo/2.png"));
        assert_eq!(np.position, Some(Duration::from_millis(12345)));
        assert_eq!(np.duration, Some(Duration::from_secs(234)));
        let radio = np.radio.unwrap();
        assert_eq!(radio.station, "Non-Stop-Pop FM");
        assert_eq!(radio.segment, None);

        let json = r#"{"on":true,"num":20,"station":"Minecraft","kind":"A","title":"Minecraft","pos_ms":1,"len_ms":30000}"#;
        let now: Now = serde_json::from_str(json).unwrap();
        let np = apply(base(), &now, "h:8080", at);
        assert_eq!(np.track.title, "Reklama");
        assert_eq!(np.track.art_url, None);
        assert_eq!(np.radio.unwrap().segment.as_deref(), Some("Reklama"));

        // Herní hudba: interpret = stanice, žádné hledání (pozná se i bez pole game_music).
        for json in [
            r#"{"on":true,"num":20,"station":"Minecraft","kind":"S","title":"Far","game_music":true,"logo":"/logo/20.png"}"#,
            r#"{"on":true,"num":21,"station":"Minecraft Discs","kind":"S","title":"Pigstep"}"#,
        ] {
            let now: Now = serde_json::from_str(json).unwrap();
            let np = apply(base(), &now, "h:8080", at);
            let radio = np.radio.unwrap();
            assert!(radio.game_music);
            assert_eq!(radio.segment, None);
            assert_eq!(np.track.artist.as_deref(), Some(radio.station.as_str()));
        }
        let gta: Now = serde_json::from_str(
            r#"{"on":true,"num":2,"station":"Non-Stop-Pop FM","kind":"S","title":"Far","game_music":false}"#,
        )
        .unwrap();
        let np = apply(base(), &gta, "h:8080", at);
        assert!(!np.radio.unwrap().game_music);
        assert_eq!(np.track.artist, None);

        let off: Now = serde_json::from_str(r#"{"espdeck_radio":1,"on":false}"#).unwrap();
        assert!(!off.on);
    }
}
