//! What to search for, and searching a category's sites for it in parallel.

use std::{collections::HashSet, time::Duration};

use futures_util::{StreamExt, stream::FuturesUnordered};
pub use reqwest::Client;
use serde::{Serialize, Serializer};

use crate::{
    sites::{Nyaa, Site},
    util::{human_bytes, parse_digits},
};

/// What to search for, in Tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Category {
    Anime,
    Movies,
    Series,
}

impl Category {
    pub const ALL: [Self; 3] = [Self::Anime, Self::Movies, Self::Series];

    pub fn name(self) -> &'static str {
        match self {
            Self::Anime => "anime",
            Self::Movies => "movies",
            Self::Series => "series",
        }
    }

    /// The category k tabs after this one, or before when negative.
    pub fn shifted(self, k: isize) -> Self {
        Self::ALL[(self as isize + k).rem_euclid(3).unsigned_abs()]
    }

    /// The sites that have the category, nyaa searched with nyaa's filter.
    pub fn sites(self, nyaa: Nyaa) -> Vec<Site> {
        match self {
            Self::Anime => vec![Site::Nyaa(nyaa)],
            Self::Movies => vec![Site::Yts, Site::TpbMovies],
            Self::Series => vec![Site::Eztv, Site::TpbTv],
        }
    }
}

/// What to search for, parsed from the terms typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    /// The terms as typed, trimmed.
    pub text: String,
    pub show: Show,
    /// The season or episode that ended the terms, as in S01E03, S01 or 1x03.
    pub episode: Option<Episode>,
}

/// The title searched for, without the episode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Show {
    /// An IMDb ID, such as tt1748166, lowercase.
    Imdb(String),
    Title(String),
}

impl Query {
    pub fn new(text: &str) -> Self {
        let text = text.trim();
        let (title, last) = text.rsplit_once(' ').unwrap_or(("", text));
        let (title, episode) = match parse_episode(last) {
            Some(e) => (title.trim_end(), Some(e)),
            None => (text, None),
        };
        let imdb = title.len() >= 9
            && title
                .get(..2)
                .is_some_and(|tt| tt.eq_ignore_ascii_case("tt"))
            && title.bytes().skip(2).all(|b| b.is_ascii_digit());
        let show = if imdb {
            Show::Imdb(title.to_ascii_lowercase())
        } else {
            Show::Title(title.to_owned())
        };
        Query {
            text: text.to_owned(),
            show,
            episode,
        }
    }
}

/// A whole season, or one episode of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Episode {
    Season(u32),
    Episode(u32, u32),
}

impl Episode {
    /// The first tag in a release or file name, such as the S01E02 in
    /// Show.S01E02.720p, or the Season 2 in Show Season 2 Complete.
    pub fn in_name(name: &str) -> Option<Self> {
        let words: Vec<_> = name.split(|c: char| !c.is_alphanumeric()).collect();
        words.iter().enumerate().find_map(|(i, w)| {
            if w.eq_ignore_ascii_case("season") {
                Some(Self::Season(parse_digits(words.get(i + 1)?)?))
            } else {
                parse_episode(w)
            }
        })
    }

    /// Whether found is this episode, or in this season.
    pub fn includes(self, found: Self) -> bool {
        match (self, found) {
            (Self::Season(s), Self::Season(f) | Self::Episode(f, _)) => s == f,
            (Self::Episode(..), _) => self == found,
        }
    }
}

/// Parses S01E02, S01 or 1x02, in any case.
fn parse_episode(s: &str) -> Option<Episode> {
    let s = s.to_ascii_lowercase();
    match s.strip_prefix('s') {
        Some(rest) => match rest.split_once('e') {
            Some((s, e)) => Some(Episode::Episode(parse_digits(s)?, parse_digits(e)?)),
            None => Some(Episode::Season(parse_digits(rest)?)),
        },
        None => {
            let (s, e) = s.split_once('x')?;
            Some(Episode::Episode(parse_digits(s)?, parse_digits(e)?))
        }
    }
}

/// A search result from any site.
#[derive(Debug, Default, Serialize)]
pub struct Torrent {
    /// A .torrent URL or magnet link.
    pub url: String,
    pub title: String,
    /// YYYY-MM-DD, or empty if the site doesn't say.
    pub date: String,
    /// In bytes, 0 if the site doesn't say, and as 1.2 GiB in JSON.
    #[serde(serialize_with = "human")]
    pub size: u64,
    pub seeders: u32,
    pub leechers: u32,
    /// Lowercase hex, or empty if the site doesn't give it.
    pub info_hash: String,
}

fn human<S: Serializer>(bytes: &u64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&human_bytes(*bytes))
}

/// A site whose search failed.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// It couldn't be reached, or took too long.
    Unreachable(&'static str),
    /// It answered with an error, such as a rate limit.
    Error(String),
}

/// How long one site gets to answer, all its requests included.
const TIMEOUT: Duration = Duration::from_secs(8);

pub fn client() -> reqwest::Result<Client> {
    Client::builder().timeout(TIMEOUT).build()
}

/// Searches sites in parallel, passing each site's live results to found as
/// it answers, without a torrent another site already listed. Returns the
/// sites that failed.
pub async fn search(
    client: &Client,
    sites: &[Site],
    query: &Query,
    mut found: impl FnMut(&'static str, Vec<Torrent>),
) -> Vec<Failure> {
    let mut searches: FuturesUnordered<_> = sites
        .iter()
        .map(async |site| {
            (
                site.name(),
                tokio::time::timeout(TIMEOUT, site.search(client, query)).await,
            )
        })
        .collect();
    let (mut seen, mut failures) = (HashSet::new(), Vec::new());
    while let Some((name, answer)) = searches.next().await {
        match answer {
            Ok(Ok(items)) => found(name, live(items, &mut seen)),
            Ok(Err(e)) if !unreachable(&e) => failures.push(Failure::Error(e.to_string())),
            Ok(Err(_)) | Err(_) => failures.push(Failure::Unreachable(name)),
        }
    }
    failures
}

/// The torrents with seeders whose info hash isn't in seen, adding theirs.
fn live(items: Vec<Torrent>, seen: &mut HashSet<String>) -> Vec<Torrent> {
    let mut new = |t: &Torrent| t.info_hash.is_empty() || seen.insert(t.info_hash.clone());
    items
        .into_iter()
        .filter(|t| t.seeders > 0 && new(t))
        .collect()
}

fn unreachable(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<reqwest::Error>())
        .any(|e| e.is_connect() || e.is_timeout())
}

/// What to say about a search of category's sites that found found results:
/// the sites that failed, and where else to look when nothing was found.
pub fn summary(
    category: Category,
    query: &str,
    found: usize,
    failures: &[Failure],
    sites: usize,
) -> String {
    let mut notes: Vec<_> = failures
        .iter()
        .map(|f| match f {
            Failure::Unreachable(site) => format!("{site} didn't answer."),
            Failure::Error(e) => format!("{e}."),
        })
        .collect();
    if found == 0 && failures.len() < sites {
        let name = category.name();
        let none = match query.trim() {
            "" => format!("No {name} to show."),
            query => format!("No {name} results for \"{query}\"."),
        };
        let [a, b] = [1, 2].map(|k| category.shifted(k).name());
        notes.push(format!("{none} Tab searches {a} and {b}."));
    }
    notes.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use Episode::{Episode as Ep, Season};

    #[test]
    fn tab_order() {
        assert_eq!(Category::Anime.shifted(-1), Category::Series);
        assert_eq!(Category::Series.shifted(1), Category::Anime);
    }

    #[test]
    fn queries() {
        let title = |t: &str| Show::Title(t.into());
        for (q, show, episode) in [
            ("big buck bunny", title("big buck bunny"), None),
            ("pioneer one S01E02", title("pioneer one"), Some(Ep(1, 2))),
            ("pioneer one s3 ", title("pioneer one"), Some(Season(3))),
            ("pioneer one 2x10", title("pioneer one"), Some(Ep(2, 10))),
            ("se10", title("se10"), None),
            ("the show s01e", title("the show s01e"), None),
            (
                "TT1748166 s01",
                Show::Imdb("tt1748166".into()),
                Some(Season(1)),
            ),
            ("tt174816", title("tt174816"), None),
        ] {
            let query = Query::new(q);
            assert_eq!((query.show, query.episode), (show, episode), "{q:?}");
        }
    }

    #[test]
    fn episodes_in_names() {
        for (name, want) in [
            ("Pioneer.One.S01E02.720p", Some(Ep(1, 2))),
            ("Pioneer One Season 1 Complete", Some(Season(1))),
            ("Show 3x04 HDTV", Some(Ep(3, 4))),
            ("The Season Finale", None),
            ("Sintel.2010.1080p", None),
        ] {
            assert_eq!(Episode::in_name(name), want, "{name:?}");
        }
        assert!(Season(1).includes(Ep(1, 3)));
        assert!(!Ep(1, 3).includes(Season(1)));
        assert!(!Ep(1, 3).includes(Ep(1, 4)));
    }

    #[test]
    fn skips_dead_and_repeated() {
        let t = |hash: &str, seeders| Torrent {
            info_hash: hash.into(),
            seeders,
            ..Torrent::default()
        };
        let mut seen = HashSet::new();
        let kept = live(
            vec![t("a", 5), t("b", 0), t("", 3), t("", 2), t("a", 9)],
            &mut seen,
        );
        assert_eq!(kept.len(), 3);
        assert!(live(vec![t("a", 1)], &mut seen).is_empty());
    }

    #[test]
    fn summaries() {
        use Category::*;
        let down = [Failure::Unreachable("tpb")];
        assert_eq!(summary(Movies, "x", 5, &[], 2), "");
        assert_eq!(summary(Movies, "x", 5, &down, 2), "tpb didn't answer.");
        assert_eq!(
            summary(Anime, "sintel ", 0, &[], 1),
            "No anime results for \"sintel\". Tab searches movies and series."
        );
        assert_eq!(
            summary(Series, "", 0, &down, 2),
            "tpb didn't answer. No series to show. Tab searches anime and movies."
        );
        let error = [Failure::Error("nyaa user \"typo\" not found".into())];
        assert_eq!(
            summary(Anime, "x", 0, &error, 1),
            "nyaa user \"typo\" not found."
        );
    }
}
