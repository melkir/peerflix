//! The window: a search over a category's sites, a torrent's episodes to pick
//! from, and the streams playing.

use std::{cmp::Ordering, hash::Hash, rc::Rc, sync::Arc, time::Duration};

use cpui::{Align, App, Color, IconName, Key, Response, TableColumn, Theme, ToastPosition, Ui};
use peerflix::{
    search::{self, Category, Failure, Query, Torrent},
    sites::Nyaa,
    torrent::{self, Listing},
    util::human_bytes,
};

use crate::{
    Runtime, Task,
    streams::{Streams, icon_button},
    window_buttons,
};

/// The title bar's height, a toolbar's.
const TITLE_BAR: f32 = 52.;

pub struct Peerflix {
    rt: Rc<Runtime>,
    category: Category,
    query: String,
    /// The search box as of the last frame, None before the first.
    input: Option<Response>,
    /// The results, each with the site it's from.
    results: Vec<(&'static str, Torrent)>,
    selected: Option<usize>,
    /// How many searches have had results, whose tables each start at the top.
    searches: usize,
    /// Why the last search found nothing, shown in place of the results.
    note: String,
    /// The search running; dropping it stops it.
    search: Option<Search>,
    page: Page,
    streams: Streams,
}

struct Search {
    text: String,
    /// How many sites it asks.
    sites: usize,
    /// Whether a site has answered, so the results are this search's.
    answered: bool,
    answers: Task<Answer>,
}

enum Answer {
    Found(&'static str, Vec<Torrent>),
    Done(Vec<Failure>),
}

/// What the window shows below the search box.
enum Page {
    Results,
    /// Fetching the files of the torrent titled title; dropping the task
    /// stops it.
    Opening {
        title: String,
        listing: Task<anyhow::Result<Listing>>,
    },
    /// The episodes of a torrent, to play one after another.
    Episodes {
        title: String,
        listing: Arc<Listing>,
        selected: Option<usize>,
        /// Whether the table is yet to take the keyboard.
        opened: bool,
    },
}

impl Peerflix {
    pub fn new(rt: Rc<Runtime>) -> Self {
        Self {
            rt,
            category: Category::Anime,
            query: String::new(),
            input: None,
            results: Vec::new(),
            selected: None,
            searches: 0,
            note: String::new(),
            search: None,
            page: Page::Results,
            streams: Streams::default(),
        }
    }

    fn set_category(&mut self, category: Category, ui: &mut Ui<'_>) {
        self.category = category;
        self.back(ui);
        self.search(Duration::ZERO, ui);
    }

    /// Searches the category's sites for what's typed after debounce,
    /// replacing the search running. The results so far stay until the
    /// first site answers.
    fn search(&mut self, debounce: Duration, ui: &Ui<'_>) {
        let text = self.query.clone();
        let sites = self.category.sites(Nyaa::default());
        let (client, query, count) = (self.rt.client.clone(), Query::new(&text), sites.len());
        let answers = self.rt.spawn(ui.waker(), |out| async move {
            tokio::time::sleep(debounce).await;
            let failures = search::search(&client, &sites, &query, |site, torrents| {
                out.send(Answer::Found(site, torrents));
            })
            .await;
            out.send(Answer::Done(failures));
        });
        self.search = Some(Search {
            text,
            sites: count,
            answered: false,
            answers,
        });
    }

    /// Takes in what the search and the torrent being opened have sent.
    fn receive(&mut self, ui: &mut Ui<'_>) {
        while let Some(answer) = self.search.as_mut().and_then(|s| s.answers.try_next()) {
            match answer {
                Answer::Found(site, torrents) => self.add_results(site, torrents),
                Answer::Done(failures) => self.end_search(&failures, ui),
            }
        }
        if let Page::Opening { title, listing } = &mut self.page
            && let Some(listed) = listing.try_next()
        {
            let title = std::mem::take(title);
            match listed {
                Ok(listing) => self.show_listing(title, listing, ui),
                Err(e) => {
                    ui.toast("Couldn't open the torrent")
                        .description(format_args!("{e:#}"))
                        .danger();
                    self.back(ui);
                }
            }
        }
    }

    /// Adds a site's results, in place of the last search's if it's the
    /// first to answer.
    fn add_results(&mut self, site: &'static str, torrents: Vec<Torrent>) {
        if let Some(search) = &mut self.search
            && !std::mem::replace(&mut search.answered, true)
        {
            self.results.clear();
            self.searches += 1;
            self.selected = None;
        }
        self.results.extend(torrents.into_iter().map(|t| (site, t)));
        if self.selected.is_none() && !self.results.is_empty() {
            self.selected = Some(0);
        }
    }

    fn end_search(&mut self, failures: &[Failure], ui: &mut Ui<'_>) {
        let Some(search) = self.search.take() else {
            return;
        };
        if !search.answered {
            self.results.clear();
        }
        let found = self.results.len();
        self.note = search::summary(self.category, &search.text, found, failures, search.sites);
        if found > 0 && !self.note.is_empty() {
            // In place of the last search's.
            ui.toast(&self.note).key("sites failed").warning();
        }
    }

    /// Fetches the selected result's files, then shows them.
    fn open_selected(&mut self, ui: &Ui<'_>) {
        let Some((_, torrent)) = self.selected.and_then(|i| self.results.get(i)) else {
            return;
        };
        let (session, url) = (self.rt.session.clone(), torrent.url.clone());
        let listing = self.rt.spawn(ui.waker(), |out| async move {
            out.send(torrent::list(&session, &url).await);
        });
        self.page = Page::Opening {
            title: torrent.title.clone(),
            listing,
        };
    }

    /// Lists listing's episodes to pick from, or plays its only one.
    fn show_listing(&mut self, title: String, listing: Listing, ui: &mut Ui<'_>) {
        let listing = Arc::new(listing);
        if let [id] = listing.episodes[..] {
            self.streams.play(&self.rt, ui.waker(), title, listing, id);
            return self.back(ui);
        }
        self.page = Page::Episodes {
            title,
            listing,
            selected: Some(0),
            opened: true,
        };
    }

    /// Plays the selected episode, staying on the episodes.
    fn play_selected(&mut self, ui: &Ui<'_>) {
        if let Page::Episodes {
            title,
            listing,
            selected: Some(row),
            ..
        } = &self.page
            && let Some(&id) = listing.episodes.get(*row)
        {
            let (title, listing) = (title.clone(), listing.clone());
            self.streams.play(&self.rt, ui.waker(), title, listing, id);
        }
    }

    fn confirm(&mut self, ui: &Ui<'_>) {
        match self.page {
            Page::Results => self.open_selected(ui),
            Page::Episodes { .. } => self.play_selected(ui),
            Page::Opening { .. } => {}
        }
    }

    /// Goes back to the results, giving up the torrent being opened.
    fn back(&mut self, ui: &mut Ui<'_>) {
        self.page = Page::Results;
        if let Some(input) = &self.input {
            ui.focus(input);
        }
    }

    /// Moves the selection in the table showing by delta rows.
    fn select(&mut self, delta: isize) {
        let (selected, rows) = match &mut self.page {
            Page::Results => (&mut self.selected, self.results.len()),
            Page::Episodes {
                listing, selected, ..
            } => (selected, listing.episodes.len()),
            Page::Opening { .. } => return,
        };
        if let Some(last) = rows.checked_sub(1) {
            let row = selected.map_or(0, |row| row.saturating_add_signed(delta));
            *selected = Some(row.min(last));
        }
    }

    /// Typing goes to the search box, and the arrows to the results. Tab
    /// switches category, as in the command line's search. The table does its
    /// own keys when it has the keyboard, but Escape.
    fn keys(&mut self, ui: &mut Ui<'_>) {
        if ui.take_key(Key::Escape) {
            self.back(ui);
        }
        if !self.input.is_some_and(|input| input.focused()) {
            return;
        }
        if ui.take_key(Key::Up) {
            self.select(-1);
        }
        if ui.take_key(Key::Down) {
            self.select(1);
        }
        if ui.take_key(Key::Tab) {
            let step = if ui.input().shift { -1 } else { 1 };
            self.set_category(self.category.shifted(step), ui);
        }
    }

    /// The title bar: the categories and the search box, beside the window's
    /// buttons, which full screen hides.
    fn title_bar(&mut self, ui: &mut Ui<'_>) {
        // Full screen hides the buttons, and the system's title bar.
        let left = if ui.title_bar_insets().height > 0. {
            window_buttons::center(ui, TITLE_BAR);
            window_buttons::WIDTH
        } else {
            12.
        };
        let theme = ui.theme();
        let mut round = Theme {
            radius: TITLE_BAR,
            radius_sm: TITLE_BAR,
            // Under the selected category.
            surface: theme.background,
            ..theme.with_font_size(14)
        };
        if theme.is_dark() {
            // A shadow only blurs the edge of what's darker than its track.
            round.shadow = theme.shadow.alpha(0.);
        }
        let mut category = self.category;
        let bar = ui.row().w_fill().h(TITLE_BAR);
        let bar = bar.pl(left).pr(12).gap(12).drag_window();
        let (switched, input) = bar.children(|ui| {
            ui.with_theme(round, |ui| {
                let categories = ui.segmented(&mut category).aria_label("Category");
                let switched = categories.children(|group| {
                    let names = ["Anime", "Movies", "Series"];
                    for (category, name) in Category::ALL.into_iter().zip(names) {
                        group.item(category, name);
                    }
                });
                (switched, self.search_box(ui))
            })
        });
        self.input = Some(input);
        if switched {
            self.set_category(category, ui);
        }
        if input.changed() {
            self.back(ui);
            self.search(Duration::from_millis(250), ui);
        }
        if input.submitted() {
            self.confirm(ui);
        }
    }

    fn search_box(&mut self, ui: &mut Ui<'_>) -> Response {
        let hint = format!("Search {}", self.category.name());
        let theme = ui.theme();
        let pill = ui.row().w_fill().h(theme.control_height).px(12).gap(8);
        let pill = pill
            .rounded_full()
            .bg_muted()
            .border(1, theme.border_strong);
        // Without cpui's frame, whose ring would always show: the search box
        // keeps the keyboard.
        let (input, pill) = pill.children_with_response(|ui| {
            let input = ui.text_input(&mut self.query).placeholder(&hint);
            let input = input.unframed().autofocus();
            let input = input.aria_label("Search").response();
            if self.search.is_some() {
                ui.spinner().size(16);
            }
            input
        });
        if pill.clicked() {
            ui.focus(&input);
        }
        input
    }

    fn page(&mut self, ui: &mut Ui<'_>) {
        match &self.page {
            Page::Results if !self.results.is_empty() || self.search.is_some() => {
                self.results_table(ui);
            }
            Page::Results => self.no_results(ui),
            Page::Opening { title, .. } => {
                if opening(title, ui) {
                    self.back(ui);
                }
            }
            Page::Episodes { .. } => self.episodes(ui),
        }
    }

    fn results_table(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let columns = [
            TableColumn::new("Title"),
            TableColumn::new("Size").w(92).align(Align::End),
            TableColumn::new("Seeders").w(72).align(Align::End),
            TableColumn::new("Date").w(100).align(Align::End),
            TableColumn::new("Site").w(64).align(Align::End),
        ];
        if self.results.is_empty() {
            return skeleton(&columns, ui);
        }
        let (results, selected) = (&self.results, &mut self.selected);
        let table = frameless(self.searches, ui, |ui| {
            let table = ui.table(&columns, results.len()).h_fill();
            table.selected(selected).show(|row, i| {
                let (site, torrent) = &results[i];
                row.text(&torrent.title).truncate();
                row.text(human_bytes(torrent.size))
                    .muted()
                    .tabular_nums(true);
                row.text(torrent.seeders)
                    .text_color(health(torrent, &theme))
                    .tabular_nums(true);
                row.text(&torrent.date).muted().tabular_nums(true);
                row.text(site).muted().truncate();
            })
        });
        if table.activated().is_some() {
            self.open_selected(ui);
        }
    }

    /// Why there are no results.
    fn no_results(&self, ui: &mut Ui<'_>) {
        let empty = ui.empty("No results").icon(IconName::Search);
        empty.description(&self.note);
    }

    fn episodes(&mut self, ui: &mut Ui<'_>) {
        let Page::Episodes {
            title,
            listing,
            selected,
            opened,
        } = &mut self.page
        else {
            return;
        };
        let bar = ui.row().w_fill().px(12).pb(8).gap(8);
        let (back, mut play) = bar.children(|ui| {
            let back = icon_button(ui, IconName::ArrowLeft, "Back to the results");
            ui.text(&*title).w_fill().truncate();
            (back, ui.button("Play").primary().small().clicked())
        });
        let columns = [
            TableColumn::new("Episode"),
            TableColumn::new("Size").w(100).align(Align::End),
        ];
        let table = frameless("episodes", ui, |ui| {
            let table = ui.table(&columns, listing.episodes.len()).h_fill();
            table.selected(selected).show(|row, i| {
                let file = listing.file(listing.episodes[i]).ok();
                row.text(file.map_or("", |f| &f.path)).truncate();
                row.text(file.map_or_else(String::new, |f| human_bytes(f.len)))
                    .muted()
                    .tabular_nums(true);
            })
        });
        if std::mem::take(opened) {
            ui.focus(&table.response());
        }
        play |= table.activated().is_some();
        if back {
            self.back(ui);
        } else if play {
            self.play_selected(ui);
        }
    }
}

impl App for Peerflix {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if self.input.is_none() {
            // Out of the way of the search box and the results' header.
            ui.set_toast_position(ToastPosition::BottomCenter);
            self.search(Duration::ZERO, ui);
        }
        self.receive(ui);
        self.keys(ui);
        self.title_bar(ui);
        let page = ui.column().fill().pt(4);
        page.children(|ui| self.page(ui));
        self.streams.ui(&self.rt, ui);
    }
}

/// The page while the files of the torrent titled title are fetched. Returns
/// whether to give up.
fn opening(title: &str, ui: &mut Ui<'_>) -> bool {
    centered(ui, |ui| {
        ui.spinner().size(24);
        ui.text("Fetching the torrent's files…");
        ui.text(title).muted().text_sm().truncate();
        ui.text("A torrent with few seeders can take minutes.")
            .muted()
            .text_sm();
        ui.button("Cancel").clicked()
    })
}

/// Shows a table of columns whose rows are on their way, as many as fit.
fn skeleton(columns: &[TableColumn<'_>], ui: &mut Ui<'_>) {
    let row_height = ui.theme().row_height;
    // Besides the rows: the title bar and the table's header.
    let height = ui.window_size().1 - TITLE_BAR - 2. * row_height;
    let rows = (height / row_height).max(1.) as usize;
    frameless("skeleton", ui, |ui| {
        ui.table(columns, rows).h_fill().show(|row, i| {
            // Titles differ in length, the rest hardly does.
            let title = [420, 340, 480, 380, 300][i % 5];
            for column in 0..columns.len() {
                let width = if column == 0 { title } else { 48 };
                row.cell(|ui| ui.skeleton().size(width, 12).rounded(6).children(|_| {}));
            }
        })
    });
}

/// Shows a table, whose state is kept by key, without the frame cpui always
/// draws around one: square, and a pixel larger than what's shown of it.
fn frameless<R>(key: impl Hash, ui: &mut Ui<'_>, table: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let square = Theme {
        radius: 0.,
        ..ui.theme()
    };
    let clip = ui.column().fill().overflow_hidden();
    clip.children(|ui| {
        let frame = ui.column().fill().m(-1);
        frame.children(|ui| ui.with_theme(square, |ui| ui.key(key, table)))
    })
}

fn centered<R>(ui: &mut Ui<'_>, contents: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let page = ui.column().fill().center().gap(12).px(32);
    page.children(|ui| contents(ui))
}

/// The color of torrent's seeders, by how they compare to its leechers.
fn health(torrent: &Torrent, theme: &Theme) -> Color {
    match torrent.seeders.cmp(&torrent.leechers) {
        Ordering::Greater => theme.success,
        Ordering::Equal => theme.warning,
        Ordering::Less => theme.danger,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use cpui_test::{Harness, Role, Setup};

    use super::*;
    use crate::testing;

    fn app(tokio: &tokio::runtime::Runtime, dir: &Path) -> Harness<Peerflix> {
        let rt = Rc::new(testing::runtime(tokio, dir));
        Harness::with(Setup::new().size(1040, 680), Peerflix::new(rt))
    }

    fn torrent(title: &str, url: &str, seeders: u32) -> Torrent {
        Torrent {
            url: url.into(),
            title: title.into(),
            date: "2026-01-02".into(),
            size: 700 << 20,
            seeders,
            leechers: 5,
            info_hash: String::new(),
        }
    }

    /// Answers the search running with torrents.
    fn answer(app: &mut Harness<Peerflix>, torrents: Vec<Torrent>) {
        app.app.add_results("nyaa", torrents);
        app.app.search = None;
        app.frame();
    }

    #[test]
    fn keys_reach_results_and_categories_from_search_box() {
        let (tokio, dir) = (testing::tokio(), tempfile::tempdir().unwrap());
        let mut app = app(&tokio, dir.path());
        assert!(app.find(Role::Label, "No results").is_none());
        let titles = ["Big Buck Bunny", "Sintel", "Pioneer One"];
        answer(&mut app, titles.map(|t| torrent(t, "", 9)).into());
        assert_eq!(app.app.selected, Some(0));
        app.key(Key::Down);
        app.key(Key::Down);
        app.key(Key::Down);
        assert_eq!(app.app.selected, Some(2));
        app.key(Key::Up);
        assert_eq!(app.app.selected, Some(1));

        app.key(Key::Tab);
        assert_eq!(app.app.category, Category::Movies);
        app.hold_shift(true);
        app.key(Key::Tab);
        app.key(Key::Tab);
        app.hold_shift(false);
        assert_eq!(app.app.category, Category::Series);
        app.click(Role::RadioButton, "Movies");
        assert_eq!(app.app.category, Category::Movies);

        // Still in the search box, whose results stay until a site answers.
        app.type_text("sintel");
        assert_eq!(app.app.query, "sintel");
        assert_eq!(app.app.search.as_ref().unwrap().text, "sintel");
        assert_eq!(app.app.results.len(), 3);
        answer(&mut app, vec![torrent("Sintel", "", 9)]);
        assert_eq!((app.app.results.len(), app.app.selected), (1, Some(0)));
    }

    #[test]
    fn says_why_there_are_no_results() {
        let (tokio, dir) = (testing::tokio(), tempfile::tempdir().unwrap());
        let mut app = app(&tokio, dir.path());
        app.app.note = "nyaa didn't answer.".into();
        app.app.search = None;
        app.frame();
        assert!(app.find(Role::Label, "nyaa didn't answer.").is_some());
    }

    #[test]
    fn opens_episodes_and_goes_back() {
        let (tokio, dir) = (testing::tokio(), tempfile::tempdir().unwrap());
        let url = tokio.block_on(testing::season(dir.path()));
        let mut app = app(&tokio, dir.path());
        answer(&mut app, vec![torrent("Pioneer One S01", &url, 9)]);

        let row = app.all(Role::Row)[0].center();
        app.click_at(row);
        app.click_at(row);
        assert!(app.find(Role::Button, "Cancel").is_some());
        tokio.block_on(async {
            while matches!(app.app.page, Page::Opening { .. }) {
                tokio::time::sleep(Duration::from_millis(5)).await;
                app.frame();
            }
        });
        assert!(app.find(Role::Label, "S01E02.mkv").is_some());

        // The episodes have the keyboard.
        app.key(Key::Down);
        assert!(matches!(
            app.app.page,
            Page::Episodes {
                selected: Some(1),
                ..
            }
        ));
        app.key(Key::Escape);
        assert!(matches!(app.app.page, Page::Results));
        assert_eq!(app.focused().unwrap().name(), Some("Search"));
    }

    #[test]
    fn says_why_a_torrent_does_not_open() {
        let (tokio, dir) = (testing::tokio(), tempfile::tempdir().unwrap());
        let mut app = app(&tokio, dir.path());
        let missing = dir.path().join("missing.torrent");
        answer(
            &mut app,
            vec![torrent("Sintel", missing.to_str().unwrap(), 9)],
        );
        app.key(Key::Enter);
        tokio.block_on(async {
            while matches!(app.app.page, Page::Opening { .. }) {
                tokio::time::sleep(Duration::from_millis(5)).await;
                app.frame();
            }
        });
        assert!(app.find(Role::Label, "Couldn't open the torrent").is_some());
    }
}
