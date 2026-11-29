//! Fuzzy-but-safe matching of search results against what the player reports.
//! Search APIs happily return a different artist with a similar name, so every
//! result is checked before we use it.

const FEATURE_SEPARATORS: &[&str] = &[
    ", ",
    " & ",
    " feat. ",
    " Feat. ",
    " feat ",
    " Feat ",
    " ft. ",
    " Ft. ",
    " featuring ",
];

/// Lowercase, letters and digits only: "P T K" == "PTK", "AC/DC" == "acdc".
pub fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// "A, B feat. C" -> "A". Players list every featured artist; APIs index the main one.
pub fn primary_artist(artist: &str) -> &str {
    let end = FEATURE_SEPARATORS
        .iter()
        .filter_map(|sep| artist.find(sep))
        .min();
    artist[..end.unwrap_or(artist.len())].trim()
}

pub fn same_artist(found: &str, wanted: &str) -> bool {
    let wanted = norm(primary_artist(wanted));
    !wanted.is_empty() && norm(primary_artist(found)) == wanted
}

/// Ignores version suffixes: "Song (Remastered 2011)", "Song - Radio Edit", "Song [Live]".
pub fn same_title(found: &str, wanted: &str) -> bool {
    let found = norm(base_title(found));
    let wanted = norm(base_title(wanted));
    !wanted.is_empty() && found == wanted
}

/// The same release: "2.1.7" and "2.1.7 (Twins Edition)" are not, since
/// editions and mixtapes reuse a song's name under a cover of their own.
/// Only the store's " - Single" / " - EP" tags are ignored.
pub fn same_album(found: &str, wanted: &str) -> bool {
    let bare = |s: &str| {
        let s = s.trim();
        let lower = s.to_lowercase();
        [" - single", " - ep"]
            .iter()
            .find_map(|tag| lower.ends_with(tag).then(|| s[..s.len() - tag.len()].to_owned()))
            .unwrap_or_else(|| s.to_owned())
    };
    let wanted = norm(&bare(wanted));
    !wanted.is_empty() && norm(&bare(found)) == wanted
}

/// "Song (Remastered 2011)" -> "Song".
pub fn base_title(title: &str) -> &str {
    let end = [" (", " [", " - "]
        .iter()
        .filter_map(|sep| title.find(sep))
        .min();
    let base = title[..end.unwrap_or(title.len())].trim();
    if base.is_empty() { title } else { base }
}

/// Přísné porovnání názvů: malá písmena bez diakritiky a interpunkce, bez
/// „(feat. …)“ a přívěšků jako „- Remastered 2011“, „(Radio Edit)“. Jiné
/// verze (remix, live, mix) zůstávají jiným názvem.
pub fn strict_title(title: &str) -> String {
    let mut t = title.trim().to_owned();
    // Jen ASCII malá písmena, ať indexy sedí na původní text.
    loop {
        let lower = t.to_ascii_lowercase();
        // Poslední závorka nebo „ - …“ na konci, pokud je to jen přívěšek.
        let cut = [" (", " [", " - "]
            .iter()
            .filter_map(|sep| lower.rfind(sep).map(|i| (i, *sep)))
            .max_by_key(|(i, _)| *i);
        let Some((i, sep)) = cut else { break };
        let tail = &lower[i + sep.len()..];
        let closes = match sep {
            " (" => tail.ends_with(')'),
            " [" => tail.ends_with(']'),
            _ => true,
        };
        if i == 0 || !closes || !is_decoration(tail) {
            break;
        }
        t.truncate(i);
    }
    // „Song feat. X“ bez závorky.
    let lower = t.to_ascii_lowercase();
    if let Some(i) = [" feat. ", " feat ", " ft. ", " featuring "]
        .iter()
        .filter_map(|sep| lower.find(sep))
        .min()
        .filter(|i| *i > 0)
    {
        t.truncate(i);
    }
    t.chars()
        .map(fold_diacritic)
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Přívěšek, který nemění písničku: featuring, remaster, edit, verze.
fn is_decoration(tail: &str) -> bool {
    const WORDS: &[&str] = &[
        "feat", "ft.", "featuring", "remaster", "radio edit", "single edit",
        "single version", "album version", "original version", "mono", "stereo",
    ];
    let tail = tail.trim_end_matches([')', ']']);
    (WORDS.iter().any(|w| tail.starts_with(w)) || tail.contains("remaster"))
        && !tail.contains("remix")
        && !tail.contains("live")
}

/// „á“ -> „a“ apod. pro latinku (čeština, němčina, španělština, ...).
fn fold_diacritic(c: char) -> char {
    const FROM: &str = "áàâäãåāăąçćčďéèêëēėęěíìîïīįľĺłñńňóòôöõøōőŕřśšşťúùûüūůűųýÿžźżÁÀÂÄÃÅĀĂĄÇĆČĎÉÈÊËĒĖĘĚÍÌÎÏĪĮĽĹŁÑŃŇÓÒÔÖÕØŌŐŔŘŚŠŞŤÚÙÛÜŪŮŰŲÝŸŽŹŻ";
    const TO: &str = "aaaaaaaaacccdeeeeeeeeiiiiiilllnnnoooooooorrsssttuuuuuuuuyyzzzAAAAAAAAACCCDEEEEEEEEIIIIIILLLNNNOOOOOOOORRSSSTUUUUUUUUYYZZZ";
    FROM.chars()
        .position(|f| f == c)
        .and_then(|i| TO.chars().nth(i))
        .unwrap_or(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artists_match_across_spacing_and_features() {
        assert!(same_artist("PTK", "P T K"));
        assert!(same_artist("Calin", "Calin, Viktor Sheen"));
        assert!(same_artist(
            "Daft Punk",
            "Daft Punk feat. Pharrell Williams"
        ));
        assert!(!same_artist("PTK Germany", "P T K"));
        assert!(!same_artist("Anyone", ""));
    }

    #[test]
    fn albums_keep_their_edition() {
        assert!(same_album("2.1.7 (Twins Edition)", "2.1.7 (Twins Edition)"));
        assert!(same_album("Kruhy & Vlny - EP", "Kruhy & Vlny"));
        assert!(!same_album("2.1.7", "2.1.7 (Twins Edition)"));
        assert!(!same_album("Kruhy & Vlny", "2.1.7 (Twins Edition)"));
        assert!(!same_album("Anything", ""));
    }

    #[test]
    fn strict_titles() {
        assert_eq!(strict_title("California Soul"), "californiasoul");
        assert_eq!(strict_title("Califórnia Soul (feat. X)"), "californiasoul");
        assert_eq!(strict_title("Song - Remastered 2011"), "song");
        assert_eq!(strict_title("Song (Radio Edit) [feat. Y]"), "song");
        assert_eq!(strict_title("Song feat. Z"), "song");
        assert_ne!(strict_title("Song (Remix)"), "song");
        assert_ne!(strict_title("Song (Live 2024)"), "song");
        assert_ne!(strict_title("Song - GIGI DAG Mix"), "song");
        assert_ne!(strict_title("Far Away"), strict_title("Far"));
    }

    #[test]
    fn titles_ignore_version_suffixes() {
        assert!(same_title("NABIJ MI TEN SMOKE", "Nabij mi ten smoke"));
        assert!(same_title(
            "Get Lucky (Radio Edit)",
            "Get Lucky - Radio Edit"
        ));
        assert!(same_title("Song [Live]", "Song"));
        assert!(!same_title("Song Two", "Song"));
    }
}
