//! Deezer public API: no key, good coverage of small/local artists.
//! Limit is 50 requests / 5 s; we stay far below.

use std::time::Duration;

use reqwest::Url;
use serde::Deserialize;

use crate::http::{FetchError, Http, Policy};
use crate::matching::{same_album, same_artist, same_title, strict_title};

const API: &str = "https://api.deezer.com";

const POLICY: Policy = Policy {
    min_interval: Duration::from_millis(250),
    ttl: Duration::from_secs(7 * 86_400),
    is_throttled,
};

/// Deezer answers quota errors with HTTP 200 and `{"error":{"code":4,...}}`.
fn is_throttled(body: &str) -> bool {
    body.starts_with("{\"error\"") && body.contains("\"code\":4")
}

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    data: Vec<SearchTrack>,
}

#[derive(Deserialize)]
struct SearchTrack {
    id: u64,
    title: String,
    artist: Artist,
    album: Album,
}

#[derive(Deserialize)]
struct Artist {
    name: String,
    picture_xl: Option<String>,
}

#[derive(Deserialize)]
struct Album {
    #[serde(default)]
    title: Option<String>,
    cover_xl: Option<String>,
}

#[derive(Deserialize)]
struct TrackDetail {
    #[serde(default)]
    bpm: f32,
}

pub(crate) struct Found {
    /// Deezer track id, for [`bpm`].
    pub id: u64,
    pub artist_picture: Option<String>,
    pub cover: Option<String>,
}

/// The song by `artist` called `title`. With the `album` the player names,
/// the cover is that release's: an album and a mixtape (or an edition of
/// it) often share a song's name but not its cover, so a song found only on
/// another release brings no cover, and the player's own stays.
pub(crate) async fn search(
    http: &Http,
    artist: &str,
    title: &str,
    album: Option<&str>,
) -> Result<Option<Found>, FetchError> {
    let album = album.map(str::trim).filter(|a| !a.is_empty());
    let mut found = query(http, &format!("{artist} {title}"), artist, title).await?;
    // The release may be further down the results: ask with its name too.
    if let Some(album) = album
        && !found.iter().any(|t| on_album(t, album))
    {
        let more = query(http, &format!("{artist} {title} {album}"), artist, title).await?;
        found.splice(0..0, more);
    }
    let picked = album
        .and_then(|album| found.iter().position(|t| on_album(t, album)))
        .or((!found.is_empty()).then_some(0));
    let Some(track) = picked.map(|i| found.swap_remove(i)) else {
        return Ok(None);
    };
    let right_release = album.is_none_or(|a| on_album(&track, a));
    Ok(Some(Found {
        id: track.id,
        artist_picture: track.artist.picture_xl.map(display_size),
        cover: track.album.cover_xl.filter(|_| right_release).map(display_size),
    }))
}

fn on_album(track: &SearchTrack, album: &str) -> bool {
    track.album.title.as_deref().is_some_and(|t| same_album(t, album))
}

/// The results for `q` that are `title` by `artist`, best first.
async fn query(http: &Http, q: &str, artist: &str, title: &str) -> Result<Vec<SearchTrack>, FetchError> {
    // Field search (artist:"..." track:"...") misses artists with spaces in the name,
    // so search loosely and verify the match ourselves.
    let url = Url::parse_with_params(&format!("{API}/search"), [("q", q), ("limit", "10")])
        .expect("valid url");
    let Some(body) = http.get_text(&url, &POLICY).await? else {
        return Ok(Vec::new());
    };
    let search: Search =
        serde_json::from_str(&body).map_err(|e| FetchError::Parse(e.to_string()))?;
    Ok(search
        .data
        .into_iter()
        .filter(|t| same_artist(&t.artist.name, artist) && same_title(&t.title, title))
        .collect())
}

/// Interpret písničky, o které víme jen název (fiktivní GTA rádio z ESPDecku
/// má jen názvy souborů). Přísně: bere se jen výsledek, jehož název po
/// normalizaci ([`strict_title`]) PŘESNĚ sedí; remixy, „Far Away“ apod. ne.
/// Radši nic než cizí interpret s cizími texty.
pub(crate) async fn artist_for_title(
    http: &Http,
    title: &str,
) -> Result<Option<String>, FetchError> {
    // `v=2`: nový klíč cache, ať se nepoužijí odpovědi z doby volného hledání.
    let url = Url::parse_with_params(
        &format!("{API}/search"),
        [("q", title), ("limit", "25"), ("v", "2")],
    )
    .expect("valid url");
    let Some(body) = http.get_text(&url, &POLICY).await? else {
        return Ok(None);
    };
    let search: Search =
        serde_json::from_str(&body).map_err(|e| FetchError::Parse(e.to_string()))?;
    Ok(pick_artist(&search.data, title))
}

/// První (nejlíp seřazený) výsledek s přesně stejným názvem.
fn pick_artist(found: &[SearchTrack], title: &str) -> Option<String> {
    let wanted = strict_title(title);
    if wanted.is_empty() {
        return None;
    }
    found
        .iter()
        .find(|t| strict_title(&t.title) == wanted)
        .map(|t| t.artist.name.trim().to_owned())
        .filter(|a| !a.is_empty())
}

/// BPM is only on the track detail and often 0 (= unknown); a miss here is fine.
pub(crate) async fn bpm(http: &Http, id: u64) -> Option<f32> {
    let url = Url::parse(&format!("{API}/track/{id}")).expect("valid url");
    match http.get_text(&url, &POLICY).await {
        Ok(Some(body)) => serde_json::from_str::<TrackDetail>(&body)
            .ok()
            .map(|d| d.bpm),
        _ => None,
    }
    .filter(|bpm| *bpm > 0.0)
}

/// `*_xl` URLs are 1000x1000; the CDN scales to the size asked for, up to the
/// original upload (e.g. 1200x1200). The app shows covers at most 1600px.
fn display_size(url: String) -> String {
    url.replace("/1000x1000-", "/1600x1600-")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(json: &str) -> Vec<SearchTrack> {
        serde_json::from_str::<Search>(json).unwrap().data
    }

    fn track(title: &str, artist: &str) -> String {
        format!(
            r#"{{"id":1,"title":"{title}","artist":{{"name":"{artist}"}},"album":{{}}}}"#
        )
    }

    #[test]
    fn foreign_titles_give_no_artist() {
        let data = results(&format!(
            r#"{{"data":[{},{},{}]}}"#,
            track("Far Away", "Some Rapper"),
            track("FAR (Remix)", "Other Rapper"),
            track("Farr", "Somebody")
        ));
        assert_eq!(pick_artist(&data, "Far"), None);

        let data = results(&format!(
            r#"{{"data":[{}]}}"#,
            track("Shadows Of The Night (GIGI DAG Mix)", "Gigi D'Agostino")
        ));
        assert_eq!(pick_artist(&data, "Shadows Of The Night"), None);
        assert_eq!(pick_artist(&results(r#"{"data":[]}"#), "Far"), None);
    }

    #[test]
    fn exact_title_wins_ignoring_feat_and_remaster() {
        let data = results(&format!(
            r#"{{"data":[{},{},{}]}}"#,
            track("Shadows Of The Night (GIGI DAG Mix)", "Gigi D'Agostino"),
            track("Shadows Of The Night - Remastered 2004", "Pat Benatar"),
            track("Shadows of the Night", "DJ BoBo")
        ));
        assert_eq!(
            pick_artist(&data, "Shadows Of The Night").as_deref(),
            Some("Pat Benatar")
        );
        let data = results(&format!(
            r#"{{"data":[{}]}}"#,
            track("Califórnia Soul (feat. Somebody)", "Marlena Shaw")
        ));
        assert_eq!(pick_artist(&data, "California Soul").as_deref(), Some("Marlena Shaw"));
    }
}
