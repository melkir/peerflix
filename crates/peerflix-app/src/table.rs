//! The table the window lists search results and episodes in, each row a
//! value to act on and its cells. The first column takes the width the
//! others leave.

use std::cmp::Ordering;

use gpui_kit::component::{
    ActiveTheme as _,
    table::{Column, TableDelegate, TableState},
};
use gpui_kit::{
    App, Context, IntoElement, ParentElement as _, Pixels, SharedString, Styled as _, Window, div,
    px,
};

pub enum Cell {
    Text(SharedString),
    Muted(SharedString),
    /// Seeders, colored by how they compare to leechers.
    Health(SharedString, Ordering),
}

impl Cell {
    fn text(&self) -> &SharedString {
        match self {
            Self::Text(s) | Self::Muted(s) | Self::Health(s, _) => s,
        }
    }
}

pub struct Table<K> {
    /// Each column's name and width; the first's is the least it takes.
    columns: &'static [(&'static str, f32)],
    pub rows: Vec<(K, Vec<Cell>)>,
    /// Whether rows are on their way, which shows while there are none.
    pub loading: bool,
    first: Pixels,
}

impl<K: 'static> Table<K> {
    pub fn new(columns: &'static [(&'static str, f32)], width: Pixels) -> Self {
        let mut table = Self {
            columns,
            rows: Vec::new(),
            loading: false,
            first: px(0.),
        };
        table.fit(width);
        table
    }

    /// Fits the first column to a table width wide. Returns whether it
    /// changed, which needs the table refreshed.
    pub fn fit(&mut self, width: Pixels) -> bool {
        // Besides the columns: the border and the filler after the last.
        let rest: f32 = self.columns.iter().skip(1).map(|&(_, w)| w).sum::<f32>() + 18.;
        let first = (width - px(rest)).max(px(self.columns[0].1));
        std::mem::replace(&mut self.first, first) != first
    }

    /// The value of the row selected in table.
    pub fn selected(table: &TableState<Self>) -> Option<&K> {
        table
            .selected_row()
            .and_then(|row| table.delegate().rows.get(row))
            .map(|(k, _)| k)
    }
}

impl<K: 'static> TableDelegate for Table<K> {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let (name, width) = self.columns[col_ix];
        let column = Column::new(name, name);
        if col_ix == 0 {
            column.width(self.first)
        } else {
            column.width(px(width)).text_right()
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let (color, text) = match &self.rows[row_ix].1[col_ix] {
            Cell::Text(s) => (theme.foreground, s),
            Cell::Muted(s) => (theme.muted_foreground, s),
            Cell::Health(s, Ordering::Greater) => (theme.green, s),
            Cell::Health(s, Ordering::Equal) => (theme.yellow, s),
            Cell::Health(s, Ordering::Less) => (theme.red, s),
        };
        div().truncate().text_color(color).child(text.clone())
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        Some(self.rows.get(row_ix)?.1.get(col_ix)?.text().clone())
    }

    fn loading(&self, _: &App) -> bool {
        self.loading && self.rows.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_column_takes_the_rest() {
        let mut table = Table::<()>::new(&[("Title", 200.), ("Size", 90.)], px(1000.));
        assert_eq!(table.first, px(1000. - 90. - 18.));
        assert!(!table.fit(px(1000.)));
        assert!(table.fit(px(250.)));
        assert_eq!(table.first, px(200.));
    }
}
