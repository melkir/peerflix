//! The streams started from the window, each a row with its download's
//! progress and buttons to pause and stop it, playing in an IINA of its own.

use std::sync::Arc;

use cpui::{IconName, Ui, Waker};
use peerflix::{
    iina::Iina,
    torrent::{Control, Listing, Status},
};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{Outbox, Runtime};

pub struct Streams {
    rows: Vec<Row>,
    next_id: usize,
    /// What the streams tell the window, each with its row's id.
    events: mpsc::UnboundedReceiver<(usize, Event)>,
    sender: mpsc::UnboundedSender<(usize, Event)>,
}

struct Row {
    id: usize,
    /// The torrent's, which plays once at a time.
    listing: Arc<Listing>,
    name: String,
    state: State,
    stop: CancellationToken,
    /// Streaming, until a stream of the same torrent takes over.
    task: Option<JoinHandle<()>>,
}

enum State {
    Starting,
    Playing {
        control: Control,
        status: Option<Status>,
    },
    Stopping,
    Failed(String),
}

/// What a stream tells the window.
enum Event {
    Playing(String, Control),
    Status(Status),
    /// Ended on its own or stopped, or failed with this error.
    Ended(Result<(), String>),
}

/// The button pressed in a row.
enum Press {
    Pause,
    Stop,
}

impl Default for Streams {
    fn default() -> Self {
        let (sender, events) = mpsc::unbounded_channel();
        Self {
            rows: Vec::new(),
            next_id: 0,
            events,
            sender,
        }
    }
}

impl Streams {
    /// Streams file id of listing, the torrent titled title, after stopping
    /// the stream of the same torrent, if any.
    pub fn play(
        &mut self,
        rt: &Runtime,
        waker: Waker,
        title: String,
        listing: Arc<Listing>,
        id: usize,
    ) {
        let previous = self
            .rows
            .iter_mut()
            .find(|r| Arc::ptr_eq(&r.listing, &listing) && r.task.is_some());
        let previous = previous.and_then(|row| {
            row.stop.cancel();
            if !matches!(row.state, State::Failed(_)) {
                row.state = State::Stopping;
            }
            row.task.take()
        });
        let row = self.next_id;
        self.next_id += 1;
        let (stop, session) = (rt.shutdown.child_token(), rt.session.clone());
        let events = Outbox::new(self.sender.clone(), waker);
        let task = rt.streams.spawn_on(
            {
                let (listing, stop) = (listing.clone(), stop.clone());
                async move {
                    if let Some(previous) = previous {
                        let _ = previous.await;
                    }
                    let tell = |event| events.send((row, event));
                    let result = stream(&session, &listing, id, &stop, &tell).await;
                    tell(Event::Ended(result.map_err(|e| format!("{e:#}"))));
                }
            },
            &rt.tokio,
        );
        self.rows.push(Row {
            id: row,
            listing,
            name: title,
            state: State::Starting,
            stop,
            task: Some(task),
        });
    }

    fn on_event(&mut self, id: usize, event: Event) {
        let Some(row) = self.rows.iter_mut().find(|r| r.id == id) else {
            return;
        };
        match (event, &mut row.state) {
            // A stream told to stop meanwhile stays stopping.
            (Event::Playing(name, control), State::Starting) => {
                row.name = name;
                row.state = State::Playing {
                    control,
                    status: None,
                };
            }
            (Event::Status(new), State::Playing { status, .. }) => *status = Some(new),
            (Event::Ended(Ok(())), _) => self.rows.retain(|r| r.id != id),
            (Event::Ended(Err(e)), _) => row.state = State::Failed(e),
            (Event::Playing(..) | Event::Status(_), _) => {}
        }
    }

    /// Shows the streams, a row each.
    pub fn ui(&mut self, rt: &Runtime, ui: &mut Ui<'_>) {
        while let Ok((id, event)) = self.events.try_recv() {
            self.on_event(id, event);
        }
        // A failed stream is forgotten as it's dismissed; the others are
        // removed once they have ended.
        self.rows
            .retain_mut(|row| match ui.key(row.id, |ui| row.ui(ui)) {
                Some(Press::Pause) => {
                    row.toggle_pause(rt);
                    true
                }
                Some(Press::Stop) if matches!(row.state, State::Failed(_)) => false,
                Some(Press::Stop) => {
                    row.state = State::Stopping;
                    row.stop.cancel();
                    true
                }
                None => true,
            });
    }
}

impl Row {
    /// Pauses the download, or resumes it, as the next status shows.
    fn toggle_pause(&self, rt: &Runtime) {
        let State::Playing {
            control,
            status: Some(status),
        } = &self.state
        else {
            return;
        };
        let (control, pause) = (control.clone(), !matches!(status, Status::Paused { .. }));
        // A failure shows as the state not changing.
        rt.tokio
            .spawn(async move { control.set_paused(pause).await });
    }

    fn ui(&self, ui: &mut Ui<'_>) -> Option<Press> {
        let theme = ui.theme();
        let (line, status) = match &self.state {
            State::Starting | State::Playing { status: None, .. } => ("Starting…".into(), None),
            State::Playing {
                status: Some(s), ..
            } => (s.describe(), Some(*s)),
            State::Stopping => ("Stopping…".into(), None),
            State::Failed(e) => (e.clone(), None),
        };
        let failed = matches!(self.state, State::Failed(_));
        // None while there's no telling, which shows as moving.
        let progress = match status {
            None | Some(Status::Checking) => failed.then_some(0.),
            Some(s) => Some(s.percent() / 100.),
        };
        ui.separator();
        ui.row().w_fill().px(12).py(8).gap(12).children(|ui| {
            ui.text(&self.name).w_fill().truncate();
            ui.progress(progress).w(160).aria_label("Download");
            let color = if failed {
                theme.danger
            } else {
                theme.muted_foreground
            };
            let line = ui.text(line).w(320).text_sm().tabular_nums(true);
            line.text_color(color).truncate();
            ui.row()
                .w(64)
                .h(theme.control_height_sm)
                .justify_end()
                .gap(4)
                .children(|ui| self.buttons(status, ui))
        })
    }

    fn buttons(&self, status: Option<Status>, ui: &mut Ui<'_>) -> Option<Press> {
        let mut press = None;
        if let Some(status) = status.filter(|s| s.pausable()) {
            let (icon, label) = if matches!(status, Status::Paused { .. }) {
                (IconName::Play, "Resume download")
            } else {
                (IconName::Pause, "Pause download")
            };
            if icon_button(ui, icon, label) {
                press = Some(Press::Pause);
            }
        }
        let stop = match self.state {
            State::Stopping => return press,
            State::Failed(_) => "Dismiss",
            State::Starting | State::Playing { .. } => "Stop",
        };
        if icon_button(ui, IconName::Close, stop) {
            press = Some(Press::Stop);
        }
        press
    }
}

/// A small button that shows icon, and label as its tooltip. Returns whether
/// it was clicked.
pub fn icon_button(ui: &mut Ui<'_>, icon: IconName, label: &str) -> bool {
    let button = ui.button(label).icon(icon).icon_only();
    button.ghost().small().tooltip(label).clicked()
}

/// Streams file id of listing into an IINA of its own until stop, the
/// player quits, or no player has been connected for a while, telling how
/// it's going.
async fn stream(
    session: &Arc<librqbit::Session>,
    listing: &Listing,
    id: usize,
    stop: &CancellationToken,
    tell: &impl Fn(Event),
) -> anyhow::Result<()> {
    let Some(playing) = stop
        .run_until_cancelled(listing.play(session, id, stop))
        .await
    else {
        return Ok(());
    };
    let playing = playing?;
    tell(Event::Playing(
        playing.stream.name.clone(),
        playing.control(),
    ));
    let (stream, idle) = (playing.stream.clone(), playing.idle());
    // Opened in here, so it's closed when watching stops.
    let player = async {
        let mut iina = Iina::open(&stream)?;
        tokio::select! {
            quit = iina.wait() => quit,
            () = idle => Ok(()),
        }
    };
    playing
        .watch(stop, player, |s| tell(Event::Status(s)))
        .await
}

#[cfg(test)]
mod tests {
    use cpui::App;
    use cpui_test::{Harness, Role, Setup};
    use peerflix::torrent;

    use super::*;
    use crate::testing;

    struct Window(Runtime, Streams);

    impl App for Window {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.1.ui(&self.0, ui);
        }
    }

    #[test]
    fn rows_follow_their_streams() {
        let (tokio, dir) = (testing::tokio(), tempfile::tempdir().unwrap());
        let rt = testing::runtime(&tokio, dir.path());
        let (listing, control) = tokio.block_on(async {
            let source = testing::season(dir.path()).await;
            let listing = torrent::list(&rt.session, &source).await.unwrap();
            let playing = listing.play(&rt.session, listing.episodes[0], &rt.shutdown);
            let control = playing.await.unwrap().control();
            (Arc::new(listing), control)
        });
        // Nothing runs from here on: the test tells the window what streams would.
        let mut streams = Streams::default();
        for id in [0, 1] {
            let title = format!("Pioneer One {id}");
            streams.play(&rt, Waker::new(|| {}), title, listing.clone(), id);
        }
        let sender = streams.sender.clone();
        let tell = |app: &mut Harness<Window>, id, event| {
            assert!(sender.send((id, event)).is_ok());
            app.frame();
        };
        let mut app = Harness::with(Setup::new().size(1040, 200), Window(rt, streams));
        // The same torrent plays once at a time.
        assert!(app.find(Role::Label, "Stopping…").is_some());
        assert!(app.find(Role::Label, "Starting…").is_some());
        tell(&mut app, 0, Event::Ended(Ok(())));
        assert_eq!(app.app.1.rows.len(), 1);

        tell(&mut app, 1, Event::Playing("S01E02.mkv".into(), control));
        let status = Status::Downloading {
            percent: 40.,
            speed: 3 << 20,
            peers: 12,
            seen: 48,
        };
        tell(&mut app, 1, Event::Status(status));
        assert!(app.find(Role::Label, "S01E02.mkv").is_some());
        assert!(app.find(Role::Button, "Pause download").is_some());
        tell(&mut app, 1, Event::Status(Status::Paused { percent: 40. }));
        assert!(app.find(Role::Button, "Resume download").is_some());

        app.click(Role::Button, "Stop");
        assert!(app.app.1.rows[0].stop.is_cancelled());
        assert!(app.find(Role::Button, "Stop").is_none());
        tell(
            &mut app,
            1,
            Event::Ended(Err("IINA isn't installed".into())),
        );
        assert!(app.find(Role::Label, "IINA isn't installed").is_some());
        app.click(Role::Button, "Dismiss");
        assert!(app.app.1.rows.is_empty());
    }
}
