//! Listing a torrent's files, and playing one: downloading it with its
//! subtitles while serving them, and following and pausing the download.

use std::{
    cmp::Ordering,
    fs::{File, TryLockError},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow, bail};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListOnlyResponse,
    ListenerOptions, Magnet, ManagedTorrent, PeerConnectionOptions, Session, SessionOptions,
    TorrentStats, TorrentStatsState, api::TorrentIdOrHash,
};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::{http::Server, search::Episode, util::human_bytes};

/// Where downloads are kept unless told otherwise, reused across runs.
pub fn default_dir() -> PathBuf {
    std::env::temp_dir().join("peerflix")
}

/// Starts a session that keeps its downloads in dir until cancel.
pub async fn session(dir: PathBuf, cancel: CancellationToken) -> anyhow::Result<Arc<Session>> {
    let opts = SessionOptions {
        cancellation_token: Some(cancel),
        // Leaves no DHT state in the user's cache dir.
        dht: Some(DhtSessionConfig {
            persistence: None,
            ..Default::default()
        }),
        listen: Some(ListenerOptions {
            enable_upnp_port_forwarding: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    Session::new_with_opts(dir, opts)
        .await
        .context("creating torrent session")
}

/// Whether s is a torrent to stream rather than search terms: a magnet link,
/// an http(s) URL or a .torrent file.
pub fn is_source(s: &str) -> bool {
    ["magnet:", "http://", "https://"]
        .iter()
        .any(|p| s.starts_with(p))
        || (s.ends_with(".torrent") && Path::new(s).is_file())
}

#[derive(Clone, Debug)]
pub struct TorrentFile {
    pub path: String,
    pub len: u64,
}

/// A torrent's files, listed without downloading any.
pub struct Listing {
    meta: ListOnlyResponse,
    /// By id, None for BEP 47 padding.
    pub files: Vec<Option<TorrentFile>>,
    /// The videos worth choosing between, in order, episodes first. Never
    /// empty.
    pub episodes: Vec<usize>,
}

/// Where the metadata of the torrent with hash is kept, so a magnet played
/// again needn't wait for peers to send it.
fn cached(hash: &str) -> PathBuf {
    std::env::temp_dir().join(format!("peerflix-{hash}.torrent"))
}

/// Lists the files of the torrent at source, a magnet link, URL or .torrent
/// file. Fails when none is a video, as in fakes that hold an archive or a
/// program.
pub async fn list(session: &Arc<Session>, source: &str) -> anyhow::Result<Listing> {
    let hash = Magnet::parse(source).ok().and_then(|m| m.as_id20());
    let add = match hash.and_then(|h| std::fs::read(cached(&h.as_string())).ok()) {
        Some(bytes) => AddTorrent::from_bytes(bytes),
        None => AddTorrent::from_cli_argument(source)?,
    };
    let opts = AddTorrentOptions {
        list_only: true,
        ..Default::default()
    };
    let AddTorrentResponse::ListOnly(meta) = session.add_torrent(add, Some(opts)).await? else {
        bail!("the torrent was added instead of listed");
    };
    let _ = std::fs::write(cached(&meta.info_hash.as_string()), &meta.torrent_bytes);
    let files: Vec<_> = meta
        .info
        .iter_file_details()
        .map(|d| {
            let path = d.filename.to_pathbuf().to_string_lossy().into_owned();
            (!d.attrs().padding).then_some(TorrentFile { path, len: d.len })
        })
        .collect();
    let episodes = episodes(&files);
    if episodes.is_empty() {
        let largest = files.iter().flatten().max_by_key(|f| f.len);
        let name = largest.map_or_else(|| "nothing".into(), |f| file_name(&f.path));
        bail!("no video in the torrent, which may be a fake: it holds {name}");
    }
    Ok(Listing {
        meta,
        files,
        episodes,
    })
}

/// The ids of the videos worth choosing between, those at least a tenth the
/// size of the largest, which leaves out samples: tagged episodes first,
/// each group in natural order.
fn episodes(files: &[Option<TorrentFile>]) -> Vec<usize> {
    let all = || {
        files
            .iter()
            .enumerate()
            .filter_map(|(i, f)| Some((i, f.as_ref()?)))
    };
    let largest = all()
        .filter(|(_, f)| is_video(&f.path))
        .map(|(_, f)| f.len)
        .max()
        .unwrap_or(0);
    let mut eps: Vec<_> = all()
        .filter(|(_, f)| is_video(&f.path) && f.len.saturating_mul(10) >= largest)
        .collect();
    let untagged = |f: &TorrentFile| !matches!(tag(&f.path), Some(Episode::Episode(..)));
    eps.sort_by(|(_, a), (_, b)| {
        untagged(a)
            .cmp(&untagged(b))
            .then_with(|| natural_cmp(&a.path, &b.path))
    });
    eps.into_iter().map(|(i, _)| i).collect()
}

/// The episode tag in a path's file name.
fn tag(path: &str) -> Option<Episode> {
    Episode::in_name(&file_name(path))
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map_or_else(|| path.into(), |n| n.to_string_lossy().into_owned())
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

fn is_video(path: &str) -> bool {
    [
        "mkv", "mp4", "m4v", "avi", "mov", "webm", "wmv", "flv", "ts", "m2ts", "mpg", "mpeg",
    ]
    .contains(&extension(path).as_str())
}

/// Compares strings with runs of digits compared as numbers, so Episode 2
/// comes before Episode 10.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let runs = |s: &str| {
        let mut runs: Vec<(bool, String)> = Vec::new();
        for c in s.chars() {
            match runs.last_mut() {
                Some((digit, run)) if *digit == c.is_ascii_digit() => run.push(c),
                _ => runs.push((c.is_ascii_digit(), c.into())),
            }
        }
        runs.into_iter().map(|(digit, run)| {
            let run = if digit {
                run.trim_start_matches('0').to_owned()
            } else {
                run
            };
            (if digit { run.len() } else { 0 }, run)
        })
    };
    runs(a).cmp(runs(b))
}

/// The subtitles that go with video id: those named after it, in a folder
/// named after it, or tagged with its episode, or all of them when the
/// torrent has a single video.
fn subtitles(files: &[Option<TorrentFile>], video: usize, single: bool) -> Vec<usize> {
    let stem = |p: &str| {
        Path::new(p)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
    };
    let path = files[video].as_ref().map_or("", |f| f.path.as_str());
    let (name, ep) = (stem(path), tag(path));
    let goes_with = |sub: &str| {
        let sub = sub.to_lowercase();
        let named = stem(&sub)
            .strip_prefix(&name)
            .is_some_and(|r| !r.starts_with(char::is_alphanumeric));
        let in_dir = Path::new(&sub)
            .parent()
            .is_some_and(|d| d.iter().any(|c| *c == *name));
        single || named || in_dir || (ep.is_some() && tag(&sub) == ep)
    };
    let subs = files
        .iter()
        .enumerate()
        .filter_map(|(i, f)| Some((i, f.as_ref()?)));
    subs.filter(|(_, f)| {
        ["srt", "ass", "ssa", "vtt"].contains(&extension(&f.path).as_str()) && goes_with(&f.path)
    })
    .map(|(i, _)| i)
    .collect()
}

impl Listing {
    /// The file at index, if the torrent has it.
    pub fn file(&self, index: usize) -> anyhow::Result<&TorrentFile> {
        let len = self.files.len();
        self.files
            .get(index)
            .and_then(Option::as_ref)
            .with_context(|| format!("no file {index} among {len}"))
    }

    /// Adds the torrent to download just the wanted files. Data already in
    /// the session's folder is checked and reused.
    async fn add(
        &self,
        session: &Arc<Session>,
        wanted: &[usize],
    ) -> anyhow::Result<Arc<ManagedTorrent>> {
        let opts = AddTorrentOptions {
            only_files: Some(wanted.to_vec()),
            overwrite: true,
            initial_peers: Some(self.meta.seen_peers.clone()),
            // A seek's piece waits behind what's queued to a peer: 32 chunks
            // rather than 128 cut long jumps from 2.6-8 s to 0.5-2.4 s.
            peer_opts: Some(PeerConnectionOptions {
                max_request_window: Some(32),
                ..Default::default()
            }),
            ..Default::default()
        };
        let add = AddTorrent::from_bytes(self.meta.torrent_bytes.clone());
        let added = session.add_torrent(add, Some(opts)).await?;
        added.into_handle().context("adding the torrent")
    }

    /// Starts downloading file id and its subtitles, serving them until the
    /// returned Playing is done watching, or stop is cancelled. The torrent
    /// plays once at a time, across peerflix processes too.
    pub async fn play(
        &self,
        session: &Arc<Session>,
        id: usize,
        stop: &CancellationToken,
    ) -> anyhow::Result<Playing> {
        let video = self.file(id)?;
        let hash = self.meta.info_hash.as_string();
        // librqbit would hand back the torrent it has, with its files.
        if session
            .get(TorrentIdOrHash::Hash(self.meta.info_hash))
            .is_some()
        {
            bail!("the torrent is already playing");
        }
        let lock = lock(&std::env::temp_dir().join(format!("peerflix-{hash}.lock"))).await?;
        let subs = subtitles(&self.files, id, self.episodes.len() < 2);
        let served: Vec<_> = std::iter::once(id)
            .chain(subs)
            .map(|i| Ok((i, self.file(i)?)))
            .collect::<anyhow::Result<_>>()?;
        let wanted: Vec<_> = served.iter().map(|&(i, _)| i).collect();
        let torrent = self.add(session, &wanted).await?;
        let control = Control {
            session: session.clone(),
            torrent,
            id,
            size: video.len,
        };
        let lens = served.iter().map(|&(i, f)| (i, f.len)).collect();
        let server = Server::start(control.clone(), lens, stop.clone()).await?;
        let mut urls = served
            .iter()
            .enumerate()
            .map(|(k, (_, f))| server.url(k, &file_name(&f.path)));
        let stream = Stream {
            name: file_name(&video.path),
            url: urls.next().context("serving the video")?,
            subtitles: urls.collect(),
            control: server.control_url(),
        };
        Ok(Playing {
            stream,
            control,
            server,
            _lock: lock,
        })
    }
}

/// Locks path, waiting up to 10 s for a peerflix just told to stop playing
/// the torrent to let go, and returns the file holding the lock.
async fn lock(path: &Path) -> anyhow::Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(TryLockError::WouldBlock) => bail!("the torrent is playing in another peerflix"),
            Err(TryLockError::Error(e)) => return Err(e).context("locking the torrent"),
        }
    }
}

/// A file served with its subtitles, as JSON for programs.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Stream {
    pub name: String,
    pub url: String,
    pub subtitles: Vec<String>,
    /// Where to follow, pause and stop the stream; see docs/json.md.
    pub control: String,
}

/// A file being downloaded and served.
pub struct Playing {
    pub stream: Stream,
    control: Control,
    server: Server,
    /// Held until the torrent is out of the session.
    _lock: File,
}

impl Playing {
    pub fn control(&self) -> Control {
        self.control.clone()
    }

    /// Returns once no player has been connected for 30 s.
    pub fn idle(&self) -> impl Future<Output = ()> + use<> {
        self.server.idle()
    }

    /// Keeps downloading, passing on_status the status every second, until
    /// cancel, the player's end or a failed download, whose error it returns.
    /// The torrent then leaves the session, keeping its files.
    pub async fn watch(
        self,
        cancel: &CancellationToken,
        player: impl Future<Output = anyhow::Result<()>>,
        mut on_status: impl FnMut(Status),
    ) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        let Control {
            session, torrent, ..
        } = &self.control;
        // Pinned in here, so the player closes as soon as watching stops.
        let result = {
            tokio::pin!(player);
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break Ok(()),
                    result = &mut player => break result,
                    _ = ticker.tick() => match self.control.status() {
                        Status::Failed => break Err(anyhow!("downloading: {}", torrent.stats().error.unwrap_or_default())),
                        status => on_status(status),
                    },
                }
            }
        };
        let removed = session
            .delete(TorrentIdOrHash::Id(torrent.id()), false)
            .await;
        result.and(removed.context("removing the torrent"))
    }
}

/// Follows and pauses the download of a file being played.
#[derive(Clone)]
pub struct Control {
    session: Arc<Session>,
    torrent: Arc<ManagedTorrent>,
    /// The file played, and its size.
    id: usize,
    size: u64,
}

impl Control {
    pub fn status(&self) -> Status {
        Status::new(&self.torrent.stats(), self.id, self.size)
    }

    /// Pauses the download, or resumes it; the player waits meanwhile.
    /// Pausing twice fails.
    pub async fn set_paused(&self, paused: bool) -> anyhow::Result<()> {
        if paused {
            self.session.pause(&self.torrent).await
        } else {
            self.session.unpause(&self.torrent).await
        }
    }

    pub(crate) fn torrent(&self) -> &Arc<ManagedTorrent> {
        &self.torrent
    }
}

/// Where the played file's download is at.
#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Status {
    /// The data already on disk is checked first.
    Checking,
    Downloading {
        percent: f64,
        speed: u64,
        peers: u32,
        seen: u32,
    },
    Paused {
        percent: f64,
    },
    Done,
    /// An error it doesn't recover from, such as a full disk.
    Failed,
}

impl Status {
    /// The status of file id, of size bytes, from the torrent's stats.
    fn new(stats: &TorrentStats, id: usize, size: u64) -> Self {
        let downloaded = stats.file_progress.get(id).copied().unwrap_or(0);
        let percent = 100. * downloaded as f64 / size.max(1) as f64;
        match (&stats.state, &stats.live) {
            (TorrentStatsState::Initializing { .. }, _) => Self::Checking,
            (TorrentStatsState::Error, _) => Self::Failed,
            _ if downloaded >= size => Self::Done,
            (TorrentStatsState::Paused, _) => Self::Paused { percent },
            (TorrentStatsState::Live, live) => Self::Downloading {
                percent,
                speed: live.as_ref().map_or(0, |l| l.download_speed.as_bytes()),
                peers: live.as_ref().map_or(0, |l| l.snapshot.peer_stats.live),
                seen: live.as_ref().map_or(0, |l| l.snapshot.peer_stats.seen),
            },
        }
    }

    pub fn percent(self) -> f64 {
        match self {
            Self::Downloading { percent, .. } | Self::Paused { percent } => percent,
            Self::Done => 100.,
            Self::Checking | Self::Failed => 0.,
        }
    }

    /// Whether the download can be paused or resumed.
    pub fn pausable(self) -> bool {
        matches!(self, Self::Downloading { .. } | Self::Paused { .. })
    }

    /// The status in a line, its numbers in columns of their own width so a
    /// line rewritten in place stays put.
    pub fn describe(self) -> String {
        match self {
            Self::Checking => "Checking existing data...".into(),
            Self::Failed => "Download failed".into(),
            Self::Done => "100.0%  downloaded".into(),
            Self::Paused { percent } => format!("{percent:5.1}%  paused"),
            Self::Downloading {
                percent,
                speed,
                peers,
                seen,
            } => {
                format!(
                    "{percent:5.1}%  {:>10}/s  {peers} peers, {seen} seen",
                    human_bytes(speed)
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use librqbit::{CreateTorrentOptions, spawn_utils::BlockingSpawner};

    use super::*;

    fn files(spec: &[(&str, u64)]) -> Vec<Option<TorrentFile>> {
        let file = |&(path, len): &(&str, u64)| {
            (len > 0).then(|| TorrentFile {
                path: path.into(),
                len,
            })
        };
        spec.iter().map(file).collect()
    }

    #[test]
    fn finds_episodes() {
        let fs = files(&[
            ("Show/Episode 10.mkv", 900),
            ("Show/Sample/sample.mkv", 50),
            ("Show/Episode 2.mkv", 1000),
            (".pad/100", 0),
            ("Show/Episode 1.mkv", 700),
            ("Show/cover.jpg", 5000),
        ]);
        assert_eq!(episodes(&fs), [4, 2, 0]);
        let pack = files(&[
            ("Featurettes/Making of.mkv", 900),
            ("Season 1/Show - S01E02.mkv", 1000),
            ("Season 1/Show - S01E01.mkv", 1000),
        ]);
        assert_eq!(episodes(&pack), [2, 1, 0]);
        assert!(episodes(&files(&[("a.txt", 1), ("b.zip", 50)])).is_empty());
    }

    #[test]
    fn finds_subtitles() {
        let fs = files(&[
            ("Show/Show.S01E01.mkv", 1000),
            ("Show/Show.S01E02.mkv", 1000),
            ("Show/Show.S01E01.en.srt", 5),
            ("Show/Show.S01E02.srt", 5),
            ("Show/Subs/Show.S01E01/2_English.srt", 5),
            ("Show/Subs/s01e01.French.ass", 5),
            ("Show/Show.S01E010.srt", 5),
            ("Show/notes.txt", 5),
        ]);
        assert_eq!(subtitles(&fs, 0, false), [2, 4, 5]);
        assert_eq!(subtitles(&fs, 1, false), [3]);
        let prefixes = files(&[
            ("Ep 1.mkv", 1000),
            ("Ep 10.mkv", 1000),
            ("Ep 1.srt", 5),
            ("Ep 10.srt", 5),
        ]);
        assert_eq!(subtitles(&prefixes, 0, false), [2]);
        let movie = files(&[("Movie/Movie.mp4", 1000), ("Movie/Subs/English.srt", 5)]);
        assert_eq!(subtitles(&movie, 0, true), [1]);
    }

    #[test]
    fn natural_order() {
        for (a, b, want) in [
            ("ep2", "ep10", Ordering::Less),
            ("S02E01", "S01E10", Ordering::Greater),
            ("ep007", "ep7", Ordering::Equal),
            ("ep1", "ep1.5", Ordering::Less),
        ] {
            assert_eq!(natural_cmp(a, b), want, "{a} vs {b}");
        }
    }

    #[test]
    fn statuses() {
        let downloading = Status::Downloading {
            percent: 25.,
            speed: 3 << 20,
            peers: 12,
            seen: 40,
        };
        assert_eq!(
            downloading.describe(),
            " 25.0%     3.0 MiB/s  12 peers, 40 seen"
        );
        assert_eq!(Status::Paused { percent: 25. }.describe(), " 25.0%  paused");
        assert!(downloading.pausable() && !Status::Done.pausable());
        let json = serde_json::to_value(Status::Paused { percent: 50. }).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"state": "paused", "percent": 50.0})
        );
    }

    /// Lists a .torrent of a file called name and its subtitles, whose data
    /// is in dir, in a session without networking.
    async fn local_torrent(
        dir: &Path,
        name: &str,
        data: &str,
    ) -> (Arc<Session>, anyhow::Result<Listing>) {
        let content = dir.join("content");
        std::fs::create_dir(&content).unwrap();
        std::fs::write(content.join(name), data).unwrap();
        std::fs::write(content.join("video.srt"), "1").unwrap();
        let opts = CreateTorrentOptions {
            piece_length: Some(16 << 10),
            ..Default::default()
        };
        let created = librqbit::create_torrent(&content, opts, &BlockingSpawner::new(1))
            .await
            .unwrap();
        let file = dir.join("content.torrent");
        std::fs::write(&file, created.as_bytes().unwrap()).unwrap();
        let source = file.to_str().unwrap();
        assert!(is_source(source) && !is_source("big buck bunny"));

        let opts = SessionOptions {
            dht: None,
            listen: None,
            disable_trackers: true,
            ..Default::default()
        };
        let session = Session::new_with_opts(dir.to_owned(), opts).await.unwrap();
        let listing = list(&session, source).await;
        (session, listing)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_torrent_without_video() {
        let dir = tempfile::tempdir().unwrap();
        let (_, listing) = local_torrent(dir.path(), "Sintel.zip", "data").await;
        let error = listing.err().unwrap().to_string();
        assert!(error.ends_with("it holds Sintel.zip"), "{error}");
    }

    /// Plays a local torrent's video and watches the download.
    #[tokio::test(flavor = "multi_thread")]
    async fn plays_local_torrent() {
        let dir = tempfile::tempdir().unwrap();
        let data = "0123456789".repeat(5000);
        let (session, listing) = local_torrent(dir.path(), "video.mkv", &data).await;
        let listing = listing.unwrap();
        let id = listing.episodes[0];
        assert_eq!(listing.file(id).unwrap().path, "video.mkv");

        let stop = CancellationToken::new();
        let playing = listing.play(&session, id, &stop).await.unwrap();
        assert_eq!(playing.stream.subtitles.len(), 1);
        let client = reqwest::Client::new();
        let get = |range: &str| {
            client
                .get(&playing.stream.url)
                .header("Range", range)
                .send()
        };
        let resp = get("bytes=20000-20009").await.unwrap();
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.text().await.unwrap(), data[20000..20010]);
        let resp = get("bytes=0-").await.unwrap();
        assert_eq!(resp.text().await.unwrap(), data);

        let control = &playing.stream.control;
        let status: serde_json::Value = client
            .get(control)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            (status["state"].as_str(), status["text"].as_str()),
            (Some("done"), Some("100.0%  downloaded"))
        );
        let err = listing.play(&session, id, &stop).await.err().unwrap();
        assert!(err.to_string().contains("already playing"), "{err:#}");
        let put = |q: &str| client.put(format!("{control}?{q}")).send();
        assert_eq!(put("pause").await.unwrap().status(), 204);
        assert_eq!(put("pause").await.unwrap().status(), 409);
        assert_eq!(put("resume").await.unwrap().status(), 204);

        let mut statuses = Vec::new();
        let player = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            Ok(())
        };
        playing
            .watch(&stop, player, |s| statuses.push(s))
            .await
            .unwrap();
        assert!(statuses.contains(&Status::Done), "{statuses:?}");

        // Out of the session, the listing plays again, until a DELETE.
        let playing = listing.play(&session, id, &stop).await.unwrap();
        client.delete(&playing.stream.control).send().await.unwrap();
        assert!(stop.is_cancelled());
        session.stop().await;
    }
}
