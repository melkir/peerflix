//! The streams started from the window, each a row with its download's
//! progress and buttons to pause and stop it, playing in an IINA of its own.

use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    progress::Progress,
    v_flex,
};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Task, Window, div, prelude::FluentBuilder as _,
};
use peerflix::{
    iina::Iina,
    torrent::{Control, Listing, Status},
};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::Runtime;

#[derive(Default)]
pub struct Streams {
    rows: Vec<Row>,
    next_id: usize,
}

struct Row {
    id: usize,
    /// The torrent's, which plays once at a time.
    listing: Arc<Listing>,
    name: SharedString,
    state: State,
    stop: CancellationToken,
    /// Streaming, until a stream of the same torrent takes over.
    task: Option<JoinHandle<()>>,
    _events: Task<()>,
}

enum State {
    Starting,
    Playing {
        control: Control,
        status: Option<Status>,
    },
    Stopping,
    Failed(SharedString),
}

/// What a stream tells the window.
enum Event {
    Playing(String, Control),
    Status(Status),
    /// Ended on its own or stopped, or failed with this error.
    Ended(Result<(), String>),
}

impl Streams {
    /// Streams file id of listing, the torrent titled title, after stopping
    /// the stream of the same torrent, if any.
    pub fn play(
        &mut self,
        title: SharedString,
        listing: Arc<Listing>,
        id: usize,
        cx: &mut Context<Self>,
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
        let rt = cx.global::<Runtime>();
        let (stop, session) = (rt.shutdown.child_token(), rt.session.clone());
        let (events, mut received) = mpsc::unbounded_channel();
        let task = rt.streams.spawn_on(
            {
                let (listing, stop) = (listing.clone(), stop.clone());
                async move {
                    if let Some(previous) = previous {
                        let _ = previous.await;
                    }
                    let result = stream(&session, &listing, id, &stop, &events).await;
                    let _ = events.send(Event::Ended(result.map_err(|e| format!("{e:#}"))));
                }
            },
            &rt.tokio,
        );
        let row = self.next_id;
        self.next_id += 1;
        let events = cx.spawn(async move |this, cx| {
            while let Some(event) = received.recv().await {
                if this
                    .update(cx, |this, cx| this.on_event(row, event, cx))
                    .is_err()
                {
                    return;
                }
            }
        });
        self.rows.push(Row {
            id: row,
            listing,
            name: title,
            state: State::Starting,
            stop,
            task: Some(task),
            _events: events,
        });
        cx.notify();
    }

    fn row(&mut self, id: usize) -> Option<&mut Row> {
        self.rows.iter_mut().find(|r| r.id == id)
    }

    fn on_event(&mut self, id: usize, event: Event, cx: &mut Context<Self>) {
        let Some(row) = self.row(id) else { return };
        match (event, &mut row.state) {
            // A stream told to stop meanwhile stays stopping.
            (Event::Playing(name, control), State::Starting) => {
                row.name = name.into();
                row.state = State::Playing {
                    control,
                    status: None,
                };
            }
            (Event::Status(new), State::Playing { status, .. }) => *status = Some(new),
            (Event::Ended(Ok(())), _) => self.rows.retain(|r| r.id != id),
            (Event::Ended(Err(e)), _) => row.state = State::Failed(e.into()),
            (Event::Playing(..) | Event::Status(_), _) => {}
        }
        cx.notify();
    }

    /// Pauses stream id's download, or resumes it, as the next status shows.
    fn toggle_pause(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(State::Playing {
            control,
            status: Some(status),
        }) = self.row(id).map(|r| &r.state)
        else {
            return;
        };
        let (control, pause) = (control.clone(), !matches!(status, Status::Paused { .. }));
        // A failure shows as the state not changing.
        cx.global::<Runtime>()
            .tokio
            .spawn(async move { control.set_paused(pause).await });
    }

    /// Stops stream id, or forgets it once it has failed.
    fn stop(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(row) = self.row(id) else { return };
        if let State::Failed(_) = row.state {
            self.rows.retain(|r| r.id != id);
        } else {
            // It's removed once it has ended.
            row.state = State::Stopping;
            row.stop.cancel();
        }
        cx.notify();
    }

    fn render_row(row: &Row, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let id = row.id;
        let theme = cx.theme();
        let (line, status): (SharedString, _) = match &row.state {
            State::Starting | State::Playing { status: None, .. } => ("Starting…".into(), None),
            State::Playing {
                status: Some(s), ..
            } => (s.describe().into(), Some(*s)),
            State::Stopping => ("Stopping…".into(), None),
            State::Failed(e) => (e.clone(), None),
        };
        let failed = matches!(row.state, State::Failed(_));
        let paused = matches!(status, Some(Status::Paused { .. }));
        let progress = Progress::new(("progress", id))
            .small()
            .loading(!failed && matches!(status, None | Some(Status::Checking)))
            .value(status.map_or(0., |s| s.percent() as f32));
        let text = if failed {
            theme.danger
        } else {
            theme.muted_foreground
        };
        h_flex()
            .id(("stream", id))
            .gap_3()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0().truncate().child(row.name.clone()))
            .child(div().w_40().child(progress))
            .child(
                div()
                    .w_72()
                    .truncate()
                    .text_sm()
                    .text_color(text)
                    .child(line),
            )
            .child(
                h_flex()
                    .w_16()
                    .justify_end()
                    .gap_1()
                    .when(status.is_some_and(Status::pausable), |el| {
                        el.child(pause_button(id, paused, cx))
                    })
                    .when(!matches!(row.state, State::Stopping), |el| {
                        el.child(stop_button(id, failed, cx))
                    }),
            )
    }
}

fn pause_button(id: usize, paused: bool, cx: &mut Context<Streams>) -> Button {
    Button::new(("pause", id))
        .ghost()
        .xsmall()
        .icon(if paused {
            IconName::Play
        } else {
            IconName::Pause
        })
        .tooltip(if paused {
            "Resume download"
        } else {
            "Pause download"
        })
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_pause(id, cx)))
}

fn stop_button(id: usize, failed: bool, cx: &mut Context<Streams>) -> Button {
    Button::new(("stop", id))
        .ghost()
        .xsmall()
        .icon(IconName::Close)
        .tooltip(if failed { "Dismiss" } else { "Stop" })
        .on_click(cx.listener(move |this, _, _, cx| this.stop(id, cx)))
}

impl Render for Streams {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = self
            .rows
            .iter()
            .map(|row| Self::render_row(row, cx))
            .collect();
        v_flex().children(rows)
    }
}

/// Streams file id of listing into an IINA of its own until stop, the
/// player quits, or no player has been connected for a while, telling
/// events how it's going.
async fn stream(
    session: &Arc<librqbit::Session>,
    listing: &Listing,
    id: usize,
    stop: &CancellationToken,
    events: &mpsc::UnboundedSender<Event>,
) -> anyhow::Result<()> {
    let Some(playing) = stop
        .run_until_cancelled(listing.play(session, id, stop))
        .await
    else {
        return Ok(());
    };
    let playing = playing?;
    let _ = events.send(Event::Playing(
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
        .watch(stop, player, |s| drop(events.send(Event::Status(s))))
        .await
}
