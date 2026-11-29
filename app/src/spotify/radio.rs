//! Mixes made here: after a song, or for an artist, songs like it, without
//! end. Spotify keeps its own radio (recommendations, related artists) from
//! new apps since 2024 and lists no genres, so what goes with what comes
//! from the user's own lists: songs liked or put in a playlist near the
//! artist's, the artists found beside them, the ones they sing with, and
//! the best songs of each.

use std::collections::{HashMap, HashSet, VecDeque};

use super::Row;

/// How many songs on either side of the artist's in a list count as near.
const NEAR: usize = 6;

/// The liked songs and the user's own playlists, each in its order.
#[derive(Default)]
pub struct Corpus {
    pub lists: Vec<Vec<Row>>,
    /// Pages still to fetch, for which list.
    pub pending: VecDeque<(usize, String)>,
    pub started: bool,
}

impl Corpus {
    /// Artists found near `seeds`' songs, most often first (not the seeds).
    pub fn neighbors(&self, seeds: &[String]) -> Vec<(String, f32)> {
        let mut score: HashMap<&str, f32> = HashMap::new();
        for (list, rows) in self.lists.iter().enumerate() {
            let weight = if list == 0 { 0.6 } else { 1.0 };
            for (i, row) in rows.iter().enumerate() {
                if !row.artist_ids.iter().any(|a| seeds.contains(a)) {
                    continue;
                }
                // Who sings with the artist counts the most.
                for a in &row.artist_ids {
                    *score.entry(a).or_default() += 2.0 * weight;
                }
                for j in i.saturating_sub(NEAR)..(i + NEAR + 1).min(rows.len()) {
                    let d = i.abs_diff(j);
                    if d == 0 {
                        continue;
                    }
                    for a in &rows[j].artist_ids {
                        *score.entry(a).or_default() += weight / (1.0 + d as f32);
                    }
                }
            }
        }
        let mut out: Vec<(String, f32)> = score
            .into_iter()
            .filter(|(a, _)| !seeds.iter().any(|s| s == a))
            .map(|(a, s)| (a.to_owned(), s))
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Songs near the seeds' in the lists, and the seeds' own, scored.
    fn candidates(&self, seeds: &[String], into: &mut HashMap<String, (Row, f32)>) {
        for (list, rows) in self.lists.iter().enumerate() {
            let weight = if list == 0 { 0.6 } else { 1.0 };
            for (i, row) in rows.iter().enumerate() {
                if !row.artist_ids.iter().any(|a| seeds.contains(a)) {
                    continue;
                }
                add(into, row, 0.8 * weight);
                for j in i.saturating_sub(NEAR)..(i + NEAR + 1).min(rows.len()) {
                    let d = i.abs_diff(j);
                    if d > 0 {
                        add(into, &rows[j], weight / (1.0 + d as f32));
                    }
                }
            }
        }
    }

    /// The artists on most songs across the lists, for mixes without a
    /// history to go by.
    pub fn favorite_artists(&self, n: usize) -> Vec<String> {
        let mut count: HashMap<&str, usize> = HashMap::new();
        for row in self.lists.iter().flatten() {
            if let Some(a) = row.artist_ids.first() {
                *count.entry(a).or_default() += 1;
            }
        }
        let mut out: Vec<(&str, usize)> = count.into_iter().collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        out.into_iter().take(n).map(|(a, _)| a.to_owned()).collect()
    }
}

fn add(into: &mut HashMap<String, (Row, f32)>, row: &Row, score: f32) {
    if row.uri.is_empty() || !row.uri.starts_with("spotify:track:") {
        return;
    }
    into.entry(row.uri.clone()).or_insert_with(|| (row.clone(), 0.0)).1 += score;
}

/// One song however often it's listed (single, album, remaster): the
/// title up to a bracket or a dash, with the first artist.
pub fn song_key(row: &Row) -> String {
    let title = row.title.to_lowercase();
    let title = title.split(" - ").next().unwrap_or("").split(['(', '[']).next().unwrap_or("").trim().to_owned();
    format!("{}|{title}", row.artist_ids.first().map_or("", String::as_str))
}

/// A mix playing: what was sent, so it goes on before it runs out.
pub struct Radio {
    /// Whose songs it's like, by id.
    pub seeds: Vec<String>,
    /// The songs in the order they were sent to Spotify.
    pub list: Vec<Row>,
    /// Everything played or sent, by uri and by [`song_key`].
    pub played: HashSet<String>,
    /// The song at which it last went on, not to go on twice.
    pub extended_at: String,
    /// Spotify takes a moment to start it: till then another song playing
    /// doesn't mean the user moved on.
    pub started: std::time::Instant,
}

impl Radio {
    pub fn new(seeds: Vec<String>) -> Self {
        Self { seeds, list: Vec::new(), played: HashSet::new(), extended_at: String::new(), started: std::time::Instant::now() }
    }

    pub fn note(&mut self, rows: &[Row]) {
        for r in rows {
            self.played.insert(r.uri.clone());
            self.played.insert(song_key(r));
            self.list.push(r.clone());
        }
    }

    /// Seeds to go on with: the first ones and whoever played lately, so
    /// it drifts the way Spotify's radio does without losing its way.
    pub fn next_seeds(&self, rng: &mut Rng) -> Vec<String> {
        let mut seeds = vec![self.seeds[rng.below(self.seeds.len())].clone()];
        for r in self.list.iter().rev().take(4) {
            if let Some(a) = r.artist_ids.first()
                && !seeds.contains(a)
                && seeds.len() < 3
                && rng.below(2) == 0
            {
                seeds.push(a.clone());
            }
        }
        seeds
    }
}

/// What goes into a mix like `seeds`: `n` songs from the lists near the
/// seeds' and from `tops` (artists' best songs, each with a weight),
/// none in `skip`, no artist twice in a row where it can be helped.
pub fn pick(seeds: &[String], corpus: &Corpus, tops: &[(Vec<Row>, f32)], skip: &HashSet<String>, n: usize, rng: &mut Rng) -> Vec<Row> {
    let mut found: HashMap<String, (Row, f32)> = HashMap::new();
    corpus.candidates(seeds, &mut found);
    for (rows, weight) in tops {
        for (i, row) in rows.iter().enumerate() {
            // The best known first.
            add(&mut found, row, weight * (1.0 - i as f32 * 0.06).max(0.3));
        }
    }
    let mut scored: Vec<(Row, f32)> = found
        .into_values()
        .filter(|(r, _)| !skip.contains(&r.uri) && !skip.contains(&song_key(r)))
        .map(|(r, s)| {
            let jitter = 0.55 + 0.9 * rng.unit();
            (r, s * jitter)
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.uri.cmp(&b.0.uri)));
    let mut keys = HashSet::new();
    let mut chosen: Vec<Row> = Vec::new();
    // No artist more than a third of the mix.
    let mut per_artist: HashMap<String, usize> = HashMap::new();
    let cap = (n / 3).max(2);
    for (row, _) in scored {
        if chosen.len() >= n {
            break;
        }
        let artist = row.artist_ids.first().cloned().unwrap_or_default();
        if !keys.insert(song_key(&row)) || per_artist.get(&artist).copied().unwrap_or(0) >= cap {
            continue;
        }
        *per_artist.entry(artist).or_default() += 1;
        chosen.push(row);
    }
    spread(chosen)
}

/// The same songs, an artist not twice in a row where another can go between.
fn spread(mut rows: Vec<Row>) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::with_capacity(rows.len());
    while !rows.is_empty() {
        let last = out.last().and_then(|r| r.artist_ids.first()).cloned();
        let i = rows.iter().position(|r| r.artist_ids.first() != last.as_ref()).unwrap_or(0);
        out.push(rows.remove(i));
    }
    out
}

/// A small random source, enough to vary a mix.
pub struct Rng(u64);

impl Rng {
    pub fn new() -> Self {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64);
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(uri: &str, title: &str, artist: &str) -> Row {
        Row { uri: format!("spotify:track:{uri}"), title: title.to_owned(), artist_ids: vec![artist.to_owned()], ..Row::default() }
    }

    fn corpus() -> Corpus {
        Corpus {
            lists: vec![
                vec![song("1", "A1", "a"), song("2", "B1", "b"), song("3", "C1", "c"), song("4", "Z1", "z")],
                vec![song("5", "B2", "b"), song("6", "A2", "a"), song("7", "D1", "d")],
            ],
            ..Corpus::default()
        }
    }

    #[test]
    fn neighbors_come_from_near_songs() {
        let n = corpus().neighbors(&["a".to_owned()]);
        assert_eq!(n[0].0, "b");
        assert!(n.iter().all(|(a, _)| a != "a"));
    }

    #[test]
    fn pick_skips_played_and_spreads_artists() {
        let mut rng = Rng(7);
        let skip: HashSet<String> = ["spotify:track:1".to_owned()].into();
        let tops = vec![(vec![song("8", "A3", "a"), song("9", "A4", "a")], 1.2)];
        let picked = pick(&["a".to_owned()], &corpus(), &tops, &skip, 6, &mut rng);
        assert!(!picked.iter().any(|r| r.uri == "spotify:track:1"));
        assert!(picked.windows(2).filter(|w| w[0].artist_ids == w[1].artist_ids).count() <= 1);
        assert!(picked.len() >= 4);
    }

    #[test]
    fn the_same_song_twice_is_one() {
        let a = song("1", "Thriller - 2008 Remaster", "mj");
        let b = song("2", "Thriller", "mj");
        assert_eq!(song_key(&a), song_key(&b));
    }
}
