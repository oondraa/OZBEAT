//! iTunes Search API: no key, album artwork at its original resolution
//! (often 3000x3000). Apple allows roughly 20 requests per minute.
//!
//! Song search misses a lot of local releases, so we resolve the artist first
//! and then scan their catalogue, which also caches well per artist.

use std::time::Duration;

use reqwest::Url;
use serde::Deserialize;

use crate::http::{FetchError, Http, Policy, never_throttled};
use crate::matching::{same_album, same_artist, same_title};

const API: &str = "https://itunes.apple.com";

const POLICY: Policy = Policy {
    min_interval: Duration::from_secs(3),
    ttl: Duration::from_secs(7 * 86_400),
    is_throttled: never_throttled,
};

#[derive(Deserialize)]
struct Results<T> {
    results: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArtistResult {
    artist_id: u64,
    artist_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogItem {
    wrapper_type: String,
    track_name: Option<String>,
    collection_name: Option<String>,
    artwork_url100: Option<String>,
}

pub(crate) async fn cover(
    http: &Http,
    country: &str,
    artist: &str,
    title: &str,
    album: Option<&str>,
) -> Result<Option<String>, FetchError> {
    let search = Url::parse_with_params(
        &format!("{API}/search"),
        [
            ("term", artist),
            ("entity", "musicArtist"),
            ("country", country),
            ("limit", "10"),
        ],
    )
    .expect("valid url");
    let Some(body) = http.get_text(&search, &POLICY).await? else {
        return Ok(None);
    };
    let artists: Results<ArtistResult> = parse(&body)?;
    let Some(found) = artists
        .results
        .into_iter()
        .find(|a| same_artist(&a.artist_name, artist))
    else {
        return Ok(None);
    };

    let lookup = Url::parse_with_params(
        &format!("{API}/lookup"),
        [
            ("id", found.artist_id.to_string().as_str()),
            ("entity", "song"),
            ("country", country),
            ("limit", "200"),
        ],
    )
    .expect("valid url");
    let Some(body) = http.get_text(&lookup, &POLICY).await? else {
        return Ok(None);
    };
    let catalog: Results<CatalogItem> = parse(&body)?;
    let songs: Vec<_> = catalog
        .results
        .into_iter()
        .filter(|i| i.wrapper_type == "track")
        .collect();

    // Any song from the album the player names has its cover. A song of the
    // same name elsewhere is no good then: an album and a mixtape (or an
    // edition) share names but not covers, and the player's own cover stays.
    let album = album.map(str::trim).filter(|a| !a.is_empty());
    let found = match album {
        Some(album) => songs.iter().find(|s| {
            s.collection_name
                .as_deref()
                .is_some_and(|c| same_album(c, album))
        }),
        None => songs.iter().find(|s| {
            s.track_name
                .as_deref()
                .is_some_and(|t| same_title(t, title))
        }),
    };
    Ok(found
        .and_then(|s| s.artwork_url100.as_deref())
        .map(display_size))
}

fn parse<T: for<'de> Deserialize<'de>>(body: &str) -> Result<T, FetchError> {
    serde_json::from_str(body).map_err(|e| FetchError::Parse(e.to_string()))
}

/// Artwork URLs end in `100x100bb.jpg`; the CDN scales to any size asked for
/// (never up). The app shows covers at most 1600px, and the original can be a
/// 5 MB 3000px JPEG that is slow to download and decode.
fn display_size(url: &str) -> String {
    url.replace("/100x100bb.", "/1600x1600bb.")
}
