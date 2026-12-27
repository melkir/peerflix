//! What the tests of the window share.

use std::path::Path;

use librqbit::{CreateTorrentOptions, Session, SessionOptions, spawn_utils::BlockingSpawner};
use peerflix::search;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::Runtime;

/// A tokio that only runs within `block_on`, so searches and streams don't
/// start on their own.
pub fn tokio() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// A runtime whose session keeps its files in dir and has no networking.
pub fn runtime(tokio: &tokio::runtime::Runtime, dir: &Path) -> Runtime {
    let opts = SessionOptions {
        dht: None,
        listen: None,
        disable_trackers: true,
        ..Default::default()
    };
    let session = Session::new_with_opts(dir.to_owned(), opts);
    Runtime {
        tokio: tokio.handle().clone(),
        session: tokio.block_on(session).unwrap(),
        client: search::client().unwrap(),
        shutdown: CancellationToken::new(),
        streams: TaskTracker::new(),
    }
}

/// Makes a .torrent file of two episodes in dir, and returns its path.
pub async fn season(dir: &Path) -> String {
    let content = dir.join("Pioneer One");
    std::fs::create_dir(&content).unwrap();
    for name in ["S01E01.mkv", "S01E02.mkv"] {
        std::fs::write(content.join(name), name).unwrap();
    }
    let opts = CreateTorrentOptions::default();
    let torrent = librqbit::create_torrent(&content, opts, &BlockingSpawner::new(1))
        .await
        .unwrap();
    let path = dir.join("season.torrent");
    std::fs::write(&path, torrent.as_bytes().unwrap()).unwrap();
    path.to_str().unwrap().to_owned()
}
