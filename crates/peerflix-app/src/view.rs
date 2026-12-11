//! The window: a search over a category's sites, a torrent's episodes to pick
//! from, and the streams playing.

use std::{sync::Arc, time::Duration};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, Theme, TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    notification::Notification,
    spinner::Spinner,
    tab::{Tab, TabBar},
    table::{DataTable, TableEvent, TableState},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Pixels, Point, Render,
    SharedString, Styled as _, Subscription, Task, Window, div, point, px,
};
use peerflix::{
    search::{self, Category, Query, Torrent},
    sites::Nyaa,
    torrent::{self, Listing},
    util::human_bytes,
};
use tokio::sync::mpsc;

use crate::{
    Back, Confirm, NextCategory, PrevCategory, Runtime, SelectNext, SelectPrev, spawn,
    streams::Streams,
    table::{Cell, Table},
};

/// The title bar's height, a toolbar's, with the traffic lights centered.
const TITLE_BAR: f32 = 52.;
pub const TRAFFIC_LIGHTS: Point<Pixels> = point(px(18.), px((TITLE_BAR - 14.) / 2.));

const RESULTS: &[(&str, f32)] = &[
    ("Title", 200.),
    ("Size", 90.),
    ("Seeders", 80.),
    ("Date", 100.),
    ("Site", 64.),
];
const EPISODES: &[(&str, f32)] = &[("Episode", 200.), ("Size", 100.)];

/// A search result's URL and title.
type Result = (SharedString, SharedString);

pub struct Peerflix {
    category: Category,
    query: Entity<InputState>,
    results: Entity<TableState<Table<Result>>>,
    /// Why the last search found nothing, shown in place of the results.
    note: SharedString,
    /// The search running; dropping it stops it.
    search: Option<Task<()>>,
    page: Page,
    streams: Entity<Streams>,
    width: Pixels,
    _subscriptions: Vec<Subscription>,
}

/// What the window shows below the search box.
enum Page {
    Results,
    /// Fetching the files of the torrent titled title; dropping the task
    /// stops it.
    Opening {
        title: SharedString,
        _task: Task<()>,
    },
    /// The episodes of a torrent, to play one after another.
    Episodes {
        title: SharedString,
        listing: Arc<Listing>,
        table: Entity<TableState<Table<usize>>>,
        _subscription: Subscription,
    },
}

/// Identifies the notification that some sites failed, so a new one
/// replaces it.
struct SitesFailed;

impl Peerflix {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Theme::sync_system_appearance(Some(window), cx);
        let width = window.viewport_size().width;
        let query = cx.new(|cx| InputState::new(window, cx).placeholder("Search anime"));
        let results = cx.new(|cx| {
            TableState::new(Table::new(RESULTS, width), window, cx).col_selectable(false)
        });
        let subscriptions = vec![
            cx.subscribe_in(&query, window, |this, _, event, window, cx| match event {
                InputEvent::Change => {
                    this.back(window, cx);
                    this.search(Duration::from_millis(250), window, cx);
                }
                InputEvent::PressEnter { .. } => this.confirm(window, cx),
                InputEvent::Focus | InputEvent::Blur => {}
            }),
            cx.subscribe_in(&results, window, |this, _, event, window, cx| {
                if let TableEvent::DoubleClickedRow(_) = event {
                    this.open_selected(window, cx);
                }
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                Theme::sync_system_appearance(Some(window), cx);
            }),
            cx.observe_window_bounds(window, |this, window, cx| {
                this.width = window.viewport_size().width;
                this.fit_columns(cx);
            }),
        ];
        query.update(cx, |query, cx| query.focus(window, cx));
        let mut this = Self {
            category: Category::Anime,
            query,
            results,
            note: SharedString::default(),
            search: None,
            page: Page::Results,
            streams: cx.new(|_| Streams::default()),
            width,
            _subscriptions: subscriptions,
        };
        this.search(Duration::ZERO, window, cx);
        this
    }

    fn set_category(&mut self, category: Category, window: &mut Window, cx: &mut Context<Self>) {
        self.category = category;
        self.query.update(cx, |query, cx| {
            query.set_placeholder(format!("Search {}", category.name()), window, cx);
        });
        self.back(window, cx);
        self.search(Duration::ZERO, window, cx);
    }

    /// Searches the category's sites for what's typed after debounce,
    /// replacing the search running. The results so far stay until the
    /// first site answers.
    fn search(&mut self, debounce: Duration, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.query.read(cx).value().to_string();
        let sites = self.category.sites(Nyaa::default());
        let client = cx.global::<Runtime>().client.clone();
        self.update_results(cx, |results| results.loading = true);
        let (found, mut answers) = mpsc::unbounded_channel();
        let failures = spawn(cx, {
            let (query, sites) = (Query::new(&text), sites.clone());
            async move {
                tokio::time::sleep(debounce).await;
                search::search(&client, &sites, &query, |site, torrents| {
                    drop(found.send((site, torrents)));
                })
                .await
            }
        });
        self.search = Some(cx.spawn_in(window, async move |this, cx| {
            let mut first = true;
            while let Some((site, torrents)) = answers.recv().await {
                let added = this.update(cx, |this, cx| this.add_results(site, torrents, first, cx));
                if added.is_err() {
                    return;
                }
                first = false;
            }
            let failures = failures.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let found = this.update_results(cx, |results| {
                    results.loading = false;
                    if first {
                        results.rows.clear();
                    }
                    results.rows.len()
                });
                let summary = search::summary(this.category, &text, found, &failures, sites.len());
                if found > 0 && !summary.is_empty() {
                    window.push_notification(
                        Notification::warning(summary.clone()).id::<SitesFailed>(),
                        cx,
                    );
                }
                this.note = summary.into();
            });
        }));
    }

    fn update_results<R>(
        &self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Table<Result>) -> R,
    ) -> R {
        self.results.update(cx, |table, cx| {
            cx.notify();
            change(table.delegate_mut())
        })
    }

    /// Adds a site's results, in place of the last search's if first.
    fn add_results(
        &self,
        site: &'static str,
        torrents: Vec<Torrent>,
        first: bool,
        cx: &mut Context<Self>,
    ) {
        self.results.update(cx, |table, cx| {
            let rows = &mut table.delegate_mut().rows;
            if first {
                rows.clear();
            }
            rows.extend(torrents.into_iter().map(|t| {
                let cells = vec![
                    Cell::Text(t.title.clone().into()),
                    Cell::Muted(human_bytes(t.size).into()),
                    Cell::Health(t.seeders.to_string().into(), t.seeders.cmp(&t.leechers)),
                    Cell::Muted(t.date.into()),
                    Cell::Muted(site.into()),
                ];
                ((t.url.into(), t.title.into()), cells)
            }));
            if first && !rows.is_empty() {
                table.set_selected_row(0, cx);
            }
            cx.notify();
        });
    }

    fn fit_columns(&self, cx: &mut Context<Self>) {
        let width = self.width;
        self.results.update(cx, |table, cx| {
            if table.delegate_mut().fit(width) {
                table.refresh(cx);
            }
        });
        if let Page::Episodes { table, .. } = &self.page {
            table.update(cx, |table, cx| {
                if table.delegate_mut().fit(width) {
                    table.refresh(cx);
                }
            });
        }
    }

    /// Moves the selection in the table showing by delta rows.
    fn select(&self, delta: isize, cx: &mut Context<Self>) {
        fn select<K: 'static>(table: &Entity<TableState<Table<K>>>, delta: isize, cx: &mut App) {
            table.update(cx, |table, cx| {
                let last = table.delegate().rows.len().checked_sub(1);
                let row = table
                    .selected_row()
                    .map_or(0, |row| row.saturating_add_signed(delta));
                if let Some(last) = last {
                    table.set_selected_row(row.min(last), cx);
                }
            });
        }
        match &self.page {
            Page::Results => select(&self.results, delta, cx),
            Page::Episodes { table, .. } => select(table, delta, cx),
            Page::Opening { .. } => {}
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.page {
            Page::Results => self.open_selected(window, cx),
            Page::Episodes { .. } => self.play_selected(cx),
            Page::Opening { .. } => {}
        }
    }

    /// Fetches the selected result's files, then shows them.
    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((url, title)) = Table::selected(self.results.read(cx)).cloned() else {
            return;
        };
        let session = cx.global::<Runtime>().session.clone();
        let fetch = spawn(cx, async move { torrent::list(&session, &url).await });
        let task = cx.spawn_in(window, {
            let title = title.clone();
            async move |this, cx| {
                let listed = fetch.await;
                let _ = this.update_in(cx, |this, window, cx| match listed {
                    Ok(listing) => this.show_listing(title, Arc::new(listing), window, cx),
                    Err(e) => {
                        let note = Notification::error(format!("{e:#}"))
                            .title("Couldn't open the torrent");
                        window.push_notification(note, cx);
                        this.back(window, cx);
                    }
                });
            }
        });
        self.page = Page::Opening { title, _task: task };
        cx.notify();
    }

    /// Lists listing's episodes to pick from, or plays its only one.
    fn show_listing(
        &mut self,
        title: SharedString,
        listing: Arc<Listing>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let [id] = listing.episodes[..] {
            self.play(title, listing, id, cx);
            return self.back(window, cx);
        }
        let mut episodes = Table::new(EPISODES, self.width);
        episodes.rows = listing
            .episodes
            .iter()
            .filter_map(|&i| {
                let f = listing.file(i).ok()?;
                Some((
                    i,
                    vec![
                        Cell::Text(f.path.clone().into()),
                        Cell::Muted(human_bytes(f.len).into()),
                    ],
                ))
            })
            .collect();
        let table = cx.new(|cx| {
            let mut table = TableState::new(episodes, window, cx).col_selectable(false);
            table.set_selected_row(0, cx);
            table
        });
        let subscription = cx.subscribe(&table, |this, _, event, cx| {
            if let TableEvent::DoubleClickedRow(_) = event {
                this.play_selected(cx);
            }
        });
        table.read(cx).focus_handle(cx).focus(window, cx);
        self.page = Page::Episodes {
            title,
            listing,
            table,
            _subscription: subscription,
        };
        cx.notify();
    }

    /// Plays the selected episode, staying on the episodes.
    fn play_selected(&mut self, cx: &mut Context<Self>) {
        let Page::Episodes {
            title,
            listing,
            table,
            ..
        } = &self.page
        else {
            return;
        };
        let Some(&id) = Table::selected(table.read(cx)) else {
            return;
        };
        let (title, listing) = (title.clone(), listing.clone());
        self.play(title, listing, id, cx);
    }

    fn play(&self, title: SharedString, listing: Arc<Listing>, id: usize, cx: &mut Context<Self>) {
        self.streams
            .update(cx, |streams, cx| streams.play(title, listing, id, cx));
    }

    /// Goes back to the results, giving up the torrent being opened.
    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Results;
        self.query.update(cx, |query, cx| query.focus(window, cx));
        cx.notify();
    }

    /// The title bar: the categories and the search box.
    fn render_title_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let searching = self.results.read(cx).delegate().loading;
        let theme = cx.theme();
        // A click on a tab would otherwise drag the window.
        let tabs = div()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                TabBar::new("categories")
                    .segmented()
                    .selected_index(self.category as usize)
                    .on_click(cx.listener(|this, ix: &usize, window, cx| {
                        this.set_category(Category::ALL[*ix], window, cx);
                    }))
                    .children(["Anime", "Movies", "Series"].map(|name| Tab::new().label(name))),
            );
        let mut input = Input::new(&self.query).rounded_full().bg(theme.secondary);
        if searching {
            input = input.suffix(Spinner::new().color(theme.muted_foreground));
        }
        TitleBar::new()
            .h(px(TITLE_BAR))
            .bg(theme.background)
            .border_b_0()
            // Clear of the traffic lights, which fullscreen hides.
            .pl(if window.is_fullscreen() {
                px(0.)
            } else {
                px(88.)
            })
            .pr_3()
            .child(
                h_flex()
                    .flex_1()
                    .gap_3()
                    .child(tabs)
                    .child(div().flex_1().child(input)),
            )
    }

    fn render_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        match &self.page {
            Page::Results => {
                let results = self.results.read(cx).delegate();
                if !results.rows.is_empty() || results.loading {
                    return framed(DataTable::new(&self.results), cx);
                }
                centered()
                    .child(
                        Icon::new(IconName::Search)
                            .size_12()
                            .text_color(muted.opacity(0.6)),
                    )
                    .child(
                        div()
                            .max_w(px(560.))
                            .text_center()
                            .text_color(muted)
                            .child(self.note.clone()),
                    )
                    .into_any_element()
            }
            Page::Opening { title, .. } => centered()
                .child(Spinner::new().large())
                .child("Fetching the torrent's files…")
                .child(div().text_sm().text_color(muted).child(title.clone()))
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("A torrent with few seeders can take minutes."),
                )
                .child(
                    Button::new("cancel")
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, w, cx| this.back(w, cx))),
                )
                .into_any_element(),
            Page::Episodes { title, table, .. } => {
                let back = Button::new("back")
                    .ghost()
                    .small()
                    .icon(IconName::ArrowLeft);
                let play = Button::new("play").primary().small().label("Play");
                let bar = h_flex()
                    .gap_2()
                    .px_3()
                    .pb_2()
                    .child(back.on_click(cx.listener(|this, _, window, cx| this.back(window, cx))))
                    .child(div().flex_1().truncate().child(title.clone()))
                    .child(play.on_click(cx.listener(|this, _, _, cx| this.play_selected(cx))));
                let table = framed(DataTable::new(table), cx);
                v_flex()
                    .size_full()
                    .child(bar)
                    .child(div().flex_1().child(table))
                    .into_any_element()
            }
        }
    }
}

impl Render for Peerflix {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .key_context("Peerflix")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|this, _: &Back, window, cx| this.back(window, cx)))
            .on_action(cx.listener(|this, _: &NextCategory, window, cx| {
                this.set_category(this.category.shifted(1), window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevCategory, window, cx| {
                this.set_category(this.category.shifted(-1), window, cx);
            }))
            .child(self.render_title_bar(window, cx))
            .child(div().flex_1().min_h_0().child(self.render_page(cx)))
            .child(self.streams.clone())
    }
}

impl gpui_kit::Focusable for Peerflix {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.read(cx).focus_handle(cx)
    }
}

fn centered() -> gpui_kit::Div {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .px_8()
}

/// Frames a table as DataTable does, but square at the top.
fn framed<K: 'static>(table: DataTable<Table<K>>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let frame = div()
        .size_full()
        .border_1()
        .border_color(theme.border)
        .rounded_b(theme.radius);
    frame.child(table.bordered(false)).into_any_element()
}
