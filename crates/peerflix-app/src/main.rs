//! peerflix in a window: search for anime, movies and series, and stream the
//! torrent into IINA.

mod streams;
#[cfg(test)]
mod testing;
mod view;
mod window_buttons;

use std::{process::ExitCode, rc::Rc, sync::Arc, time::Duration};

use cpui::{BaseColor, Color, Options, Theme, Waker};
use librqbit::Session;
use peerflix::{search, torrent, util};
use tokio::sync::mpsc;
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};

/// tokio, which the lib's async work needs and cpui doesn't have, and what
/// every stream and search shares, for as long as the app runs.
pub struct Runtime {
    pub tokio: tokio::runtime::Handle,
    pub session: Arc<Session>,
    pub client: search::Client,
    /// Cancelled as the app quits, which stops the session and the streams.
    pub shutdown: CancellationToken,
    /// The streams, waited on as the app quits so they close their players
    /// and name their finished files.
    pub streams: TaskTracker,
}

/// Where work on tokio leaves messages for the window, which draws a frame
/// to read them.
pub struct Outbox<T> {
    sender: mpsc::UnboundedSender<T>,
    waker: Waker,
}

impl<T> Outbox<T> {
    pub fn new(sender: mpsc::UnboundedSender<T>, waker: Waker) -> Self {
        Self { sender, waker }
    }

    pub fn send(&self, message: T) {
        // No one is left to read it once the window or the task is gone.
        if self.sender.send(message).is_ok() {
            self.waker.wake();
        }
    }
}

/// Work on tokio and the messages it left. Dropping it stops the work.
pub struct Task<T> {
    messages: mpsc::UnboundedReceiver<T>,
    _work: AbortOnDropHandle<()>,
}

impl<T> Task<T> {
    /// The next message, if there is one already.
    pub fn try_next(&mut self) -> Option<T> {
        self.messages.try_recv().ok()
    }
}

impl Runtime {
    /// Runs work on tokio, handing it an outbox that wakes the window.
    pub fn spawn<T, F>(&self, waker: Waker, work: impl FnOnce(Outbox<T>) -> F) -> Task<T>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let (sender, messages) = mpsc::unbounded_channel();
        Task {
            messages,
            _work: AbortOnDropHandle::new(self.tokio.spawn(work(Outbox::new(sender, waker)))),
        }
    }

    /// Stops the streams, closing their players and naming their finished
    /// files, then the session, for up to 2 s.
    async fn stop(&self) {
        self.shutdown.cancel();
        self.streams.close();
        let stopping = async {
            self.streams.wait().await;
            self.session.stop().await;
        };
        let stopped = tokio::time::timeout(Duration::from_secs(2), stopping).await;
        if stopped.is_err() {
            eprintln!("Quitting without waiting further for the streams to stop");
        }
    }
}

/// The body text's size, the others following: cpui's own on macOS, 13, is
/// small for a list to read.
const FONT_SIZE: f32 = 15.;

/// cpui's theme, base, in neutral grays and with white text on its blue,
/// which cpui makes black in the dark.
fn theme(base: Theme) -> Theme {
    Theme {
        accent_foreground: Color::hex(0xff_ffff),
        ..base
            .with_base_color(BaseColor::Neutral)
            .with_accent(Color::hex(0x34_78f6))
            .with_font_size(FONT_SIZE)
            .with_radius(8)
    }
}

fn main() -> ExitCode {
    util::raise_open_file_limit();
    let tokio = tokio::runtime::Runtime::new().expect("tokio starts");
    let result = run(&tokio);
    // Without waiting for its threads: the next run's data check catches any
    // piece left unwritten.
    tokio.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Runs the app until it quits.
fn run(tokio: &tokio::runtime::Runtime) -> anyhow::Result<()> {
    let shutdown = CancellationToken::new();
    let session = tokio.block_on(torrent::session(
        torrent::default_dir(),
        shutdown.child_token(),
    ))?;
    let rt = Rc::new(Runtime {
        tokio: tokio.handle().clone(),
        session,
        client: search::client()?,
        shutdown,
        streams: TaskTracker::new(),
    });
    let options = Options::new("Peerflix")
        .size(1040, 680)
        .min_size(640, 360)
        .centered()
        // The categories and the search box go beside the window's buttons.
        .integrated_title_bar(true)
        .themes(theme(Theme::light()), theme(Theme::dark()));
    let ran = cpui::run(options, view::Peerflix::new(rt.clone()));
    tokio.block_on(rt.stop());
    Ok(ran?)
}
