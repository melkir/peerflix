//! peerflix in a window: search for anime, movies and series, and stream the
//! torrent into IINA.

mod streams;
mod table;
mod theme;
mod view;

use std::{sync::Arc, time::Duration};

use gpui_kit::{
    App, AppContext as _, Bounds, Global, KeyBinding, Menu, MenuItem, TitlebarOptions,
    WindowBounds, WindowOptions, component::TitleBar, px, size,
};
use librqbit::Session;
use peerflix::{search, torrent, util};
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};

gpui_kit::actions!(
    peerflix,
    [
        /// Quits the app, stopping every stream.
        Quit,
        SelectPrev,
        SelectNext,
        /// Opens the selected result, or plays the selected episode.
        Confirm,
        /// Goes back to the results.
        Back,
        NextCategory,
        PrevCategory,
    ]
);

/// tokio, which the lib's async work needs and GPUI's executor isn't, and
/// what every stream and search shares, for as long as the app runs.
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

impl Global for Runtime {}

/// Runs fut on tokio, returning a future of its output that GPUI can await
/// and whose drop aborts fut.
pub fn spawn<F>(cx: &App, fut: F) -> impl Future<Output = F::Output> + use<F>
where
    F: Future<Output: Send + 'static> + Send + 'static,
{
    let task = AbortOnDropHandle::new(cx.global::<Runtime>().tokio.spawn(fut));
    // Only this future's drop aborts it, so an error is a panic.
    async move {
        task.await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    }
}

fn main() {
    util::raise_open_file_limit();
    let tokio = tokio::runtime::Runtime::new().expect("tokio starts");
    let shutdown = CancellationToken::new();
    let session = tokio.block_on(torrent::session(
        torrent::default_dir(),
        shutdown.child_token(),
    ));
    let started = session.and_then(|session| Ok((session, search::client()?)));
    let (session, client) = started.unwrap_or_else(|e| {
        eprintln!("error: {e:#}");
        std::process::exit(1)
    });
    let streams = TaskTracker::new();
    let runtime = Runtime {
        tokio: tokio.handle().clone(),
        session,
        client,
        shutdown,
        streams,
    };
    // Quitting exits from within run, so tokio is never shut down: the next
    // run's data check catches any piece left unwritten.
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            theme::init(cx);
            cx.set_global(runtime);
            // Typing goes to the search box, and the arrows and Enter to the
            // results. Tab switches category, as in the command line's search.
            let input = Some("Peerflix > Input");
            cx.bind_keys([
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("up", SelectPrev, input),
                KeyBinding::new("down", SelectNext, input),
                KeyBinding::new("tab", NextCategory, input),
                KeyBinding::new("shift-tab", PrevCategory, input),
                KeyBinding::new("escape", Back, input),
                KeyBinding::new("enter", Confirm, Some("Peerflix > DataTable")),
                KeyBinding::new("escape", Back, Some("Peerflix > DataTable")),
            ]);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.set_menus([Menu {
                name: "Peerflix".into(),
                items: vec![MenuItem::action("Quit Peerflix", Quit)],
                disabled: false,
            }]);
            cx.on_app_quit(|cx| {
                stop(cx.global::<Runtime>());
                std::future::ready(())
            })
            .detach();
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            open_window(cx);
        });
}

/// Stops the streams, closing their players and naming their finished
/// files, then the session. GPUI gives quitting only 200 ms, so this blocks
/// GPUI's thread, not one of tokio's, for up to 2 s.
fn stop(rt: &Runtime) {
    rt.shutdown.cancel();
    rt.streams.close();
    let (streams, session) = (rt.streams.clone(), rt.session.clone());
    let stopping = async move {
        streams.wait().await;
        session.stop().await;
    };
    let stopped = rt
        .tokio
        .block_on(async { tokio::time::timeout(Duration::from_secs(2), stopping).await });
    if stopped.is_err() {
        eprintln!("Quitting without waiting further for the streams to stop");
    }
}

/// Opens the window, which draws its own title bar, a toolbar, with the
/// traffic lights centered in it.
fn open_window(cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(1040.), px(680.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            // Hidden, but named in the Dock's menu and Mission Control.
            title: Some("Peerflix".into()),
            traffic_light_position: Some(view::TRAFFIC_LIGHTS),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };
    let window = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| view::Peerflix::new(window, cx))
    });
    cx.spawn(async move |cx| match window.await {
        Ok(_) => cx.update(|cx| cx.activate(true)),
        Err(e) => {
            eprintln!("error: opening the window: {e:#}");
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
}
