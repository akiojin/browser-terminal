//! The page's terminal without its history: the rules of `TermCore` in
//! `src/ui.html`, operation by operation. Where TermCore does something odd,
//! this does the same. The shared cases (`cases.json`) and
//! `tests/terminal-state.test.js` hold the two to each other.
//!
//! Of the history only one thing comes back to the screen: whether its last
//! row goes on in the screen's first one (`joined`).
use super::{Doubt, Reason};
use std::sync::Arc;

/// Characters that combine without end belong to no screen worth keeping.
const MARKS_MAX: usize = 1024;
const IMAGES_MAX: usize = 16; // TC_IMAGE_ROW_MOST
const IMAGE_ROWS_MAX: f64 = 200.0; // TC_IMAGE_ROWS_MAX

pub(super) const MOUSE: [u32; 4] = [1000, 1002, 1003, 1006];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Color {
    #[default]
    Unset,
    Index(u32),
    Rgb(u32, u32, u32),
}

/// The attributes in SGR's order: 1 bold, 2 dim, 3 italic, 4 underline,
/// 5 blink, 7 reverse, 8 conceal, 9 strike.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Style {
    pub fg: Color,
    pub bg: Color,
    pub attrs: u8,
}
pub(super) const ATTRS: [u32; 8] = [1, 2, 3, 4, 5, 7, 8, 9];
const UNDERLINE: u8 = 1 << 3;
const REVERSE: u8 = 1 << 5;
const STRIKE: u8 = 1 << 7;

impl Style {
    /// Background colour erase: the background and nothing else.
    fn erased(self) -> Self {
        Self {
            bg: self.bg,
            ..Self::default()
        }
    }

    pub fn apply(&mut self, params: &[u32]) {
        let params = if params.is_empty() { &[0] } else { params };
        let mut i = 0;
        while i < params.len() {
            let color = |i: &mut usize| match params.get(*i + 1) {
                Some(5) => params.get(*i + 2).map(|&n| {
                    *i += 2;
                    Color::Index(n)
                }),
                Some(2) => params.get(*i + 4).map(|&b| {
                    let c = Color::Rgb(params[*i + 2], params[*i + 3], b);
                    *i += 4;
                    c
                }),
                _ => None,
            };
            match params[i] {
                0 => *self = Self::default(),
                n @ 1..=5 => self.attrs |= 1 << (n - 1),
                6 => self.attrs |= 1 << 4,
                n @ 7..=9 => self.attrs |= 1 << (n - 2),
                22 => self.attrs &= !0b11,
                n @ 23..=25 => self.attrs &= !(1 << (n - 21)),
                n @ 27..=29 => self.attrs &= !(1 << (n - 22)),
                n @ 30..=37 => self.fg = Color::Index(n - 30),
                38 => self.fg = color(&mut i).unwrap_or(self.fg),
                39 => self.fg = Color::Unset,
                n @ 40..=47 => self.bg = Color::Index(n - 40),
                48 => self.bg = color(&mut i).unwrap_or(self.bg),
                49 => self.bg = Color::Unset,
                n @ 90..=97 => self.fg = Color::Index(n - 82),
                n @ 100..=107 => self.bg = Color::Index(n - 92),
                _ => {}
            }
            i += 1;
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Cell {
    /// NUL in the second half of a wide character.
    pub ch: char,
    pub w: u8,
    pub style: Style,
    pub link: Option<Arc<str>>,
    pub marks: Option<Box<str>>,
    /// Which printing made it (0: none did). The page knows the character
    /// printed last by its cell, wherever that was moved to since.
    pub id: u64,
}
impl Cell {
    pub fn blank(style: Style) -> Self {
        Self {
            ch: ' ',
            w: 1,
            style,
            link: None,
            marks: None,
            id: 0,
        }
    }
    /// A cell with nothing in it but, maybe, a background.
    pub fn is_erased(&self) -> bool {
        self.is_space() && self.link.is_none() && self.style == self.style.erased()
    }
    pub fn is_default(&self) -> bool {
        self.is_erased() && self.style.bg == Color::Unset
    }
    fn is_space(&self) -> bool {
        self.ch == ' ' && self.marks.is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Image {
    pub id: u64,
    pub x: usize,
    pub c: u32,
    pub r: u32,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Row {
    pub cells: Vec<Cell>,
    /// It goes on in the next row: the width it was wrapped at.
    pub wrapped: usize,
    /// 1: the last cell was left out for a wide character.
    pub pad: usize,
    /// 1: a prompt begins here, 2: one whose command failed.
    pub prompt: u8,
    /// How far this row was written again with the text it had.
    pub same: usize,
    pub images: Vec<Image>,
    /// It was erased whole to this background and not touched since: to
    /// erase it again is no work. (`None`: not known.)
    pub clean: Option<Color>,
}
impl Row {
    pub fn blank(cols: usize) -> Self {
        Self::of(vec![Cell::blank(Style::default()); cols])
    }
    /// `cells` are blank.
    fn of(cells: Vec<Cell>) -> Self {
        Self {
            cells,
            clean: Some(Color::Unset),
            ..Self::default()
        }
    }
    fn blank_from(&self, x: usize) -> bool {
        self.cells[x..].iter().all(|c| c.w == 0 || c.is_space())
    }
    /// `rowText(row) !== ""`
    fn has_text(&self) -> bool {
        self.cells.iter().any(|c| {
            c.w != 0
                && (!js_space(c.ch) || c.marks.as_ref().is_some_and(|m| !m.chars().all(js_space)))
        })
    }
    /// `rowContentLength`
    fn content(&self, last: u64) -> usize {
        self.cells
            .iter()
            .rposition(|c| {
                (c.id != 0 && c.id == last)
                    || c.w != 1
                    || !c.is_space()
                    || c.link.is_some()
                    || c.style.bg != Color::Unset
                    || c.style.attrs & (REVERSE | UNDERLINE | STRIKE) != 0
            })
            .map_or(0, |x| x + 1)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Grid {
    pub rows: Vec<Row>,
    /// `resizeTail`: rows below a screen that became lower than its text
    /// with the cursor on the first row. The next resize puts them back.
    pub tail: Vec<Row>,
}
impl Grid {
    fn blank(cols: usize, rows: usize) -> Self {
        Self {
            rows: vec![Row::blank(cols); rows],
            tail: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Pen {
    pub style: Style,
    /// G0, G1: DEC graphics? Then: is G1 the one in use (SO)?
    pub charsets: [bool; 3],
    pub origin: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Saved {
    pub x: usize,
    pub y: usize,
    pub pending: bool,
    pub pen: Pen,
}

/// Where a row went when the cursor left it for the next one.
enum Went {
    To(usize),
    History,
}

#[derive(Clone, Debug)]
pub(super) struct Screen {
    pub cols: usize,
    pub rows: usize,
    /// The screen on show, and the main one while the alternate is.
    pub grid: Grid,
    pub under: Option<Grid>,
    pub joined: bool,
    pub cx: usize,
    pub cy: usize,
    pub pending: bool,
    pub pen: Pen,
    pub link: Option<Arc<str>>,
    pub saved: Option<Saved>,
    pub alt_saved: Option<Saved>,
    pub top: usize,
    pub bottom: usize,
    pub insert: bool,
    pub wrap: bool,
    pub tabs: Option<Vec<bool>>,
    pub app_cursor: bool,
    pub keypad: bool,
    pub visible: bool,
    /// The number DECSCUSR has for it.
    pub shape: u8,
    pub focus: bool,
    pub mouse: [bool; 4],
    pub paste: bool,
    pub sync: bool,
    /// The alternate screen is kept when it is left (OSC 7373).
    pub keep: bool,
    pub last: Option<char>,
    pub printed: u64,
    /// The cell of the character printed last is on no screen any more. (A
    /// cell can only go, and be moved: this holds until the next one.)
    gone: bool,
    /// Where it was found last, if not behind the cursor.
    found: (u8, usize, usize),
    pub doubt: Doubt,
    /// Cells written since the follower last asked.
    pub work: u64,
}

impl Screen {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self::with(Grid::blank(cols, rows), cols, rows)
    }
    /// `grid` is blank.
    fn with(grid: Grid, cols: usize, rows: usize) -> Self {
        Self {
            cols,
            rows,
            grid,
            under: None,
            joined: false,
            cx: 0,
            cy: 0,
            pending: false,
            pen: Pen::default(),
            link: None,
            saved: None,
            alt_saved: None,
            top: 0,
            bottom: rows - 1,
            insert: false,
            wrap: true,
            tabs: None,
            app_cursor: false,
            keypad: false,
            visible: true,
            shape: 1,
            focus: false,
            mouse: [false; 4],
            paste: false,
            sync: false,
            keep: false,
            last: None,
            printed: 0,
            gone: false,
            found: (0, 0, 0),
            doubt: Doubt::default(),
            work: 0,
        }
    }
    pub fn reset(&mut self) {
        let work = self.work + self.cells();
        // (In place: new rows take several times as long.)
        let mut grid = std::mem::take(&mut self.grid);
        grid.tail.clear();
        for row in &mut grid.rows {
            let mut cells = std::mem::take(&mut row.cells);
            if row.clean != Some(Color::Unset) {
                cells.fill(Cell::blank(Style::default()));
            }
            *row = Row::of(cells);
        }
        *self = Self::with(grid, self.cols, self.rows);
        self.work = work;
    }
    fn cells(&self) -> u64 {
        (self.cols * self.rows) as u64
    }
    fn alt(&self) -> bool {
        self.under.is_some()
    }

    // --- what is not known --------------------------------------------------
    /// Something is written where the cursor is.
    fn writes(&mut self) {
        if self.doubt.cursor {
            self.doubt_screen();
        }
    }
    fn doubt_screen(&mut self) {
        if self.alt() {
            self.doubt.alt = true;
        } else {
            self.doubt.main = true;
        }
    }
    fn cursor_known(&mut self) {
        self.doubt.cursor = false;
    }
    /// The whole screen was erased.
    fn screen_known(&mut self) {
        if self.alt() {
            self.doubt.alt = false;
        } else {
            self.doubt.main = false;
        }
    }

    // --- rows that go on ----------------------------------------------------
    fn above_wrapped(&self, y: usize) -> bool {
        match y {
            0 => !self.alt() && self.joined,
            _ => self.grid.rows[y - 1].wrapped != 0,
        }
    }
    fn break_above(&mut self, y: usize) {
        if y > 0 {
            self.grid.rows[y - 1].wrapped = 0;
        } else if !self.alt() {
            self.joined = false;
        }
    }
    fn set_wrapped(&mut self, went: Went, pad: usize) {
        match went {
            Went::To(y) => {
                let row = &mut self.grid.rows[y];
                row.wrapped = self.cols;
                row.pad = pad;
            }
            Went::History => {
                if !self.alt() {
                    self.joined = true;
                }
            }
        }
    }
    fn push_history(&mut self, row: &Row) {
        self.joined = row.wrapped != 0;
    }

    /// One row is made anew, the others move (a very high window has many).
    fn moves_rows(&mut self, n: usize) {
        self.work += (self.cols + n.saturating_sub(256)) as u64;
    }
    /// So many cells of a row are looked at: only a very wide window is work.
    fn looks_at(&mut self, n: usize) {
        self.work += n.saturating_sub(256) as u64;
    }
    fn scroll_up(&mut self, top: usize, bottom: usize, n: usize) {
        if bottom == self.rows - 1 {
            self.grid.tail.clear();
        }
        if top > 0 {
            self.break_above(top);
        }
        // (Past the region's height it only pushes blank rows.)
        for _ in 0..n.min(bottom - top + 2) {
            self.moves_rows(bottom - top);
            self.grid.rows[bottom].wrapped = 0;
            let mut row = std::mem::take(&mut self.grid.rows[top]);
            if top == 0 && !self.alt() {
                self.push_history(&row);
            }
            self.grid.rows[top..=bottom].rotate_left(1);
            let mut cells = std::mem::take(&mut row.cells);
            cells.fill(Cell::blank(Style::default()));
            self.grid.rows[bottom] = Row::of(cells);
        }
    }
    fn scroll_down(&mut self, top: usize, bottom: usize, n: usize) {
        if bottom == self.rows - 1 {
            self.grid.tail.clear();
        }
        self.break_above(top);
        for _ in 0..n.min(bottom - top + 1) {
            self.moves_rows(bottom - top);
            self.grid.rows[top..=bottom].rotate_right(1);
            self.grid.rows[top] = Row::blank(self.cols);
        }
        self.grid.rows[bottom].wrapped = 0;
    }
    fn index(&mut self) -> Went {
        self.writes();
        if self.cy == self.bottom {
            self.scroll_up(self.top, self.bottom, 1);
            if self.top == self.bottom {
                return Went::History; // (a screen of one row)
            }
            return Went::To(self.cy - 1);
        }
        if self.cy < self.rows - 1 {
            self.cy += 1;
            return Went::To(self.cy - 1);
        }
        Went::To(self.cy)
    }
    fn reverse_index(&mut self) {
        self.writes();
        if self.cy == self.top {
            self.scroll_down(self.top, self.bottom, 1);
        } else if self.cy > 0 {
            self.cy -= 1;
        }
    }

    // --- the cursor ---------------------------------------------------------
    fn save(&self) -> Saved {
        Saved {
            x: self.cx,
            y: self.cy,
            pending: self.pending,
            pen: self.pen,
        }
    }
    fn restore(&mut self, saved: Option<Saved>) {
        let Some(s) = saved else { return };
        self.cx = s.x.min(self.cols - 1);
        self.cy = s.y.min(self.rows - 1);
        self.pen = s.pen;
        if self.pen.origin {
            self.cy = self.cy.clamp(self.top, self.bottom);
        }
        self.pending = false;
    }
    fn row_given(&self, r: usize) -> usize {
        if self.pen.origin {
            self.top.saturating_add(r).min(self.bottom)
        } else {
            r.min(self.rows - 1)
        }
    }
    fn home(&mut self) {
        self.cx = 0;
        self.cy = self.row_given(0);
        self.pending = false;
        self.cursor_known();
    }

    fn tab_at(&self, x: usize) -> bool {
        self.tabs.as_ref().map_or(x.is_multiple_of(8), |t| t[x])
    }
    fn own_tabs(&mut self) -> &mut Vec<bool> {
        let cols = self.cols;
        self.tabs
            .get_or_insert_with(|| (0..cols).map(|x| x % 8 == 0).collect())
    }
    pub fn tab(&mut self) {
        self.doubt.cursor |= self.doubt.tabs;
        self.looks_at(self.cols - self.cx);
        self.cx = (self.cx + 1..self.cols)
            .find(|&x| self.tab_at(x))
            .unwrap_or(self.cols - 1);
    }
    fn back_tab(&mut self) {
        self.doubt.cursor |= self.doubt.tabs;
        self.looks_at(self.cx);
        self.cx = (1..self.cx).rev().find(|&x| self.tab_at(x)).unwrap_or(0);
    }

    // --- printing -----------------------------------------------------------
    pub fn control(&mut self, c: u8) {
        match c {
            b'\r' => {
                self.cx = 0;
                self.pending = false;
            }
            b'\n' | 0x0b | 0x0c => {
                self.index();
                self.pending = false;
            }
            0x08 => {
                self.cx = self.cx.saturating_sub(1);
                self.pending = false;
            }
            b'\t' => {
                self.tab();
                self.pending = false;
            }
            0x0e => self.pen.charsets[2] = true,
            0x0f => self.pen.charsets[2] = false,
            _ => {}
        }
    }

    pub fn print(&mut self, ch: char) {
        let w = crate::supervisor::terminal::width(ch);
        if w == 0 {
            self.combine(ch);
            return;
        }
        self.writes();
        self.work += if self.insert { self.cols as u64 } else { 1 };
        let cols = self.cols;
        let mut goes_on = false;
        if self.pending {
            self.cx = 0;
            let went = self.index();
            self.pending = false;
            self.set_wrapped(went, 0);
            goes_on = true;
        }
        let blank = Cell::blank(self.pen.style);
        if self.cx + w > cols {
            self.grid.rows[self.cy].clean = None;
            let cells = &mut self.grid.rows[self.cy].cells;
            if cells[cols - 1].w == 0 {
                cells[cols - 2] = blank.clone();
            }
            cells[cols - 1] = blank.clone();
            self.cx = 0;
            let went = self.index();
            self.set_wrapped(went, 1);
            goes_on = true;
        }
        let text = if self.pen.charsets[usize::from(self.pen.charsets[2])] {
            graphics(ch)
        } else {
            ch
        };
        let (x, y) = (self.cx, self.cy);
        if goes_on {
            self.grid.rows[y].same = 0;
        } else if (x == 0 || self.grid.rows[y].same == x) && !self.insert {
            self.write_over(text, w);
        }
        let row = &mut self.grid.rows[y];
        row.clean = None;
        let cells = &mut row.cells;
        if x > 0 && cells[x].w == 0 {
            cells[x - 1] = blank.clone();
        }
        if self.insert {
            cells[x..].rotate_right(w);
            if w == 2 {
                cells[x + 1] = blank;
            }
        } else if w == 1 && cells[x].w == 2 && x + 1 < cols {
            cells[x + 1] = blank;
        } else if w == 2 && x + 2 < cols && cells[x + 1].w == 2 {
            cells[x + 2] = blank;
        }
        self.printed += 1;
        self.gone = false;
        cells[x] = Cell {
            ch: text,
            w: w as u8,
            style: self.pen.style,
            link: self.link.clone(),
            marks: None,
            id: self.printed,
        };
        if w == 2 {
            cells[x + 1] = Cell {
                ch: '\0',
                w: 0,
                id: 0,
                ..cells[x].clone()
            };
        }
        if self.insert || x + w == cols {
            row.pad = 0;
        }
        if self.insert {
            fix_pairs(cells);
        }
        self.last = Some(ch);
        if x + w >= cols {
            self.pending |= self.wrap;
            self.cx = cols - 1;
        } else {
            self.cx += w;
        }
    }
    fn write_over(&mut self, text: char, w: usize) {
        let (x, y) = (self.cx, self.cy);
        let wrapped = self.above_wrapped(y);
        if wrapped {
            self.looks_at(self.cols - x);
        }
        let row = &mut self.grid.rows[y];
        if !wrapped || row.blank_from(x) {
            row.same = 0;
            return;
        }
        let c = &row.cells[x];
        if c.ch == text && c.marks.is_none() && usize::from(c.w) == w {
            row.same = x + w;
            return;
        }
        row.same = 0;
        self.break_above(y);
    }
    /// The cell printed last: which grid (0 main, 1 alternate, 2 the tail
    /// of the main one), row, column. `None`: it is on none of them.
    pub fn last_at(&self) -> Option<(u8, usize, usize)> {
        if self.printed == 0 {
            return None;
        }
        let find = |rows: &[Row]| {
            rows.iter().enumerate().find_map(|(y, r)| {
                r.cells
                    .iter()
                    .position(|c| c.id == self.printed)
                    .map(|x| (y, x))
            })
        };
        let (main, alt) = match &self.under {
            Some(main) => (main, Some(&self.grid)),
            None => (&self.grid, None),
        };
        alt.and_then(|g| find(&g.rows).map(|(y, x)| (1, y, x)))
            .or_else(|| find(&main.rows).map(|(y, x)| (0, y, x)))
            .or_else(|| find(&main.tail).map(|(y, x)| (2, y, x)))
    }
    fn is_last(&self, (which, y, x): (u8, usize, usize)) -> bool {
        let rows = match (which, &self.under) {
            (0, Some(main)) => &main.rows,
            (2, Some(main)) => &main.tail,
            (2, None) => &self.grid.tail,
            (0, None) | (1, Some(_)) => &self.grid.rows,
            _ => return false,
        };
        let cell = rows.get(y).and_then(|r| r.cells.get(x));
        self.printed != 0 && cell.is_some_and(|c| c.id == self.printed)
    }
    fn combine(&mut self, ch: char) {
        // Nearly always it is the cell behind the cursor.
        let near = (0..=2).find_map(|d| {
            let x = self.cx.checked_sub(d)?;
            (self.printed != 0 && self.grid.rows[self.cy].cells[x].id == self.printed)
                .then_some((self.cy, x))
        });
        let mut on_main = !self.alt();
        let cell = match near {
            Some((y, x)) => &mut self.grid.rows[y].cells[x],
            None if self.gone => return,
            None => {
                if !self.is_last(self.found) {
                    self.work += self.cells();
                    let Some(at) = self.last_at() else {
                        self.gone = true;
                        return;
                    };
                    self.found = at;
                }
                let (which, y, x) = self.found;
                on_main = which != 1;
                let grid = match &mut self.under {
                    Some(main) if which != 1 => main,
                    _ => &mut self.grid,
                };
                let rows = if which == 2 {
                    &mut grid.tail
                } else {
                    &mut grid.rows
                };
                &mut rows[y].cells[x]
            }
        };
        let mut marks = cell.marks.take().map_or_else(String::new, String::from);
        if marks.len() < MARKS_MAX {
            marks.push(ch);
            cell.marks = Some(marks.into());
        } else {
            cell.marks = Some(marks.into());
            self.doubt.why = Reason::TooLarge;
            self.doubt_screen();
            self.doubt.main |= on_main;
        }
    }

    fn erase(&mut self, y: usize, mut x0: usize, mut x1: usize) {
        let cols = self.cols;
        let style = self.pen.style.erased();
        let row = &mut self.grid.rows[y];
        if row.clean == Some(style.bg) {
            // (What follows would find it blank and leave it so.)
            self.work += 1;
            if x1 >= cols - 1 {
                row.wrapped = 0;
                if x0 == 0 {
                    row.prompt = 0;
                    row.images.clear();
                }
            }
            return;
        }
        self.work += (x1 + 1).saturating_sub(x0) as u64;
        self.looks_at(cols.saturating_sub(x0));
        let row = &self.grid.rows[y];
        if x0 > 0 && row.cells[x0].w == 0 {
            x0 -= 1;
        }
        if x1 < cols - 1 && row.cells[x1].w == 2 {
            x1 += 1;
        }
        if (x0 == 0 || x0 <= row.same) && !row.blank_from(x0) {
            self.break_above(y);
            self.grid.rows[y].same = 0;
        }
        let row = &mut self.grid.rows[y];
        row.cells[x0..=x1].fill(Cell::blank(style));
        row.clean = (x0 == 0 && x1 >= cols - 1).then_some(style.bg);
        if x1 >= cols - 1 {
            row.wrapped = 0;
            if x0 == 0 {
                row.prompt = 0;
                row.images.clear();
            }
        }
    }

    pub fn esc(&mut self, ch: char) {
        match ch {
            '7' => {
                self.saved = Some(self.save());
                self.doubt.saved = self.doubt.cursor;
            }
            '8' => self.restore_saved(),
            'D' => drop(self.index()),
            'E' => {
                self.cx = 0;
                self.index();
            }
            'M' => self.reverse_index(),
            'H' => {
                self.doubt.tabs |= self.doubt.cursor;
                let x = self.cx;
                self.own_tabs()[x] = true;
            }
            '=' => self.keypad = true,
            '>' => self.keypad = false,
            _ => {}
        }
    }
    fn restore_saved(&mut self) {
        if self.saved.is_some() {
            self.doubt.cursor = self.doubt.saved;
        }
        self.restore(self.saved);
    }
    /// ESC # 8
    pub fn align(&mut self) {
        self.work += self.cells();
        for y in 0..self.rows {
            self.grid.rows[y].cells.fill(Cell {
                ch: 'E',
                ..Cell::blank(Style::default())
            });
            self.grid.rows[y].clean = None;
            self.break_above(y);
            self.grid.rows[y].wrapped = 0;
        }
    }

    // --- control sequences --------------------------------------------------
    pub fn csi(&mut self, prefix: u8, inter: &str, raw: &str, last: char) {
        if !inter.is_empty() {
            if inter == " " && last == 'q' && prefix == 0 && raw.bytes().all(|b| b.is_ascii_digit())
            {
                match number(raw) {
                    0 => self.shape = 1,
                    n @ 1..=6 => self.shape = n as u8,
                    _ => {}
                }
            }
            return;
        }
        let nums: Vec<u32> = if raw.is_empty() {
            Vec::new()
        } else {
            raw.split(';').map(number).collect()
        };
        let count = |i: usize| nums.get(i).map_or(1, |&n| n.max(1)) as usize;
        let mode = nums.first().copied().unwrap_or(0);
        let p1 = count(0);
        let (cols, rows) = (self.cols, self.rows);
        match last {
            'A' | 'F' => {
                self.cy = self.cy.saturating_sub(p1);
                self.pending = false;
                if last == 'F' {
                    self.cx = 0;
                }
            }
            'B' | 'E' | 'e' => {
                self.cy = self.cy.saturating_add(p1).min(rows - 1);
                self.pending = false;
                if last == 'E' {
                    self.cx = 0;
                }
            }
            'C' | 'a' => {
                self.cx = self.cx.saturating_add(p1).min(cols - 1);
                self.pending = false;
            }
            'D' => {
                self.cx = self.cx.saturating_sub(p1);
                self.pending = false;
            }
            'G' | '`' => {
                self.cx = (p1 - 1).min(cols - 1);
                self.pending = false;
            }
            'H' | 'f' => {
                self.cy = self.row_given(p1 - 1);
                self.cx = (count(1) - 1).min(cols - 1);
                self.pending = false;
                self.cursor_known();
            }
            'd' => {
                self.cy = self.row_given(p1 - 1);
                self.pending = false;
            }
            'J' => self.erase_display(mode),
            'K' => {
                self.writes();
                match mode {
                    0 => self.erase(self.cy, self.cx, cols - 1),
                    1 => self.erase(self.cy, 0, self.cx),
                    2 => {
                        self.break_above(self.cy);
                        self.erase(self.cy, 0, cols - 1);
                    }
                    _ => {}
                }
            }
            'L' | 'M' => {
                self.writes();
                if self.cy >= self.top && self.cy <= self.bottom {
                    if last == 'L' {
                        self.scroll_down(self.cy, self.bottom, p1);
                    } else {
                        self.scroll_up(self.cy, self.bottom, p1.min(self.bottom - self.cy + 1));
                    }
                }
            }
            'P' => {
                self.writes();
                self.work += cols as u64;
                let blank = Cell::blank(self.pen.style.erased());
                self.grid.rows[self.cy].clean = None;
                let cells = &mut self.grid.rows[self.cy].cells;
                let start = character(cells, self.cx);
                let mut x = start;
                for _ in 0..p1 {
                    if x >= cols {
                        break;
                    }
                    x += if cells[x].w == 2 { 2 } else { 1 };
                }
                let n = (x - start).min(cols - start);
                cells[start..].rotate_left(n);
                cells[cols - n..].fill(blank);
                fix_pairs(cells);
            }
            '@' => {
                self.writes();
                self.work += cols as u64;
                let blank = Cell::blank(self.pen.style.erased());
                let row = &mut self.grid.rows[self.cy];
                row.clean = None;
                let start = character(&row.cells, self.cx);
                let n = p1.min(cols - start);
                row.cells[start..].rotate_right(n);
                row.cells[start..start + n].fill(blank);
                row.pad = 0;
                fix_pairs(&mut row.cells);
            }
            'X' => {
                self.writes();
                self.erase(
                    self.cy,
                    self.cx,
                    (self.cx + (p1 - 1).min(cols)).min(cols - 1),
                );
            }
            'S' => self.scroll_up(self.top, self.bottom, p1),
            'T' => self.scroll_down(self.top, self.bottom, p1),
            'Z' => {
                for _ in 0..p1 {
                    if self.cx == 0 {
                        break;
                    }
                    self.back_tab();
                }
                self.pending = false;
            }
            'I' => {
                for _ in 0..p1 {
                    if self.cx >= cols - 1 {
                        break;
                    }
                    self.tab();
                }
            }
            'g' if prefix == 0 => match mode {
                0 => {
                    self.doubt.tabs |= self.doubt.cursor;
                    let x = self.cx;
                    self.own_tabs()[x] = false;
                }
                3 => {
                    self.own_tabs().fill(false);
                    self.doubt.tabs = false;
                }
                _ => {}
            },
            'b' => {
                if let Some(ch) = self.last {
                    // Once the screen is full of it, every row's worth of
                    // it leaves the same screen: count those only once.
                    let row = cols / crate::supervisor::terminal::width(ch).max(1);
                    let full = row * (rows * 2 + 4);
                    let n = if p1 > full {
                        full + (p1 - full) % row
                    } else {
                        p1
                    };
                    for _ in 0..n {
                        self.print(ch);
                    }
                }
            }
            'r' => {
                let b = nums
                    .get(1)
                    .map_or(rows, |&n| if n == 0 { rows } else { n as usize })
                    - 1;
                if p1 - 1 < b && b < rows {
                    self.top = p1 - 1;
                    self.bottom = b;
                    self.home();
                }
            }
            's' => {
                self.saved = Some(self.save());
                self.doubt.saved = self.doubt.cursor;
            }
            'u' if prefix == 0 => self.restore_saved(),
            'm' if prefix == 0 => self.pen.style.apply(&nums),
            'h' | 'l' => {
                for &n in &nums {
                    if prefix == b'?' {
                        self.private_mode(n, last == 'h');
                    } else if n == 4 {
                        self.insert = last == 'h';
                    }
                }
            }
            _ => {}
        }
    }
    fn erase_display(&mut self, mode: u32) {
        let last = self.cols - 1;
        if mode == 0 || mode == 2 {
            self.grid.tail.clear();
        }
        match mode {
            0 => {
                self.writes();
                if self.cx == 0 {
                    self.break_above(self.cy);
                }
                self.erase(self.cy, self.cx, last);
                for y in self.cy + 1..self.rows {
                    self.erase(y, 0, last);
                }
                if self.cx == 0 && self.cy == 0 && !self.doubt.cursor {
                    self.screen_known();
                }
            }
            1 => {
                self.writes();
                self.erase(self.cy, 0, self.cx);
                for y in 0..self.cy {
                    self.erase(y, 0, last);
                }
            }
            2 => {
                self.break_above(0);
                for y in 0..self.rows {
                    self.erase(y, 0, last);
                }
                self.screen_known();
            }
            // The history goes, whichever screen is shown.
            3 => self.joined = false,
            _ => {}
        }
    }
    fn private_mode(&mut self, n: u32, set: bool) {
        match n {
            1 => self.app_cursor = set,
            6 => {
                self.pen.origin = set;
                self.home();
            }
            7 => self.wrap = set,
            25 => self.visible = set,
            66 => self.keypad = set,
            1004 => self.focus = set,
            47 | 1047 => self.set_alt(set, false),
            1048 if set => {
                self.alt_saved = Some(self.save());
                self.doubt.alt_saved = self.doubt.cursor;
            }
            1048 => {
                if self.alt_saved.is_some() {
                    self.doubt.cursor = self.doubt.alt_saved;
                }
                self.restore(self.alt_saved);
            }
            1049 => self.set_alt(set, true),
            2004 => self.paste = set,
            2026 => self.sync = set,
            _ => {
                if let Some(i) = MOUSE.iter().position(|&m| m == n) {
                    self.mouse[i] = set;
                }
            }
        }
    }
    fn set_alt(&mut self, on: bool, cursor: bool) {
        let (cols, rows) = (self.cols, self.rows);
        self.work += self.cells();
        if on && !self.alt() {
            if cursor {
                self.alt_saved = Some(self.save());
                self.doubt.alt_saved = self.doubt.cursor;
            }
            self.under = Some(std::mem::replace(&mut self.grid, Grid::blank(cols, rows)));
            self.top = 0;
            self.bottom = rows - 1;
            self.doubt.alt = false;
            self.keep = false;
            self.cx = 0;
            self.cy = 0;
            self.pending = false;
            self.cursor_known();
        } else if !on && self.alt() {
            let alt = std::mem::replace(&mut self.grid, self.under.take().unwrap());
            let keep = std::mem::take(&mut self.keep);
            let unsure = std::mem::take(&mut self.doubt.alt);
            self.top = 0;
            self.bottom = rows - 1;
            if cursor {
                let saved = self.alt_saved.take();
                let unsure = std::mem::take(&mut self.doubt.alt_saved);
                if let Some(s) = saved {
                    self.doubt.cursor = unsure;
                    self.restore(Some(s));
                    if self.wrap && s.pending && self.cx == cols - 1 {
                        self.pending = true;
                    }
                }
            }
            if keep {
                self.keep_rows(&alt);
                if unsure {
                    // Whether anything was kept decides about the screen.
                    self.doubt.main = true;
                    self.doubt.cursor = true;
                }
            }
        }
    }
    fn keep_rows(&mut self, alt: &Grid) {
        let Some(last) = alt.rows.iter().rposition(Row::has_text) else {
            return;
        };
        self.joined = alt.rows[last].wrapped != 0;
        self.grid = Grid::blank(self.cols, self.rows);
        self.cx = 0;
        self.cy = 0;
        self.pending = false;
        self.doubt.main = false;
        self.cursor_known();
    }

    // --- strings ------------------------------------------------------------
    /// A terminated OSC string; `over`: not all of it was kept.
    pub fn osc(&mut self, s: &str, over: bool) {
        if s == "7373;bt;keep-screen" {
            self.keep = self.alt();
        } else if let Some(rest) = s
            .strip_prefix("133;")
            .filter(|r| r.chars().nth(1).map_or(!r.is_empty(), |c| c == ';'))
        {
            self.prompt(rest);
        } else if let Some(rest) = s.strip_prefix("8;") {
            self.link = rest
                .split_once(';')
                .map(|(_, url)| url)
                .filter(|url| !over && is_link(url))
                .map(Into::into);
        } else if let Some(rest) = s.strip_prefix("7373;bt;image;").filter(|_| !over) {
            self.image(&rest.split(';').collect::<Vec<_>>());
        }
    }
    fn prompt(&mut self, rest: &str) {
        if self.alt() {
            return;
        }
        self.writes();
        if rest.starts_with('A') {
            self.grid.rows[self.cy].prompt = 1;
        } else if rest.starts_with('D') {
            let code = rest.get(2..).unwrap_or("").split(';').next().unwrap_or("");
            let digits = code.strip_prefix('-').unwrap_or(code);
            if !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && digits.bytes().any(|b| b != b'0')
            {
                // (Further up it is in the history.)
                let rows = &mut self.grid.rows[..=self.cy];
                if let Some(row) = rows.iter_mut().rev().find(|r| r.prompt != 0) {
                    row.prompt = 2;
                }
            }
        }
    }
    fn image(&mut self, p: &[&str]) {
        let digits = |s: &str, most: usize| {
            !s.is_empty()
                && s.len() <= most
                && !s.starts_with('0')
                && s.bytes().all(|b| b.is_ascii_digit())
        };
        if p.len() < 3 || !digits(p[0], 16) || !digits(p[1], 5) || !digits(p[2], 5) {
            return;
        }
        self.writes();
        let field = |i: usize| p.get(i).copied().unwrap_or("");
        let (x, y) = (self.cx, self.cy);
        if self.grid.rows[y].images.len() >= IMAGES_MAX {
            return;
        }
        let exact = field(5) == "0";
        let Some((c, r)) = exact
            .then(|| image_box(field(3), field(4), self.cols, self.rows, self.cols - x))
            .flatten()
        else {
            // How many cells it takes is decided by the page's font.
            self.doubt.why = Reason::ImageSize;
            self.doubt_screen();
            if field(6) != "1" {
                self.pending = false;
                self.doubt.cursor = true;
            }
            return;
        };
        self.grid.rows[y].images.push(Image {
            id: p[0].parse::<f64>().unwrap() as u64, // (as JavaScript reads it)
            x,
            c,
            r,
        });
        if field(6) == "1" {
            return;
        }
        self.pending = false;
        for _ in 1..r {
            self.index();
        }
        self.cx = (self.cx + c as usize).min(self.cols - 1);
    }

    // --- another size -------------------------------------------------------
    pub fn resize(&mut self, cols: usize, rows: usize) {
        if cols == self.cols && rows == self.rows {
            return;
        }
        // Where the text and the cursor go depends on each other.
        if self.alt() {
            let d = self.doubt.cursor || self.doubt.alt;
            (self.doubt.cursor, self.doubt.alt) = (d, d);
            let d = self.doubt.alt_saved || self.doubt.main;
            (self.doubt.alt_saved, self.doubt.main) = (d, d);
        } else {
            let d = self.doubt.cursor || self.doubt.main;
            (self.doubt.cursor, self.doubt.main) = (d, d);
        }
        if let Some(tabs) = &mut self.tabs {
            for x in tabs.len()..cols {
                tabs.push(x % 8 == 0);
            }
            tabs.truncate(cols);
        }
        let last = self.printed;
        let main = self.under.as_mut().unwrap_or(&mut self.grid);
        let tail = std::mem::take(&mut main.tail);
        main.rows.extend(tail);
        if cols != self.cols {
            self.cols = cols;
            let wrap = self.wrap;
            if let Some(under) = &mut self.under {
                for row in &mut self.grid.rows {
                    let mut next = Row::blank(cols);
                    next.clean = None;
                    for (x, c) in row.cells.drain(..).enumerate().take(cols) {
                        if x + usize::from(c.w) <= cols {
                            next.cells[x] = c;
                        }
                    }
                    if row.wrapped <= cols {
                        next.wrapped = row.wrapped;
                        next.pad = row.pad;
                    }
                    next.prompt = row.prompt;
                    next.images = std::mem::take(&mut row.images);
                    *row = next;
                }
                let mut cursor = self.alt_saved;
                under.rows = reflow(
                    std::mem::take(&mut under.rows),
                    &mut cursor,
                    cols,
                    wrap,
                    last,
                );
                self.alt_saved = cursor;
                self.pending = false;
            } else {
                let mut cursor = Some(self.save());
                self.grid.rows = reflow(
                    std::mem::take(&mut self.grid.rows),
                    &mut cursor,
                    cols,
                    wrap,
                    last,
                );
                let cursor = cursor.unwrap();
                (self.cx, self.cy, self.pending) = (cursor.x, cursor.y, cursor.pending);
            }
        }
        if let Some(mut under) = self.under.take() {
            self.cy = self.fit(None, self.cy, rows);
            let y = self.alt_saved.map_or(rows - 1, |s| s.y);
            let y = self.fit(Some(&mut under), y, rows);
            if let Some(s) = &mut self.alt_saved {
                s.y = y.min(rows - 1);
            }
            self.under = Some(under);
        } else {
            let mut grid = std::mem::take(&mut self.grid);
            self.cy = self.fit(Some(&mut grid), self.cy, rows);
            self.grid = grid;
        }
        self.rows = rows;
        self.cx = self.cx.min(cols - 1);
        self.cy = self.cy.min(rows - 1);
        self.top = 0;
        self.bottom = rows - 1;
    }
    /// `None`: the alternate screen, which has no history.
    fn fit(&mut self, main: Option<&mut Grid>, mut cy: usize, rows: usize) -> usize {
        let (cols, last) = (self.cols, self.printed);
        let history = main.is_some();
        let mut joined = self.joined;
        let grid = main.unwrap_or(&mut self.grid);
        while grid.rows.len() > rows {
            let low = grid.rows.len() - 1;
            let row = &grid.rows[low];
            if cy < low
                && cy < rows
                && row.images.is_empty()
                && row.prompt == 0
                && row.content(last) == 0
            {
                grid.rows.pop();
            } else if history && cy == 0 {
                grid.tail = grid.rows.split_off(rows);
            } else {
                let top = grid.rows.remove(0);
                if history {
                    joined = top.wrapped != 0;
                }
                cy = cy.saturating_sub(1);
            }
        }
        while grid.rows.len() < rows {
            grid.rows.push(Row::blank(cols));
        }
        self.joined = joined;
        cy
    }
}

/// `reflowScreen`: the main screen, folded again to `cols`.
fn reflow(
    rows: Vec<Row>,
    cursor: &mut Option<Saved>,
    cols: usize,
    wrap: bool,
    last: u64,
) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::new();
    let mut col = 0;
    let mut open = false; // the last row of `out` is still being filled
    let at = cursor.filter(|c| c.y < rows.len()).map(|c| {
        let x = c.x.min(rows[c.y].cells.len() - 1) + usize::from(c.pending);
        (c.y, x)
    });
    let mut place = |out: &Vec<Row>, col: usize| {
        if let Some(c) = cursor.as_mut() {
            c.y = out.len() - 1;
            c.x = col.min(cols - 1);
            c.pending = col == cols && wrap;
        }
    };
    let n = rows.len();
    for (y, row) in rows.into_iter().enumerate() {
        if !open {
            out.push(Row::blank(cols));
            col = 0;
        }
        let here = at.filter(|&(cy, _)| cy == y).map(|(_, x)| x);
        let joins = row.wrapped != 0 && y + 1 < n;
        let end = if joins {
            row.wrapped - row.pad
        } else {
            row.content(last).max(here.unwrap_or(0))
        };
        let extent = row.images.iter().map(|im| im.x + 1).fold(end, usize::max);
        if extent == 0 && row.prompt != 0 {
            out.last_mut().unwrap().prompt = row.prompt;
        }
        // (Past the row there is nothing: the cursor may stand behind it.)
        let blank = Cell::blank(Style::default());
        let mut cells = row.cells.into_iter();
        for x in 0..extent {
            let cell = cells.next().unwrap_or_else(|| blank.clone());
            if col + usize::from(cell.w) > cols {
                let dest = out.last_mut().unwrap();
                dest.wrapped = cols;
                dest.pad = cols - col;
                out.push(Row::blank(cols));
                col = 0;
            }
            let dest = out.last_mut().unwrap();
            if x == 0 && row.prompt != 0 {
                dest.prompt = row.prompt;
            }
            dest.images.extend(
                row.images
                    .iter()
                    .filter(|im| im.x == x)
                    .map(|im| Image { x: col, ..*im }),
            );
            if here == Some(x) {
                place(&out, col);
            }
            let dest = out.last_mut().unwrap();
            dest.cells[col] = cell;
            dest.clean = None;
            col += 1;
        }
        if here.is_some_and(|x| x >= extent) {
            place(&out, col);
        }
        open = joins;
    }
    out
}

/// The first cell of the character at `x`, or of the next one.
fn character(cells: &[Cell], x: usize) -> usize {
    if x < cells.len() - 1 && cells[x].w == 0 {
        x + 1
    } else {
        x
    }
}
fn fix_pairs(cells: &mut [Cell]) {
    for x in 0..cells.len() {
        let w = cells[x].w;
        let broken = w == 0 && (x == 0 || cells[x - 1].w != 2)
            || w == 2 && cells.get(x + 1).is_none_or(|c| c.w != 0);
        if broken {
            cells[x] = Cell::blank(cells[x].style);
        }
    }
}

/// `parseInt(s, 10)`, 0 where that is NaN. (Only digits and `:;<=>?` come
/// here. Beyond 32 bits every use of a number is past its limit.)
fn number(s: &str) -> u32 {
    s.bytes().take_while(u8::is_ascii_digit).fold(0u32, |n, b| {
        n.saturating_mul(10).saturating_add((b - b'0').into())
    })
}

/// JavaScript's `\s`
fn js_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// `tcIsLinkUrl`
pub(super) fn is_link(url: &str) -> bool {
    let rest = ["https://", "http://"].iter().find_map(|p| {
        url.get(..p.len())
            .filter(|s| s.eq_ignore_ascii_case(p))
            .map(|_| &url[p.len()..])
    });
    rest.is_some_and(|r| {
        r.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '[')
            && !r.contains(|c: char| c <= '\u{20}' || c == '\u{7f}' || js_space(c))
    })
}

/// `tcImageBox` for an image that fills the box it asked for, in cells or
/// in parts of the screen: then the size of a cell cancels out. `None`: it
/// does not, or it is too near to the next cell to be sure.
fn image_box(w: &str, h: &str, cols: usize, rows: usize, room: usize) -> Option<(u32, u32)> {
    let ask = |spec: &str, whole: usize| {
        let (n, part) = spec.strip_suffix('%').map_or((spec, false), |n| (n, true));
        (!n.is_empty() && n.len() <= 5 && n.bytes().all(|b| b.is_ascii_digit()))
            .then(|| n.parse::<f64>().unwrap())
            .filter(|&n| n > 0.0)
            .map(|n| if part { whole as f64 * n / 100.0 } else { n })
    };
    let (mut w, mut h) = (ask(w, cols)?, ask(h, rows)?);
    let room = room.max(1) as f64;
    if w > room {
        h = h * room / w;
        w = room;
    }
    if h > IMAGE_ROWS_MAX {
        w = w * IMAGE_ROWS_MAX / h;
        h = IMAGE_ROWS_MAX;
    }
    let cells = |n: f64| {
        let over = n - 1e-6;
        ((over - over.round()).abs() > 1e-9).then(|| over.ceil().max(1.0) as u32)
    };
    Some((cells(w)?, cells(h)?))
}

/// `TC_DEC_GRAPHICS`
pub(super) fn graphics(c: char) -> char {
    const MAP: &str = "◆▒␉␌␍␊°±␤␋┘┐┌└┼⎺⎻─⎼⎽├┤┴┬│≤≥π";
    match c {
        '`'..='{' => MAP.chars().nth(c as usize - '`' as usize).unwrap(),
        '}' => '£',
        '~' => '·',
        _ => c,
    }
}
