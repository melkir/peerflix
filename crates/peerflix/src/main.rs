//! peerflix streams a torrent (magnet link, .torrent file or URL) into IINA,
//! or searches for one in fzf.

use std::{
    io::{IsTerminal, Write},
    path::PathBuf,
    process::{ExitCode, Stdio},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, bail};
use clap::Parser;
use librqbit::Session;
use peerflix::{
    iina::Iina,
    search::{self, Category, Query, Torrent},
    sites::Nyaa,
    torrent::{self, Listing, is_source},
    util::{self, human_bytes},
};
use serde::Serialize;
use tokio::{io::AsyncWriteExt, signal::unix::SignalKind};
use tokio_util::sync::CancellationToken;

/// The release version, or the crate's for `cargo install` builds.
const VERSION: &str = match option_env!("PEERFLIX_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

/// Search for anime, movies and series, and stream the torrent into IINA.
///
/// Search terms (or none) open the search in fzf, where Tab switches
/// category. A magnet link, .torrent file or http(s) URL streams right away.
#[derive(Parser, Debug)]
#[command(version = VERSION)]
struct Cli {
    /// Search terms, or a magnet link, .torrent file or URL to stream
    #[arg(value_name = "QUERY | SOURCE")]
    source: Vec<String>,

    /// Category to start searching in
    #[arg(short, long, value_enum, default_value_t = Category::Anime)]
    category: Category,

    /// Only search this nyaa uploader's anime (name or profile URL)
    #[arg(short, long)]
    user: Option<String>,

    /// Only search trusted nyaa uploads
    #[arg(short, long)]
    trusted: bool,

    /// File to stream, instead of picking the episode in fzf
    #[arg(short, long)]
    index: Option<usize>,

    /// Where to keep downloads, reused across runs [default: $TMPDIR/peerflix]
    #[arg(short, long)]
    dir: Option<PathBuf>,

    /// Print JSON for programs, such as the IINA plugin (see docs/json.md)
    #[arg(long)]
    json: bool,

    /// Print results as fzf input, for the live search to reload with
    #[arg(long, hide = true, conflicts_with = "json")]
    print: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    util::raise_open_file_limit();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio starts");
    let result = rt.block_on(run(cli));
    // librqbit's disk writes aren't waited on: the next run's check catches
    // any piece left unwritten.
    rt.shutdown_timeout(Duration::from_secs(1));
    if let Err(e) = result {
        eprintln!("error: {e:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let query = cli.source.join(" ");
    let nyaa = Nyaa {
        user: cli.user.as_deref().map(nyaa_user),
        trusted: cli.trusted,
    };
    let sites = cli.category.sites(nyaa.clone());
    if cli.print || (cli.json && !is_source(&query)) {
        let client = search::client()?;
        let mut out = std::io::stdout().lock();
        let mut results = Vec::new();
        let failures = search::search(&client, &sites, &Query::new(&query), |site, found| {
            if cli.print {
                // A closed pipe means fzf moved on to the next query.
                let _ = found.iter().try_for_each(|t| {
                    writeln!(out, "{}", line(t, (sites.len() > 1).then_some(site)))
                });
                let _ = out.flush();
            }
            results.extend(found.into_iter().map(|torrent| Found { site, torrent }));
        })
        .await;
        let summary = search::summary(cli.category, &query, results.len(), &failures, sites.len());
        if cli.json {
            return print_json(&Results { results, summary });
        }
        // The live search shows it as its header.
        if let Some(path) = std::env::var_os("PEERFLIX_STATUS") {
            std::fs::write(path, summary)?;
        }
        return Ok(());
    }
    let source = if is_source(&query) {
        Some(query)
    } else {
        search_in_fzf(&query, cli.category, &nyaa).await?
    };
    let Some(source) = source else { return Ok(()) };
    // After fzf, which handles Ctrl-C itself.
    let cancel = CancellationToken::new();
    let mut term = tokio::signal::unix::signal(SignalKind::terminate())?;
    tokio::spawn({
        let cancel = cancel.clone();
        async move {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
            cancel.cancel();
        }
    });
    let dir = cli.dir.clone().unwrap_or_else(torrent::default_dir);
    let session = torrent::session(dir, cancel.child_token()).await?;
    let result = stream(&cancel, &session, &source, &cli).await;
    session.stop().await;
    result
}

/// The name in a nyaa uploader's profile URL, or the name given.
fn nyaa_user(s: &str) -> String {
    let s = s.trim_end_matches('/');
    s.rsplit_once("/user/")
        .map_or(s, |(_, name)| name)
        .to_owned()
}

#[derive(Serialize)]
struct Results {
    results: Vec<Found>,
    summary: String,
}

#[derive(Serialize)]
struct Found {
    site: &'static str,
    #[serde(flatten)]
    torrent: Torrent,
}

/// Prints a line of JSON, which a program reads as soon as it's written.
fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    writeln!(out)?;
    Ok(out.flush()?)
}

/// Prints listing's episodes, each its index, path and size, as JSON.
fn print_episodes(listing: &Listing) -> anyhow::Result<()> {
    #[derive(Serialize)]
    struct File<'a> {
        index: usize,
        path: &'a str,
        size: String,
    }
    let file = |&index| {
        let f = listing.file(index)?;
        let (path, size) = (&f.path, human_bytes(f.len));
        anyhow::Ok(File { index, path, size })
    };
    let episodes = listing
        .episodes
        .iter()
        .map(file)
        .collect::<anyhow::Result<Vec<_>>>()?;
    print_json(&serde_json::json!({ "episodes": episodes }))
}

async fn stream(
    cancel: &CancellationToken,
    session: &Arc<Session>,
    source: &str,
    cli: &Cli,
) -> anyhow::Result<()> {
    eprintln!("Fetching torrent metadata...");
    let Some(listing) = cancel
        .run_until_cancelled(torrent::list(session, source))
        .await
    else {
        return Ok(());
    };
    let listing = listing?;
    match (cli.json, cli.index) {
        (true, None) => print_episodes(&listing),
        (true, Some(id)) => {
            let Some(playing) = cancel
                .run_until_cancelled(listing.play(session, id, cancel))
                .await
            else {
                return Ok(());
            };
            let playing = playing?;
            print_json(&playing.stream)?;
            // The program plays it; once it's done, no player is connected.
            let idle = playing.idle();
            playing
                .watch(
                    cancel,
                    async {
                        idle.await;
                        Ok(())
                    },
                    |_| {},
                )
                .await
        }
        (false, Some(id)) => play(cancel, session, &listing, id).await,
        // A season goes back to its episodes once one is watched, with it
        // selected, until Esc.
        (false, None) => {
            let mut played = listing.episodes[0];
            if listing.episodes.len() < 2 || !std::io::stdin().is_terminal() {
                return play(cancel, session, &listing, played).await;
            }
            while let Some(id) = pick_episode(&listing, played).await? {
                play(cancel, session, &listing, id).await?;
                if cancel.is_cancelled() {
                    return Ok(());
                }
                played = id;
            }
            Ok(())
        }
    }
}

/// Streams file id of listing into IINA until it quits or peerflix is
/// cancelled.
async fn play(
    cancel: &CancellationToken,
    session: &Arc<Session>,
    listing: &Listing,
    id: usize,
) -> anyhow::Result<()> {
    let Some(playing) = cancel
        .run_until_cancelled(listing.play(session, id, cancel))
        .await
    else {
        return Ok(());
    };
    let playing = playing?;
    let stream = playing.stream.clone();
    let subs = stream.subtitles.len();
    eprintln!(
        "Streaming {} with {subs} subtitles\n{}",
        stream.name, stream.url
    );
    let player = async { Iina::open(&stream)?.wait().await };
    // Progress rewrites one line, which only suits a terminal.
    let tty = std::io::stderr().is_terminal();
    let result = playing
        .watch(cancel, player, |s| {
            if tty {
                eprint!("\r\x1b[K{}", s.describe());
            }
        })
        .await;
    if tty {
        eprintln!();
    }
    result
}

/// Options both of fzf's lists share. Lines are tab separated: the value to
/// return, hidden, then columns, of which the second, the title or path, is
/// what typing matches, exactly, ignoring case, keeping the lines' order.
const LIST: [&str; 15] = [
    "--ansi",
    "--exact",
    "-i",
    "--no-sort",
    "--tabstop",
    "1",
    "--wrap",
    "--delimiter",
    "\t",
    "--with-nth",
    "2..",
    // Counted after --with-nth hides the value.
    "--nth",
    "2",
    "--accept-nth",
    "1",
];

const FZF: &str = "running fzf (0.60 or later is required)";

/// Runs fzf over live searches, starting in category, and returns the
/// torrent picked, or None if the user quits. Tab and Shift-Tab switch
/// category, keeping the query.
async fn search_in_fzf(
    initial: &str,
    category: Category,
    nyaa: &Nyaa,
) -> anyhow::Result<Option<String>> {
    let exe = std::env::current_exe()?;
    // The prompt holds the category, as in "movies> ".
    let mut search =
        shell_quote(&exe.to_string_lossy()) + r#" --print --category "${FZF_PROMPT%> }""#;
    if let Some(user) = &nyaa.user {
        search += " --user ";
        search += &shell_quote(user);
    }
    if nyaa.trusted {
        search += " --trusted";
    }
    search += " -- {q}";
    // Tab changes the prompt and reloads in one transform, since a reload
    // chained after change-prompt sees the old prompt. The search comes from
    // PEERFLIX_SEARCH so that fzf fills in {q} at reload time.
    let cycle = |k: isize| {
        let cases: String = Category::ALL
            .map(|c| format!("{}*) n={};; ", c.name(), c.shifted(k).name()))
            .concat();
        format!(
            r#"transform:case $FZF_PROMPT in {cases}esac; echo "change-prompt($n> )+reload:$PEERFLIX_SEARCH""#
        )
    };
    // Each search writes its summary there, the header once it has loaded.
    let status = std::env::temp_dir().join(format!("peerflix-{}.status", std::process::id()));
    let out = tokio::process::Command::new("fzf")
        .env("PEERFLIX_SEARCH", &search)
        .env("PEERFLIX_STATUS", &status)
        .args(LIST)
        .args([
            "--query",
            initial,
            "--prompt",
            &format!("{}> ", category.name()),
            "--with-shell",
            "sh -c",
        ])
        .args([
            "--bind",
            "enter:accept-non-empty",
            "--bind",
            &format!("tab:{}", cycle(1)),
        ])
        .args([
            "--bind",
            &format!("shift-tab:{}", cycle(-1)),
            "--bind",
            &format!("start:reload:{search}"),
        ])
        // fzf kills a running reload when the next starts: the sleep debounces typing.
        .args(["--bind", &format!("change:reload:sleep 0.25; {search}")])
        .args([
            "--bind",
            r#"load:transform-header:cat "$PEERFLIX_STATUS" 2>/dev/null"#,
        ])
        .stderr(Stdio::inherit())
        .output()
        .await;
    let _ = std::fs::remove_file(&status);
    choice(&out.context(FZF)?)
}

/// Lets the user pick one of listing's episodes in fzf, starting on played.
async fn pick_episode(listing: &Listing, played: usize) -> anyhow::Result<Option<usize>> {
    let line = |&i| {
        let (size, path) = listing
            .file(i)
            .map(|f| (human_bytes(f.len), one_line(&f.path)))?;
        anyhow::Ok(format!("{i}\t\x1b[90m{size:>9}\x1b[0m  \t{path}\n"))
    };
    let lines = listing
        .episodes
        .iter()
        .map(line)
        .collect::<anyhow::Result<String>>()?;
    let pos = listing
        .episodes
        .iter()
        .position(|&e| e == played)
        .unwrap_or(0);
    let mut child = tokio::process::Command::new("fzf")
        .args(LIST)
        // fzf counts from 1.
        .args([
            "--prompt",
            "episode> ",
            "--bind",
            &format!("load:pos({})", pos + 1),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context(FZF)?;
    let mut stdin = child.stdin.take().context(FZF)?;
    // fzf may quit before reading it all.
    let _ = stdin.write_all(lines.as_bytes()).await;
    drop(stdin);
    let picked = choice(&child.wait_with_output().await.context(FZF)?)?;
    picked
        .map(|id| id.parse().context("reading fzf's choice"))
        .transpose()
}

/// What fzf printed for the accepted line, or None if the user quit.
fn choice(out: &std::process::Output) -> anyhow::Result<Option<String>> {
    match out.status.code() {
        Some(0) => {
            Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
                .filter(|c| !c.is_empty()))
        }
        // No match, or Esc or Ctrl-C.
        Some(1 | 130) => Ok(None),
        _ => bail!("{FZF}: {}", out.status),
    }
}

/// The live search's line for a torrent: its URL, hidden, then the date,
/// size, seeders colored by health and site, and the title.
fn line(t: &Torrent, site: Option<&str>) -> String {
    let health = match t.seeders.cmp(&t.leechers) {
        std::cmp::Ordering::Greater => "\x1b[32m",
        std::cmp::Ordering::Equal => "\x1b[33m",
        std::cmp::Ordering::Less => "\x1b[38;5;208m",
    };
    let site = site.map_or_else(String::new, |s| format!("  {s:<4}"));
    let (date, size, seeders) = (&t.date, human_bytes(t.size), t.seeders);
    let title = one_line(&t.title);
    format!(
        "{}\t\x1b[90m{date:10}  {size:>10}\x1b[0m  {health}{seeders:>5}\x1b[90m{site}\x1b[0m \t{title}",
        t.url
    )
}

/// s with control characters made spaces, to keep to its column and line.
fn one_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from([
            "peerflix", "--print", "-u", "bob", "-c", "series", "--", "-dash",
        ])
        .unwrap();
        assert_eq!(
            (cli.category, cli.user.as_deref(), &cli.source[..]),
            (Category::Series, Some("bob"), &["-dash".to_owned()][..])
        );
    }

    #[test]
    fn plugin_version_matches() {
        let version = env!("CARGO_PKG_VERSION");
        let info: serde_json::Value =
            serde_json::from_str(include_str!("../../../iina-plugin/Info.json")).unwrap();
        assert_eq!(info["version"], version);
        assert!(
            include_str!("../../../iina-plugin/global.js")
                .contains(&format!("const VERSION = \"{version}\";"))
        );
    }

    #[test]
    fn helpers() {
        assert_eq!(nyaa_user("https://nyaa.si/user/someone/"), "someone");
        assert_eq!(nyaa_user("someone"), "someone");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        let t = Torrent {
            url: "u".into(),
            title: "Big\tBuck\nBunny".into(),
            seeders: 42,
            leechers: 3,
            ..Torrent::default()
        };
        let l = line(&t, Some("yts"));
        assert_eq!(l.split('\t').count(), 3, "{l:?}");
        assert!(
            l.contains("\x1b[32m   42\x1b[90m  yts ") && l.ends_with("\tBig Buck Bunny"),
            "{l:?}"
        );
    }
}
