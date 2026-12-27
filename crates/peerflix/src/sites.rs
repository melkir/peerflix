//! The torrent sites. Each site's base URL can be pointed elsewhere, such as
//! at a mirror or a mock, with its PEERFLIX_<SITE>_URL variable.

use anyhow::{Context, anyhow, bail};
use futures_util::future::join_all;
use serde::{Deserialize, Deserializer, de::DeserializeOwned};

use crate::{
    search::{Episode, Query, Show, Torrent},
    util::{magnet, unix_date},
};

#[derive(Clone, Debug)]
pub enum Site {
    Nyaa(Nyaa),
    Yts,
    Eztv,
    TpbMovies,
    TpbTv,
}

/// What of nyaa's anime to search.
#[derive(Clone, Debug, Default)]
pub struct Nyaa {
    /// Only this uploader's.
    pub user: Option<String>,
    /// Only trusted uploads.
    pub trusted: bool,
}

impl Site {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Nyaa(_) => "nyaa",
            Self::Yts => "yts",
            Self::Eztv => "eztv",
            Self::TpbMovies | Self::TpbTv => "tpb",
        }
    }

    /// Searches the site, returning its results in its own order, dead
    /// torrents and all.
    pub async fn search(
        &self,
        client: &reqwest::Client,
        query: &Query,
    ) -> anyhow::Result<Vec<Torrent>> {
        match self {
            Self::Nyaa(nyaa) => nyaa.search(client, query).await,
            Self::Yts => yts(client, query).await,
            Self::Eztv => eztv(client, query).await,
            Self::TpbMovies => tpb(client, query, true).await,
            Self::TpbTv => tpb(client, query, false).await,
        }
    }
}

fn base(site: &str, default: &str) -> String {
    std::env::var(format!("PEERFLIX_{site}_URL")).unwrap_or_else(|_| default.to_owned())
}

/// Sends req to site and returns its answer, failing unless it's 200 OK.
async fn get(req: reqwest::RequestBuilder, site: &str) -> anyhow::Result<reqwest::Response> {
    ok(
        req.send()
            .await
            .with_context(|| format!("searching {site}"))?,
        site,
    )
}

fn ok(resp: reqwest::Response, site: &str) -> anyhow::Result<reqwest::Response> {
    match resp.status() {
        reqwest::StatusCode::OK => Ok(resp),
        status => Err(anyhow!("searching {site}: {status}")),
    }
}

async fn get_json<T: DeserializeOwned>(
    req: reqwest::RequestBuilder,
    site: &str,
) -> anyhow::Result<T> {
    let body = get(req, site)
        .await?
        .bytes()
        .await
        .with_context(|| format!("searching {site}"))?;
    serde_json::from_slice(&body).with_context(|| format!("parsing {site} results"))
}

impl Nyaa {
    /// Searches nyaa's anime, newest first, up to 75 of them.
    async fn search(
        &self,
        client: &reqwest::Client,
        query: &Query,
    ) -> anyhow::Result<Vec<Torrent>> {
        if let Show::Imdb(_) = query.show {
            return Ok(Vec::new());
        }
        let filter = if self.trusted { "2" } else { "0" };
        // 1_0 is anime, leaving out nyaa's music, books and live action.
        let mut params = vec![
            ("page", "rss"),
            ("q", &query.text),
            ("c", "1_0"),
            ("f", filter),
        ];
        params.extend(self.user.as_deref().map(|u| ("u", u)));
        let req = client.get(base("NYAA", "https://nyaa.si")).query(&params);
        let resp = req.send().await.context("searching nyaa")?;
        if let (reqwest::StatusCode::NOT_FOUND, Some(user)) = (resp.status(), &self.user) {
            bail!("nyaa user {user:?} not found");
        }
        parse_nyaa(&ok(resp, "nyaa")?.text().await.context("searching nyaa")?)
    }
}

fn parse_nyaa(xml: &str) -> anyhow::Result<Vec<Torrent>> {
    #[derive(Deserialize)]
    struct Rss {
        channel: Channel,
    }
    #[derive(Deserialize)]
    struct Channel {
        #[serde(default)]
        item: Vec<Item>,
    }
    // The nyaa: elements match by their local names.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item {
        title: String,
        link: String,
        pub_date: String,
        seeders: u32,
        leechers: u32,
        #[serde(default)]
        info_hash: String,
        size: String,
    }
    let rss: Rss = quick_xml::de::from_str(xml).context("parsing nyaa results")?;
    let torrents = rss.channel.item.into_iter().map(|it| Torrent {
        date: rfc1123_date(&it.pub_date).unwrap_or_default(),
        size: nyaa_size(&it.size).unwrap_or(0),
        url: it.link,
        title: it.title,
        seeders: it.seeders,
        leechers: it.leechers,
        info_hash: it.info_hash.to_ascii_lowercase(),
    });
    Ok(torrents.collect())
}

/// The YYYY-MM-DD of an RFC 1123 date, such as Sat, 26 Sep 2026 12:00:00 -0000.
fn rfc1123_date(s: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let [_, day, month, year, ..] = s.split(' ').collect::<Vec<_>>()[..] else {
        return None;
    };
    let month = MONTHS.iter().position(|&m| m == month)? + 1;
    Some(format!("{year}-{month:02}-{day}"))
}

/// A size as nyaa writes it, such as 1.2 GiB or 940 Bytes, in bytes.
fn nyaa_size(s: &str) -> Option<u64> {
    const UNITS: [&str; 6] = ["Bytes", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let (n, unit) = s.split_once(' ')?;
    let exp = UNITS.iter().position(|&u| u == unit)?;
    let n: f64 = n.parse().ok().filter(|n| *n >= 0.)?;
    Some((n * 1024f64.powi(i32::try_from(exp).ok()?)) as u64)
}

/// Searches YTS's movies by title or IMDb ID, most seeded first, one result
/// per movie and quality. Without terms, it finds nothing rather than all.
async fn yts(client: &reqwest::Client, query: &Query) -> anyhow::Result<Vec<Torrent>> {
    #[derive(Deserialize)]
    struct Response {
        status_message: String,
        data: Option<Data>,
    }
    #[derive(Deserialize)]
    struct Data {
        #[serde(default)]
        movies: Vec<Movie>,
    }
    #[derive(Deserialize)]
    struct Movie {
        title_long: String,
        torrents: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        hash: String,
        quality: String,
        #[serde(rename = "type")]
        kind: String,
        seeds: u32,
        peers: u32,
        size_bytes: u64,
        date_uploaded: String,
    }
    if query.text.is_empty() {
        return Ok(Vec::new());
    }
    let terms = match &query.show {
        Show::Imdb(id) => id,
        Show::Title(_) => &query.text,
    };
    let url = base("YTS", "https://movies-api.accel.li") + "/api/v2/list_movies.json";
    let req = client.get(url).query(&[
        ("query_term", terms.as_str()),
        ("limit", "50"),
        ("sort_by", "seeds"),
    ]);
    let resp: Response = get_json(req, "yts").await?;
    let Some(data) = resp.data else {
        bail!("searching yts: {}", resp.status_message);
    };
    let torrents = data.movies.into_iter().flat_map(|movie| {
        movie.torrents.into_iter().map(move |it| {
            let title = format!("{} [{} {}]", movie.title_long, it.quality, it.kind);
            Torrent {
                url: magnet(&it.hash, &title),
                title,
                date: it.date_uploaded.get(..10).unwrap_or_default().to_owned(),
                size: it.size_bytes,
                seeders: it.seeds,
                leechers: it.peers,
                info_hash: it.hash.to_ascii_lowercase(),
            }
        })
    });
    Ok(torrents.collect())
}

/// Searches EZTV for the show IMDb suggests for the title, newest first,
/// narrowed to the query's season or episode. EZTV only knows IMDb IDs.
async fn eztv(client: &reqwest::Client, query: &Query) -> anyhow::Result<Vec<Torrent>> {
    let id = match &query.show {
        Show::Title(t) if t.is_empty() => return Ok(Vec::new()),
        Show::Title(t) => match show_id(client, t).await? {
            Some(id) => id,
            None => return Ok(Vec::new()),
        },
        Show::Imdb(id) => id.clone(),
    };
    let first = eztv_page(client, &id, 1).await?;
    // Up to 5 pages of 100 for an episode, which can be old.
    let pages = if query.episode.is_some() {
        first.torrents_count.div_ceil(100).min(5)
    } else {
        1
    };
    let later = join_all((2..=pages).map(|n| eztv_page(client, &id, n))).await;
    let items = std::iter::once(first)
        .chain(later.into_iter().flatten())
        .filter_map(|p| p.torrents)
        .flatten();
    let wanted = |it: &EztvItem| {
        let found = match (it.season.parse(), it.episode.parse()) {
            (Ok(s), Ok(e)) => Some(Episode::Episode(s, e)),
            (Ok(s), Err(_)) => Some(Episode::Season(s)),
            (Err(_), _) => None,
        };
        query
            .episode
            .is_none_or(|w| found.is_some_and(|f| w.includes(f)))
    };
    let torrents = items.filter(wanted).map(|it| Torrent {
        title: it
            .title
            .strip_suffix(" EZTV")
            .unwrap_or(&it.title)
            .to_owned(),
        url: it.magnet_url,
        date: unix_date(it.date_released_unix),
        size: it.size_bytes.parse().unwrap_or(0),
        seeders: it.seeds,
        leechers: it.peers,
        info_hash: it.hash.to_ascii_lowercase(),
    });
    Ok(torrents.collect())
}

#[derive(Deserialize)]
struct EztvPage {
    torrents_count: usize,
    /// Null when there are none.
    torrents: Option<Vec<EztvItem>>,
}

#[derive(Deserialize)]
struct EztvItem {
    #[serde(default)]
    hash: String,
    magnet_url: String,
    title: String,
    season: String,
    episode: String,
    seeds: u32,
    peers: u32,
    size_bytes: String,
    date_released_unix: u64,
}

async fn eztv_page(client: &reqwest::Client, id: &str, page: usize) -> anyhow::Result<EztvPage> {
    let url = base("EZTV", "https://eztvx.to") + "/api/get-torrents";
    let id = id.trim_start_matches("tt");
    let req = client.get(url).query(&[
        ("imdb_id", id),
        ("limit", "100"),
        ("page", &page.to_string()),
    ]);
    get_json(req, "eztv").await
}

/// The IMDb ID of the first TV show IMDb suggests for title.
async fn show_id(client: &reqwest::Client, title: &str) -> anyhow::Result<Option<String>> {
    #[derive(Deserialize)]
    struct Suggestions {
        #[serde(default)]
        d: Vec<Suggestion>,
    }
    #[derive(Deserialize)]
    struct Suggestion {
        id: String,
        #[serde(default)]
        qid: String,
    }
    let mut url = reqwest::Url::parse(&base("IMDB", "https://v3.sg.media-imdb.com"))?;
    url.path_segments_mut()
        .map_err(|()| anyhow!("invalid IMDb URL"))?
        .pop_if_empty()
        .extend(["suggestion", "x", &format!("{}.json", title.to_lowercase())]);
    let s: Suggestions = get_json(client.get(url), "imdb").await?;
    let show =
        s.d.into_iter()
            .find(|s| matches!(s.qid.as_str(), "tvSeries" | "tvMiniSeries"));
    Ok(show.map(|s| s.id))
}

/// Searches The Pirate Bay's categories, most seeded first, or without terms
/// lists the top 100 of the HD one. An IMDb ID is searched alone, as apibay
/// finds nothing for it with other terms, and the results narrowed to the
/// query's episode by name.
async fn tpb(
    client: &reqwest::Client,
    query: &Query,
    movies: bool,
) -> anyhow::Result<Vec<Torrent>> {
    // SD, HD and 4K, leaving out DVD images and 3D.
    let (hd, categories) = if movies {
        ("207", "201,207,211")
    } else {
        ("208", "205,208,212")
    };
    let (terms, wanted) = match &query.show {
        Show::Imdb(id) => (id.as_str(), query.episode),
        Show::Title(_) => (query.text.as_str(), None),
    };
    let base = base("TPB", "https://apibay.org");
    let req = match terms {
        "" => client.get(format!("{base}/precompiled/data_top100_{hd}.json")),
        terms => client
            .get(format!("{base}/q.php"))
            .query(&[("q", terms), ("cat", categories)]),
    };
    let body = get(req, "tpb")
        .await?
        .bytes()
        .await
        .context("searching tpb")?;
    parse_tpb(&body, movies, wanted)
}

fn parse_tpb(json: &[u8], movies: bool, wanted: Option<Episode>) -> anyhow::Result<Vec<Torrent>> {
    #[derive(Deserialize)]
    struct Item {
        name: String,
        info_hash: String,
        #[serde(deserialize_with = "number")]
        seeders: u32,
        #[serde(deserialize_with = "number")]
        leechers: u32,
        #[serde(deserialize_with = "number")]
        size: u64,
        #[serde(deserialize_with = "number")]
        added: u64,
    }
    let items: Vec<Item> = serde_json::from_slice(json).context("parsing tpb results")?;
    let keep = |it: &Item| {
        // No results come back as one placeholder with an all-zero hash.
        it.info_hash.bytes().any(|b| b != b'0')
            && !(movies && is_cam(&it.name))
            && wanted.is_none_or(|w| Episode::in_name(&it.name).is_some_and(|f| w.includes(f)))
    };
    let torrents = items.into_iter().filter(keep).map(|it| Torrent {
        url: magnet(&it.info_hash, &it.name),
        date: unix_date(it.added),
        size: it.size,
        seeders: it.seeders,
        leechers: it.leechers,
        info_hash: it.info_hash.to_ascii_lowercase(),
        title: it.name,
    });
    Ok(torrents.collect())
}

/// Whether a movie's name tags it a cam, telesync or screener copy.
fn is_cam(name: &str) -> bool {
    const TAGS: [&str; 14] = [
        "cam", "camrip", "hdcam", "ts", "hdts", "telesync", "tc", "hdtc", "telecine", "scr",
        "hdscr", "screener", "dvdscr", "bdscr",
    ];
    name.split(|c: char| !c.is_alphanumeric())
        .any(|w| TAGS.contains(&w.to_ascii_lowercase().as_str()))
}

/// Reads a number apibay sends as a string in search results and as a
/// number in its top 100. Anything else is 0.
fn number<'de, D: Deserializer<'de>, N: Deserialize<'de> + std::str::FromStr + Default>(
    d: D,
) -> Result<N, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value<N> {
        Number(N),
        Text(String),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Value::deserialize(d)? {
        Value::Number(n) => n,
        Value::Text(s) => s.parse().unwrap_or_default(),
        Value::Other(_) => N::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nyaa() {
        let feed = r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel>
            <item><title>[Group] Big Buck Bunny - 01 [1080p].mkv</title>
              <link>https://nyaa.si/download/1.torrent</link>
              <pubDate>Sat, 26 Sep 2026 12:00:00 -0000</pubDate>
              <nyaa:seeders>42</nyaa:seeders><nyaa:leechers>3</nyaa:leechers>
              <nyaa:infoHash>0123456789ABCDEF0123456789abcdef01234567</nyaa:infoHash>
              <nyaa:size>1.2 GiB</nyaa:size></item>
            <item><title>Dead</title><link>x</link><pubDate>yesterday</pubDate>
              <nyaa:seeders>0</nyaa:seeders><nyaa:leechers>0</nyaa:leechers>
              <nyaa:size>940 Bytes</nyaa:size></item>
        </channel></rss>"#;
        let items = parse_nyaa(feed).unwrap();
        let it = &items[0];
        assert_eq!((it.seeders, it.leechers, it.size), (42, 3, 1_288_490_188));
        assert_eq!(
            (it.date.as_str(), it.info_hash.as_str()),
            ("2026-09-26", "0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!((items[1].date.as_str(), items[1].size), ("", 940));
    }

    #[test]
    fn parses_tpb() {
        let json = br#"[
            {"name":"Pioneer One S01E01 720p","info_hash":"AB","seeders":"892","leechers":"94","size":"1991613584","added":"1339547627"},
            {"name":"Pioneer One S01 Complete","info_hash":"CD","seeders":6824,"leechers":null,"size":"x","added":0},
            {"name":"Pioneer One S02E01 HDCAM","info_hash":"EF","seeders":"1","leechers":"0","size":"0","added":"0"},
            {"name":"No results returned","info_hash":"0000","seeders":"0","leechers":"0","size":"0","added":"0"}
        ]"#;
        let all = parse_tpb(json, false, None).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(
            (
                all[0].seeders,
                all[0].date.as_str(),
                all[0].info_hash.as_str()
            ),
            (892, "2012-06-13", "ab")
        );
        assert_eq!((all[1].seeders, all[1].leechers, all[1].size), (6824, 0, 0));
        assert_eq!(
            parse_tpb(json, true, None).unwrap().len(),
            2,
            "cams are left out of movies"
        );
        let season = parse_tpb(json, false, Some(Episode::Season(1))).unwrap();
        assert_eq!(season.len(), 2);
    }

    #[test]
    fn parses_empty_eztv() {
        let json =
            r#"{"imdb_id":"1748166","torrents_count":0,"limit":100,"page":1,"torrents":null}"#;
        let page: EztvPage = serde_json::from_str(json).unwrap();
        assert!(page.torrents.is_none());
    }

    #[test]
    fn spots_cams() {
        assert!(is_cam("New.Movie.2026.HDCAM.x264") && is_cam("Movie 2026 1080p TS"));
        assert!(!is_cam("Tsubasa Webster Cameron"));
    }

    #[test]
    fn nyaa_sizes() {
        for (s, want) in [
            ("1.5 KiB", Some(1536)),
            ("2.0 GiB", Some(2 << 30)),
            ("big", None),
            ("-1 KiB", None),
        ] {
            assert_eq!(nyaa_size(s), want, "{s:?}");
        }
    }
}
