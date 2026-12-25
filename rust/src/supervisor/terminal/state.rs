//! The record of a terminal (BT-009 FR-51), version 1. The shared cases hold
//! the same JSON, made by the page's terminal.
//!
//! Only what counts from here on is written, in one way only, so that equal
//! terminals have equal records:
//! * a saved cursor stays where it was saved, also outside of a screen that
//!   became smaller: a larger one finds it there again;
//! * `pad` and `same` only where the row (above) goes on, own tab stops only
//!   where they differ from every 8th column, blanks at a row's end not at
//!   all.
use super::screen::{
    graphics, is_link, Cell, Color, Grid, Image, Pen, Row, Saved, Screen, Style, ATTRS, MOUSE,
};
use super::{size, width, Reason, Unknown, CELLS_MAX};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io;
use std::sync::Arc;

pub const VERSION: u32 = 1;
/// The most an encoded record takes. A screen of 200 × 50 with another
/// 24-bit colour in every cell takes about a tenth of it.
pub const STATE_MAX: usize = 4 * 1024 * 1024;

const TOO_LARGE: Unknown = Unknown {
    reason: Reason::TooLarge,
};
/// The rows of the screen with the hidden ones below it.
fn fits(cols: usize, rows: usize, tail: usize) -> bool {
    tail <= STATE_MAX / 64
        && (rows + tail)
            .checked_mul(cols)
            .is_some_and(|n| n <= 2 * CELLS_MAX)
}

fn unset<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// Text, then its SGR parameters, then its link; the last two left out
/// where they are empty.
type Run = Vec<String>;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(super) struct Line {
    #[serde(skip_serializing_if = "unset")]
    text: Vec<Run>,
    #[serde(skip_serializing_if = "unset")]
    wrapped: usize,
    #[serde(skip_serializing_if = "unset")]
    pad: usize,
    #[serde(skip_serializing_if = "unset")]
    prompt: u8,
    #[serde(skip_serializing_if = "unset")]
    same: usize,
    /// Number, column, columns, rows.
    #[serde(skip_serializing_if = "unset")]
    images: Vec<(u64, usize, u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    x: usize,
    y: usize,
    /// The next character wraps first.
    pending: bool,
    style: String,
    /// G0 and G1 are the line drawing set; G1 is in use.
    charsets: [bool; 3],
    origin: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Last {
    ch: char,
    /// 0 main, 1 alternate, 2 `tail`; row; column.
    at: Option<(u8, usize, usize)>,
}

/// The page supports none of them and says so when asked (FR-51).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Keys {
    kitty: bool,
    flags: u32,
    depth: u32,
    modify_other_keys: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    version: u32,
    cols: usize,
    rows: usize,
    main: Vec<Line>,
    /// Rows below the main screen that a higher window brings back.
    tail: Vec<Line>,
    alt: Option<Vec<Line>>,
    /// The history's last row goes on in the main screen's first one.
    joined: bool,
    cursor: Cursor,
    link: Option<String>,
    saved: Option<Cursor>,
    alt_saved: Option<Cursor>,
    region: (usize, usize),
    insert: bool,
    wrap: bool,
    tabs: Option<Vec<usize>>,
    app_cursor: bool,
    keypad: bool,
    visible: bool,
    shape: u8,
    focus: bool,
    mouse: Vec<u32>,
    paste: bool,
    sync: bool,
    keep: bool,
    last: Option<Last>,
    keys: Keys,
}

/// The rows of the table in FR-51.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Screen,
    TextAndMovement,
    DisplayAndInput,
    ExtendedKeys,
}
/// The first thing two states differ in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Difference {
    pub item: Item,
    pub what: &'static str,
}

pub(super) fn sgr(style: Style) -> String {
    let mut out: Vec<String> = (0..8)
        .filter(|i| style.attrs & 1 << i != 0)
        .map(|i| ATTRS[i].to_string())
        .collect();
    for (code, color) in [(38, style.fg), (48, style.bg)] {
        match color {
            Color::Unset => {}
            Color::Index(n) => out.push(format!("{code};5;{n}")),
            Color::Rgb(r, g, b) => out.push(format!("{code};2;{r};{g};{b}")),
        }
    }
    out.join(";")
}

/// `room`: how much may still be written. Each run repeats its link, which
/// can make a record far larger than the screen it is of.
fn line(row: &Row, goes_on_from: bool, room: &mut usize) -> Option<Line> {
    let wide = |c: &Cell| c.w != 0;
    let used = row.cells.iter().rposition(|c| !c.is_default());
    let mut text: Vec<Run> = Vec::new();
    let mut before: Option<&Cell> = None;
    for c in row.cells[..used.map_or(0, |x| x + 1)]
        .iter()
        .filter(|c| wide(c))
    {
        if before.is_none_or(|b| b.style != c.style || b.link != c.link) {
            let mut run = vec![String::new()];
            if c.style != Style::default() || c.link.is_some() {
                run.push(sgr(c.style));
            }
            let link = c.link.as_deref();
            let repeated = run.get(1).map_or(0, String::len) + link.map_or(0, str::len);
            *room = room.checked_sub(5 + repeated)?;
            run.extend(link.map(String::from));
            text.push(run);
        }
        *room = room.checked_sub(c.ch.len_utf8() + c.marks.as_ref().map_or(0, |m| m.len()))?;
        let run = &mut text.last_mut().unwrap()[0];
        run.push(c.ch);
        run.push_str(c.marks.as_deref().unwrap_or(""));
        before = Some(c);
    }
    Some(Line {
        text,
        wrapped: row.wrapped,
        pad: if row.wrapped != 0 { row.pad } else { 0 },
        prompt: row.prompt,
        same: if goes_on_from { row.same } else { 0 },
        images: row.images.iter().map(|i| (i.id, i.x, i.c, i.r)).collect(),
    })
}
fn lines(rows: &[Row], joined: bool, room: &mut usize) -> Option<Vec<Line>> {
    rows.iter()
        .enumerate()
        .map(|(y, row)| {
            line(
                row,
                if y > 0 {
                    rows[y - 1].wrapped != 0
                } else {
                    joined
                },
                room,
            )
        })
        .collect()
}
fn cursor(s: &Saved) -> Cursor {
    Cursor {
        x: s.x,
        y: s.y,
        pending: s.pending,
        style: sgr(s.pen.style),
        charsets: s.pen.charsets,
        origin: s.pen.origin,
    }
}

impl State {
    pub(super) fn of(s: &Screen) -> Result<Self, Unknown> {
        Self::write(s).ok_or(TOO_LARGE)
    }
    fn write(s: &Screen) -> Option<Self> {
        let (cols, rows) = (s.cols, s.rows);
        let (main, alt) = match &s.under {
            Some(main) => (main, Some(&s.grid)),
            None => (&s.grid, None),
        };
        let at = |saved: Option<Saved>| saved.map(|s| cursor(&s));
        if !fits(cols, rows, main.tail.len()) {
            return None;
        }
        let room = &mut { STATE_MAX };
        Some(Self {
            version: VERSION,
            cols,
            rows,
            main: lines(&main.rows, s.joined, room)?,
            tail: lines(
                &main.tail,
                main.rows.last().is_some_and(|r| r.wrapped != 0),
                room,
            )?,
            alt: match alt {
                Some(g) => Some(lines(&g.rows, false, room)?),
                None => None,
            },
            joined: s.joined,
            cursor: cursor(&Saved {
                x: s.cx,
                y: s.cy,
                pending: s.pending,
                pen: s.pen,
            }),
            link: s.link.as_deref().map(String::from),
            saved: at(s.saved).map(|c| Cursor {
                pending: false, // (ESC 8 does not bring it back)
                ..c
            }),
            alt_saved: at(s.alt_saved),
            region: (s.top, s.bottom),
            insert: s.insert,
            wrap: s.wrap,
            tabs: s
                .tabs
                .as_ref()
                .filter(|t| t.iter().enumerate().any(|(x, &t)| t != (x % 8 == 0)))
                .map(|t| (0..cols).filter(|&x| t[x]).collect()),
            app_cursor: s.app_cursor,
            keypad: s.keypad,
            visible: s.visible,
            shape: s.shape,
            focus: s.focus,
            mouse: (0..4).filter(|&i| s.mouse[i]).map(|i| MOUSE[i]).collect(),
            paste: s.paste,
            sync: s.sync,
            keep: s.keep,
            last: s.last.map(|ch| Last {
                ch,
                at: s.last_at(),
            }),
            keys: Keys::default(),
        })
    }

    /// As output can set it: a saved cursor is on the screen.
    pub(super) fn within(&self) -> Self {
        let mut s = self.clone();
        for c in [&mut s.saved, &mut s.alt_saved].into_iter().flatten() {
            c.x = c.x.min(self.cols - 1);
            c.y = c.y.min(self.rows - 1);
        }
        s
    }
    /// What a page that was drawn again has to have in common with this
    /// ([`super::hold::Witness`]). Two differences are allowed (BT-009
    /// FR-51): whether the history's last row goes on in the first one (a
    /// page that folded the history at another width need not agree; copied
    /// text, the search and a link across the two show it), and how far
    /// outside of the screen a cursor was saved. That one can show when the
    /// window changes again: a program that restores the cursor on a larger
    /// one finds it at the old edge, and the main screen under the alternate
    /// one can be folded a row further up or down.
    pub(super) fn on_page(&self) -> Self {
        let mut s = self.within();
        s.joined = false;
        s.main[0].same = 0;
        s
    }
    pub(super) fn joined(&self) -> bool {
        self.joined
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols as u16, self.rows as u16)
    }

    pub fn encode(&self) -> Result<Vec<u8>, Unknown> {
        self.check_size()?;
        Ok(serde_json::to_vec(self).expect("a state is plain data"))
    }
    pub(super) fn check_size(&self) -> Result<(), Unknown> {
        struct Room(usize);
        impl io::Write for Room {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0 = self.0.checked_sub(b.len()).ok_or(io::ErrorKind::Other)?;
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        serde_json::to_writer(Room(STATE_MAX), self).map_err(|_| TOO_LARGE)
    }

    /// Accept only what [`Self::encode`] can have written.
    pub fn decode(bytes: &[u8]) -> Result<Self, Unknown> {
        let failed = |reason| Unknown { reason };
        if bytes.len() > STATE_MAX {
            return Err(failed(Reason::TooLarge));
        }
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }
        let v: Version = serde_json::from_slice(bytes).map_err(|_| failed(Reason::Damaged))?;
        if v.version != VERSION {
            return Err(failed(Reason::UnknownVersion));
        }
        let state: Self = serde_json::from_slice(bytes).map_err(|e| {
            failed(if e.to_string().starts_with("unknown field") {
                Reason::Unlisted
            } else {
                Reason::Damaged
            })
        })?;
        state.to_screen()?;
        Ok(state)
    }

    pub fn digest(&self) -> [u8; 32] {
        Sha256::digest(serde_json::to_vec(self).expect("a state is plain data")).into()
    }

    /// Does this terminal do the same as `other` from here on?
    pub fn compare(&self, other: &Self) -> Result<(), Difference> {
        use Item::*;
        let (a, b) = (self, other);
        let pen = |c: &Cursor| (c.style.clone(), c.charsets, c.origin);
        let first = [
            (Screen, "size", (a.cols, a.rows) == (b.cols, b.rows)),
            (Screen, "active-screen", a.alt.is_some() == b.alt.is_some()),
            (Screen, "main", a.main == b.main && a.tail == b.tail),
            (Screen, "alternate", a.alt == b.alt),
            (Screen, "history-joined", a.joined == b.joined),
            (
                Screen,
                "cursor",
                (a.cursor.x, a.cursor.y) == (b.cursor.x, b.cursor.y),
            ),
            (
                Screen,
                "saved-cursor",
                a.saved == b.saved && a.alt_saved == b.alt_saved,
            ),
            (
                Screen,
                "cursor-look",
                (a.visible, a.shape) == (b.visible, b.shape),
            ),
            (Screen, "keep-screen", a.keep == b.keep),
            (TextAndMovement, "region", a.region == b.region),
            (TextAndMovement, "insert", a.insert == b.insert),
            (
                TextAndMovement,
                "wrap",
                (a.wrap, a.cursor.pending) == (b.wrap, b.cursor.pending),
            ),
            (TextAndMovement, "tabs", a.tabs == b.tabs),
            (
                TextAndMovement,
                "attributes",
                pen(&a.cursor) == pen(&b.cursor) && a.link == b.link,
            ),
            (TextAndMovement, "last-character", a.last == b.last),
            (DisplayAndInput, "sync", a.sync == b.sync),
            (DisplayAndInput, "cursor-keys", a.app_cursor == b.app_cursor),
            (DisplayAndInput, "keypad", a.keypad == b.keypad),
            (DisplayAndInput, "focus", a.focus == b.focus),
            (DisplayAndInput, "mouse", a.mouse == b.mouse),
            (DisplayAndInput, "paste", a.paste == b.paste),
            (
                ExtendedKeys,
                "extended-keys",
                a.version == b.version && a.keys == b.keys,
            ),
        ]
        .into_iter()
        .find(|(_, _, same)| !same);
        debug_assert_eq!(first.is_none(), a == b);
        first.map_or(Ok(()), |(item, what, _)| Err(Difference { item, what }))
    }

    /// The terminal this is the state of. Everything a damaged record could
    /// say is checked before it is used; that it says nothing else than
    /// [`Self::of`] would is checked at the end.
    pub(super) fn to_screen(&self) -> Result<Screen, Unknown> {
        let screen = self.build().ok_or(Unknown {
            reason: Reason::Damaged,
        })?;
        if self.version != VERSION {
            return Err(Unknown {
                reason: Reason::UnknownVersion,
            });
        }
        if self.keys != Keys::default() {
            return Err(Unknown {
                reason: Reason::Unlisted,
            });
        }
        if Self::of(&screen).as_ref() != Ok(self) {
            return Err(Unknown {
                reason: Reason::Damaged,
            });
        }
        Ok(screen)
    }
    fn build(&self) -> Option<Screen> {
        let ok = |yes: bool| yes.then_some(());
        let (cols, rows) = (self.cols, self.rows);
        let (c, r) = (cols.try_into().ok()?, rows.try_into().ok()?);
        ok(size(c, r) == (cols, rows) && cols * rows <= CELLS_MAX)?;
        ok(self.main.len() == rows && fits(cols, rows, self.tail.len()))?;
        ok(self.alt.as_ref().is_none_or(|a| a.len() == rows))?;
        ok(self.alt.is_some() || !self.keep)?;
        let grid = |lines: &[Line]| {
            lines
                .iter()
                .map(|l| l.row(cols))
                .collect::<Option<Vec<_>>>()
        };
        let at = |c: &Cursor| -> Option<Saved> {
            ok(c.x < usize::from(u16::MAX) && c.y < usize::from(u16::MAX))?;
            Some(Saved {
                x: c.x,
                y: c.y,
                pending: c.pending,
                pen: Pen {
                    style: style(&c.style)?,
                    charsets: c.charsets,
                    origin: c.origin,
                },
            })
        };
        let saved = |c: &Option<Cursor>| match c {
            Some(c) => at(c).map(Some),
            None => Some(None),
        };
        let mut s = Screen::new(cols, rows);
        s.grid = Grid {
            rows: grid(&self.main)?,
            tail: grid(&self.tail)?,
        };
        if let Some(alt) = &self.alt {
            let alt = Grid {
                rows: grid(alt)?,
                tail: Vec::new(),
            };
            s.under = Some(std::mem::replace(&mut s.grid, alt));
        }
        s.joined = self.joined;
        let cursor = at(&self.cursor)?;
        ok(cursor.x < cols && cursor.y < rows)?;
        (s.cx, s.cy, s.pending, s.pen) = (cursor.x, cursor.y, cursor.pending, cursor.pen);
        ok(self.link.as_deref().is_none_or(is_link))?;
        s.link = self.link.as_deref().map(Arc::from);
        s.saved = saved(&self.saved)?;
        s.alt_saved = saved(&self.alt_saved)?;
        (s.top, s.bottom) = self.region;
        ok(s.bottom < rows && (s.top < s.bottom || (s.top, rows) == (0, 1)))?;
        s.insert = self.insert;
        s.wrap = self.wrap;
        if let Some(stops) = &self.tabs {
            let mut tabs = vec![false; cols];
            for &x in stops {
                *tabs.get_mut(x)? = true;
            }
            s.tabs = Some(tabs);
        }
        s.app_cursor = self.app_cursor;
        s.keypad = self.keypad;
        s.visible = self.visible;
        ok((1..=6).contains(&self.shape))?;
        s.shape = self.shape;
        s.focus = self.focus;
        for m in &self.mouse {
            s.mouse[MOUSE.iter().position(|n| n == m)?] = true;
        }
        s.paste = self.paste;
        s.sync = self.sync;
        s.keep = self.keep;
        if let Some(last) = &self.last {
            ok(width(last.ch) > 0)?;
            s.last = Some(last.ch);
            s.printed = 1;
            if let Some((which, y, x)) = last.at {
                let rows = match (which, &mut s.under) {
                    (0, Some(main)) => &mut main.rows,
                    (2, Some(main)) => &mut main.tail,
                    (1, Some(_)) | (0, None) => &mut s.grid.rows,
                    (2, None) => &mut s.grid.tail,
                    _ => return None,
                };
                let cell = rows.get_mut(y)?.cells.get_mut(x)?;
                ok(cell.ch == last.ch || cell.ch == graphics(last.ch))?;
                cell.id = 1;
            }
        }
        Some(s)
    }
}

impl Line {
    fn row(&self, cols: usize) -> Option<Row> {
        let ok = |yes: bool| yes.then_some(());
        ok(self.wrapped <= cols && self.pad <= 1 && self.prompt <= 2 && self.same <= cols)?;
        ok(self.pad <= self.wrapped)?;
        let mut row = Row::blank(cols);
        row.clean = None;
        let mut x = 0;
        for run in &self.text {
            ok((1..=3).contains(&run.len()))?;
            let style = style(run.get(1).map_or("", String::as_str))?;
            let link: Option<Arc<str>> = run.get(2).map(|l| Arc::from(l.as_str()));
            ok(link.as_deref().is_none_or(is_link))?;
            let mut marks = String::new();
            let mut first = true;
            for ch in run[0].chars() {
                let w = width(ch);
                ok(w > 0 || (!first && ch > '\u{7f}'))?;
                if w == 0 {
                    marks.push(ch);
                    continue;
                }
                if !marks.is_empty() {
                    put_marks(&mut row, x, &mut marks);
                }
                first = false;
                ok(x + w <= cols)?;
                row.cells[x] = Cell {
                    ch,
                    w: w as u8,
                    link: link.clone(),
                    ..Cell::blank(style)
                };
                if w == 2 {
                    row.cells[x + 1] = Cell {
                        ch: '\0',
                        w: 0,
                        ..row.cells[x].clone()
                    };
                }
                x += w;
            }
            ok(!first)?;
            if !marks.is_empty() {
                put_marks(&mut row, x, &mut marks);
            }
        }
        row.wrapped = self.wrapped;
        row.pad = self.pad;
        row.prompt = self.prompt;
        row.same = self.same;
        ok(self.images.len() <= STATE_MAX / 16)?;
        row.images = self
            .images
            .iter()
            .map(|&(id, x, c, r)| Image { id, x, c, r })
            .collect();
        ok(row
            .images
            .iter()
            .all(|i| i.id != 0 && i.x < u16::MAX.into() && i.c != 0 && (1..=200).contains(&i.r)))?;
        Some(row)
    }
}
/// `marks` join the character that ends before `x`.
fn put_marks(row: &mut Row, x: usize, marks: &mut String) {
    let x = if row.cells[x - 1].w == 0 {
        x - 2
    } else {
        x - 1
    };
    row.cells[x].marks = Some(std::mem::take(marks).into());
}

/// The style [`sgr`] wrote; `None`: it did not write this.
fn style(text: &str) -> Option<Style> {
    let mut style = Style::default();
    if !text.is_empty() {
        let nums = text
            .split(';')
            .map(|n| n.parse().ok())
            .collect::<Option<Vec<u32>>>()?;
        style.apply(&nums);
    }
    (sgr(style) == text).then_some(style)
}
