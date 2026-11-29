//! Bluesound / BluOS players over their local HTTP API (port 11000).
//!
//! `/Status` supports long polling: pass back the `etag` from the previous
//! response and the player holds the request until something changes or
//! `timeout` seconds pass.

use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use mdns_sd::{ServiceDaemon, ServiceEvent};
use mv_core::{NowPlaying, PlaybackState, Repeat, SourceEvent, SourceId, Track};

use crate::EventSender;
use crate::espdeck;

const PORT: u16 = 11000;
const LONG_POLL_SECS: u64 = 100;
const RETRY_DELAY: Duration = Duration::from_secs(5);
const MDNS_SERVICE: &str = "_musc._tcp.local.";
/// `secs` is whole seconds, so a fresh status can be up to a second behind.
/// Polling this often until it ticks over pins the fraction down.
const TICK_POLL: Duration = Duration::from_millis(50);
const TICK_WAIT: Duration = Duration::from_millis(1300);
/// Při ESPDeck rádiu se ptáme často: /Status hlásí jen stanici, co hraje
/// doopravdy, víme jen z ESP (`/now`).
const RADIO_POLL_SECS: u64 = 1;
/// Tolik nepovedených dotazů na ESP po sobě přečkáme se starým stavem.
const RADIO_MISSES: u32 = 5;

/// ESPDeck, ze kterého přehrávač naposledy hrál rádio.
struct EspRadio {
    /// `ip:port` ESP.
    host: String,
    /// Poslední stanice, pro záložní poznání bez `streamUrl`.
    station: String,
    /// Hraje teď (podle posledního `/Status`) jeho rádio?
    active: bool,
    misses: u32,
}

/// Polls one player until the receiver goes away.
pub fn spawn(host: String, tx: EventSender) {
    tokio::spawn(run(host, tx));
}

/// Finds players on the LAN via mDNS and spawns a poller for each new one.
/// `known` hosts (e.g. configured manually) are skipped.
pub fn discover(tx: EventSender, mut known: HashSet<String>) -> Result<(), mdns_sd::Error> {
    let mdns = ServiceDaemon::new()?;
    let events = mdns.browse(MDNS_SERVICE)?;
    tokio::spawn(async move {
        let _mdns = mdns; // dropping the daemon stops the browse
        while let Ok(event) = events.recv_async().await {
            let ServiceEvent::ServiceResolved(service) = event else {
                continue;
            };
            // A player may answer on several interfaces; one IPv4 address is enough.
            let Some(ip) = service
                .addresses
                .iter()
                .map(|a| a.to_ip_addr())
                .find(|ip| ip.is_ipv4())
            else {
                continue;
            };
            let host = ip.to_string();
            if known.insert(host.clone()) {
                spawn(host, tx.clone());
            }
        }
    });
    Ok(())
}

async fn run(host: String, tx: EventSender) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(LONG_POLL_SECS + 20))
        .build()
        .expect("failed to build http client");
    let id = SourceId::new("bluos", host.clone());
    let mut etag: Option<String> = None;
    let mut last: Option<NowPlaying> = None;
    let mut name: Option<String> = None;
    let mut esp: Option<EspRadio> = None;

    loop {
        if name.is_none() {
            name = fetch_name(&client, &host).await;
            if let Some(name) = &name
                && tx
                    .send(SourceEvent::Present(id.clone(), name.clone()))
                    .is_err()
            {
                return;
            }
        }

        let poll = if esp.as_ref().is_some_and(|e| e.active) {
            RADIO_POLL_SECS
        } else {
            LONG_POLL_SECS
        };
        let mut url = format!("http://{host}:{PORT}/Status?timeout={poll}");
        if let Some(tag) = &etag {
            url.push_str("&etag=");
            url.push_str(tag);
        }

        let status = match fetch(&client, &url).await {
            Ok(body) => parse_status(&body, &host, name.as_deref(), SystemTime::now()),
            Err(e) => Err(e),
        };
        let status = match status {
            Ok(status) => status,
            Err(e) => {
                eprintln!("bluos {host}: {e}");
                etag = None;
                if last.take().is_some() && tx.send(SourceEvent::Gone(id.clone())).is_err() {
                    return;
                }
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
        };

        etag = status.etag;
        let now_playing = with_espdeck(
            &client,
            &mut esp,
            status.stream_url.as_deref(),
            status.now_playing,
            last.as_ref(),
        )
        .await;
        let changed = match (&now_playing, &last) {
            (Some(a), Some(b)) if a.radio.is_some() && b.radio.is_some() => {
                !espdeck::same_moment(a, b)
            }
            _ => now_playing != last,
        };
        if changed {
            let event = match &now_playing {
                Some(np) => SourceEvent::Updated(id.clone(), np.clone()),
                None => SourceEvent::Gone(id.clone()),
            };
            if tx.send(event).is_err() {
                return;
            }
            last = now_playing;
        }

        // Send the rough position right away, then the exact one once found.
        // (ESPDeck rádio hlásí polohu v milisekundách samo.)
        if let Some(np) = &last
            && np.state == PlaybackState::Playing
            && np.radio.is_none()
            && let Some(exact) = find_tick(&client, &host, name.as_deref(), np).await
        {
            if tx.send(SourceEvent::Updated(id.clone(), exact.clone())).is_err() {
                return;
            }
            last = Some(exact);
        }
    }
}

/// Když přehrávač hraje stream ESPDeck rádia (`streamUrl` vede na
/// `:8080/s<N>.mp3`), nahradí název stanice tím, co hraje doopravdy, podle
/// `/now` na ESP. Bez `streamUrl` pozná rádio záložně podle názvu stanice
/// u ESP, které už jednou hrálo. Ostatní streamy nechá, jak jsou.
async fn with_espdeck(
    client: &reqwest::Client,
    esp: &mut Option<EspRadio>,
    stream_url: Option<&str>,
    np: Option<NowPlaying>,
    last: Option<&NowPlaying>,
) -> Option<NowPlaying> {
    let from_url = stream_url.and_then(espdeck::stream_host);
    let host = from_url.or_else(|| {
        let e = esp.as_ref()?;
        let title = &np.as_ref()?.track.title;
        (stream_url.is_none() && !e.station.is_empty() && *title == e.station)
            .then(|| e.host.clone())
    });
    let (Some(host), Some(np)) = (host, np.clone()) else {
        if let Some(e) = esp {
            e.active = false;
        }
        return np;
    };
    match espdeck::fetch_now(client, &host).await {
        Ok(Some((now, at))) => {
            *esp = Some(EspRadio {
                host: host.clone(),
                station: now.station.trim().to_owned(),
                active: true,
                misses: 0,
            });
            Some(espdeck::apply(np, &now, &host, at))
        }
        // Rádio na ESP neběží: obyčejný stream.
        Ok(None) => {
            if let Some(e) = esp {
                e.active = false;
            }
            Some(np)
        }
        Err(e) => {
            let entry = esp.get_or_insert_with(|| EspRadio {
                host: host.clone(),
                station: String::new(),
                active: true,
                misses: 0,
            });
            entry.active = true;
            entry.misses += 1;
            if entry.misses == 1 || entry.misses == RADIO_MISSES + 1 {
                eprintln!("espdeck {host}: {e}");
            }
            // Krátký výpadek přečkáme se starou písničkou, jen stav bereme nový.
            match last.filter(|l| l.radio.is_some() && entry.misses <= RADIO_MISSES) {
                Some(prev) => Some(NowPlaying {
                    state: np.state,
                    volume: np.volume,
                    muted: np.muted,
                    device: np.device,
                    ..prev.clone()
                }),
                None => Some(np),
            }
        }
    }
}

/// Polls `/Status` until `secs` ticks over and returns `np` with the
/// position anchored to that moment, i.e. accurate to a few tens of ms
/// instead of up to a second late. `None` if it didn't tick cleanly
/// (paused, seeked, track changed) within [`TICK_WAIT`].
async fn find_tick(
    client: &reqwest::Client,
    host: &str,
    name: Option<&str>,
    np: &NowPlaying,
) -> Option<NowPlaying> {
    let url = format!("http://{host}:{PORT}/Status");
    let started = std::time::Instant::now();
    // (secs, when the previous sample was answered)
    let mut prev: Option<(Duration, SystemTime)> = None;
    while started.elapsed() < TICK_WAIT {
        let sent = SystemTime::now();
        let body = fetch(client, &url).await.ok()?;
        let answered = SystemTime::now();
        let sample = parse_status(&body, host, name, answered).ok()?.now_playing?;
        if sample.track != np.track || sample.state != PlaybackState::Playing {
            return None;
        }
        let secs = sample.position?;
        // The player read its clock somewhere between sending and answering.
        let at = sent + answered.duration_since(sent).unwrap_or_default() / 2;
        match prev {
            Some((before, _)) if secs == before => {}
            Some((before, before_at)) if secs == before + Duration::from_secs(1) => {
                // It ticked between the two samples; take the middle.
                let tick = before_at + at.duration_since(before_at).unwrap_or_default() / 2;
                return Some(NowPlaying {
                    position: Some(secs),
                    position_at: tick,
                    ..sample
                });
            }
            Some(_) => return None,
            None => {}
        }
        prev = Some((secs, at));
        tokio::time::sleep(TICK_POLL).await;
    }
    None
}

/// Sets the player's volume, 0..=100.
pub fn set_volume(host: &str, level: u8) -> Result<(), String> {
    command(host, &format!("/Volume?level={}", level.min(100)))
}

/// The next song in the queue, or (`forward` false) the previous one.
pub fn skip(host: &str, forward: bool) -> Result<(), String> {
    command(host, if forward { "/Skip" } else { "/Back" })
}

/// Turns shuffle on or off.
pub fn set_shuffle(host: &str, on: bool) -> Result<(), String> {
    command(host, if on { "/Shuffle?state=1" } else { "/Shuffle?state=0" })
}

/// Sets what the player repeats.
pub fn set_repeat(host: &str, repeat: Repeat) -> Result<(), String> {
    let state = match repeat {
        Repeat::All => 0,
        Repeat::One => 1,
        Repeat::Off => 2,
    };
    command(host, &format!("/Repeat?state={state}"))
}

/// Pauses a playing player, resumes a paused one.
pub fn toggle_pause(host: &str) -> Result<(), String> {
    command(host, "/Pause?toggle=1")
}

/// A one-off request from the UI side, which has no async runtime; the
/// answer (the new state) arrives through the status long poll anyway.
fn command(host: &str, path: &str) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};

    let timeout = Duration::from_secs(3);
    let addr = (host, PORT)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("no address")?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    write!(stream, "GET {path} HTTP/1.0
Host: {host}

").map_err(|e| e.to_string())?;
    let mut head = [0; 12];
    stream.read_exact(&mut head).map_err(|e| e.to_string())?;
    // "HTTP/1.1 200"
    match head.get(9..12) {
        Some(b"200") => Ok(()),
        _ => Err(format!("{path}: {}", String::from_utf8_lossy(&head).trim())),
    }
}

/// The name set in the BluOS app ("Living Room"), from `/SyncStatus`.
async fn fetch_name(client: &reqwest::Client, host: &str) -> Option<String> {
    let body = fetch(client, &format!("http://{host}:{PORT}/SyncStatus"))
        .await
        .ok()?;
    let doc = roxmltree::Document::parse(&body).ok()?;
    let name = doc.root_element().attribute("name")?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

async fn fetch(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let response = client.get(url).send().await.map_err(|e| e.to_string())?;
    let response = response.error_for_status().map_err(|e| e.to_string())?;
    response.text().await.map_err(|e| e.to_string())
}

#[derive(Debug)]
struct Status {
    etag: Option<String>,
    /// Adresa streamu, který přehrávač hraje (internetová rádia apod.).
    stream_url: Option<String>,
    now_playing: Option<NowPlaying>,
}

fn parse_status(
    body: &str,
    host: &str,
    name: Option<&str>,
    now: SystemTime,
) -> Result<Status, String> {
    let doc = roxmltree::Document::parse(body).map_err(|e| e.to_string())?;
    let root = doc.root_element();
    let etag = root.attribute("etag").map(str::to_owned);
    let field = |name: &str| {
        root.children()
            .find(|n| n.has_tag_name(name))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let seconds = |name: &str| {
        field(name)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|s| *s >= 0.0)
            .map(Duration::from_secs_f64)
    };

    // Local library tracks have name/artist/album; streams and radio often only title1-3.
    let Some(title) = field("name").or_else(|| field("title1")) else {
        return Ok(Status {
            etag,
            stream_url: None,
            now_playing: None,
        });
    };

    let state = match field("state").as_deref() {
        Some("play" | "stream") => PlaybackState::Playing,
        Some("pause") => PlaybackState::Paused,
        Some("connecting") => PlaybackState::Buffering,
        _ => PlaybackState::Stopped,
    };

    let art_url = field("image").map(|img| {
        if img.starts_with("http://") || img.starts_with("https://") {
            img
        } else {
            let sep = if img.starts_with('/') { "" } else { "/" };
            format!("http://{host}:{PORT}{sep}{img}")
        }
    });

    Ok(Status {
        etag,
        stream_url: field("streamUrl"),
        now_playing: Some(NowPlaying {
            track: Track {
                title,
                artist: field("artist").or_else(|| field("title2")),
                album: field("album").or_else(|| field("title3")),
                art_url,
            },
            state,
            duration: seconds("totlen").filter(|d| !d.is_zero()),
            position: seconds("secs"),
            position_at: now,
            device: Some(name.unwrap_or(host).to_owned()),
            // 0..100; players with a fixed-level output report -1.
            volume: field("volume")
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| *v >= 0.0)
                .map(|v| (v / 100.0).min(1.0)),
            shuffle: field("shuffle").map(|s| s == "1"),
            // 0 repeats the queue, 1 the song, 2 nothing.
            repeat: field("repeat").map(|r| match r.as_str() {
                "0" => Repeat::All,
                "1" => Repeat::One,
                _ => Repeat::Off,
            }),
            muted: field("mute").as_deref() == Some("1"),
            radio: None,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_library_track() {
        let body = r#"<status etag="4e266c9fbfba6d13d1a4d6ff4bd2e1e6">
            <album>Discovery</album>
            <artist>Daft Punk</artist>
            <name>One More Time</name>
            <image>/Artwork?service=LocalMusic&amp;songid=42</image>
            <secs>83</secs>
            <totlen>320</totlen>
            <state>play</state>
            <volume>13</volume>
            <mute>0</mute>
        </status>"#;
        let now = SystemTime::now();
        let status = parse_status(body, "10.0.0.5", Some("Ondra Pulse"), now).unwrap();
        assert_eq!(
            status.etag.as_deref(),
            Some("4e266c9fbfba6d13d1a4d6ff4bd2e1e6")
        );

        let np = status.now_playing.unwrap();
        assert_eq!(np.track.title, "One More Time");
        assert_eq!(np.track.artist.as_deref(), Some("Daft Punk"));
        assert_eq!(np.track.album.as_deref(), Some("Discovery"));
        assert_eq!(
            np.track.art_url.as_deref(),
            Some("http://10.0.0.5:11000/Artwork?service=LocalMusic&songid=42")
        );
        assert_eq!(np.state, PlaybackState::Playing);
        assert_eq!(np.position, Some(Duration::from_secs(83)));
        assert_eq!(np.duration, Some(Duration::from_secs(320)));
        assert_eq!(np.position_at, now);
        assert_eq!(np.device.as_deref(), Some("Ondra Pulse"));
        assert_eq!(np.volume, Some(0.13));
        assert!(!np.muted);
    }

    #[test]
    fn falls_back_to_title_lines_for_streams() {
        let body = r#"<status etag="1">
            <title1>Radio Wave</title1>
            <title2>Some Artist - Some Song</title2>
            <state>stream</state>
            <secs>12</secs>
        </status>"#;
        let np = parse_status(body, "h", None, SystemTime::now())
            .unwrap()
            .now_playing
            .unwrap();
        assert_eq!(np.track.title, "Radio Wave");
        assert_eq!(np.track.artist.as_deref(), Some("Some Artist - Some Song"));
        assert_eq!(np.state, PlaybackState::Playing);
        assert_eq!(np.duration, None);
    }

    #[test]
    fn idle_player_reports_nothing() {
        let body = r#"<status etag="2"><state>stop</state></status>"#;
        let status = parse_status(body, "h", None, SystemTime::now()).unwrap();
        assert_eq!(status.etag.as_deref(), Some("2"));
        assert!(status.now_playing.is_none());
    }
}
