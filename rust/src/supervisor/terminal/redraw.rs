//! A recorded state as output: ordinary sequences that bring any screen of
//! the page's terminal of that size into this state.
//!
//! They ask nothing, ring nothing, set no clipboard, and move no line into
//! the history. The history itself stays as it is. Whether its last row goes
//! on in the first one of the screen can be ended by output, not begun: it
//! is kept where the page has it. A cursor that was saved outside of the
//! screen is saved at its edge.
use super::screen::{Cell, Grid, Pen, Saved, Screen, Style, MOUSE};
use super::state::sgr;
use super::{width, Follower, State};
use std::fmt::Write;

/// The state can't be brought about by output alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inexpressible {
    /// Rows wait below a window that became lower: only a resize hides rows.
    HiddenRows,
    /// A row goes on at another width than the screen has (the alternate
    /// screen after a wider window), or on the last row of a tiny screen.
    Wrap,
    /// The next character wraps, but not because of the one printed last.
    PendingWrap,
    /// An image wider than the room it has now.
    Image,
    /// The character printed last has gone, or is on the main screen, and
    /// there is no place to print it unseen.
    LastCharacter,
    /// The sequences were tried and gave something else.
    Unproven,
}
use Inexpressible as No;

/// Blank the screen from row 1 on without writing over what the history's
/// last row goes on with: that would end it.
const BLANK: &str = "\x1b[H\x1b[99999P\x1b[K\x1b[1;2H\x1b[J";

struct Out {
    s: String,
    /// The history goes on in the first row, and stays so.
    joined: bool,
    style: Style,
    link: Option<String>,
}
impl Out {
    fn go(&mut self, y: usize, x: usize) {
        let _ = write!(self.s, "\x1b[{};{}H", y + 1, x + 1);
    }
    fn mode(&mut self, n: u32, on: bool) {
        let _ = write!(self.s, "\x1b[?{n}{}", if on { 'h' } else { 'l' });
    }
    fn style(&mut self, style: Style) {
        if self.style != style {
            let _ = write!(self.s, "\x1b[0;{}m", sgr(style));
            self.style = style;
        }
    }
    fn link(&mut self, link: Option<&str>) {
        if self.link.as_deref() != link {
            let _ = write!(self.s, "\x1b]8;;{}\x1b\\", link.unwrap_or(""));
            self.link = link.map(String::from);
        }
    }
    fn plain(&mut self) {
        self.style(Style::default());
        self.link(None);
    }
    fn cell(&mut self, c: &Cell) {
        self.style(c.style);
        self.link(c.link.as_deref());
        self.s.push(c.ch);
        self.s.push_str(c.marks.as_deref().unwrap_or(""));
    }
    fn charsets(&mut self, [g0, g1, so]: [bool; 3]) {
        let set = |on| if on { '0' } else { 'B' };
        let _ = write!(self.s, "\x1b({}\x1b){}", set(g0), set(g1));
        self.s.push(if so { '\x0e' } else { '\x0f' });
    }
    /// The pen, but for the origin: setting that moves the cursor.
    fn pen(&mut self, pen: &Pen) {
        self.charsets(pen.charsets);
        self.style(pen.style);
    }
    /// The cursor, inside the region `top` begins and with the origin set.
    fn place(&mut self, y: usize, x: usize, top: usize, origin: bool) {
        if !origin {
            self.go(y, x);
            return;
        }
        self.mode(6, true); // …and it is at the region's top.
        if y != top {
            let _ = write!(
                self.s,
                "\x1b[{}{}",
                y.abs_diff(top),
                if y > top { 'B' } else { 'A' }
            );
        }
        let _ = write!(self.s, "\x1b[{}G", x + 1);
    }

    /// `last`: the cell to leave out. `print`: text may be printed.
    fn paint(
        &mut self,
        grid: &Grid,
        last: Option<(usize, usize)>,
        print: bool,
    ) -> Result<(), Inexpressible> {
        let rows = &grid.rows;
        let cols = rows[0].cells.len();
        // First the rows that go on: by wrapping a character. What was
        // printed for it is deleted, which leaves the wrap.
        for (y, row) in rows.iter().enumerate().filter(|(_, r)| r.wrapped != 0) {
            let end = &row.cells[cols - 1];
            let low = y == rows.len() - 1;
            if row.wrapped != cols || !print || (low && rows.len() < 3) {
                return Err(No::Wrap);
            }
            if low {
                // Below a region the cursor stays on its row.
                let _ = write!(self.s, "\x1b[1;{y}r");
            }
            self.go(y, cols - 1);
            let next = if low { y } else { y + 1 };
            if row.pad == 1 {
                self.style(end.style);
                self.s.push('\u{3000}');
                self.plain();
            } else {
                self.s.push_str("xx");
                self.go(y, cols - 1);
                self.s.push_str("\x1b[P");
            }
            self.go(next, 0);
            let _ = write!(self.s, "\x1b[{}P", 1 + row.pad);
            if low {
                self.s.push_str("\x1b[r");
            }
        }
        for (y, row) in rows.iter().enumerate() {
            let mut at = usize::MAX; // where the cursor is on this row
            let mut x = 0;
            while x < cols {
                let c = &row.cells[x];
                let w = usize::from(c.w.max(1));
                let left_out =
                    last == Some((y, x)) && x >= row.same || row.pad == 1 && x == cols - 1;
                if c.is_default() || left_out {
                    x += w;
                    continue;
                }
                if at != x {
                    self.go(y, x);
                }
                if print {
                    self.cell(c);
                } else if c.is_erased() {
                    self.style(c.style);
                    self.s.push_str("\x1b[X");
                    x += 1;
                    continue;
                } else {
                    return Err(No::LastCharacter);
                }
                x += w;
                at = x;
            }
            self.plain();
            // Written again as it was (if that ends with the character
            // printed last: see there).
            if row.same > 0
                && (y > 0 || self.joined)
                && last.is_none_or(|l| l.0 != y || l.1 >= row.same)
            {
                self.go(y, 0);
                for c in row.cells[..row.same].iter().filter(|c| c.w != 0) {
                    self.cell(c);
                }
                self.plain();
            }
            if row.prompt != 0 {
                self.go(y, 0);
                self.s.push_str("\x1b]133;A\x1b\\");
                if row.prompt == 2 {
                    self.s.push_str("\x1b]133;D;1\x1b\\");
                }
            }
            for im in &row.images {
                if im.x >= cols || im.c as usize > cols - im.x {
                    return Err(No::Image);
                }
                self.go(y, im.x);
                let (id, c, r) = (im.id, im.c, im.r);
                let _ = write!(self.s, "\x1b]7373;bt;image;{id};1;1;{c};{r};0;1\x1b\\");
            }
        }
        Ok(())
    }

    /// Print the character that was printed last, at its place, where the
    /// cursor was put already.
    fn last(&mut self, grid: &Grid, y: usize, x: usize, ch: char) {
        let row = &grid.rows[y];
        let c = &row.cells[x];
        if row.same > x {
            self.s.push('\r');
            for c in row.cells[..x].iter().filter(|c| c.w != 0) {
                self.cell(c);
            }
        }
        // Another text over the first cells of a row ends the wrap before
        // it. Moved in between the others it does not.
        let between = row.pad == 0 && (x == 0 || row.same == x);
        if between {
            self.plain();
            let _ = write!(self.s, "\x1b[{}P\x1b[4h", c.w);
        }
        self.charsets([c.ch != ch, false, false]);
        self.style(c.style);
        self.link(c.link.as_deref());
        self.s.push(ch);
        self.s.push_str(c.marks.as_deref().unwrap_or(""));
        self.charsets([false; 3]);
        if between {
            self.s.push_str("\x1b[4l");
        }
    }
    /// Print the cell at the right edge again: the next character wraps.
    fn edge(&mut self, grid: &Grid, y: usize) -> Result<(), Inexpressible> {
        let row = &grid.rows[y];
        let cols = row.cells.len();
        let x = cols - if row.cells[cols - 1].w == 0 { 2 } else { 1 };
        if row.wrapped != 0 && row.pad == 1 {
            return Err(No::PendingWrap);
        }
        self.go(y, x);
        self.cell(&row.cells[x]);
        Ok(())
    }
    fn save(&mut self, at: &Saved, how: &str) {
        self.mode(6, at.pen.origin);
        self.go(at.y, at.x);
        self.pen(&at.pen);
        self.s.push_str(how);
        self.mode(6, false);
        self.charsets([false; 3]);
        self.plain();
    }
}

impl State {
    /// What to send a page of this size, after the replay, so that its
    /// terminal is in this state. It works from whatever the replay left.
    /// (Two things only a reset undoes: that a character was printed, that
    /// a cursor was saved. Where the state has none, the program reset the
    /// terminal, and the replay holds that or nothing of either.)
    pub fn redraw(&self) -> Result<Vec<u8>, Inexpressible> {
        let s = self.within().to_screen().map_err(|_| No::Unproven)?;
        let mut out = Out {
            s: String::new(),
            joined: s.joined && s.last.is_some(),
            style: Style::default(),
            link: None,
        };
        // Known ground, the screen blank. An alternate screen that is to be
        // kept goes into the history when it is left, unless it is blank.
        // Leaving it by ?1049 also forgets the cursor saved with it.
        let _ = write!(
            out.s,
            "\x1b[?2026h\x1b[r\x1b[?6l\x1b[0m{BLANK}\x1b[?47l\x1b[?47h\x1b[?1049l\
             \x1b[r\x1b[?6l\x1b[?7h\x1b[4l\x1b(B\x1b)B\x0f\x1b[0m\x1b]8;;\x1b\\"
        );
        if out.joined {
            // (Printed on a blank row, the character takes `same` away.)
            let _ = write!(out.s, "{BLANK}\x1b[Hx\x1b[H\x1b[P");
        } else {
            out.s.push_str("\x1b[H\x1b[J");
        }
        out.draw(&s)?;
        out.s.push_str(if s.sync { "" } else { "\x1b[?2026l" });
        let bytes = out.s.into_bytes();

        // Not trusted but tried, on the terminal the page's is held to.
        let (cols, rows) = self.size();
        let mut page = Follower::new(cols, rows);
        page.screen.joined = self.joined();
        page.feed(&bytes);
        let (at, got) = page.state().map_err(|_| No::Unproven)?;
        let same = at == bytes.len() as u64 && got == self.within();
        same.then_some(bytes).ok_or(No::Unproven)
    }
}

impl Out {
    fn draw(&mut self, s: &Screen) -> Result<(), Inexpressible> {
        let cols = s.cols;
        let main = s.under.as_ref().unwrap_or(&s.grid);
        if !main.tail.is_empty() {
            return Err(No::HiddenRows);
        }
        self.s.push_str("\x1b[3g");
        for x in 0..cols {
            if s.tabs.as_ref().map_or(x % 8 == 0, |t| t[x]) {
                self.go(0, x);
                self.s.push_str("\x1bH");
            }
        }

        let last = s.last_at();
        let on_main = last.filter(|l| l.0 == 0).map(|(_, y, x)| (y, x));
        self.paint(main, on_main, s.last.is_some())?;
        if let Some(at) = s.alt_saved {
            if at.pending {
                self.mode(6, at.pen.origin);
                if s.last.is_none() || at.x != cols - 1 {
                    return Err(No::PendingWrap);
                }
                if on_main.is_some_and(|(y, x)| y == at.y && x + 2 >= cols) && s.under.is_none() {
                    // (It would be the one printed last, and is not painted.)
                    return Err(No::PendingWrap);
                }
                self.edge(main, at.y)?;
                self.link(None);
                self.pen(&at.pen);
                self.s.push_str("\x1b[?1048h");
                self.mode(6, false);
                self.charsets([false; 3]);
                self.plain();
            } else {
                self.save(&at, "\x1b[?1048h");
            }
        }
        if let Some(at) = s.saved {
            self.save(&at, "\x1b7");
        }

        let mut here = on_main;
        if s.under.is_some() {
            if let (Some((y, x)), Some(ch)) = (on_main, s.last) {
                self.go(y, x);
                self.last(main, y, x, ch);
                self.plain();
            }
            here = last.filter(|l| l.0 == 1).map(|(_, y, x)| (y, x));
            let unseen = s.last.filter(|_| last.is_none());
            // With nothing printed on it, the alternate screen can be drawn
            // without printing: then what was printed before stays the last.
            let bare = s
                .grid
                .rows
                .iter()
                .all(|r| r.wrapped == 0 && r.cells.iter().all(Cell::is_erased));
            if let Some(ch) = unseen {
                let _ = write!(self.s, "\x1b[?47h{ch}\x1b[?47l");
            }
            self.s.push_str("\x1b[?47h");
            self.paint(&s.grid, here, !bare && on_main.is_none())?;
            if let Some(ch) = unseen.filter(|_| !bare && !s.pending) {
                self.unseen(&s.grid, ch)?;
            }
            if s.keep {
                self.s.push_str("\x1b]7373;bt;keep-screen\x1b\\");
            }
        }
        self.finish(s, here, last.is_none())?;

        for (n, on) in [
            (7, s.wrap),
            (1, s.app_cursor),
            (25, s.visible),
            (1004, s.focus),
            (2004, s.paste),
        ] {
            self.mode(n, on);
        }
        for (i, &n) in MOUSE.iter().enumerate() {
            self.mode(n, s.mouse[i]);
        }
        self.s
            .push_str(if s.insert { "\x1b[4h" } else { "\x1b[4l" });
        self.s.push_str(if s.keypad { "\x1b=" } else { "\x1b>" });
        let _ = write!(self.s, "\x1b[{} q", s.shape);
        self.pen(&s.pen);
        self.link(s.link.as_deref());
        Ok(())
    }

    /// The character printed last, the region and the cursor. `here`: where
    /// that character is on the screen shown; `gone`: it is on neither.
    fn finish(
        &mut self,
        s: &Screen,
        here: Option<(usize, usize)>,
        gone: bool,
    ) -> Result<(), Inexpressible> {
        let (cols, grid) = (s.cols, &s.grid);
        let origin = s.pen.origin;
        let full = (s.top, s.bottom) == (0, s.rows - 1);
        let alt = s.under.is_some();
        let region = |out: &mut Self| {
            if !full {
                let _ = write!(out.s, "\x1b[{};{}r", s.top + 1, s.bottom + 1);
            }
        };
        let char_width = s.last.map_or(1, width);
        if !s.pending {
            if let (Some((y, x)), Some(ch)) = (here, s.last) {
                self.go(y, x);
                self.last(grid, y, x, ch);
            } else if let (false, true, Some(ch)) = (alt, gone, s.last) {
                self.plain();
                let _ = write!(self.s, "\x1b[?47h{ch}\x1b[?47l");
            }
            region(self);
            self.place(s.cy, s.cx, s.top, origin);
            return Ok(());
        }
        let ch = s.last.ok_or(No::PendingWrap)?;
        let edge = cols - char_width;
        if s.cx != cols - 1 {
            // ESC E keeps a wrap that was to come, at the row's start.
            return Err(No::PendingWrap);
        }
        if here == Some((s.cy, edge)) {
            region(self);
            self.place(s.cy, edge, s.top, origin);
            self.last(grid, s.cy, edge, ch);
            return Ok(());
        }
        let row = &grid.rows[s.cy];
        let end = &row.cells[cols - 1];
        if gone && row.wrapped == 0 && row.cells[edge..].iter().all(Cell::is_erased) {
            // Print it at the edge and erase it there.
            region(self);
            self.place(s.cy, edge, s.top, origin);
            self.link(None);
            self.s.push(ch);
            self.style(end.style);
            self.s.push_str("\x1b[K");
            return Ok(());
        }
        // The cursor that ?1049 brings back brings the wrap back, too.
        if alt || !full || s.alt_saved.is_some() {
            return Err(No::PendingWrap);
        }
        self.mode(6, origin);
        self.edge(grid, s.cy)?;
        self.pen(&s.pen);
        self.s.push_str("\x1b[?1048h");
        self.mode(6, false);
        self.charsets([false; 3]);
        if let Some((y, x)) = here {
            self.go(y, x);
            self.last(grid, y, x, ch);
            self.s.push_str("\x1b[?47h\x1b[?1049l");
        } else {
            let _ = write!(self.s, "\x1b[?47h{ch}\x1b[?1049l");
        }
        self.style = s.pen.style;
        Ok(())
    }

    /// Print `ch` and erase it again, on a cell that is erased anyway.
    fn unseen(&mut self, grid: &Grid, ch: char) -> Result<(), Inexpressible> {
        let w = width(ch);
        let place = grid.rows.iter().enumerate().find_map(|(y, row)| {
            if row.wrapped != 0 {
                return None;
            }
            (1..=row.cells.len().saturating_sub(w))
                .find(|&x| {
                    let c = &row.cells[x..x + w];
                    x != row.same && c.iter().all(Cell::is_erased) && c[0].style == c[w - 1].style
                })
                .map(|x| (y, x, row.cells[x].style))
        });
        let (y, x, style) = place.ok_or(No::LastCharacter)?;
        self.go(y, x);
        self.plain();
        self.s.push(ch);
        self.go(y, x);
        self.style(style);
        let _ = write!(self.s, "\x1b[{w}X");
        self.plain();
        Ok(())
    }
}
