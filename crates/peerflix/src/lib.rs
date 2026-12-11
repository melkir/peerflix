//! Finding torrents and streaming them into IINA.
//!
//! [`search`] queries the [`sites`] of a category in parallel. [`torrent`]
//! lists a torrent's files and plays one: it downloads it with its subtitles
//! while [`http`] serves them to [`iina`], each request prioritizing the
//! pieces around its read position.

mod http;
pub mod iina;
pub mod search;
pub mod sites;
pub mod torrent;
pub mod util;
