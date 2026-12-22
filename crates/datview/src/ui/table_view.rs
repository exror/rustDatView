//! The raw table view: one source's rows as a grid with the habits of a
//! spreadsheet (search, sort, exact-value filters, hidden rows, range
//! selection with totals, exact copy) and the link to the chart cursor.
//!
//! The grid reads cells straight from the source frame. Only a row-index map
//! is kept, and only when the mask, the search, a filter, a hidden row or a
//! sort changes what is shown. Everything here is view state: the source
//! data, its mask and the chart are never modified.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::time::Duration;

use dv_core::common::clean_col;
use dv_core::dataframe::{format_datetime, format_float};
use dv_core::{ColumnData, Table};
use eframe::egui::{self, RichText};
use egui_extras::{Column, TableBuilder};
use serde::{Deserialize, Serialize};

use super::{
    theme::{self, Tokens},
    widgets,
};
use crate::workspace::{Mode, Workspace};

const ROW_HEIGHT: f32 = 21.0;
const HEADER_HEIGHT: f32 = 34.0;
/// Cells a search has to scan before typing waits for a short pause.
const SLOW_SEARCH_CELLS: usize = 2_000_000;
const SEARCH_PAUSE: f64 = 0.35;
/// Largest block placed on the clipboard in one go.
const MAX_COPY_CELLS: usize = 20_000_000;
const NOTICE_SECONDS: f64 = 4.0;
const LABEL_CHARS: usize = 36;

/// Data revision, source index and table identity.
type DataKey = (u64, usize, u64);

// ---------------------------------------------------------------------------
// What a session keeps
// ---------------------------------------------------------------------------

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// A column named by its text and by how many same-named columns precede it,
/// so saved state survives columns being added or reordered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedColumn {
    name: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    occurrence: usize,
}

impl SavedColumn {
    fn of(names: &[String], index: usize) -> Option<Self> {
        names.get(index).map(|name| Self {
            name: name.clone(),
            occurrence: occurrence(names, index),
        })
    }

    fn resolve(&self, names: &[String]) -> Option<usize> {
        resolve(names, &self.name, self.occurrence)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedSort {
    column: SavedColumn,
    #[serde(default)]
    descending: bool,
}

/// Numbers are stored as text (`inf`, `-0.0`, `25.5`) because JSON has no
/// representation for infinities; NaN is never stored, it is `Missing`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SavedValue {
    Missing,
    Number(String),
    Text(String),
}

impl SavedValue {
    fn of(value: &Value) -> Self {
        match value {
            Value::Missing => Self::Missing,
            Value::Number(number) => Self::Number(format!("{number:?}")),
            Value::Text(text) => Self::Text(text.clone()),
        }
    }

    fn value(&self) -> Option<Value> {
        match self {
            Self::Missing => Some(Value::Missing),
            Self::Number(text) => text
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|number| !number.is_nan())
                .map(Value::Number),
            Self::Text(text) => (!text.trim().is_empty()).then(|| Value::Text(text.clone())),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedFilter {
    column: SavedColumn,
    value: SavedValue,
    #[serde(default)]
    exclude: bool,
}

/// The saved search, sort, exact filters and hidden rows of one source.
/// Selection and scroll position are not part of it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TableFilters {
    #[serde(skip_serializing_if = "String::is_empty")]
    query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    search_column: Option<SavedColumn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sort: Option<SavedSort>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    filters: Vec<SavedFilter>,
    /// Hidden source rows as half-open, zero-based ranges.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hidden: Vec<[usize; 2]>,
    /// Row count of the source when saved. Hidden rows are only restored for
    /// a table of the same length, where they still mean the same rows.
    #[serde(skip_serializing_if = "is_zero")]
    rows: usize,
}

// ---------------------------------------------------------------------------
// Row view: search, sort, exact filters, hidden rows
// ---------------------------------------------------------------------------

/// A cell value as the exact filters see it.
#[derive(Clone, Debug, PartialEq)]
enum Value {
    /// NaN, NaT and blank text.
    Missing,
    Number(f64),
    Text(String),
}

fn is_missing(data: &ColumnData, row: usize) -> bool {
    match data {
        ColumnData::Float(values) => values[row].is_nan(),
        ColumnData::DateTime(values) => !values[row].is_finite(),
        ColumnData::Str(values) => values[row].trim().is_empty(),
    }
}

impl Value {
    fn of(data: &ColumnData, row: usize) -> Self {
        if is_missing(data, row) {
            return Self::Missing;
        }
        match data {
            ColumnData::Float(values) | ColumnData::DateTime(values) => Self::Number(values[row]),
            ColumnData::Str(values) => Self::Text(values[row].clone()),
        }
    }

    fn matches(&self, data: &ColumnData, row: usize) -> bool {
        match (self, data) {
            (Self::Missing, _) => is_missing(data, row),
            (Self::Number(number), ColumnData::Float(values) | ColumnData::DateTime(values)) => {
                values[row] == *number
            }
            (Self::Text(text), ColumnData::Str(values)) => values[row] == *text,
            _ => false,
        }
    }

    /// Whether a column of this kind can hold the value at all.
    fn fits(&self, data: &ColumnData) -> bool {
        matches!(
            (self, data),
            (Self::Missing, _)
                | (
                    Self::Number(_),
                    ColumnData::Float(_) | ColumnData::DateTime(_)
                )
                | (Self::Text(_), ColumnData::Str(_))
        )
    }

    fn label(&self, data: &ColumnData) -> String {
        match self {
            Self::Missing => "missing".to_owned(),
            Self::Number(number) if matches!(data, ColumnData::DateTime(_)) => {
                format_datetime(*number)
            }
            Self::Number(number) => format_float(*number),
            Self::Text(text) => format!("“{text}”"),
        }
    }
}

/// One filter per column. Keeping a value replaces whatever the column had;
/// excluding values accumulates, so several unwanted values can be hidden.
#[derive(Clone, Debug, PartialEq)]
enum ColumnFilter {
    Keep(Value),
    Exclude(Vec<Value>),
}

impl ColumnFilter {
    fn passes(&self, data: &ColumnData, row: usize) -> bool {
        match self {
            Self::Keep(value) => value.matches(data, row),
            Self::Exclude(values) => !values.iter().any(|value| value.matches(data, row)),
        }
    }

    /// Drops values the column can no longer hold; false when nothing is left.
    fn retain_fitting(&mut self, data: &ColumnData) -> bool {
        match self {
            Self::Keep(value) => value.fits(data),
            Self::Exclude(values) => {
                values.retain(|value| value.fits(data));
                !values.is_empty()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sort {
    column: usize,
    descending: bool,
}

/// Source rows hidden by the user, as sorted, disjoint, non-adjacent
/// half-open ranges: hiding a long run of rows costs one range.
#[derive(Clone, Debug, Default, PartialEq)]
struct Hidden(Vec<[usize; 2]>);

impl Hidden {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn len(&self) -> usize {
        self.0.iter().map(|[start, end]| end - start).sum()
    }

    fn ranges(&self) -> &[[usize; 2]] {
        &self.0
    }

    #[cfg(test)]
    fn contains(&self, row: usize) -> bool {
        let index = self.0.partition_point(|range| range[1] <= row);
        self.0.get(index).is_some_and(|range| range[0] <= row)
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    fn add_range(&mut self, start: usize, end: usize) {
        if start < end {
            self.0.push([start, end]);
            self.normalize();
        }
    }

    fn add_rows(&mut self, mut rows: Vec<usize>) {
        rows.sort_unstable();
        rows.dedup();
        let mut runs: Vec<[usize; 2]> = Vec::new();
        for row in rows {
            match runs.last_mut() {
                Some(run) if run[1] == row => run[1] = row.saturating_add(1),
                _ => runs.push([row, row.saturating_add(1)]),
            }
        }
        self.0.extend(runs);
        self.normalize();
    }

    /// Ranges from outside, clipped to `limit` rows and made well-formed.
    fn from_ranges(ranges: impl IntoIterator<Item = [usize; 2]>, limit: usize) -> Self {
        let mut hidden = Self(
            ranges
                .into_iter()
                .map(|[start, end]| [start, end.min(limit)])
                .filter(|[start, end]| start < end)
                .collect(),
        );
        hidden.normalize();
        hidden
    }

    fn normalize(&mut self) {
        self.0.sort_unstable();
        let mut merged: Vec<[usize; 2]> = Vec::with_capacity(self.0.len());
        for &[start, end] in &self.0 {
            if start >= end {
                continue;
            }
            match merged.last_mut() {
                Some(last) if start <= last[1] => last[1] = last[1].max(end),
                _ => merged.push([start, end]),
            }
        }
        self.0 = merged;
    }
}

/// What a source's grid shows: search, sort, exact filters and hidden rows.
/// Revisions let the grid rebuild its row map only when something changed.
#[derive(Clone, Debug, Default)]
struct RowView {
    query: String,
    search_column: Option<usize>,
    sort: Option<Sort>,
    filters: BTreeMap<usize, ColumnFilter>,
    hidden: Hidden,
    /// Column names and row count this state was last matched against.
    schema: Vec<String>,
    rows: usize,
    /// Bumped by every change except typing in the search box.
    spec_rev: u64,
    query_rev: u64,
}

fn column_names(table: &Table) -> Vec<String> {
    table
        .data
        .columns()
        .iter()
        .map(|column| column.name.clone())
        .collect()
}

/// Number of earlier columns that carry the same name.
fn occurrence(names: &[String], index: usize) -> usize {
    names[..index]
        .iter()
        .filter(|name| **name == names[index])
        .count()
}

fn resolve(names: &[String], name: &str, occurrence: usize) -> Option<usize> {
    names
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.as_str() == name)
        .nth(occurrence)
        .map(|(index, _)| index)
}

impl RowView {
    fn is_default(&self) -> bool {
        self.query.trim().is_empty()
            && self.sort.is_none()
            && self.filters.is_empty()
            && self.hidden.is_empty()
    }

    /// Whether anything removes rows from the view.
    fn is_filtering(&self) -> bool {
        !self.query.trim().is_empty() || !self.filters.is_empty() || !self.hidden.is_empty()
    }

    fn set_query(&mut self, text: &str) {
        if self.query != text {
            self.query = text.to_owned();
            self.query_rev += 1;
        }
    }

    fn set_scope(&mut self, column: Option<usize>) {
        if self.search_column != column {
            self.search_column = column;
            self.spec_rev += 1;
        }
    }

    fn set_sort(&mut self, sort: Option<Sort>) {
        self.sort = sort;
        self.spec_rev += 1;
    }

    /// Ascending, then descending, then the original order.
    fn cycle_sort(&mut self, column: usize) {
        self.sort = match self.sort {
            Some(sort) if sort.column == column && !sort.descending => Some(Sort {
                column,
                descending: true,
            }),
            Some(sort) if sort.column == column => None,
            _ => Some(Sort {
                column,
                descending: false,
            }),
        };
        self.spec_rev += 1;
    }

    fn keep(&mut self, column: usize, value: Value) {
        self.filters.insert(column, ColumnFilter::Keep(value));
        self.spec_rev += 1;
    }

    fn exclude(&mut self, column: usize, value: Value) {
        let values = match self.filters.remove(&column) {
            Some(ColumnFilter::Exclude(mut values)) => {
                if !values.contains(&value) {
                    values.push(value);
                }
                values
            }
            _ => vec![value],
        };
        self.filters.insert(column, ColumnFilter::Exclude(values));
        self.spec_rev += 1;
    }

    fn remove_exclusion(&mut self, column: usize, value: &Value) {
        let mut emptied = false;
        if let Some(ColumnFilter::Exclude(values)) = self.filters.get_mut(&column) {
            values.retain(|candidate| candidate != value);
            emptied = values.is_empty();
        }
        if emptied {
            self.filters.remove(&column);
        }
        self.spec_rev += 1;
    }

    fn clear_column(&mut self, column: usize) {
        self.filters.remove(&column);
        self.spec_rev += 1;
    }

    fn hide_rows(&mut self, rows: Vec<usize>) {
        self.hidden.add_rows(rows);
        self.spec_rev += 1;
    }

    fn hide_range(&mut self, start: usize, end: usize) {
        self.hidden.add_range(start, end);
        self.spec_rev += 1;
    }

    fn restore_hidden(&mut self) {
        self.hidden.clear();
        self.spec_rev += 1;
    }

    fn reset(&mut self) {
        self.query.clear();
        self.search_column = None;
        self.sort = None;
        self.filters.clear();
        self.hidden.clear();
        self.spec_rev += 1;
        self.query_rev += 1;
    }

    /// Match the state to a (re)loaded table: columns are followed by name,
    /// filters that no longer fit their column are dropped, and hidden rows
    /// are forgotten when the row count changed (they would name other rows).
    fn reconcile(&mut self, table: &Table) {
        let names = column_names(table);
        let columns = table.data.ncols();
        if self.schema != names {
            if !self.schema.is_empty() {
                let moved: Vec<Option<usize>> = (0..self.schema.len())
                    .map(|old| resolve(&names, &self.schema[old], occurrence(&self.schema, old)))
                    .collect();
                let remap = |column: usize| moved.get(column).copied().flatten();
                self.search_column = self.search_column.and_then(remap);
                self.sort = self
                    .sort
                    .and_then(|sort| remap(sort.column).map(|column| Sort { column, ..sort }));
                self.filters = std::mem::take(&mut self.filters)
                    .into_iter()
                    .filter_map(|(column, filter)| remap(column).map(|column| (column, filter)))
                    .collect();
            }
            self.schema = names;
        }
        self.sort = self.sort.filter(|sort| sort.column < columns);
        self.search_column = self.search_column.filter(|&column| column < columns);
        let data = &table.data;
        self.filters.retain(|&column, filter| {
            column < columns && filter.retain_fitting(&data.column(column).data)
        });
        let rows = data.nrows();
        if self.rows != rows {
            self.hidden.clear();
            self.rows = rows;
        }
        self.spec_rev += 1;
    }

    fn to_saved(&self, table: &Table) -> TableFilters {
        let names = column_names(table);
        let mut filters = Vec::new();
        for (&index, filter) in &self.filters {
            let Some(column) = SavedColumn::of(&names, index) else {
                continue;
            };
            match filter {
                ColumnFilter::Keep(value) => filters.push(SavedFilter {
                    column,
                    value: SavedValue::of(value),
                    exclude: false,
                }),
                ColumnFilter::Exclude(values) => {
                    filters.extend(values.iter().map(|value| SavedFilter {
                        column: column.clone(),
                        value: SavedValue::of(value),
                        exclude: true,
                    }));
                }
            }
        }
        TableFilters {
            query: self.query.clone(),
            search_column: self
                .search_column
                .and_then(|column| SavedColumn::of(&names, column)),
            sort: self.sort.and_then(|sort| {
                Some(SavedSort {
                    column: SavedColumn::of(&names, sort.column)?,
                    descending: sort.descending,
                })
            }),
            filters,
            hidden: self.hidden.ranges().to_vec(),
            rows: if self.hidden.is_empty() {
                0
            } else {
                table.data.nrows()
            },
        }
    }

    /// Saved state checked against the table it is applied to: unknown
    /// columns, values of the wrong kind, unreadable numbers and out-of-range
    /// rows are dropped instead of trusted.
    fn from_saved(saved: &TableFilters, table: &Table) -> Self {
        let names = column_names(table);
        let rows = table.data.nrows();
        let mut view = Self {
            query: saved.query.clone(),
            search_column: saved
                .search_column
                .as_ref()
                .and_then(|column| column.resolve(&names)),
            sort: saved.sort.as_ref().and_then(|sort| {
                Some(Sort {
                    column: sort.column.resolve(&names)?,
                    descending: sort.descending,
                })
            }),
            schema: names.clone(),
            rows,
            ..Self::default()
        };
        for filter in &saved.filters {
            let Some(column) = filter.column.resolve(&names) else {
                continue;
            };
            let Some(value) = filter.value.value() else {
                continue;
            };
            if !value.fits(&table.data.column(column).data) {
                continue;
            }
            if filter.exclude {
                view.exclude(column, value);
            } else {
                view.keep(column, value);
            }
        }
        if saved.rows == rows {
            view.hidden = Hidden::from_ranges(saved.hidden.iter().copied(), rows);
        }
        view
    }
}

// ---------------------------------------------------------------------------
// Building the visible rows
// ---------------------------------------------------------------------------

/// The words of a search. Every word has to be found.
fn search_words(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

struct Word {
    text: String,
    /// Could occur in the text of a finite number.
    number_like: bool,
    /// Could occur in the text of a date.
    date_like: bool,
}

impl Word {
    fn new(text: String) -> Self {
        let number_like = text
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, '+' | '-' | '.'))
            || "inf".contains(text.as_str())
            || "-inf".contains(text.as_str());
        let date_like = text
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, '-' | ':' | '.'));
        Self {
            text,
            number_like,
            date_like,
        }
    }
}

/// Case-insensitive substring test; `needle` is already lowercase.
fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if haystack.is_ascii() && needle.is_ascii() {
        let needle = needle.as_bytes();
        return haystack.len() >= needle.len()
            && haystack
                .as_bytes()
                .windows(needle.len())
                .any(|window| window.eq_ignore_ascii_case(needle));
    }
    haystack.to_lowercase().contains(needle)
}

/// Searches the text the grid shows. Missing cells never match, and columns
/// whose text cannot contain a word are not formatted at all.
struct Search<'a> {
    columns: Vec<&'a ColumnData>,
    words: Vec<Word>,
    scratch: String,
}

impl<'a> Search<'a> {
    fn new(table: &'a Table, column: Option<usize>, query: &str) -> Self {
        let columns = match column.filter(|&column| column < table.data.ncols()) {
            Some(column) => vec![&table.data.column(column).data],
            None => table.data.columns().iter().map(|c| &c.data).collect(),
        };
        Self {
            columns,
            words: search_words(query).into_iter().map(Word::new).collect(),
            scratch: String::new(),
        }
    }

    fn matches(&mut self, row: usize) -> bool {
        let Self {
            columns,
            words,
            scratch,
        } = self;
        words.iter().all(|word| {
            columns
                .iter()
                .any(|data| cell_contains(data, row, word, scratch))
        })
    }
}

fn cell_contains(data: &ColumnData, row: usize, word: &Word, scratch: &mut String) -> bool {
    match data {
        ColumnData::Str(values) => contains_ignore_case(&values[row], &word.text),
        ColumnData::Float(values) => {
            let value = values[row];
            if !word.number_like || value.is_nan() {
                return false;
            }
            scratch.clear();
            let _ = write!(scratch, "{value}");
            scratch.contains(word.text.as_str())
        }
        ColumnData::DateTime(values) => {
            let value = values[row];
            if !word.date_like || !value.is_finite() {
                return false;
            }
            format_datetime(value).contains(word.text.as_str())
        }
    }
}

/// Rows that pass the mask, the hidden rows and the exact filters, in source
/// order. `None` means every row.
fn base_rows(table: &Table, view: &RowView) -> Option<Vec<usize>> {
    if table.mask.is_none() && view.hidden.is_empty() && view.filters.is_empty() {
        return None;
    }
    let data = &table.data;
    let filters: Vec<(&ColumnData, &ColumnFilter)> = view
        .filters
        .iter()
        .filter(|(&column, _)| column < data.ncols())
        .map(|(&column, filter)| (&data.column(column).data, filter))
        .collect();
    let mask = table.mask.as_deref();
    let hidden = view.hidden.ranges();
    let mut next_hidden = 0;
    let mut rows = Vec::new();
    for row in 0..data.nrows() {
        if mask.is_some_and(|mask| !mask.get(row).copied().unwrap_or(false)) {
            continue;
        }
        while next_hidden < hidden.len() && hidden[next_hidden][1] <= row {
            next_hidden += 1;
        }
        if next_hidden < hidden.len() && hidden[next_hidden][0] <= row {
            continue;
        }
        if filters
            .iter()
            .all(|(data, filter)| filter.passes(data, row))
        {
            rows.push(row);
        }
    }
    Some(rows)
}

/// Applies the search to `rows` (every row when `None`), keeping their order.
fn search_rows(table: &Table, view: &RowView, rows: Option<&[usize]>) -> Vec<usize> {
    let mut search = Search::new(table, view.search_column, &view.query);
    match rows {
        Some(rows) => rows
            .iter()
            .copied()
            .filter(|&row| search.matches(row))
            .collect(),
        None => (0..table.data.nrows())
            .filter(|&row| search.matches(row))
            .collect(),
    }
}

/// Case-insensitive, then exact, so equal words stay in a fixed order.
fn compare_text(a: &str, b: &str) -> std::cmp::Ordering {
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
        .then_with(|| a.cmp(b))
}

/// Stable sort of `rows` by one column. Missing values come last whichever
/// way the column is sorted.
fn sort_rows(data: &ColumnData, descending: bool, rows: &mut [usize]) {
    use std::cmp::Ordering;
    let orient = |order: Ordering| if descending { order.reverse() } else { order };
    match data {
        ColumnData::Float(values) | ColumnData::DateTime(values) => rows.sort_by(|&a, &b| {
            let (x, y) = (values[a], values[b]);
            match (x.is_nan(), y.is_nan()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => orient(x.total_cmp(&y)),
            }
        }),
        ColumnData::Str(values) => rows.sort_by(|&a, &b| {
            let (x, y) = (values[a].as_str(), values[b].as_str());
            match (x.trim().is_empty(), y.trim().is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => orient(compare_text(x, y)),
            }
        }),
    }
}

/// The rows of the grid, in display order. `None` is every row in source
/// order, so an unfiltered table costs nothing.
fn visible_rows(table: &Table, view: &RowView) -> Option<Vec<usize>> {
    let mut rows = base_rows(table, view);
    if !search_words(&view.query).is_empty() {
        rows = Some(search_rows(table, view, rows.as_deref()));
    }
    if let Some(sort) = view.sort.filter(|sort| sort.column < table.data.ncols()) {
        let rows = rows.get_or_insert_with(|| (0..table.data.nrows()).collect());
        sort_rows(&table.data.column(sort.column).data, sort.descending, rows);
    }
    rows
}

fn raw_row(rows: Option<&[usize]>, position: usize) -> usize {
    rows.map_or(position, |rows| rows[position])
}

fn position_of(rows: Option<&[usize]>, count: usize, raw: usize) -> Option<usize> {
    match rows {
        None => (raw < count).then_some(raw),
        Some(rows) => rows.iter().position(|&row| row == raw),
    }
}

// ---------------------------------------------------------------------------
// Selection, totals and copying
// ---------------------------------------------------------------------------

/// A rectangle of the grid in view positions: rows of the visible list and
/// slots, where slot 0 is the row-number column (the synthetic one, or the
/// `Index` column when it is shown first).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    anchor: (usize, usize),
    end: (usize, usize),
}

impl Selection {
    fn cell(position: usize, slot: usize) -> Self {
        Self {
            anchor: (position, slot),
            end: (position, slot),
        }
    }

    fn row(position: usize, last_slot: usize) -> Self {
        Self {
            anchor: (position, 0),
            end: (position, last_slot),
        }
    }

    fn rows(&self) -> (usize, usize) {
        (self.anchor.0.min(self.end.0), self.anchor.0.max(self.end.0))
    }

    fn slots(&self) -> (usize, usize) {
        (self.anchor.1.min(self.end.1), self.anchor.1.max(self.end.1))
    }

    fn contains(&self, position: usize, slot: usize) -> bool {
        let (first, last) = self.rows();
        let (left, right) = self.slots();
        (first..=last).contains(&position) && (left..=right).contains(&slot)
    }

    fn row_count(&self) -> usize {
        let (first, last) = self.rows();
        last - first + 1
    }

    fn slot_count(&self) -> usize {
        let (left, right) = self.slots();
        right - left + 1
    }

    fn is_single(&self) -> bool {
        self.anchor == self.end
    }

    fn fits(&self, rows: usize, slots: usize) -> bool {
        self.rows().1 < rows && self.slots().1 < slots
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Nav {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    FirstRow,
    LastRow,
    FirstSlot,
    LastSlot,
}

/// Key, its plain move and its Ctrl/Cmd move.
const NAV_KEYS: [(egui::Key, Nav, Nav); 8] = [
    (egui::Key::ArrowUp, Nav::Up, Nav::FirstRow),
    (egui::Key::ArrowDown, Nav::Down, Nav::LastRow),
    (egui::Key::ArrowLeft, Nav::Left, Nav::FirstSlot),
    (egui::Key::ArrowRight, Nav::Right, Nav::LastSlot),
    (egui::Key::PageUp, Nav::PageUp, Nav::FirstRow),
    (egui::Key::PageDown, Nav::PageDown, Nav::LastRow),
    (egui::Key::Home, Nav::FirstSlot, Nav::FirstRow),
    (egui::Key::End, Nav::LastSlot, Nav::LastRow),
];

/// Moves the active end of the selection, clamped to the grid. Without
/// `extend` the selection collapses onto the new cell.
fn navigate(
    selection: Selection,
    nav: Nav,
    rows: usize,
    slots: usize,
    page: usize,
    extend: bool,
) -> Selection {
    let (row, slot) = selection.end;
    let last_row = rows.saturating_sub(1);
    let last_slot = slots.saturating_sub(1);
    let (row, slot) = match nav {
        Nav::Up => (row.saturating_sub(1), slot),
        Nav::Down => ((row + 1).min(last_row), slot),
        Nav::Left => (row, slot.saturating_sub(1)),
        Nav::Right => (row, (slot + 1).min(last_slot)),
        Nav::PageUp => (row.saturating_sub(page), slot),
        Nav::PageDown => ((row + page).min(last_row), slot),
        Nav::FirstRow => (0, slot),
        Nav::LastRow => (last_row, slot),
        Nav::FirstSlot => (row, 0),
        Nav::LastSlot => (row, last_slot),
    };
    Selection {
        anchor: if extend {
            selection.anchor
        } else {
            (row, slot)
        },
        end: (row, slot),
    }
}

/// Neumaier-compensated sum: long selections do not drift.
#[derive(Default)]
struct Sum {
    total: f64,
    compensation: f64,
}

impl Sum {
    fn add(&mut self, value: f64) {
        let next = self.total + value;
        if self.total.abs() >= value.abs() {
            self.compensation += (self.total - next) + value;
        } else {
            self.compensation += (value - next) + self.total;
        }
        self.total = next;
    }

    fn value(&self) -> f64 {
        let value = self.total + self.compensation;
        if value.is_nan() {
            self.total
        } else {
            value
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Totals {
    count: usize,
    sum: f64,
    min: f64,
    max: f64,
}

/// Count, sum, minimum and maximum of the finite numbers of `columns` over
/// the view positions `first..=last`. Text and dates are not numbers.
fn sum_cells(
    table: &Table,
    rows: Option<&[usize]>,
    first: usize,
    last: usize,
    columns: &[usize],
) -> Totals {
    let mut sum = Sum::default();
    let mut totals = Totals {
        min: f64::INFINITY,
        max: f64::NEG_INFINITY,
        ..Totals::default()
    };
    for &column in columns {
        let ColumnData::Float(values) = &table.data.column(column).data else {
            continue;
        };
        for position in first..=last {
            let value = values[raw_row(rows, position)];
            if value.is_finite() {
                sum.add(value);
                totals.count += 1;
                totals.min = totals.min.min(value);
                totals.max = totals.max.max(value);
            }
        }
    }
    totals.sum = sum.value();
    if totals.count == 0 {
        totals.min = 0.0;
        totals.max = 0.0;
    }
    totals
}

fn totals_text(selection: Selection, columns: usize, totals: Totals) -> String {
    let mut text = format!(
        "{} × {} selected",
        count(selection.row_count()),
        count(columns)
    );
    if totals.count > 0 {
        let number = |value: f64| dv_chart::format::format_value(value, "", 10);
        let mean = totals.sum / totals.count as f64;
        let _ = write!(
            text,
            "  ·  {} {}  ·  sum {}  ·  mean {}  ·  min {}  ·  max {}",
            count(totals.count),
            plural(totals.count, "number", "numbers"),
            number(totals.sum),
            number(mean),
            number(totals.min),
            number(totals.max),
        );
    }
    text
}

/// True when column 0 is the `Index` column the loader generates (0, 1, 2…).
fn is_generated_index(table: &Table) -> bool {
    table.data.ncols() > 0
        && crate::selection::is_index(&table.data.column(0).name)
        && matches!(
            &table.data.column(0).data,
            ColumnData::Float(values)
                if values.iter().enumerate().all(|(row, &value)| value == row as f64)
        )
}

/// A field in tab-separated clipboard text: quoted when it holds a tab, a
/// line break or a quote, the way spreadsheets read and write it.
fn push_field(out: &mut String, text: &str) {
    if text.contains(|ch: char| matches!(ch, '\t' | '\n' | '\r' | '"')) {
        out.push('"');
        for ch in text.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(text);
    }
}

/// A cell as exact text: full-precision numbers, ISO dates, the stored text;
/// missing numbers and dates are empty.
fn push_cell(out: &mut String, data: &ColumnData, row: usize) {
    match data {
        ColumnData::Float(values) => {
            let value = values[row];
            if !value.is_nan() {
                let _ = write!(out, "{value}");
            }
        }
        ColumnData::DateTime(values) => {
            let value = values[row];
            if value.is_finite() {
                out.push_str(&format_datetime(value));
            }
        }
        ColumnData::Str(values) => push_field(out, &values[row]),
    }
}

fn exact_text(data: &ColumnData, row: usize) -> String {
    match data {
        ColumnData::Str(values) => values[row].clone(),
        _ => {
            let mut text = String::new();
            push_cell(&mut text, data, row);
            text
        }
    }
}

/// Tab-separated text of the view positions `first..=last` and `columns`.
fn tsv(
    table: &Table,
    rows: Option<&[usize]>,
    first: usize,
    last: usize,
    columns: &[usize],
    headers: bool,
) -> String {
    write_tsv(
        table,
        (first..=last).map(|p| raw_row(rows, p)),
        columns,
        headers,
    )
}

fn write_tsv(
    table: &Table,
    raw_rows: impl Iterator<Item = usize>,
    columns: &[usize],
    headers: bool,
) -> String {
    let mut out = String::new();
    if headers {
        for (index, &column) in columns.iter().enumerate() {
            if index > 0 {
                out.push('\t');
            }
            push_field(&mut out, &table.data.column(column).name);
        }
        out.push('\n');
    }
    for raw in raw_rows {
        for (index, &column) in columns.iter().enumerate() {
            if index > 0 {
                out.push('\t');
            }
            push_cell(&mut out, &table.data.column(column).data, raw);
        }
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------
// Chart cursor lookup
// ---------------------------------------------------------------------------

/// Ordering of the plotted X values over the visible rows, so the chart
/// cursor can find its row without scanning.
enum XIndex {
    Missing,
    Ascending,
    Descending,
    /// Positions of the finite values, sorted by value.
    Indexed {
        rows: Vec<usize>,
        ascending: bool,
    },
}

fn build_x_index(values: &[f64], rows: Option<&[usize]>) -> XIndex {
    let count = rows.map_or(values.len(), <[usize]>::len);
    let value_at = |position: usize| values[raw_row(rows, position)];
    let mut ascending = true;
    let mut descending = true;
    let mut finite = true;
    let mut previous = None;
    let mut first = None;
    for position in 0..count {
        let value = value_at(position);
        if !value.is_finite() {
            finite = false;
            continue;
        }
        first.get_or_insert(value);
        if let Some(previous) = previous {
            ascending &= value >= previous;
            descending &= value <= previous;
        }
        previous = Some(value);
    }
    if first.is_none() {
        XIndex::Missing
    } else if finite && ascending {
        XIndex::Ascending
    } else if finite && descending {
        XIndex::Descending
    } else {
        let mut order: Vec<usize> = (0..count)
            .filter(|&position| value_at(position).is_finite())
            .collect();
        if !ascending && !descending {
            order.sort_unstable_by(|&a, &b| value_at(a).total_cmp(&value_at(b)));
        }
        XIndex::Indexed {
            rows: order,
            ascending: ascending || !descending,
        }
    }
}

/// Position in the visible rows whose X is closest to `target`.
fn nearest(index: &XIndex, rows: Option<&[usize]>, values: &[f64], target: f64) -> Option<usize> {
    if !target.is_finite() {
        return None;
    }
    let len = rows.map_or(values.len(), <[usize]>::len);
    let value_at = |position: usize| values[raw_row(rows, position)];
    match index {
        XIndex::Missing => None,
        XIndex::Ascending | XIndex::Descending => {
            let ascending = matches!(index, XIndex::Ascending);
            let mut lo = 0;
            let mut hi = len;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let before = if ascending {
                    value_at(mid) < target
                } else {
                    value_at(mid) > target
                };
                if before {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            closest(lo, len, target, value_at)
        }
        XIndex::Indexed {
            rows: order,
            ascending,
        } => {
            let insertion = order.partition_point(|&position| {
                if *ascending {
                    value_at(position) < target
                } else {
                    value_at(position) > target
                }
            });
            closest(insertion, order.len(), target, |slot| value_at(order[slot]))
                .map(|slot| order[slot])
        }
    }
}

fn numeric_values(data: &ColumnData) -> Option<&[f64]> {
    match data {
        ColumnData::Float(values) | ColumnData::DateTime(values) => Some(values),
        ColumnData::Str(_) => None,
    }
}

fn closest(
    index: usize,
    len: usize,
    target: f64,
    value_at: impl Fn(usize) -> f64,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if index == 0 {
        return Some(0);
    }
    if index == len {
        return Some(len - 1);
    }
    if (value_at(index - 1) - target).abs() <= (value_at(index) - target).abs() {
        Some(index - 1)
    } else {
        Some(index)
    }
}

fn count(value: usize) -> String {
    let raw = value.to_string();
    let mut result = String::with_capacity(raw.len() + raw.len() / 3);
    for (index, ch) in raw.chars().enumerate() {
        if index > 0 && (raw.len() - index) % 3 == 0 {
            result.push(',');
        }
        result.push(ch);
    }
    result
}

fn plural(value: usize, one: &'static str, many: &'static str) -> &'static str {
    if value == 1 {
        one
    } else {
        many
    }
}

/// Single-line text of at most `limit` characters.
fn shorten(text: &str, limit: usize) -> String {
    let flat: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if flat.chars().count() <= limit {
        return flat;
    }
    let mut short: String = flat.chars().take(limit.saturating_sub(1)).collect();
    short.push('…');
    short
}

// ---------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------

/// Everything a frame can ask the view to do. Collected while drawing and
/// applied afterwards, so drawing never mutates what it is iterating.
enum Action {
    Click {
        position: usize,
        slot: usize,
        shift: bool,
    },
    Secondary {
        position: usize,
        slot: usize,
    },
    /// Move the chart cursor to a row, as a click would.
    Follow(usize),
    SelectAll,
    SelectColumn(usize),
    Clear,
    CycleSort(usize),
    SetSort(Option<Sort>),
    SetQuery(String),
    SetScope(Option<usize>),
    Keep {
        column: usize,
        value: Value,
    },
    Exclude {
        column: usize,
        value: Value,
    },
    RemoveExclusion {
        column: usize,
        value: Value,
    },
    ClearColumn(usize),
    Hide(Selection),
    RestoreHidden,
    ResetView,
    Copy {
        selection: Selection,
        headers: bool,
    },
    CopyView,
    CopyText {
        text: String,
        notice: String,
    },
}

/// Visible positions, not raw row numbers. Ordered runs need no allocation.
#[derive(Default)]
enum LinkedRows {
    #[default]
    Empty,
    Run(std::ops::Range<usize>),
    Scattered(Vec<usize>),
}

impl LinkedRows {
    fn first(&self) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::Run(run) => run.clone().next(),
            Self::Scattered(rows) => rows.first().copied(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Run(run) => run.len(),
            Self::Scattered(rows) => rows.len(),
        }
    }

    fn contains(&self, position: usize) -> bool {
        match self {
            Self::Empty => false,
            Self::Run(run) => run.contains(&position),
            Self::Scattered(rows) => rows.binary_search(&position).is_ok(),
        }
    }
}

struct Clip {
    text: Option<String>,
    notice: String,
}

#[derive(Default)]
struct Outcome {
    x: Option<f64>,
    clip: Option<Clip>,
}

struct Built {
    data: DataKey,
    spec_rev: u64,
    query_rev: u64,
    query: String,
}

/// The table reads visible cells directly from the source dataframe. Only a
/// row-index map and, when necessary, an X search index are kept.
#[derive(Default)]
pub(crate) struct TableView {
    pub(crate) source: usize,
    /// Column finder: filters the columns shown, not the rows.
    pub(crate) search: String,
    /// Row search, sort, filters and hidden rows of every source seen.
    states: HashMap<String, RowView>,
    /// Session state not yet applied: its source has not been shown yet.
    restored: BTreeMap<String, TableFilters>,
    cache_key: Option<DataKey>,
    cached_x_key: Option<String>,
    cached_search: Option<String>,
    built: Option<Built>,
    columns: Vec<usize>,
    rows: Option<Vec<usize>>,
    rows_gen: u64,
    /// Rows left after the mask, before search and filters.
    pool: usize,
    generated_index: bool,
    has_index: bool,
    x_column: Option<usize>,
    origin: f64,
    x_index: Option<XIndex>,
    selection: Option<Selection>,
    totals: Option<(Selection, u64, Totals)>,
    last_cursor: Option<(u64, u64)>,
    linked: LinkedRows,
    linked_key: Option<([f64; 2], f64, u64, u64)>,
    table_range: Option<[f64; 2]>,
    scroll_to: Option<(usize, Option<egui::Align>)>,
    reveal: Option<(usize, usize)>,
    offset: egui::Vec2,
    page: usize,
    focused: bool,
    /// Row search as typed; applied after a pause on large tables.
    query_text: String,
    text_key: String,
    typed_at: f64,
    notice: Option<(String, f64)>,
}

/// Everything the toolbar rows draw from, borrowed for one frame.
#[derive(Clone, Copy)]
struct Draw<'a> {
    table: &'a Table,
    view: &'a RowView,
    tokens: Tokens,
    row_count: usize,
    now: f64,
}

impl TableView {
    fn shift(&self, workspace: &Workspace) -> f64 {
        let source = &workspace.sources[self.source];
        source.offset - if source.align_start { self.origin } else { 0.0 }
    }

    /// Refresh the link even when the table is collapsed. The X index addresses
    /// the filtered, sorted grid, so duplicate X values and gaps stay intact.
    pub(crate) fn link(&mut self, workspace: &Workspace, range: Option<[f64; 2]>) {
        let Some([a, b]) = range.filter(|_| workspace.mode == Mode::Signals) else {
            self.linked_key = None;
            self.linked = LinkedRows::Empty;
            self.table_range = None;
            return;
        };
        self.source = self.source.min(workspace.tables.tabs.len() - 1);
        let table = &workspace.tables.tabs[self.source];
        let key = workspace.sources[self.source].stable_key();
        let mut view = self.take_view(&key, table);
        self.prepare(workspace, &mut view, &key);
        self.states.insert(key, view);
        self.refresh_columns(table);
        let shift = self.shift(workspace);
        let key = (
            [a.min(b), a.max(b)],
            shift,
            self.rows_gen,
            workspace.generation,
        );
        if self.linked_key == Some(key) {
            return;
        }
        self.linked_key = Some(key);
        if self.table_range != Some(key.0) {
            self.selection = None;
            self.reveal = None;
            self.table_range = None;
        }
        self.linked = self.matching_rows(workspace, table, key.0, shift);
        if self.table_range.is_none() {
            self.scroll_to = self.linked.first().map(|row| (row, Some(egui::Align::Min)));
        }
    }

    fn matching_rows(
        &mut self,
        workspace: &Workspace,
        table: &Table,
        [lo, hi]: [f64; 2],
        shift: f64,
    ) -> LinkedRows {
        let Some(values) = self
            .x_column
            .and_then(|i| numeric_values(&table.data.column(i).data))
        else {
            return LinkedRows::Empty;
        };
        let rows = self.rows.as_deref();
        let index = self
            .x_index
            .get_or_insert_with(|| build_x_index(values, rows));
        let (ascending, positions) = match index {
            XIndex::Missing => return LinkedRows::Empty,
            XIndex::Ascending => (true, None),
            XIndex::Descending => (false, None),
            XIndex::Indexed { rows, ascending } => (*ascending, Some(rows.as_slice())),
        };
        let len =
            positions.map_or_else(|| rows.map_or(values.len(), <[usize]>::len), <[usize]>::len);
        let x = |p| values[raw_row(rows, p)] + shift;
        let bound = |upper: bool| {
            let (mut left, mut right) = (0, len);
            while left < right {
                let mid = left + (right - left) / 2;
                let value = x(raw_row(positions, mid));
                let before = match (ascending, upper) {
                    (true, false) => value < lo,
                    (true, true) => value <= hi,
                    (false, false) => value > hi,
                    (false, true) => value >= lo,
                };
                if before {
                    left = mid + 1;
                } else {
                    right = mid;
                }
            }
            left
        };
        let run = bound(false)..bound(true);
        let masks = workspace.rules.iter().filter(|rule| {
            rule.enabled
                && rule.mode == Mode::Signals
                && rule.target.is_empty()
                && rule.bounds[2..] == [None, None]
        });
        if positions.is_none() && masks.clone().next().is_none() {
            return LinkedRows::Run(run);
        }
        let mut matched: Vec<_> = run
            .map(|i| raw_row(positions, i))
            .filter(|&p| masks.clone().all(|rule| rule.accepts(x(p), 0.0)))
            .collect();
        if positions.is_some() {
            matched.sort_unstable();
        }
        LinkedRows::Scattered(matched)
    }

    pub(crate) fn linked_count(&self) -> usize {
        self.linked.len()
    }

    pub(crate) fn copy_linked(
        &self,
        workspace: &Workspace,
        headers: bool,
    ) -> Result<String, String> {
        let table = &workspace.tables.tabs[self.source];
        let cols = self.slot_columns(0, self.slot_total().saturating_sub(1), false);
        let n = self.linked.len();
        if n == 0 || cols.is_empty() {
            return Err("No matching rows or columns in this table".into());
        }
        if n.saturating_mul(cols.len()) > MAX_COPY_CELLS {
            return Err("Too much to copy. Select a smaller range or fewer columns.".into());
        }
        let rows = self.rows.as_deref();
        match &self.linked {
            LinkedRows::Run(run) => Ok(tsv(table, rows, run.start, run.end - 1, &cols, headers)),
            LinkedRows::Scattered(positions) => {
                let raw = positions.iter().map(|&p| raw_row(rows, p));
                Ok(write_tsv(table, raw, &cols, headers))
            }
            LinkedRows::Empty => unreachable!(),
        }
    }

    pub(crate) fn table_range(&self) -> Option<[f64; 2]> {
        self.table_range
    }

    /// `cursor` is a chart X coordinate. Returns the corresponding plotted X
    /// when a table row is clicked, so the application can move its cursor.
    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        workspace: &Workspace,
        cursor: Option<f64>,
    ) -> Option<f64> {
        if workspace.tables.tabs.is_empty() {
            ui.label("Open a file to view its data.");
            return None;
        }
        self.source = self.source.min(workspace.tables.tabs.len() - 1);
        let key = workspace.sources.get(self.source)?.stable_key();
        let mut view = self.take_view(&key, &workspace.tables.tabs[self.source]);
        let clicked = self.show_view(ui, workspace, cursor, &key, &mut view);
        self.states.insert(key, view);
        clicked
    }

    /// Search, sort, filters and hidden rows of every source with something
    /// set, keyed by `Source::stable_key`, for saving in a session. Entries
    /// restored for sources that have not been shown yet are kept as they
    /// are, so saving again never loses them.
    pub(crate) fn snapshot(&self, workspace: &Workspace) -> BTreeMap<String, TableFilters> {
        let mut saved = self.restored.clone();
        for (source, table) in workspace.sources.iter().zip(&workspace.tables.tabs) {
            let key = source.stable_key();
            if let Some(view) = self.states.get(&key) {
                if view.is_default() {
                    saved.remove(&key);
                } else {
                    saved.insert(key, view.to_saved(table));
                }
            }
        }
        saved
    }

    /// Replaces all per-source state with a session's. Each entry is checked
    /// against its table when that source is next shown.
    pub(crate) fn restore(&mut self, filters: BTreeMap<String, TableFilters>) {
        self.states.clear();
        self.restored = filters;
        self.cache_key = None;
        self.text_key.clear();
        self.selection = None;
        self.notice = None;
    }

    fn take_view(&mut self, key: &str, table: &Table) -> RowView {
        if let Some(view) = self.states.remove(key) {
            return view;
        }
        match self.restored.remove(key) {
            Some(saved) => RowView::from_saved(&saved, table),
            None => RowView::default(),
        }
    }

    fn show_view(
        &mut self,
        ui: &mut egui::Ui,
        workspace: &Workspace,
        cursor: Option<f64>,
        key: &str,
        view: &mut RowView,
    ) -> Option<f64> {
        let table = &workspace.tables.tabs[self.source];
        let tokens = Tokens::for_dark(theme::is_dark(ui.ctx()));
        let now = ui.input(|input| input.time);
        self.track_focus(ui);
        self.prepare(workspace, view, key);

        let mut actions = Vec::new();
        let chosen = {
            let draw = Draw {
                table,
                view,
                tokens,
                row_count: self.row_count(table),
                now,
            };
            self.toolbar(ui, workspace, draw, &mut actions)
        };
        self.refresh_columns(table);

        let row_count = self.row_count(table);
        let slots = self.slot_total();
        if self
            .selection
            .is_some_and(|selection| !selection.fits(row_count, slots))
        {
            self.selection = None;
        }
        let totals = self
            .selection
            .filter(|selection| !selection.is_single())
            .map(|selection| (selection, self.selection_totals(table, selection)));
        {
            let draw = Draw {
                table,
                view,
                tokens,
                row_count,
                now,
            };
            self.status(ui, draw, totals, &mut actions);
            chips(ui, draw, &mut actions);
        }
        if row_count == 0 && table.data.nrows() > 0 {
            ui.label(
                RichText::new("No rows match the search and filters.").color(tokens.text_muted),
            );
        }
        if self.columns.is_empty() {
            ui.label("No columns match the search.");
        }
        if self.linked_key.is_none() {
            self.follow_cursor(workspace, table, cursor);
        }
        let before = self.selection;
        self.handle_keys(ui, row_count, slots, &mut actions);

        let grid = Grid {
            table,
            view,
            columns: &self.columns,
            rows: self.rows.as_deref(),
            row_count,
            has_index: self.has_index,
            selection: self.selection,
            linked: &self.linked,
            tokens,
            search: &self.search,
            scroll_to: self.scroll_to.take(),
            reveal: self.reveal,
            offset: self.offset,
            height: ui.available_height().max(80.0),
        };
        let output = show_grid(ui, &grid);
        self.offset = output.offset;
        self.page = output.page;
        if output.revealed {
            self.reveal = None;
        }
        actions.extend(output.actions);

        let mut outcome = self.apply(workspace, table, view, actions);
        if workspace.mode == Mode::Signals && self.selection != before {
            self.table_range = None;
            if let Some(selection) = self.selection {
                let (first, last) = selection.rows();
                if first != last {
                    if let Some(values) = self
                        .x_column
                        .and_then(|i| numeric_values(&table.data.column(i).data))
                    {
                        let shift = self.shift(workspace);
                        let mut lo = f64::INFINITY;
                        let mut hi = f64::NEG_INFINITY;
                        for position in first..=last {
                            let x = values[raw_row(self.rows.as_deref(), position)] + shift;
                            if x.is_finite() {
                                lo = lo.min(x);
                                hi = hi.max(x);
                            }
                        }
                        if lo <= hi {
                            self.table_range = Some([lo, hi]);
                            outcome.x = Some(hi);
                        }
                    }
                }
            }
        }
        if let Some(clip) = outcome.clip {
            if let Some(text) = clip.text {
                ui.ctx().copy_text(text);
            }
            self.notice = Some((clip.notice, now));
        }
        if chosen != self.source {
            self.source = chosen;
            ui.ctx().request_repaint();
        }
        outcome.x
    }

    /// Keyboard shortcuts act on the grid after a click inside the view.
    fn track_focus(&mut self, ui: &egui::Ui) {
        if !ui.input(|input| input.pointer.any_pressed()) {
            return;
        }
        if let Some(position) = ui.input(|input| input.pointer.interact_pos()) {
            if ui.ctx().layer_id_at(position) == Some(ui.layer_id()) {
                self.focused = ui.max_rect().contains(position);
            }
        }
    }

    /// Brings the caches in line with the data and the view, without drawing.
    fn prepare(&mut self, workspace: &Workspace, view: &mut RowView, key: &str) {
        let table = &workspace.tables.tabs[self.source];
        let data_key = (workspace.data_revision, self.source, table.identity());
        let data_changed = self.cache_key != Some(data_key);
        if data_changed {
            view.reconcile(table);
            self.pool = table.mask.as_ref().map_or(table.data.nrows(), |mask| {
                mask.iter()
                    .take(table.data.nrows())
                    .filter(|&&keep| keep)
                    .count()
            });
            self.generated_index = is_generated_index(table);
            self.selection = None;
            self.totals = None;
            self.reveal = None;
            self.scroll_to = None;
            self.built = None;
            self.cached_search = None;
            self.cache_key = Some(data_key);
            self.states.retain(|state_key, _| {
                workspace
                    .sources
                    .iter()
                    .any(|source| source.stable_key() == *state_key)
            });
        }
        if data_changed || self.cached_x_key != workspace.x_key {
            self.locate_x(workspace, table);
            self.cached_x_key.clone_from(&workspace.x_key);
        }
        if self.text_key != key {
            self.query_text.clone_from(&view.query);
            self.text_key = key.to_owned();
        }
        self.rebuild_rows(table, view, data_key);
    }

    fn locate_x(&mut self, workspace: &Workspace, table: &Table) {
        self.x_column = workspace.x_key.as_ref().and_then(|key| {
            table.data.columns().iter().position(|column| {
                clean_col(&column.name) == *key && (column.is_float() || column.is_datetime())
            })
        });
        self.linked_key = None;
        self.origin = self
            .x_column
            .and_then(|index| numeric_values(&table.data.column(index).data))
            .and_then(|values| values.iter().copied().find(|value| value.is_finite()))
            .unwrap_or(0.0);
        self.x_index = None;
        self.last_cursor = None;
    }

    /// Recomputes the visible rows when the data, the filters or the sort
    /// changed. Typing more of a search narrows the previous result instead
    /// of scanning the table again. A selection of one row stays on that row.
    fn rebuild_rows(&mut self, table: &Table, view: &RowView, data_key: DataKey) {
        let current = (data_key, view.spec_rev, view.query_rev);
        if self
            .built
            .as_ref()
            .is_some_and(|built| (built.data, built.spec_rev, built.query_rev) == current)
        {
            return;
        }
        let previous = self.built.take();
        let same_data = previous
            .as_ref()
            .is_some_and(|built| built.data == data_key);
        let refined = previous.as_ref().is_some_and(|built| {
            built.data == data_key
                && built.spec_rev == view.spec_rev
                && view.query.starts_with(&built.query)
                && !search_words(&view.query).is_empty()
        });
        let remembered = self.remember_row();
        self.rows = if refined {
            Some(search_rows(table, view, self.rows.as_deref()))
        } else {
            visible_rows(table, view)
        };
        self.built = Some(Built {
            data: data_key,
            spec_rev: view.spec_rev,
            query_rev: view.query_rev,
            query: view.query.clone(),
        });
        self.rows_gen += 1;
        self.x_index = None;
        self.totals = None;
        self.selection = remembered.and_then(|(raw, anchor, end)| {
            position_of(self.rows.as_deref(), table.data.nrows(), raw).map(|position| Selection {
                anchor: (position, anchor),
                end: (position, end),
            })
        });
        self.scroll_to = if let Some(selection) = self.selection {
            Some((selection.end.0, Some(egui::Align::Center)))
        } else if same_data {
            Some((0, Some(egui::Align::Min)))
        } else {
            None
        };
    }

    /// Source row and slots of a one-row selection, to find it again after
    /// the rows are reordered or filtered.
    fn remember_row(&self) -> Option<(usize, usize, usize)> {
        let selection = self.selection?;
        if selection.anchor.0 != selection.end.0 {
            return None;
        }
        let rows = self.rows.as_deref();
        let count = self.row_count_hint();
        (selection.end.0 < count).then(|| {
            (
                raw_row(rows, selection.end.0),
                selection.anchor.1,
                selection.end.1,
            )
        })
    }

    /// Visible row count of the current map, without needing the table.
    fn row_count_hint(&self) -> usize {
        self.rows.as_ref().map_or(usize::MAX, Vec::len)
    }

    fn row_count(&self, table: &Table) -> usize {
        self.rows.as_ref().map_or(table.data.nrows(), Vec::len)
    }

    fn slot_total(&self) -> usize {
        self.columns.len() + usize::from(!self.has_index)
    }

    /// The columns shown, after the column finder, and whether the first of
    /// them stands in for the row number.
    fn refresh_columns(&mut self, table: &Table) {
        if self.cached_search.as_deref() != Some(self.search.as_str()) {
            let query = self.search.trim().to_lowercase();
            self.columns = table
                .data
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, column)| {
                    query.is_empty() || column.name.to_lowercase().contains(&query)
                })
                .map(|(index, _)| index)
                .collect();
            self.cached_search = Some(self.search.clone());
            self.selection = None;
            self.totals = None;
        }
        self.has_index = self.columns.contains(&0)
            && table
                .data
                .columns()
                .first()
                .is_some_and(|column| crate::selection::is_index(&column.name));
    }

    fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        workspace: &Workspace,
        draw: Draw<'_>,
        actions: &mut Vec<Action>,
    ) -> usize {
        let Draw {
            table, view, now, ..
        } = draw;
        let mut chosen = self.source;
        let mut submitted = false;
        ui.horizontal_wrapped(|ui| {
            if workspace.sources.len() > 1 {
                let label = workspace
                    .sources
                    .get(self.source)
                    .map(|source| source.name.as_str())
                    .unwrap_or("Table");
                egui::ComboBox::from_id_salt("table-source")
                    .selected_text(label)
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        for (index, source) in workspace.sources.iter().enumerate() {
                            ui.selectable_value(&mut chosen, index, &source.name);
                        }
                    });
            }
            ui.allocate_ui(egui::vec2(250.0, 30.0), |ui| {
                let response = widgets::search_field(ui, &mut self.query_text, "Find rows…");
                if response.changed() {
                    self.typed_at = now;
                }
                submitted =
                    response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            });
            let mut scope = view.search_column;
            let scope_label = scope
                .and_then(|column| table.data.columns().get(column))
                .map_or("All columns", |column| column.name.as_str());
            egui::ComboBox::from_id_salt("table-search-scope")
                .selected_text(scope_label)
                .width(150.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut scope, None, "All columns");
                    for (index, column) in table.data.columns().iter().enumerate() {
                        ui.selectable_value(&mut scope, Some(index), &column.name);
                    }
                });
            if scope != view.search_column {
                actions.push(Action::SetScope(scope));
            }
            ui.allocate_ui(
                egui::vec2(ui.available_width().clamp(170.0, 240.0), 30.0),
                |ui| {
                    widgets::search_field(ui, &mut self.search, "Find a column…");
                },
            );
        });
        if self.query_text != view.query {
            let searched = if view.search_column.is_some() {
                1
            } else {
                table.data.ncols()
            };
            let wait = if table.data.nrows().saturating_mul(searched) > SLOW_SEARCH_CELLS {
                SEARCH_PAUSE
            } else {
                0.0
            };
            let elapsed = now - self.typed_at;
            if submitted || elapsed >= wait {
                actions.push(Action::SetQuery(self.query_text.clone()));
            } else {
                ui.ctx()
                    .request_repaint_after(Duration::from_secs_f64(wait - elapsed));
            }
        }
        chosen
    }

    fn status(
        &mut self,
        ui: &mut egui::Ui,
        draw: Draw<'_>,
        totals: Option<(Selection, Totals)>,
        actions: &mut Vec<Action>,
    ) {
        let Draw {
            table,
            view,
            tokens,
            row_count,
            now,
        } = draw;
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, at)| now - *at >= NOTICE_SECONDS)
        {
            self.notice = None;
        }
        let rows = if view.is_filtering() {
            format!(
                "{} of {} {}",
                count(row_count),
                count(self.pool),
                plural(self.pool, "row", "rows")
            )
        } else {
            format!("{} {}", count(row_count), plural(row_count, "row", "rows"))
        };
        let summary = format!(
            "{rows}  ·  {} of {} {}",
            count(self.columns.len()),
            count(table.data.ncols()),
            plural(table.data.ncols(), "column", "columns")
        );
        let selection = self.selection;
        let hidden = view.hidden.len();
        let gutter_synthetic = !self.has_index;
        ui.horizontal(|ui| {
            ui.label(RichText::new(summary).size(11.5).color(tokens.text_muted));
            if let Some((selection, totals)) = totals {
                let columns = selection.slot_count()
                    - usize::from(gutter_synthetic && selection.slots().0 == 0);
                let text = totals_text(selection, columns.max(1), totals);
                let response = ui
                    .add(
                        egui::Label::new(
                            RichText::new(text.as_str()).size(11.5).color(tokens.accent),
                        )
                        .sense(egui::Sense::click())
                        .selectable(false),
                    )
                    .on_hover_text("Click to copy these totals");
                if response.clicked() {
                    actions.push(Action::CopyText {
                        text,
                        notice: "Copied totals".to_owned(),
                    });
                }
            }
            if let Some((text, at)) = &self.notice {
                ui.label(
                    RichText::new(text.as_str())
                        .size(11.5)
                        .color(tokens.success),
                );
                ui.ctx().request_repaint_after(Duration::from_secs_f64(
                    (NOTICE_SECONDS - (now - *at)).max(0.05),
                ));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let button = |text: &str| {
                    egui::Button::new(RichText::new(text).size(12.0))
                        .min_size(egui::vec2(0.0, 24.0))
                };
                if !view.is_default()
                    && ui
                        .add(button("Reset view"))
                        .on_hover_text("Clear the search, sort, filters and hidden rows")
                        .clicked()
                {
                    actions.push(Action::ResetView);
                }
                if hidden > 0
                    && ui
                        .add(button(&format!("Restore {} hidden", count(hidden))))
                        .on_hover_text("Show the hidden rows again")
                        .clicked()
                {
                    actions.push(Action::RestoreHidden);
                }
                let label = match selection {
                    Some(selection) => format!(
                        "Hide {} {}",
                        count(selection.row_count()),
                        plural(selection.row_count(), "row", "rows")
                    ),
                    None => "Hide rows".to_owned(),
                };
                if ui
                    .add_enabled(selection.is_some(), button(&label))
                    .on_hover_text(
                        "Hide the selected rows from this view. The data is not changed; \
                         restore them any time.",
                    )
                    .clicked()
                {
                    if let Some(selection) = selection {
                        actions.push(Action::Hide(selection));
                    }
                }
                ui.menu_button(RichText::new("Copy").size(12.0), |ui| {
                    ui.set_min_width(220.0);
                    if ui
                        .add_enabled(
                            selection.is_some(),
                            egui::Button::new("Copy selection").shortcut_text("Ctrl+C"),
                        )
                        .clicked()
                    {
                        if let Some(selection) = selection {
                            actions.push(Action::Copy {
                                selection,
                                headers: false,
                            });
                        }
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            selection.is_some(),
                            egui::Button::new("Copy selection with headers"),
                        )
                        .clicked()
                    {
                        if let Some(selection) = selection {
                            actions.push(Action::Copy {
                                selection,
                                headers: true,
                            });
                        }
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Copy view").clicked() {
                        actions.push(Action::CopyView);
                        ui.close();
                    }
                })
                .response
                .on_hover_text(
                    "Copy cells for a spreadsheet. “Copy view” takes every visible row.",
                );
            });
        });
    }

    fn handle_keys(
        &mut self,
        ui: &egui::Ui,
        row_count: usize,
        slots: usize,
        actions: &mut Vec<Action>,
    ) {
        if !self.focused || row_count == 0 || ui.ctx().text_edit_focused() {
            return;
        }
        let has_selection = self.selection.is_some();
        let (copy, select_all, escape, moves) = ui.input_mut(|input| {
            let copy = has_selection
                && input
                    .events
                    .iter()
                    .any(|event| matches!(event, egui::Event::Copy));
            if copy {
                input
                    .events
                    .retain(|event| !matches!(event, egui::Event::Copy));
            }
            let select_all = input.consume_key(egui::Modifiers::COMMAND, egui::Key::A);
            let escape =
                has_selection && input.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
            let mut moves = Vec::new();
            for (key, plain, jump) in NAV_KEYS {
                for (modifiers, extend, nav) in [
                    (
                        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                        true,
                        jump,
                    ),
                    (egui::Modifiers::COMMAND, false, jump),
                    (egui::Modifiers::SHIFT, true, plain),
                    (egui::Modifiers::NONE, false, plain),
                ] {
                    for _ in 0..input.count_and_consume_key(modifiers, key) {
                        moves.push((nav, extend));
                    }
                }
            }
            (copy, select_all, escape, moves)
        });
        if copy {
            if let Some(selection) = self.selection {
                actions.push(Action::Copy {
                    selection,
                    headers: false,
                });
            }
        }
        if select_all {
            actions.push(Action::SelectAll);
        }
        if escape {
            actions.push(Action::Clear);
        }
        if moves.is_empty() {
            return;
        }
        // The first key without a selection only selects the starting cell.
        let mut skip = self.selection.is_none();
        let mut selection = self
            .selection
            .unwrap_or_else(|| Selection::cell(0, 1.min(slots.saturating_sub(1))));
        let mut moved_row = false;
        for (nav, extend) in moves {
            if std::mem::take(&mut skip) {
                continue;
            }
            let before = selection.end.0;
            selection = navigate(selection, nav, row_count, slots, self.page.max(1), extend);
            moved_row = !extend && selection.end.0 != before;
        }
        self.selection = Some(selection);
        self.reveal = Some(selection.end);
        self.scroll_to = Some((selection.end.0, None));
        if moved_row {
            actions.push(Action::Follow(selection.end.0));
        }
    }

    /// The chart cursor selects the nearest visible row and scrolls to it.
    fn follow_cursor(&mut self, workspace: &Workspace, table: &Table, cursor: Option<f64>) {
        if workspace.mode != Mode::Signals {
            self.last_cursor = None;
            return;
        }
        let Some(source) = workspace.sources.get(self.source) else {
            return;
        };
        let x_values = self
            .x_column
            .and_then(|index| numeric_values(&table.data.column(index).data));
        let (Some(cursor), Some(x_values)) = (cursor.filter(|value| value.is_finite()), x_values)
        else {
            self.last_cursor = None;
            return;
        };
        let shift = source.offset - if source.align_start { self.origin } else { 0.0 };
        let key = (cursor.to_bits(), shift.to_bits());
        if self.last_cursor == Some(key) {
            return;
        }
        self.last_cursor = Some(key);
        let position = self.nearest_position(x_values, cursor - shift);
        let last_slot = self.slot_total().saturating_sub(1);
        self.selection = position.map(|position| Selection::row(position, last_slot));
        self.scroll_to = position.map(|position| (position, Some(egui::Align::Center)));
        self.reveal = None;
    }

    fn nearest_position(&mut self, values: &[f64], target: f64) -> Option<usize> {
        let rows = self.rows.as_deref();
        let index = self
            .x_index
            .get_or_insert_with(|| build_x_index(values, rows));
        nearest(index, rows, values, target)
    }

    /// Plotted X of a visible row, for moving the chart cursor there.
    fn follow(&mut self, workspace: &Workspace, table: &Table, position: usize) -> Option<f64> {
        if workspace.mode != Mode::Signals {
            return None;
        }
        let raw = raw_row(self.rows.as_deref(), position);
        let values = self
            .x_column
            .and_then(|index| numeric_values(&table.data.column(index).data))?;
        let value = values.get(raw).copied().filter(|value| value.is_finite())?;
        let shift = self.shift(workspace);
        let x = value + shift;
        // The chart will report this cursor back; it is already ours.
        self.last_cursor = Some((x.to_bits(), shift.to_bits()));
        Some(x)
    }

    fn apply(
        &mut self,
        workspace: &Workspace,
        table: &Table,
        view: &mut RowView,
        actions: Vec<Action>,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        for action in actions {
            let row_count = self.row_count(table);
            let slots = self.slot_total();
            match action {
                Action::Click {
                    position,
                    slot,
                    shift,
                } => {
                    if position >= row_count || slot >= slots {
                        continue;
                    }
                    let last = slots - 1;
                    let gutter = slot == 0;
                    self.selection = Some(match (shift, self.selection) {
                        (true, Some(current)) if gutter => Selection {
                            anchor: (current.anchor.0, 0),
                            end: (position, last),
                        },
                        (true, Some(current)) => Selection {
                            anchor: current.anchor,
                            end: (position, slot),
                        },
                        _ if gutter => Selection::row(position, last),
                        _ => Selection::cell(position, slot),
                    });
                    self.focused = true;
                    self.reveal = None;
                    if !shift {
                        outcome.x = self.follow(workspace, table, position);
                    }
                }
                Action::Secondary { position, slot } => {
                    if position >= row_count || slot >= slots {
                        continue;
                    }
                    self.selection = Some(match self.selection {
                        Some(current) if current.contains(position, slot) => current,
                        _ if slot == 0 => Selection::row(position, slots - 1),
                        _ => Selection::cell(position, slot),
                    });
                    self.focused = true;
                }
                Action::Follow(position) => {
                    if position < row_count {
                        outcome.x = self.follow(workspace, table, position);
                    }
                }
                Action::SelectAll => {
                    if row_count > 0 {
                        self.selection = Some(Selection {
                            anchor: (0, 0),
                            end: (row_count - 1, slots - 1),
                        });
                    }
                }
                Action::SelectColumn(slot) => {
                    if row_count > 0 && slot < slots {
                        self.selection = Some(Selection {
                            anchor: (0, slot),
                            end: (row_count - 1, slot),
                        });
                    }
                }
                Action::Clear => self.selection = None,
                Action::CycleSort(column) => view.cycle_sort(column),
                Action::SetSort(sort) => view.set_sort(sort),
                Action::SetQuery(text) => view.set_query(&text),
                Action::SetScope(scope) => view.set_scope(scope),
                Action::Keep { column, value } => view.keep(column, value),
                Action::Exclude { column, value } => view.exclude(column, value),
                Action::RemoveExclusion { column, value } => {
                    view.remove_exclusion(column, &value);
                }
                Action::ClearColumn(column) => view.clear_column(column),
                Action::Hide(selection) => {
                    let (first, last) = selection.rows();
                    if last < row_count {
                        match self.rows.as_deref() {
                            None => view.hide_range(first, last + 1),
                            Some(rows) => view.hide_rows(rows[first..=last].to_vec()),
                        }
                    }
                    self.selection = None;
                }
                Action::RestoreHidden => view.restore_hidden(),
                Action::ResetView => {
                    view.reset();
                    self.query_text.clear();
                }
                Action::Copy { selection, headers } => {
                    if selection.fits(row_count, slots) {
                        outcome.clip = Some(self.clip_selection(table, selection, headers));
                    }
                }
                Action::CopyView => outcome.clip = Some(self.clip_view(table, row_count)),
                Action::CopyText { text, notice } => {
                    outcome.clip = Some(Clip {
                        text: Some(text),
                        notice,
                    });
                }
            }
        }
        outcome
    }

    /// Dataframe columns of slots `first..=last`. The generated `Index` is
    /// left out unless it is all that was asked for (`lone_index`).
    fn slot_columns(&self, first: usize, last: usize, lone_index: bool) -> Vec<usize> {
        let offset = usize::from(!self.has_index);
        let mut columns: Vec<usize> = (first..=last)
            .filter_map(|slot| {
                slot.checked_sub(offset)
                    .and_then(|index| self.columns.get(index))
                    .copied()
            })
            .collect();
        if self.generated_index && (!lone_index || columns.len() > 1) {
            columns.retain(|&column| column != 0);
        }
        columns
    }

    fn selection_totals(&mut self, table: &Table, selection: Selection) -> Totals {
        if let Some((cached, generation, totals)) = self.totals {
            if cached == selection && generation == self.rows_gen {
                return totals;
            }
        }
        let (first, last) = selection.rows();
        let (left, right) = selection.slots();
        let columns = self.slot_columns(left, right, false);
        let totals = sum_cells(table, self.rows.as_deref(), first, last, &columns);
        self.totals = Some((selection, self.rows_gen, totals));
        totals
    }

    fn clip_selection(&self, table: &Table, selection: Selection, headers: bool) -> Clip {
        let (first, last) = selection.rows();
        let (left, right) = selection.slots();
        let columns = self.slot_columns(left, right, true);
        let rows = selection.row_count();
        if columns.is_empty() {
            // Only the synthetic row-number column: copy the numbers shown.
            let mut text = String::new();
            for position in first..=last {
                let _ = writeln!(text, "{}", raw_row(self.rows.as_deref(), position) + 1);
            }
            return Clip {
                text: Some(text),
                notice: format!(
                    "Copied {} row {}",
                    count(rows),
                    plural(rows, "number", "numbers")
                ),
            };
        }
        if rows.saturating_mul(columns.len()) > MAX_COPY_CELLS {
            return Clip {
                text: None,
                notice: "Too much to copy at once. Select fewer cells, or use File → Export data."
                    .to_owned(),
            };
        }
        Clip {
            text: Some(tsv(
                table,
                self.rows.as_deref(),
                first,
                last,
                &columns,
                headers,
            )),
            notice: format!(
                "Copied {} {} × {} {}",
                count(rows),
                plural(rows, "row", "rows"),
                count(columns.len()),
                plural(columns.len(), "column", "columns")
            ),
        }
    }

    fn clip_view(&self, table: &Table, row_count: usize) -> Clip {
        let slots = self.slot_total();
        let columns = self.slot_columns(0, slots.saturating_sub(1), true);
        if columns.is_empty() || row_count == 0 {
            return Clip {
                text: None,
                notice: "Nothing to copy".to_owned(),
            };
        }
        if row_count.saturating_mul(columns.len()) > MAX_COPY_CELLS {
            return Clip {
                text: None,
                notice: "Too much to copy at once. Narrow the view, or use File → Export data."
                    .to_owned(),
            };
        }
        Clip {
            text: Some(tsv(
                table,
                self.rows.as_deref(),
                0,
                row_count - 1,
                &columns,
                true,
            )),
            notice: format!(
                "Copied the view: {} {} × {} {}",
                count(row_count),
                plural(row_count, "row", "rows"),
                count(columns.len()),
                plural(columns.len(), "column", "columns")
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// Filter chips and menus
// ---------------------------------------------------------------------------

/// The active exact filters, each removable with one click.
fn chips(ui: &mut egui::Ui, draw: Draw<'_>, actions: &mut Vec<Action>) {
    let Draw {
        table,
        view,
        tokens,
        ..
    } = draw;
    if view.filters.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Filters").size(11.5).color(tokens.text_muted));
        for (&column, filter) in &view.filters {
            let Some(source) = table.data.columns().get(column) else {
                continue;
            };
            let name = shorten(&source.name, LABEL_CHARS);
            match filter {
                ColumnFilter::Keep(value) => {
                    let text = format!(
                        "{name} = {}  ×",
                        shorten(&value.label(&source.data), LABEL_CHARS)
                    );
                    if widgets::chip(ui, &text)
                        .on_hover_text("Click to remove this filter")
                        .clicked()
                    {
                        actions.push(Action::ClearColumn(column));
                    }
                }
                ColumnFilter::Exclude(values) => {
                    for value in values {
                        let text = format!(
                            "{name} ≠ {}  ×",
                            shorten(&value.label(&source.data), LABEL_CHARS)
                        );
                        if widgets::chip(ui, &text)
                            .on_hover_text("Click to show these rows again")
                            .clicked()
                        {
                            actions.push(Action::RemoveExclusion {
                                column,
                                value: value.clone(),
                            });
                        }
                    }
                }
            }
        }
    });
}

fn header_menu(
    ui: &mut egui::Ui,
    column: usize,
    slot: usize,
    name: &str,
    view: &RowView,
    actions: &mut Vec<Action>,
) {
    let sort = view.sort.filter(|sort| sort.column == column);
    if ui
        .selectable_label(
            matches!(sort, Some(sort) if !sort.descending),
            "Sort ascending",
        )
        .clicked()
    {
        actions.push(Action::SetSort(Some(Sort {
            column,
            descending: false,
        })));
        ui.close();
    }
    if ui
        .selectable_label(
            matches!(sort, Some(sort) if sort.descending),
            "Sort descending",
        )
        .clicked()
    {
        actions.push(Action::SetSort(Some(Sort {
            column,
            descending: true,
        })));
        ui.close();
    }
    if view.sort.is_some() && ui.button("Clear sort").clicked() {
        actions.push(Action::SetSort(None));
        ui.close();
    }
    ui.separator();
    if ui.button("Select column").clicked() {
        actions.push(Action::SelectColumn(slot));
        ui.close();
    }
    if ui.button("Copy column name").clicked() {
        actions.push(Action::CopyText {
            text: name.to_owned(),
            notice: "Copied column name".to_owned(),
        });
        ui.close();
    }
    ui.separator();
    if ui.button("Only missing values").clicked() {
        actions.push(Action::Keep {
            column,
            value: Value::Missing,
        });
        ui.close();
    }
    if ui.button("Hide missing values").clicked() {
        actions.push(Action::Exclude {
            column,
            value: Value::Missing,
        });
        ui.close();
    }
    if view.filters.contains_key(&column) && ui.button("Clear filters on this column").clicked() {
        actions.push(Action::ClearColumn(column));
        ui.close();
    }
}

#[derive(Clone, Copy)]
struct CellMenu<'a> {
    table: &'a Table,
    /// Dataframe column, or `None` for the synthetic row-number column.
    column: Option<usize>,
    raw: usize,
    /// What copy and hide act on: the selection when the cell is inside it,
    /// otherwise the cell (or its row, for the row-number column).
    target: Selection,
}

fn cell_menu(ui: &mut egui::Ui, menu: CellMenu<'_>, actions: &mut Vec<Action>) {
    let CellMenu {
        table,
        column,
        raw,
        target,
    } = menu;
    if let Some(column) = column {
        let data = &table.data.column(column).data;
        if ui.button("Copy exact value").clicked() {
            actions.push(Action::CopyText {
                text: exact_text(data, raw),
                notice: "Copied value".to_owned(),
            });
            ui.close();
        }
    }
    if !target.is_single() {
        if ui
            .add(egui::Button::new("Copy selection").shortcut_text("Ctrl+C"))
            .clicked()
        {
            actions.push(Action::Copy {
                selection: target,
                headers: false,
            });
            ui.close();
        }
        if ui.button("Copy selection with headers").clicked() {
            actions.push(Action::Copy {
                selection: target,
                headers: true,
            });
            ui.close();
        }
    }
    if let Some(column) = column {
        let data = &table.data.column(column).data;
        let value = Value::of(data, raw);
        let label = shorten(&value.label(data), 28);
        ui.separator();
        if ui.button(format!("Keep only {label}")).clicked() {
            actions.push(Action::Keep {
                column,
                value: value.clone(),
            });
            ui.close();
        }
        if ui.button(format!("Exclude {label}")).clicked() {
            actions.push(Action::Exclude { column, value });
            ui.close();
        }
    }
    ui.separator();
    let rows = target.row_count();
    if ui
        .button(format!(
            "Hide {} {}",
            count(rows),
            plural(rows, "row", "rows")
        ))
        .clicked()
    {
        actions.push(Action::Hide(target));
        ui.close();
    }
}

// ---------------------------------------------------------------------------
// The grid
// ---------------------------------------------------------------------------

struct Grid<'a> {
    table: &'a Table,
    view: &'a RowView,
    columns: &'a [usize],
    rows: Option<&'a [usize]>,
    row_count: usize,
    has_index: bool,
    selection: Option<Selection>,
    linked: &'a LinkedRows,
    tokens: Tokens,
    /// Column finder text; a different finder means different columns.
    search: &'a str,
    scroll_to: Option<(usize, Option<egui::Align>)>,
    reveal: Option<(usize, usize)>,
    offset: egui::Vec2,
    height: f32,
}

struct GridOutput {
    actions: Vec<Action>,
    offset: egui::Vec2,
    page: usize,
    revealed: bool,
}

fn paint_cell(ui: &mut egui::Ui, tokens: &Tokens, data: &ColumnData, row: usize, active: bool) {
    if active {
        ui.painter().rect_stroke(
            ui.max_rect(),
            0.0,
            ui.visuals().selection.stroke,
            egui::StrokeKind::Inside,
        );
    }
    let missing = |ui: &mut egui::Ui, text: &str| {
        ui.add(egui::Label::new(RichText::new(text).color(tokens.text_muted)).selectable(false))
            .on_hover_text("Missing value");
    };
    match data {
        ColumnData::Float(values) => {
            let value = values[row];
            if value.is_nan() {
                missing(ui, "—");
            } else {
                ui.add(egui::Label::new(format_float(value)).selectable(false));
            }
        }
        ColumnData::DateTime(values) => {
            let value = values[row];
            if value.is_finite() {
                ui.add(egui::Label::new(format_datetime(value)).selectable(false));
            } else {
                missing(ui, "NaT");
            }
        }
        ColumnData::Str(values) => {
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let value = values[row].as_str();
                if value.trim().is_empty() {
                    missing(ui, "—");
                } else {
                    ui.add(egui::Label::new(value).truncate().selectable(false))
                        .on_hover_text(value);
                }
            });
        }
    }
}

/// Draws the header and the visible rows. Middle-drag pans both axes;
/// Shift+wheel scrolls sideways through the horizontal scroll area.
fn show_grid(ui: &mut egui::Ui, grid: &Grid<'_>) -> GridOutput {
    let table = grid.table;
    let view = grid.view;
    let tokens = grid.tokens;
    let has_index = grid.has_index;
    let columns = grid.columns;
    let rows = grid.rows;
    let selection = grid.selection;
    let last_slot = (columns.len() + usize::from(!has_index)).saturating_sub(1);
    let area = ui.available_rect_before_wrap();
    let shift = ui.input(|input| input.modifiers.shift);
    let pan = ui.input(|input| {
        (input.pointer.middle_down()
            && input
                .pointer
                .press_origin()
                .is_some_and(|origin| area.contains(origin)))
        .then(|| input.pointer.delta())
    });
    if pan.is_some() {
        ui.set_cursor_icon(egui::CursorIcon::Grabbing);
    }
    let mut actions: Vec<Action> = Vec::new();
    let mut revealed: Option<egui::Rect> = None;
    let mut scroll = egui::ScrollArea::horizontal().id_salt("table-horizontal");
    if let Some(delta) = pan {
        scroll = scroll.horizontal_scroll_offset((grid.offset.x - delta.x).max(0.0));
    }
    let output = scroll.show(ui, |ui| {
        let mut builder = TableBuilder::new(ui)
            .id_salt(("data-table", table.identity(), grid.search))
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .min_scrolled_height(0.0)
            .max_scroll_height(grid.height)
            .cell_layout(egui::Layout::right_to_left(egui::Align::Center));
        if !has_index {
            builder = builder.column(Column::initial(64.0).at_least(50.0).clip(true));
        }
        for &index in columns {
            let width = match table.data.column(index).data {
                ColumnData::DateTime(_) => 190.0,
                ColumnData::Str(_) => 150.0,
                ColumnData::Float(_)
                    if crate::selection::is_index(&table.data.column(index).name) =>
                {
                    70.0
                }
                ColumnData::Float(_) => 130.0,
            };
            builder = builder.column(Column::initial(width).at_least(56.0).clip(true));
        }
        if let Some(delta) = pan {
            builder = builder.vertical_scroll_offset((grid.offset.y - delta.y).max(0.0));
        } else if let Some((row, align)) = grid.scroll_to {
            builder = builder.scroll_to_row(row, align);
        }
        let body = builder
            .header(HEADER_HEIGHT, |mut header| {
                if !has_index {
                    let (_, response) = header.col(|ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Row").size(11.5).color(tokens.text_muted),
                            )
                            .selectable(false),
                        );
                    });
                    if response.clicked() {
                        actions.push(Action::SelectAll);
                    }
                    response.on_hover_text("Click to select every row");
                }
                for (offset, &index) in columns.iter().enumerate() {
                    let slot = offset + usize::from(!has_index);
                    let name = &table.data.column(index).name;
                    let (label, unit) = dv_core::units::split_name_unit(name);
                    let sort = view.sort.filter(|sort| sort.column == index);
                    let filtered = view.filters.contains_key(&index);
                    let (_, response) = header.col(|ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                            let text = match sort {
                                Some(sort) if sort.descending => format!("↓ {label}"),
                                Some(_) => format!("↑ {label}"),
                                None => label.clone(),
                            };
                            let color = if sort.is_some() || filtered {
                                tokens.accent
                            } else {
                                tokens.text
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(text)
                                        .size(12.0)
                                        .family(theme::semibold())
                                        .color(color),
                                )
                                .truncate()
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if unit.is_empty() {
                                        " ".to_owned()
                                    } else {
                                        dv_core::units::parse_unit(&unit).symbol
                                    })
                                    .size(11.0)
                                    .color(tokens.text_muted),
                                )
                                .selectable(false),
                            );
                        });
                    });
                    if response.clicked() {
                        actions.push(Action::CycleSort(index));
                    }
                    response
                        .context_menu(|ui| header_menu(ui, index, slot, name, view, &mut actions));
                    response.on_hover_text(format!(
                        "{name}\nClick to sort · right-click for filters and copy"
                    ));
                }
            })
            .body(|body| {
                body.rows(ROW_HEIGHT, grid.row_count, |mut row| {
                    let position = row.index();
                    let raw = raw_row(rows, position);
                    let linked = selection.is_none() && grid.linked.contains(position);
                    let mut slot = 0;
                    if !has_index {
                        row.set_selected(
                            linked || selection.is_some_and(|s| s.contains(position, slot)),
                        );
                        let active = selection.is_some_and(|s| s.end == (position, slot));
                        let (_, response) = row.col(|ui| {
                            if active {
                                ui.painter().rect_stroke(
                                    ui.max_rect(),
                                    0.0,
                                    ui.visuals().selection.stroke,
                                    egui::StrokeKind::Inside,
                                );
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(count(raw + 1)).color(tokens.text_muted),
                                )
                                .selectable(false),
                            );
                        });
                        cell_events(
                            &response,
                            position,
                            slot,
                            shift,
                            raw,
                            None,
                            table,
                            selection,
                            last_slot,
                            grid.reveal,
                            &mut revealed,
                            &mut actions,
                        );
                        slot += 1;
                    }
                    for &index in columns {
                        row.set_selected(
                            linked || selection.is_some_and(|s| s.contains(position, slot)),
                        );
                        let active = selection.is_some_and(|s| s.end == (position, slot));
                        let data = &table.data.column(index).data;
                        let (_, response) =
                            row.col(|ui| paint_cell(ui, &tokens, data, raw, active));
                        cell_events(
                            &response,
                            position,
                            slot,
                            shift,
                            raw,
                            Some(index),
                            table,
                            selection,
                            last_slot,
                            grid.reveal,
                            &mut revealed,
                            &mut actions,
                        );
                        slot += 1;
                    }
                });
            });
        if let Some(rect) = revealed {
            ui.scroll_to_rect(rect, None);
        }
        body
    });
    let body = output.inner;
    let pitch = ROW_HEIGHT + ui.spacing().item_spacing.y;
    let page = ((body.inner_rect.height() / pitch).floor() as usize)
        .saturating_sub(1)
        .max(1);
    GridOutput {
        actions,
        offset: egui::vec2(
            output.state.clamped_offset().x,
            body.state.clamped_offset().y,
        ),
        page,
        revealed: revealed.is_some(),
    }
}

/// Clicks, right-clicks, the context menu and keyboard reveal of one cell.
#[allow(clippy::too_many_arguments)]
fn cell_events(
    response: &egui::Response,
    position: usize,
    slot: usize,
    shift: bool,
    raw: usize,
    column: Option<usize>,
    table: &Table,
    selection: Option<Selection>,
    last_slot: usize,
    reveal: Option<(usize, usize)>,
    revealed: &mut Option<egui::Rect>,
    actions: &mut Vec<Action>,
) {
    if response.clicked() {
        actions.push(Action::Click {
            position,
            slot,
            shift,
        });
    } else if response.secondary_clicked() {
        actions.push(Action::Secondary { position, slot });
    }
    if reveal == Some((position, slot)) {
        *revealed = Some(response.rect);
    }
    response.context_menu(|ui| {
        let target = match selection {
            Some(current) if current.contains(position, slot) => current,
            _ if slot == 0 => Selection::row(position, last_slot),
            _ => Selection::cell(position, slot),
        };
        cell_menu(
            ui,
            CellMenu {
                table,
                column,
                raw,
                target,
            },
            actions,
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Source;
    use dv_core::{Column as DvColumn, DataFrame};

    fn table(columns: Vec<DvColumn>) -> Table {
        Table::from_df(DataFrame::from_columns(columns).unwrap(), "test")
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// Columns: 0 Index, 1 Value, 2 Label. Five source rows.
    fn sample() -> Table {
        table(vec![
            DvColumn::float("Value", vec![30.0, 10.0, 20.0, f64::NAN, 10.0]),
            DvColumn::string("Label", strings(&["alpha", "Beta", "alpha", "", "gamma"])),
        ])
    }

    fn rows(table: &Table, setup: impl FnOnce(&mut RowView)) -> Vec<usize> {
        let mut view = RowView::default();
        setup(&mut view);
        visible_rows(table, &view).unwrap_or_else(|| (0..table.data.nrows()).collect())
    }

    fn ascending(column: usize) -> Option<Sort> {
        Some(Sort {
            column,
            descending: false,
        })
    }

    fn descending(column: usize) -> Option<Sort> {
        Some(Sort {
            column,
            descending: true,
        })
    }

    struct Harness {
        workspace: Workspace,
        state: TableView,
        view: RowView,
    }

    impl Harness {
        fn new(table: Table) -> Self {
            let mut workspace = Workspace::new(false);
            workspace.tables.tabs.push(table);
            workspace.sources.push(Source {
                path: "run.csv".into(),
                name: "run".into(),
                ..Default::default()
            });
            let mut harness = Self {
                workspace,
                state: TableView::default(),
                view: RowView::default(),
            };
            harness.refresh();
            harness
        }

        fn table(&self) -> &Table {
            &self.workspace.tables.tabs[0]
        }

        fn refresh(&mut self) {
            self.state.prepare(&self.workspace, &mut self.view, "run");
            self.state.refresh_columns(&self.workspace.tables.tabs[0]);
        }

        fn rows(&self) -> Vec<usize> {
            self.state
                .rows
                .clone()
                .unwrap_or_else(|| (0..self.table().data.nrows()).collect())
        }

        fn apply(&mut self, actions: Vec<Action>) -> Outcome {
            let outcome = self.state.apply(
                &self.workspace,
                &self.workspace.tables.tabs[0],
                &mut self.view,
                actions,
            );
            self.refresh();
            outcome
        }

        fn commit(&mut self) {
            let key = self.workspace.sources[0].stable_key();
            self.state.states.insert(key, self.view.clone());
        }
    }

    #[test]
    fn keep_replaces_and_exclusions_accumulate_per_column() {
        let t = sample();
        assert_eq!(rows(&t, |_| {}), [0, 1, 2, 3, 4]);
        assert_eq!(rows(&t, |v| v.keep(2, Value::Text("alpha".into()))), [0, 2]);
        assert_eq!(
            rows(&t, |v| {
                v.exclude(1, Value::Number(10.0));
                v.exclude(1, Value::Number(30.0));
                v.exclude(1, Value::Number(30.0));
            }),
            [2, 3]
        );
        // Keeping after excluding replaces the exclusions, and the other way round.
        assert_eq!(
            rows(&t, |v| {
                v.exclude(1, Value::Number(10.0));
                v.keep(1, Value::Number(30.0));
            }),
            [0]
        );
        assert_eq!(
            rows(&t, |v| {
                v.keep(1, Value::Number(30.0));
                v.exclude(1, Value::Number(10.0));
            }),
            [0, 2, 3]
        );
        // Different columns combine.
        assert_eq!(
            rows(&t, |v| {
                v.keep(2, Value::Text("alpha".into()));
                v.exclude(1, Value::Number(30.0));
            }),
            [2]
        );
        // Removing the last excluded value removes the column filter.
        let mut view = RowView::default();
        view.exclude(1, Value::Number(10.0));
        view.remove_exclusion(1, &Value::Number(10.0));
        assert!(view.filters.is_empty());
    }

    #[test]
    fn missing_values_filter_as_one_group() {
        let t = sample();
        assert_eq!(rows(&t, |v| v.keep(1, Value::Missing)), [3]);
        assert_eq!(rows(&t, |v| v.exclude(1, Value::Missing)), [0, 1, 2, 4]);
        assert_eq!(rows(&t, |v| v.keep(2, Value::Missing)), [3]);
        assert_eq!(rows(&t, |v| v.exclude(2, Value::Missing)), [0, 1, 2, 4]);
        // A blank cell and a NaN cell are both "missing" to the exact filter.
        let data = &t.data.column(2).data;
        assert_eq!(Value::of(data, 3), Value::Missing);
        assert_eq!(Value::of(&t.data.column(1).data, 3), Value::Missing);
        assert_eq!(Value::of(data, 1), Value::Text("Beta".into()));
        // Infinity is a value, not missing.
        let inf = ColumnData::Float(vec![f64::INFINITY]);
        assert_eq!(Value::of(&inf, 0), Value::Number(f64::INFINITY));
        assert!(Value::Number(f64::INFINITY).matches(&inf, 0));
    }

    #[test]
    fn sorting_puts_missing_last_both_ways_and_keeps_ties_in_source_order() {
        let t = sample();
        assert_eq!(rows(&t, |v| v.set_sort(ascending(1))), [1, 4, 2, 0, 3]);
        assert_eq!(rows(&t, |v| v.set_sort(descending(1))), [0, 2, 1, 4, 3]);
        // Text sorts without regard to case; blank text is missing.
        assert_eq!(rows(&t, |v| v.set_sort(ascending(2))), [0, 2, 1, 4, 3]);
        assert_eq!(rows(&t, |v| v.set_sort(descending(2))), [4, 1, 0, 2, 3]);
        // Sorting respects a filter and leaves the source untouched.
        assert_eq!(
            rows(&t, |v| {
                v.exclude(2, Value::Missing);
                v.set_sort(descending(1));
            }),
            [0, 2, 1, 4]
        );
    }

    #[test]
    fn cycling_a_header_sorts_ascending_descending_then_restores_the_order() {
        let mut view = RowView::default();
        view.cycle_sort(1);
        assert_eq!(view.sort, ascending(1));
        view.cycle_sort(1);
        assert_eq!(view.sort, descending(1));
        view.cycle_sort(1);
        assert_eq!(view.sort, None);
        view.cycle_sort(1);
        view.cycle_sort(2);
        assert_eq!(view.sort, ascending(2));
    }

    #[test]
    fn row_search_needs_every_word_somewhere_and_ignores_case() {
        let t = sample();
        let find = |query: &str, scope: Option<usize>| {
            rows(&t, |v| {
                v.set_query(query);
                v.set_scope(scope);
            })
        };
        assert_eq!(find("ALPHA", None), [0, 2]);
        assert_eq!(find("alpha 30", None), [0]);
        assert_eq!(find("alpha 30", Some(2)), Vec::<usize>::new());
        assert_eq!(find("  ", None), [0, 1, 2, 3, 4]);
        assert_eq!(find("1", Some(1)), [1, 4]);
        assert_eq!(find("gam", Some(2)), [4]);
        // Missing cells never match, whatever their display text.
        assert_eq!(find("nan", None), Vec::<usize>::new());
        assert_eq!(find("-", Some(1)), Vec::<usize>::new());
        // Search composes with filters and sort.
        assert_eq!(
            rows(&t, |v| {
                v.set_query("alpha");
                v.exclude(1, Value::Number(30.0));
            }),
            [2]
        );
    }

    #[test]
    fn searching_numbers_and_dates_uses_their_shown_text() {
        let t = table(vec![
            DvColumn::float("Value", vec![1.0, f64::INFINITY, -2.5, 1234.5]),
            DvColumn::datetime("Time", vec![0.0, 86_400.0, f64::NAN, 172_800.5]),
        ]);
        let find = |query: &str| rows(&t, |v| v.set_query(query));
        assert_eq!(find("inf"), [1]);
        assert_eq!(find("2.5"), [2]);
        assert_eq!(find("234"), [3]);
        assert_eq!(find("1970-01-02"), [1]);
        assert_eq!(find("00:00:00.500"), [3]);
        // A word with letters cannot be a number or a date.
        assert_eq!(find("x"), Vec::<usize>::new());
    }

    #[test]
    fn narrowing_a_search_matches_scanning_again() {
        let t = sample();
        let mut view = RowView::default();
        view.set_sort(descending(1));
        let mut found = visible_rows(&t, &view);
        let mut typed = String::new();
        for ch in "alpha 3".chars() {
            typed.push(ch);
            view.set_query(&typed);
            found = Some(search_rows(&t, &view, found.as_deref()));
            assert_eq!(found, visible_rows(&t, &view), "after typing {typed:?}");
        }
        assert_eq!(found, Some(vec![0]));
    }

    #[test]
    fn masked_rows_stay_masked_through_everything() {
        let mut t = sample();
        t.mask = Some(vec![true, false, true, true, true]);
        assert_eq!(rows(&t, |_| {}), [0, 2, 3, 4]);
        assert_eq!(
            rows(&t, |v| v.keep(2, Value::Text("Beta".into()))),
            Vec::<usize>::new()
        );
        assert_eq!(rows(&t, |v| v.set_sort(ascending(1))), [4, 2, 0, 3]);
        assert_eq!(rows(&t, |v| v.hide_rows(vec![0])), [2, 3, 4]);
        assert_eq!(rows(&t, |v| v.set_query("beta")), Vec::<usize>::new());
        // A mask shorter than the data masks the rows it does not cover.
        t.mask = Some(vec![true, true]);
        assert_eq!(rows(&t, |_| {}), [0, 1]);
    }

    #[test]
    fn hidden_rows_merge_into_ranges_and_answer_membership() {
        let mut hidden = Hidden::default();
        hidden.add_rows(vec![5, 3, 4, 9, 3]);
        hidden.add_range(7, 9);
        assert_eq!(hidden.ranges(), &[[3, 6], [7, 10]]);
        assert_eq!(hidden.len(), 6);
        assert!(hidden.contains(3) && hidden.contains(5) && hidden.contains(9));
        assert!(!hidden.contains(2) && !hidden.contains(6) && !hidden.contains(10));
        hidden.add_range(6, 7);
        assert_eq!(hidden.ranges(), &[[3, 10]]);
        hidden.add_range(4, 4);
        assert_eq!(hidden.ranges(), &[[3, 10]]);
        let clipped = Hidden::from_ranges([[8, 2], [2, 5], [4, 100], [200, 300]], 10);
        assert_eq!(clipped.ranges(), &[[2, 10]]);
        hidden.clear();
        assert!(hidden.is_empty() && !hidden.contains(3));
    }

    #[test]
    fn hiding_in_a_sorted_view_hides_source_rows_and_is_reversible() {
        let mut h = Harness::new(sample());
        h.view.set_sort(ascending(1));
        h.refresh();
        assert_eq!(h.rows(), [1, 4, 2, 0, 3]);
        h.apply(vec![Action::Hide(Selection {
            anchor: (1, 1),
            end: (0, 2),
        })]);
        assert_eq!(h.rows(), [2, 0, 3]);
        assert_eq!(h.view.hidden.len(), 2);
        // The same source rows stay hidden when the order changes.
        h.view.set_sort(None);
        h.refresh();
        assert_eq!(h.rows(), [0, 2, 3]);
        assert!(h.state.selection.is_none());
        h.apply(vec![Action::RestoreHidden]);
        assert_eq!(h.rows(), [0, 1, 2, 3, 4]);
        // Hiding in an unsorted view needs no row list at all.
        h.apply(vec![Action::Hide(Selection::cell(1, 1))]);
        assert_eq!(h.view.hidden.ranges(), &[[1, 2]]);
        assert!(h.state.rows.is_some());
        h.apply(vec![Action::ResetView]);
        assert!(h.view.is_default());
        assert_eq!(h.rows(), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn clicks_select_cells_and_shift_extends_cells_or_whole_rows() {
        let mut h = Harness::new(sample());
        assert!(h.state.has_index);
        assert_eq!(h.state.slot_total(), 3);
        h.apply(vec![Action::Click {
            position: 1,
            slot: 2,
            shift: false,
        }]);
        assert_eq!(h.state.selection, Some(Selection::cell(1, 2)));
        h.apply(vec![Action::Click {
            position: 3,
            slot: 1,
            shift: true,
        }]);
        assert_eq!(
            h.state.selection,
            Some(Selection {
                anchor: (1, 2),
                end: (3, 1)
            })
        );
        // The row-number column selects whole rows; Shift extends over rows.
        h.apply(vec![Action::Click {
            position: 0,
            slot: 0,
            shift: false,
        }]);
        assert_eq!(h.state.selection, Some(Selection::row(0, 2)));
        h.apply(vec![Action::Click {
            position: 2,
            slot: 0,
            shift: true,
        }]);
        assert_eq!(
            h.state.selection,
            Some(Selection {
                anchor: (0, 0),
                end: (2, 2)
            })
        );
        // Shift-click without a selection starts one; stale positions are ignored.
        h.apply(vec![Action::Clear]);
        h.apply(vec![Action::Click {
            position: 4,
            slot: 1,
            shift: true,
        }]);
        assert_eq!(h.state.selection, Some(Selection::cell(4, 1)));
        h.apply(vec![Action::Click {
            position: 99,
            slot: 1,
            shift: false,
        }]);
        assert_eq!(h.state.selection, Some(Selection::cell(4, 1)));
        h.apply(vec![Action::SelectColumn(2)]);
        assert_eq!(
            h.state.selection,
            Some(Selection {
                anchor: (0, 2),
                end: (4, 2)
            })
        );
        h.apply(vec![Action::SelectAll]);
        assert_eq!(
            h.state.selection,
            Some(Selection {
                anchor: (0, 0),
                end: (4, 2)
            })
        );
    }

    #[test]
    fn right_click_keeps_a_selection_it_lands_in_and_replaces_one_it_misses() {
        let mut h = Harness::new(sample());
        let block = Selection {
            anchor: (0, 1),
            end: (2, 2),
        };
        h.state.selection = Some(block);
        h.apply(vec![Action::Secondary {
            position: 1,
            slot: 1,
        }]);
        assert_eq!(h.state.selection, Some(block));
        h.apply(vec![Action::Secondary {
            position: 4,
            slot: 2,
        }]);
        assert_eq!(h.state.selection, Some(Selection::cell(4, 2)));
        h.apply(vec![Action::Secondary {
            position: 3,
            slot: 0,
        }]);
        assert_eq!(h.state.selection, Some(Selection::row(3, 2)));
    }

    #[test]
    fn a_selected_row_stays_selected_when_the_view_reorders_or_filters() {
        let mut h = Harness::new(sample());
        h.state.selection = Some(Selection::cell(2, 1)); // source row 2
        h.view.set_sort(ascending(1));
        h.refresh();
        // Source row 2 sits at position 2 of [1, 4, 2, 0, 3].
        assert_eq!(h.state.selection, Some(Selection::cell(2, 1)));
        h.view.exclude(1, Value::Number(10.0));
        h.refresh();
        assert_eq!(h.rows(), [2, 0, 3]);
        assert_eq!(h.state.selection, Some(Selection::cell(0, 1)));
        assert_eq!(h.state.scroll_to, Some((0, Some(egui::Align::Center))));
        h.view.exclude(1, Value::Number(20.0));
        h.refresh();
        assert_eq!(h.state.selection, None);
        // A multi-row selection cannot follow a reorder and is dropped.
        h.view.reset();
        h.refresh();
        h.state.selection = Some(Selection {
            anchor: (0, 1),
            end: (2, 1),
        });
        h.view.set_sort(descending(1));
        h.refresh();
        assert_eq!(h.state.selection, None);
    }

    #[test]
    fn keyboard_navigation_clamps_extends_and_pages() {
        let start = Selection::cell(1, 1);
        assert_eq!(
            navigate(start, Nav::Up, 5, 3, 2, false),
            Selection::cell(0, 1)
        );
        assert_eq!(
            navigate(Selection::cell(0, 0), Nav::Up, 5, 3, 2, false),
            Selection::cell(0, 0)
        );
        assert_eq!(
            navigate(start, Nav::Down, 5, 3, 2, true),
            Selection {
                anchor: (1, 1),
                end: (2, 1)
            }
        );
        assert_eq!(
            navigate(Selection::cell(4, 2), Nav::Down, 5, 3, 2, false),
            Selection::cell(4, 2)
        );
        assert_eq!(
            navigate(start, Nav::PageDown, 5, 3, 2, false),
            Selection::cell(3, 1)
        );
        assert_eq!(
            navigate(start, Nav::PageDown, 5, 3, 9, false),
            Selection::cell(4, 1)
        );
        assert_eq!(
            navigate(start, Nav::LastSlot, 5, 3, 2, true),
            Selection {
                anchor: (1, 1),
                end: (1, 2)
            }
        );
        assert_eq!(
            navigate(start, Nav::FirstRow, 5, 3, 2, false),
            Selection::cell(0, 1)
        );
        assert_eq!(
            navigate(start, Nav::LastRow, 5, 3, 2, false),
            Selection::cell(4, 1)
        );
        assert_eq!(
            navigate(Selection::row(2, 2), Nav::Left, 5, 3, 2, false),
            Selection::cell(2, 1)
        );
        // An empty grid cannot underflow.
        assert_eq!(
            navigate(Selection::cell(0, 0), Nav::Down, 0, 0, 1, false),
            Selection::cell(0, 0)
        );
    }

    #[test]
    fn selection_geometry_is_independent_of_the_drag_direction() {
        let selection = Selection {
            anchor: (4, 2),
            end: (1, 0),
        };
        assert_eq!(selection.rows(), (1, 4));
        assert_eq!(selection.slots(), (0, 2));
        assert_eq!(selection.row_count(), 4);
        assert_eq!(selection.slot_count(), 3);
        assert!(selection.contains(1, 0) && selection.contains(4, 2) && selection.contains(2, 1));
        assert!(
            !selection.contains(0, 0) && !selection.contains(5, 1) && !selection.contains(2, 3)
        );
        assert!(selection.fits(5, 3) && !selection.fits(4, 3) && !selection.fits(5, 2));
        assert!(!selection.is_single() && Selection::cell(2, 2).is_single());
    }

    #[test]
    fn totals_count_finite_numbers_only_and_skip_the_generated_index() {
        let mut h = Harness::new(table(vec![
            DvColumn::float("Value", vec![1.0, f64::NAN, 2.0, f64::INFINITY, 3.5]),
            DvColumn::string("Label", strings(&["a", "b", "c", "d", "e"])),
            DvColumn::datetime("Time", vec![0.0, 1.0, 2.0, 3.0, 4.0]),
        ]));
        assert!(h.state.generated_index);
        let all = Selection {
            anchor: (0, 0),
            end: (4, 3),
        };
        let totals = h.state.selection_totals(&h.workspace.tables.tabs[0], all);
        assert_eq!(totals.count, 3);
        assert_eq!(totals.sum, 6.5);
        assert_eq!((totals.min, totals.max), (1.0, 3.5));
        // Only the Index column selected: nothing to total.
        let lone = Selection {
            anchor: (0, 0),
            end: (4, 0),
        };
        let totals = h.state.selection_totals(&h.workspace.tables.tabs[0], lone);
        assert_eq!(totals.count, 0);
        assert_eq!((totals.min, totals.max, totals.sum), (0.0, 0.0, 0.0));
        // A partial column selection follows the view order.
        h.view.set_sort(descending(1));
        h.refresh();
        let top_two = Selection {
            anchor: (0, 1),
            end: (1, 1),
        };
        let totals = h
            .state
            .selection_totals(&h.workspace.tables.tabs[0], top_two);
        assert_eq!(totals.count, 1);
        assert_eq!(totals.sum, 3.5);
        let text = totals_text(
            all,
            3,
            Totals {
                count: 3,
                sum: 6.5,
                min: 1.0,
                max: 3.5,
            },
        );
        assert!(text.starts_with("5 × 3 selected"), "{text}");
        assert!(
            text.contains("3 numbers") && text.contains("sum 6.5"),
            "{text}"
        );
    }

    #[test]
    fn compensated_sums_do_not_lose_small_terms() {
        let mut sum = Sum::default();
        for value in [1e16, 1.0, -1e16] {
            sum.add(value);
        }
        assert_eq!(sum.value(), 1.0);
        let mut sum = Sum::default();
        sum.add(f64::MAX);
        sum.add(f64::MAX);
        assert!(sum.value().is_infinite());
    }

    #[test]
    fn copied_text_is_tab_separated_quoted_and_leaves_missing_numbers_empty() {
        let t = table(vec![
            DvColumn::float("Value", vec![1.5, f64::NAN, 3.0, f64::NEG_INFINITY]),
            DvColumn::string(
                "Note",
                strings(&["plain", "tab\there", "say \"hi\"\nnow", ""]),
            ),
        ]);
        assert_eq!(
            tsv(&t, None, 0, 3, &[1, 2], true),
            "Value\tNote\n1.5\tplain\n\t\"tab\there\"\n3\t\"say \"\"hi\"\"\nnow\"\n-inf\t\n"
        );
        assert_eq!(tsv(&t, Some(&[2, 0]), 0, 1, &[1], false), "3\n1.5\n");
        let mut field = String::new();
        push_field(&mut field, "a\u{a0}b");
        assert_eq!(field, "a\u{a0}b");
        assert_eq!(exact_text(&t.data.column(1).data, 1), "");
        assert_eq!(exact_text(&t.data.column(1).data, 0), "1.5");
        assert_eq!(exact_text(&t.data.column(2).data, 1), "tab\there");
    }

    #[test]
    fn copying_follows_the_view_and_leaves_out_the_generated_index() {
        let mut h = Harness::new(sample());
        h.view.set_sort(descending(1));
        h.refresh();
        assert_eq!(h.rows(), [0, 2, 1, 4, 3]);
        let table = &h.workspace.tables.tabs[0];
        let clip = h.state.clip_selection(
            table,
            Selection {
                anchor: (1, 1),
                end: (2, 2),
            },
            true,
        );
        assert_eq!(clip.text.unwrap(), "Value\tLabel\n20\talpha\n10\tBeta\n");
        assert_eq!(clip.notice, "Copied 2 rows × 2 columns");
        let clip = h.state.clip_selection(table, Selection::row(0, 2), false);
        assert_eq!(clip.text.unwrap(), "30\talpha\n");
        // The Index column is copied when it is all that is selected.
        let clip = h.state.clip_selection(table, Selection::cell(2, 0), false);
        assert_eq!(clip.text.unwrap(), "1\n");
        // The whole view: visible rows in view order, headers first, no Index.
        h.view.exclude(2, Value::Missing);
        h.refresh();
        let outcome = h.apply(vec![Action::CopyView]);
        let clip = outcome.clip.unwrap();
        assert_eq!(
            clip.text.unwrap(),
            "Value\tLabel\n30\talpha\n20\talpha\n10\tBeta\n10\tgamma\n"
        );
        assert!(
            clip.notice.starts_with("Copied the view: 4 rows"),
            "{}",
            clip.notice
        );
    }

    #[test]
    fn copying_respects_the_column_finder_and_the_row_number_column() {
        let mut h = Harness::new(sample());
        h.state.search = "val".into();
        h.refresh();
        assert_eq!(h.state.columns, [1]);
        assert!(!h.state.has_index);
        assert_eq!(h.state.slot_total(), 2);
        let outcome = h.apply(vec![Action::CopyView]);
        assert_eq!(
            outcome.clip.unwrap().text.unwrap(),
            "Value\n30\n10\n20\n\n10\n"
        );
        // The synthetic row number column copies the numbers it shows.
        let clip = h.state.clip_selection(
            &h.workspace.tables.tabs[0],
            Selection {
                anchor: (1, 0),
                end: (2, 0),
            },
            false,
        );
        assert_eq!(clip.text.unwrap(), "2\n3\n");
        // Changing the finder invalidates the selection's columns.
        h.state.selection = Some(Selection::cell(0, 1));
        h.state.search.clear();
        h.refresh();
        assert_eq!(h.state.selection, None);
        // A finder that matches nothing leaves nothing to copy.
        h.state.search = "zzz".into();
        h.refresh();
        let outcome = h.apply(vec![Action::CopyView]);
        assert!(outcome.clip.unwrap().text.is_none());
    }

    #[test]
    fn oversized_copies_are_refused_instead_of_built() {
        let h = Harness::new(sample());
        let mut state = TableView::default();
        state.columns = vec![1, 2];
        let huge = Selection {
            anchor: (0, 1),
            end: (MAX_COPY_CELLS, 2),
        };
        let clip = state.clip_selection(h.table(), huge, false);
        assert!(clip.text.is_none());
        assert!(clip.notice.contains("Too much"));
    }

    #[test]
    fn chart_copy_is_inclusive_and_preserves_grid_order_and_filters() {
        let mut h = Harness::new(sample());
        h.workspace.x_key = Some("value".into());
        h.workspace.sources[0].align_start = true;
        h.workspace.sources[0].offset = 5.;
        let key = h.workspace.sources[0].stable_key();
        h.state.link(&h.workspace, Some([-5., -15.]));
        assert_eq!(h.state.linked_count(), 3);
        assert!(h.state.linked.contains(4));
        assert!(!h.state.linked.contains(3));
        assert_eq!(
            h.state.copy_linked(&h.workspace, true).unwrap(),
            "Value\tLabel\n10\tBeta\n20\talpha\n10\tgamma\n"
        );
        let view = h.state.states.get_mut(&key).unwrap();
        view.set_sort(descending(1));
        view.hide_rows(vec![1]);
        h.state.search = "Label".into();
        h.state.link(&h.workspace, Some([-15., -5.]));
        assert_eq!(
            h.state.copy_linked(&h.workspace, false).unwrap(),
            "alpha\ngamma\n"
        );
        h.state.link(&h.workspace, Some([99., 100.]));
        assert!(h.state.copy_linked(&h.workspace, false).is_err());
    }

    #[test]
    fn descending_chart_copy_obeys_table_mask_and_chart_hide() {
        let mut t = table(vec![DvColumn::float("Time", vec![4., 3., 2., 1., 0.])]);
        t.mask = Some(vec![true, false, true, true, true]);
        let mut h = Harness::new(t);
        h.workspace.x_key = Some("time".into());
        h.state.link(&h.workspace, Some([1., 4.]));
        assert_eq!(
            h.state.copy_linked(&h.workspace, false).unwrap(),
            "4\n2\n1\n"
        );
        crate::ui::chart_view::mask_selection(
            &mut h.workspace,
            [1.5, 2.5],
            crate::ui::chart_view::MaskAction::Hide,
        );
        h.workspace.rebuild();
        h.state.link(&h.workspace, Some([1., 4.]));
        assert_eq!(h.state.copy_linked(&h.workspace, false).unwrap(), "4\n1\n");
    }

    #[test]
    fn chart_link_uses_visible_rows_in_view_order() {
        let t = table(vec![
            DvColumn::float("Time [s]", vec![0.0, 1.0, 2.0, 3.0, 4.0]),
            DvColumn::float("Power [W]", vec![5.0, 1.0, 4.0, 2.0, 3.0]),
        ]);
        let mut h = Harness::new(t);
        h.workspace.x_key = Some("time".into());
        h.refresh();
        assert_eq!(h.state.x_column, Some(1));
        let x = [0.0, 1.0, 2.0, 3.0, 4.0];
        assert_eq!(h.state.nearest_position(&x, 2.1), Some(2));
        // Sorted by power, source row 2 sits at position 3.
        h.view.set_sort(ascending(2));
        h.refresh();
        assert_eq!(h.rows(), [1, 3, 4, 2, 0]);
        assert_eq!(h.state.nearest_position(&x, 2.1), Some(3));
        // A hidden row is never the answer; the next closest visible one is.
        h.view.hide_rows(vec![2]);
        h.refresh();
        assert_eq!(h.rows(), [1, 3, 4, 0]);
        assert_eq!(h.state.nearest_position(&x, 2.1), Some(1));
        // Clicking a row reports its plotted X; range gestures do not.
        let click = |position, shift| Action::Click {
            position,
            slot: 1,
            shift,
        };
        assert_eq!(h.apply(vec![click(1, false)]).x, Some(3.0));
        assert_eq!(h.apply(vec![click(3, true)]).x, None);
        assert_eq!(
            h.apply(vec![Action::Secondary {
                position: 0,
                slot: 1
            }])
            .x,
            None
        );
        assert_eq!(h.apply(vec![Action::Follow(2)]).x, Some(4.0));
        // The cursor the click produced is not selected again as a new one.
        h.state.selection = None;
        let before = h.state.last_cursor;
        h.state
            .follow_cursor(&h.workspace, &h.workspace.tables.tabs[0], Some(4.0));
        assert_eq!(h.state.last_cursor, before);
        assert_eq!(h.state.selection, None);
        // A different cursor selects the nearest visible row and scrolls to it.
        h.state
            .follow_cursor(&h.workspace, &h.workspace.tables.tabs[0], Some(0.2));
        assert_eq!(h.state.selection, Some(Selection::row(3, 2)));
        assert_eq!(h.state.scroll_to, Some((3, Some(egui::Align::Center))));
    }

    #[test]
    fn chart_link_honours_source_offsets_and_alignment() {
        let t = table(vec![DvColumn::float("Time [s]", vec![10.0, 11.0, 12.0])]);
        let mut h = Harness::new(t);
        h.workspace.x_key = Some("time".into());
        h.workspace.sources[0].offset = 5.0;
        h.workspace.sources[0].align_start = true;
        h.refresh();
        // Aligned to start: X = value - first + offset.
        assert_eq!(h.apply(vec![Action::Follow(2)]).x, Some(7.0));
        h.state
            .follow_cursor(&h.workspace, &h.workspace.tables.tabs[0], Some(6.0));
        assert_eq!(h.state.selection, Some(Selection::row(1, 1)));
        // Only Signals mode is linked to the chart.
        h.workspace.mode = Mode::Spectrum;
        assert_eq!(h.apply(vec![Action::Follow(2)]).x, None);
    }

    #[test]
    fn nearest_finds_the_closest_finite_sample_for_any_ordering() {
        let ascending = [0.0, 1.0, 2.0, 4.0];
        let index = build_x_index(&ascending, None);
        assert!(matches!(index, XIndex::Ascending));
        assert_eq!(nearest(&index, None, &ascending, 3.1), Some(3));
        assert_eq!(nearest(&index, None, &ascending, -9.0), Some(0));
        assert_eq!(nearest(&index, None, &ascending, 99.0), Some(3));
        assert_eq!(nearest(&index, None, &ascending, 1.0 + 1.0), Some(2));
        // Equal distance picks the earlier row.
        assert_eq!(nearest(&index, None, &[0.0, 2.0], 1.0), Some(0));
        let descending = [4.0, 2.0, 1.0, 0.0];
        let index = build_x_index(&descending, None);
        assert!(matches!(index, XIndex::Descending));
        assert_eq!(nearest(&index, None, &descending, 1.6), Some(1));
        let shuffled = [3.0, 1.0, 2.0, f64::NAN];
        let index = build_x_index(&shuffled, None);
        assert!(matches!(index, XIndex::Indexed { .. }));
        assert_eq!(nearest(&index, None, &shuffled, 2.4), Some(2));
        assert_eq!(nearest(&index, None, &shuffled, f64::NAN), None);
        let nothing = [f64::NAN, f64::INFINITY];
        let index = build_x_index(&nothing, None);
        assert!(matches!(index, XIndex::Missing));
        assert_eq!(nearest(&index, None, &nothing, 1.0), None);
        let rows: [usize; 2] = [3, 0];
        let index = build_x_index(&ascending, Some(&rows));
        assert_eq!(nearest(&index, Some(&rows), &ascending, 3.9), Some(0));
        assert_eq!(nearest(&index, Some(&[]), &ascending, 1.0), None);
    }

    #[test]
    fn saved_filters_survive_json_including_infinities_and_negative_zero() {
        let t = table(vec![
            DvColumn::float("Value", vec![f64::INFINITY, -0.0, 2.5, f64::NAN]),
            DvColumn::string("Label", strings(&["a", "b", "", "d"])),
        ]);
        let mut view = RowView::default();
        view.reconcile(&t);
        view.keep(1, Value::Number(f64::INFINITY));
        view.exclude(2, Value::Text("a".into()));
        view.exclude(2, Value::Missing);
        view.set_query("x y");
        view.set_scope(Some(2));
        view.set_sort(descending(1));
        view.hide_rows(vec![1, 2]);
        let saved = view.to_saved(&t);
        let json = serde_json::to_string(&saved).unwrap();
        assert!(json.contains("\"inf\"") && !json.contains("null"), "{json}");
        let back: TableFilters = serde_json::from_str(&json).unwrap();
        assert_eq!(back, saved);
        let restored = RowView::from_saved(&back, &t);
        assert_eq!(restored.filters, view.filters);
        assert_eq!(restored.query, "x y");
        assert_eq!(restored.search_column, Some(2));
        assert_eq!(restored.sort, descending(1));
        assert_eq!(restored.hidden.ranges(), &[[1, 3]]);
        assert_eq!(rows_of(&t, &restored), rows_of(&t, &view));
        // Negative zero and zero are the same number to a filter.
        let zero = SavedValue::Number(format!("{:?}", -0.0_f64))
            .value()
            .unwrap();
        assert!(zero.matches(&t.data.column(1).data, 1));
        // Nothing set writes nothing.
        assert_eq!(
            serde_json::to_string(&TableFilters::default()).unwrap(),
            "{}"
        );
        assert_eq!(
            serde_json::from_str::<TableFilters>("{}").unwrap(),
            TableFilters::default()
        );
    }

    fn rows_of(table: &Table, view: &RowView) -> Vec<usize> {
        visible_rows(table, view).unwrap_or_else(|| (0..table.data.nrows()).collect())
    }

    #[test]
    fn restoring_drops_what_no_longer_fits_the_table() {
        let t = sample();
        let column = |name: &str, occurrence: usize| SavedColumn {
            name: name.into(),
            occurrence,
        };
        let saved = TableFilters {
            query: "alpha".into(),
            search_column: Some(column("Gone", 0)),
            sort: Some(SavedSort {
                column: column("Value", 3),
                descending: true,
            }),
            filters: vec![
                SavedFilter {
                    column: column("Label", 0),
                    value: SavedValue::Text("alpha".into()),
                    exclude: true,
                },
                SavedFilter {
                    column: column("Label", 0),
                    value: SavedValue::Number("5".into()),
                    exclude: true,
                },
                SavedFilter {
                    column: column("Value", 0),
                    value: SavedValue::Number("nan".into()),
                    exclude: false,
                },
                SavedFilter {
                    column: column("Value", 0),
                    value: SavedValue::Number("oops".into()),
                    exclude: false,
                },
                SavedFilter {
                    column: column("Label", 0),
                    value: SavedValue::Text("  ".into()),
                    exclude: true,
                },
                SavedFilter {
                    column: column("Nope", 0),
                    value: SavedValue::Missing,
                    exclude: true,
                },
            ],
            hidden: vec![[1, 3], [4, 99], [7, 7], [9, 2]],
            rows: 5,
        };
        let view = RowView::from_saved(&saved, &t);
        assert_eq!(view.query, "alpha");
        assert_eq!(view.search_column, None);
        assert_eq!(view.sort, None);
        assert_eq!(view.filters.len(), 1);
        assert_eq!(
            view.filters.get(&2),
            Some(&ColumnFilter::Exclude(vec![Value::Text("alpha".into())]))
        );
        assert_eq!(view.hidden.ranges(), &[[1, 3], [4, 5]]);
        // Hidden rows of a table with another length name other rows.
        let longer = TableFilters {
            rows: 6,
            ..saved.clone()
        };
        assert!(RowView::from_saved(&longer, &t).hidden.is_empty());
        let unknown = TableFilters { rows: 0, ..saved };
        assert!(RowView::from_saved(&unknown, &t).hidden.is_empty());
    }

    #[test]
    fn duplicate_column_names_are_told_apart_by_occurrence() {
        let t = table(vec![
            DvColumn::float("Power", vec![1.0, 2.0]),
            DvColumn::float("Power", vec![3.0, 4.0]),
        ]);
        let mut view = RowView::default();
        view.reconcile(&t);
        view.keep(2, Value::Number(4.0));
        let saved = view.to_saved(&t);
        assert_eq!(
            saved.filters[0].column,
            SavedColumn {
                name: "Power".into(),
                occurrence: 1
            }
        );
        let restored = RowView::from_saved(&saved, &t);
        assert!(restored.filters.contains_key(&2));
        assert_eq!(rows_of(&t, &restored), [1]);
    }

    #[test]
    fn a_reloaded_table_keeps_filters_by_name_and_forgets_rows_that_changed() {
        let before = sample();
        let mut view = RowView::default();
        view.reconcile(&before);
        view.keep(2, Value::Text("alpha".into()));
        view.set_sort(ascending(1));
        view.set_scope(Some(2));
        view.hide_rows(vec![1]);
        // A column inserted in front shifts every index; the rows are the same.
        let wider = table(vec![
            DvColumn::float("Extra", vec![0.0; 5]),
            DvColumn::float("Value", vec![30.0, 10.0, 20.0, f64::NAN, 10.0]),
            DvColumn::string("Label", strings(&["alpha", "Beta", "alpha", "", "gamma"])),
        ]);
        view.reconcile(&wider);
        assert_eq!(view.sort, ascending(2));
        assert_eq!(view.search_column, Some(3));
        assert_eq!(
            view.filters.get(&3),
            Some(&ColumnFilter::Keep(Value::Text("alpha".into())))
        );
        assert_eq!(view.hidden.len(), 1);
        // A column that changed type drops the filter it can no longer hold.
        let retyped = table(vec![
            DvColumn::float("Extra", vec![0.0; 5]),
            DvColumn::float("Value", vec![30.0, 10.0, 20.0, f64::NAN, 10.0]),
            DvColumn::float("Label", vec![1.0; 5]),
        ]);
        view.reconcile(&retyped);
        assert!(view.filters.is_empty());
        assert_eq!(view.sort, ascending(2));
        // Another row count: the hidden rows would name different data.
        let shorter = table(vec![
            DvColumn::float("Extra", vec![0.0; 4]),
            DvColumn::float("Value", vec![30.0, 10.0, 20.0, 1.0]),
            DvColumn::float("Label", vec![1.0; 4]),
        ]);
        view.reconcile(&shorter);
        assert!(view.hidden.is_empty());
        // A column that disappeared takes its sort with it.
        let gone = table(vec![DvColumn::float("Other", vec![1.0, 2.0])]);
        view.reconcile(&gone);
        assert_eq!(view.sort, None);
        assert_eq!(view.search_column, None);
    }

    #[test]
    fn snapshot_reports_changed_sources_and_keeps_entries_never_shown() {
        let mut h = Harness::new(sample());
        h.view.keep(2, Value::Text("alpha".into()));
        h.commit();
        let saved = h.state.snapshot(&h.workspace);
        assert_eq!(saved.len(), 1);
        let key = h.workspace.sources[0].stable_key();
        assert!(saved.contains_key(&key));
        // A source back at its defaults writes nothing.
        h.view.reset();
        h.commit();
        assert!(h.state.snapshot(&h.workspace).is_empty());
        // Entries restored for sources not shown yet survive another save.
        let mut fresh = TableView::default();
        let mut entries = saved.clone();
        entries.insert("elsewhere.csv".into(), TableFilters::default());
        fresh.restore(entries);
        assert_eq!(fresh.snapshot(&h.workspace).len(), 2);
        // Restoring replaces everything and applies when the source is shown.
        h.state.restore(saved);
        assert!(h.state.states.is_empty());
        let adopted = h.state.take_view(&key, &h.workspace.tables.tabs[0]);
        assert_eq!(adopted.filters.len(), 1);
        assert!(h.state.restored.is_empty());
        let again = h.state.take_view(&key, &h.workspace.tables.tabs[0]);
        assert!(again.is_default());
    }

    fn input(time: f64, events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 500.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        }
    }

    fn frame(
        ctx: &egui::Context,
        state: &mut TableView,
        workspace: &Workspace,
        time: f64,
        events: Vec<egui::Event>,
    ) -> Option<f64> {
        let mut clicked = None;
        ctx.run_ui(input(time, events), |ui| {
            clicked = state.show(ui, workspace, None);
        })
        .textures_delta
        .clear();
        clicked
    }

    fn wide_workspace() -> Workspace {
        let columns: Vec<DvColumn> = (0..30)
            .map(|index| {
                DvColumn::float(
                    format!("Channel {index}"),
                    (0..400).map(f64::from).collect(),
                )
            })
            .collect();
        let mut workspace = Workspace::new(false);
        workspace.tables.tabs.push(table(columns));
        workspace.sources.push(Source {
            path: "wide.csv".into(),
            name: "wide".into(),
            ..Default::default()
        });
        workspace
    }

    fn pointer(pos: egui::Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn middle_drag_pans_both_axes_of_a_wide_table() {
        let workspace = wide_workspace();
        let ctx = egui::Context::default();
        let mut state = TableView::default();
        let start = egui::pos2(300.0, 300.0);
        frame(&ctx, &mut state, &workspace, 0.0, vec![]);
        frame(&ctx, &mut state, &workspace, 0.1, vec![]);
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.2,
            vec![egui::Event::PointerMoved(start)],
        );
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.3,
            vec![pointer(start, egui::PointerButton::Middle, true)],
        );
        assert_eq!(state.offset, egui::Vec2::ZERO);
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.4,
            vec![egui::Event::PointerMoved(start - egui::vec2(120.0, 90.0))],
        );
        assert!((state.offset.x - 120.0).abs() < 1.0, "{:?}", state.offset);
        assert!((state.offset.y - 90.0).abs() < 1.0, "{:?}", state.offset);
        // Dragging back returns the same distance, never past the start.
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.5,
            vec![egui::Event::PointerMoved(start + egui::vec2(200.0, 200.0))],
        );
        assert!(
            state.offset.x.abs() < 1.0 && state.offset.y.abs() < 1.0,
            "{:?}",
            state.offset
        );
        // Once released, moving the pointer no longer pans.
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.6,
            vec![
                egui::Event::PointerMoved(start - egui::vec2(50.0, 0.0)),
                pointer(start, egui::PointerButton::Middle, false),
            ],
        );
        let held = state.offset;
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.7,
            vec![egui::Event::PointerMoved(start - egui::vec2(150.0, 100.0))],
        );
        assert_eq!(state.offset, held);
    }

    #[test]
    fn a_drag_that_starts_outside_the_grid_does_not_pan_it() {
        let workspace = wide_workspace();
        let ctx = egui::Context::default();
        let mut state = TableView::default();
        let outside = egui::pos2(300.0, 5.0);
        frame(&ctx, &mut state, &workspace, 0.0, vec![]);
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.1,
            vec![egui::Event::PointerMoved(outside)],
        );
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.2,
            vec![pointer(outside, egui::PointerButton::Middle, true)],
        );
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.3,
            vec![egui::Event::PointerMoved(egui::pos2(100.0, 300.0))],
        );
        assert_eq!(state.offset, egui::Vec2::ZERO);
    }

    #[test]
    fn shift_wheel_scrolls_a_wide_table_sideways() {
        let workspace = wide_workspace();
        let ctx = egui::Context::default();
        let mut state = TableView::default();
        let over = egui::pos2(300.0, 300.0);
        frame(&ctx, &mut state, &workspace, 0.0, vec![]);
        frame(
            &ctx,
            &mut state,
            &workspace,
            0.1,
            vec![egui::Event::PointerMoved(over)],
        );
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            delta: egui::vec2(0.0, -240.0),
            modifiers: egui::Modifiers::SHIFT,
        };
        frame(&ctx, &mut state, &workspace, 0.2, vec![wheel]);
        for step in 0..12 {
            frame(
                &ctx,
                &mut state,
                &workspace,
                0.25 + f64::from(step) * 0.02,
                vec![],
            );
        }
        assert!(state.offset.x > 50.0, "{:?}", state.offset);
        assert!(state.offset.y.abs() < 1.0, "{:?}", state.offset);
    }

    #[test]
    fn the_grid_draws_every_kind_of_view_without_panicking() {
        let mut workspace = Workspace::new(false);
        workspace.tables.tabs.push({
            let mut t = table(vec![
                DvColumn::float("Time [s]", (0..60).map(f64::from).collect()),
                DvColumn::float("Power [W]", (0..60).map(|i| f64::from(i % 7)).collect()),
                DvColumn::string(
                    "State",
                    (0..60)
                        .map(|i| {
                            if i % 5 == 0 {
                                String::new()
                            } else {
                                format!("s{}", i % 3)
                            }
                        })
                        .collect(),
                ),
                DvColumn::datetime("Stamp", (0..60).map(|i| f64::from(i) * 60.0).collect()),
            ]);
            t.mask = Some((0..60).map(|i| i % 10 != 9).collect());
            t
        });
        workspace.sources.push(Source {
            path: "run.csv".into(),
            name: "run".into(),
            ..Default::default()
        });
        workspace.x_key = Some("time".into());
        let key = workspace.sources[0].stable_key();
        let ctx = egui::Context::default();
        let mut state = TableView::default();
        let mut time = 0.0;
        let mut draw = |state: &mut TableView, workspace: &Workspace| {
            time += 0.05;
            frame(&ctx, state, workspace, time, vec![]);
            frame(&ctx, state, workspace, time + 0.01, vec![]);
        };
        draw(&mut state, &workspace);
        let mut view = RowView::default();
        view.set_query("s1");
        view.set_sort(descending(2));
        view.exclude(3, Value::Missing);
        view.keep(1, Value::Number(3.0));
        view.hide_rows(vec![2, 3]);
        state.states.insert(key.clone(), view);
        state.selection = Some(Selection {
            anchor: (0, 0),
            end: (1, 3),
        });
        state.focused = true;
        draw(&mut state, &workspace);
        // Everything filtered away, then a finder that matches nothing.
        state
            .states
            .get_mut(&key)
            .unwrap()
            .set_query("no such text");
        draw(&mut state, &workspace);
        assert_eq!(state.rows.as_deref(), Some(&[][..]));
        state.search = "zzz".into();
        draw(&mut state, &workspace);
        state.search.clear();
        state.states.get_mut(&key).unwrap().reset();
        draw(&mut state, &workspace);
        assert_eq!(state.row_count(&workspace.tables.tabs[0]), 54);
        // The chart cursor selects the nearest visible row.
        let mut cursor_state = TableView::default();
        ctx.run_ui(input(9.0, vec![]), |ui| {
            cursor_state.show(ui, &workspace, Some(20.2));
        })
        .textures_delta
        .clear();
        assert_eq!(
            cursor_state.selection.map(|selection| selection.end.0),
            Some(20 - 20 / 10)
        );
    }

    #[test]
    fn switching_sources_keeps_each_sources_view() {
        let mut workspace = Workspace::new(false);
        for name in ["a.csv", "b.csv"] {
            workspace.tables.tabs.push(sample());
            workspace.sources.push(Source {
                path: name.into(),
                name: name.into(),
                ..Default::default()
            });
        }
        let ctx = egui::Context::default();
        let mut state = TableView::default();
        frame(&ctx, &mut state, &workspace, 0.0, vec![]);
        let first = workspace.sources[0].stable_key();
        let second = workspace.sources[1].stable_key();
        state
            .states
            .get_mut(&first)
            .unwrap()
            .keep(2, Value::Text("alpha".into()));
        state.source = 1;
        frame(&ctx, &mut state, &workspace, 0.1, vec![]);
        frame(&ctx, &mut state, &workspace, 0.2, vec![]);
        assert!(state.states[&second].is_default());
        assert_eq!(state.rows, None);
        state.source = 0;
        frame(&ctx, &mut state, &workspace, 0.3, vec![]);
        frame(&ctx, &mut state, &workspace, 0.4, vec![]);
        assert_eq!(state.rows.as_deref(), Some(&[0, 2][..]));
        let saved = state.snapshot(&workspace);
        assert_eq!(saved.len(), 1);
        assert!(saved.contains_key(&first));
    }

    #[test]
    fn long_text_and_controls_are_shortened_to_one_line() {
        assert_eq!(shorten("abc", 5), "abc");
        assert_eq!(shorten("abcdef", 4), "abc…");
        assert_eq!(shorten("a\nb\tc", 9), "a b c");
        assert_eq!(shorten("é𝄞x", 3), "é𝄞x");
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(count(12), "12");
    }
}
