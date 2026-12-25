//! The icon and its native menu (Windows, macOS), and on Windows the
//! thread they live on: the message loop the system delivers clicks
//! through. (On macOS they live on the process's first thread: `macos`.)
//!
//! The menu is built ONCE, with every item of the model in its place.
//! From then on a state reaches it only as changes to those items (BT-005
//! FR-6): nothing is appended, removed or rebuilt. The one exception is
//! the submenu for developers (FR-23), which is built once as well and
//! goes into the menu, and out of it, as a whole.

use super::model::{self, badge, Item, ItemId, State, DEVELOPER_ID, DEVELOPER_TITLE, GROUPS};
use super::ToIcon;
use std::sync::mpsc;
use tray_icon::menu::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, MenuItemKind, PredefinedMenuItem, Submenu};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// The icons, as the Node version ships them: plain, and with the badge
/// that says "an update is offered" (FR-7).
///
/// macOS has pictures of its own: template images — black and
/// transparency only, which the system draws in the menu bar's colour,
/// light or dark — at two pixels a point.
#[cfg(not(target_os = "macos"))]
const PLAIN: &[u8] = include_bytes!("../../../assets/tray-icon.png");
#[cfg(not(target_os = "macos"))]
const BADGED: &[u8] = include_bytes!("../../../assets/tray-icon-update.png");
#[cfg(target_os = "macos")]
const PLAIN: &[u8] = include_bytes!("../../../assets/tray-icon-macos.png");
#[cfg(target_os = "macos")]
const BADGED: &[u8] = include_bytes!("../../../assets/tray-icon-macos-update.png");
/// Pixels a point in the pictures (macOS draws by points).
const PIXELS_A_POINT: f64 = if cfg!(target_os = "macos") { 2.0 } else { 1.0 };

const TOOLTIP: &str = "browser-terminal";
/// How often the icon's thread looks for a new state while the system
/// has nothing for it.
pub(super) const LOOK_EVERY_MS: u32 = 200;

/// A PNG as RGBA, 8 bits a channel.
fn decode(png_bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let size = reader.output_buffer_size().ok_or("the icon is too large")?;
    let mut pixels = vec![0u8; size];
    let frame = reader.next_frame(&mut pixels).map_err(|e| e.to_string())?;
    pixels.truncate(frame.buffer_size());
    let rgba: Vec<u8> = match frame.color_type {
        png::ColorType::Rgba => pixels,
        png::ColorType::Rgb => pixels.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => pixels.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&p| [p, p, p, 255]).collect(),
        other => return Err(format!("an icon of colour type {other:?} is not expected")),
    };
    Ok((rgba, frame.width, frame.height))
}

fn icon(badged: bool) -> Result<tray_icon::Icon, String> {
    let (rgba, width, height) = decode(if badged { BADGED } else { PLAIN })?;
    tray_icon::Icon::from_rgba_with_scale(rgba, width, height, PIXELS_A_POINT).map_err(|e| e.to_string())
}

enum Entry {
    Plain(MenuItem),
    Check(CheckMenuItem),
}

impl Entry {
    fn new(item: &Item) -> Entry {
        match item.checked {
            Some(checked) => Entry::Check(CheckMenuItem::with_id(item.id.name(), &item.title, item.enabled, checked, None)),
            None => Entry::Plain(MenuItem::with_id(item.id.name(), &item.title, item.enabled, None)),
        }
    }

    fn as_item(&self) -> &dyn IsMenuItem {
        match self {
            Entry::Plain(item) => item,
            Entry::Check(item) => item,
        }
    }

    /// Bring the native item to `new`. `old` is what it was last brought
    /// to: only what differs is sent. The check mark is sent always — the
    /// system flips it on a click by itself, and what it shows has to be
    /// what is the case, not what was clicked.
    fn change(&self, old: &Item, new: &Item) {
        match self {
            Entry::Plain(item) => {
                if old.title != new.title {
                    item.set_text(&new.title);
                }
                if old.enabled != new.enabled {
                    item.set_enabled(new.enabled);
                }
            }
            Entry::Check(item) => {
                if old.title != new.title {
                    item.set_text(&new.title);
                }
                if old.enabled != new.enabled {
                    item.set_enabled(new.enabled);
                }
                item.set_checked(new.checked.unwrap_or(false));
            }
        }
    }

    fn read(&self, id: ItemId) -> Item {
        match self {
            Entry::Plain(item) => Item { id, title: item.text(), enabled: item.is_enabled(), checked: None },
            Entry::Check(item) => Item { id, title: item.text(), enabled: item.is_enabled(), checked: Some(item.is_checked()) },
        }
    }
}

/// The icon while it is up: the native items, and what they were last
/// brought to. It stays on the thread it was put up on.
pub(super) struct Up {
    tray: TrayIcon,
    entries: Vec<Entry>,
    shown: Vec<Item>,
    badged: bool,
    developer: Developer,
}

/// The submenu for developers (FR-23): made once, with its items, and in
/// the menu while Developer mode is on.
struct Developer {
    menu: Menu,
    submenu: Submenu,
    entries: Vec<Entry>,
    shown: Vec<Item>,
}

impl Developer {
    fn new(menu: Menu, state: &State) -> Result<Developer, String> {
        let shown = model::developer_items(state);
        let entries: Vec<Entry> = shown.iter().map(Entry::new).collect();
        let submenu = Submenu::with_id(DEVELOPER_ID, DEVELOPER_TITLE, true);
        for entry in &entries {
            submenu.append(entry.as_item()).map_err(|e| e.to_string())?;
        }
        let developer = Developer { menu, submenu, entries, shown };
        developer.place(state)?;
        Ok(developer)
    }

    /// Where it is in the native menu, if it is there.
    fn position(&self) -> Option<usize> {
        self.menu.items().iter().position(|item| item.id().0 == DEVELOPER_ID)
    }

    /// Put the submenu into the menu — right under "Developer mode" — or
    /// take it out, as `state` says.
    fn place(&self, state: &State) -> Result<(), String> {
        match (model::shows_developer(state), self.position()) {
            (true, None) => {
                let above = ItemId::Channel.name();
                let at = self.menu.items().iter().position(|item| item.id().0 == above).ok_or("the menu has no Developer mode")?;
                self.menu.insert(&self.submenu, at + 1).map_err(|e| e.to_string())
            }
            (false, Some(_)) => self.menu.remove(&self.submenu).map_err(|e| e.to_string()),
            _ => Ok(()),
        }
    }

    fn show(&mut self, state: &State) {
        let new = model::developer_items(state);
        for ((entry, old), new) in self.entries.iter().zip(&self.shown).zip(&new) {
            entry.change(old, new);
        }
        self.shown = new;
        if let Err(why) = self.place(state) {
            crate::log_warn!("tray: the submenu for developers: {why}");
        }
    }

    fn read(&self) -> Option<Vec<Item>> {
        self.position().map(|_| self.entries.iter().zip(&self.shown).map(|(entry, item)| entry.read(item.id)).collect())
    }
}

impl Up {
    /// Put the icon up, showing `state`. From now on `picked` is called
    /// — on this thread — with each item the user picks.
    /// `opened` is called — on this thread too — when a click on the icon
    /// is about to open the menu.
    pub(super) fn put_up(
        state: &State,
        picked: Box<dyn Fn(ItemId) + Send + Sync>,
        opened: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Up, String> {
        let (tray, entries, developer) = build(state)?;
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click { button, button_state, .. } = event {
                if opens_menu(button, button_state) {
                    opened();
                }
            }
        }));
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
            if let Some(id) = ItemId::from_name(&event.id.0) {
                picked(id);
            }
        })));
        Ok(Up { tray, entries, shown: model::items(state), badged: badge(state), developer })
    }

    /// Carry out everything the owner has sent. `false`: the icon is to
    /// go (the owner said so, or is gone).
    pub(super) fn follow(&mut self, from_owner: &mpsc::Receiver<ToIcon>) -> bool {
        loop {
            match from_owner.try_recv() {
                Ok(ToIcon::Show(state)) => {
                    let new = model::items(&state);
                    for ((entry, old), new) in self.entries.iter().zip(&self.shown).zip(&new) {
                        entry.change(old, new);
                    }
                    self.shown = new;
                    self.developer.show(&state);
                    if badge(&state) != self.badged {
                        self.badged = badge(&state);
                        if let Ok(icon) = icon(self.badged) {
                            #[cfg(target_os = "macos")]
                            let _ = self.tray.set_icon_templated(Some(icon));
                            #[cfg(not(target_os = "macos"))]
                            let _ = self.tray.set_icon(Some(icon));
                        }
                    }
                }
                Ok(ToIcon::Read(reply)) => {
                    let _ = reply.send(self.entries.iter().zip(&self.shown).map(|(entry, item)| entry.read(item.id)).collect());
                }
                Ok(ToIcon::ReadOrder(reply)) => {
                    let named = |item: &MenuItemKind| (!matches!(item, MenuItemKind::Predefined(_))).then(|| item.id().0.clone());
                    let _ = reply.send(self.developer.menu.items().iter().filter_map(named).collect());
                }
                Ok(ToIcon::ReadDeveloper(reply)) => {
                    let _ = reply.send(self.developer.read());
                }
                Ok(ToIcon::Close) | Err(mpsc::TryRecvError::Disconnected) => return false,
                Err(mpsc::TryRecvError::Empty) => return true,
            }
        }
    }
}

impl Drop for Up {
    /// Dropping the icon removes it from the tray.
    fn drop(&mut self) {
        MenuEvent::set_event_handler(None);
        TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
    }
}

/// Whether this click on the icon is the one the menu opens with. The
/// menu has no "about to open" of its own; the click that opens it is
/// reported right before, in the same turn of the system's loop — the
/// button going up on Windows, going down on macOS — and nothing the
/// owner sends is shown until the menu has closed again.
fn opens_menu(button: MouseButton, state: MouseButtonState) -> bool {
    let with = if cfg!(target_os = "macos") { MouseButtonState::Down } else { MouseButtonState::Up };
    matches!(button, MouseButton::Left | MouseButton::Right) && state == with
}

/// The menu for `state` and its items, in the model's order.
fn build(state: &State) -> Result<(TrayIcon, Vec<Entry>, Developer), String> {
    let shown = model::items(state);
    let entries: Vec<Entry> = shown.iter().map(Entry::new).collect();
    let menu = Menu::new();
    let separator = || PredefinedMenuItem::separator();
    for (index, group) in GROUPS.iter().enumerate() {
        if index > 0 {
            menu.append(&separator()).map_err(|e| e.to_string())?;
        }
        for id in group.iter() {
            let at = shown.iter().position(|item| item.id == *id).expect("every item is in the model");
            menu.append(entries[at].as_item()).map_err(|e| e.to_string())?;
        }
    }
    let developer = Developer::new(menu.clone(), state)?;
    let builder = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip(TOOLTIP);
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon(badge(state))?);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(icon(badge(state))?);
    let tray = builder
        .build()
        .map_err(|e| format!("the tray icon could not be created: {e}"))?;
    Ok((tray, entries, developer))
}

/// The icon's thread (Windows).
#[cfg(windows)]
pub(super) fn run(
    state: State,
    picked: Box<dyn Fn(ItemId) + Send + Sync>,
    opened: Box<dyn Fn() + Send + Sync>,
    from_owner: mpsc::Receiver<ToIcon>,
    started: mpsc::Sender<Result<(), String>>,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, KillTimer, SetTimer, TranslateMessage, MSG};

    let mut up = match Up::put_up(&state, picked, opened) {
        Ok(up) => up,
        Err(why) => {
            let _ = started.send(Err(why));
            return;
        }
    };
    let _ = started.send(Ok(()));

    // The loop wakes for the system's messages (a click, the menu) and,
    // while there are none, for this timer — then it looks for a state.
    // SAFETY: a timer of this thread, without a window or a callback.
    let timer = unsafe { SetTimer(std::ptr::null_mut(), 0, LOOK_EVERY_MS, None) };
    // SAFETY: MSG is plain data; the system fills it.
    let mut message: MSG = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: a valid pointer to a MSG of this thread.
        if unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) } <= 0 {
            break;
        }
        // SAFETY: the message just received.
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        if !up.follow(&from_owner) {
            break;
        }
    }
    // SAFETY: the timer set above, on this thread.
    unsafe { KillTimer(std::ptr::null_mut(), timer) };
    // Dropping the icon removes it from the tray.
    drop(up);
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::super::model::Update;
    #[cfg(windows)]
    use super::super::Icon;
    use super::*;

    /// Issue #125: the click the menu opens with, and no other.
    #[test]
    fn the_click_that_opens_the_menu_is_told_from_the_others() {
        let (with, without) = if cfg!(target_os = "macos") {
            (MouseButtonState::Down, MouseButtonState::Up)
        } else {
            (MouseButtonState::Up, MouseButtonState::Down)
        };
        assert!(opens_menu(MouseButton::Left, with));
        assert!(opens_menu(MouseButton::Right, with));
        // The other half of the same click: one click, one opening.
        assert!(!opens_menu(MouseButton::Left, without));
        assert!(!opens_menu(MouseButton::Right, without));
        assert!(!opens_menu(MouseButton::Middle, with));
    }

    #[test]
    fn both_icons_decode_and_the_badge_is_a_different_picture() {
        let (plain, width, height) = decode(PLAIN).unwrap();
        let (badged, badged_width, badged_height) = decode(BADGED).unwrap();
        assert_eq!(plain.len(), (width * height * 4) as usize);
        assert_eq!((width, height), (badged_width, badged_height));
        assert!(width >= 16 && plain != badged);
        assert!(plain.chunks_exact(4).any(|pixel| pixel[3] != 0), "the icon is fully transparent");
        // macOS: a template image — the system draws it by its
        // transparency alone, in the menu bar's colour, so every pixel
        // that shows is black — of 18 points.
        if cfg!(target_os = "macos") {
            assert_eq!(width as f64 / PIXELS_A_POINT, 18.0);
            for pixel in plain.chunks_exact(4).chain(badged.chunks_exact(4)).filter(|pixel| pixel[3] != 0) {
                assert_eq!(pixel[..3], [0, 0, 0]);
            }
        }
        icon(false).unwrap();
        icon(true).unwrap();
    }

    /// FR-6, AC-1, AC-3 against the native menu: through a round of every
    /// toggle and an update, the menu holds the same items in the same
    /// order, and each says what the state says. (macOS: the same round
    /// is `tests/tray_native.rs` — the icon needs the first thread.)
    #[cfg(windows)]
    #[test]
    fn the_native_menu_keeps_its_items_through_every_state() {
        use crate::diagnostics::{Diagnostics, Memory, Serving, Sessions, StoreSize};
        let mut state = State {
            serving: true,
            has_config: true,
            autostart: false,
            autostart_available: true,
            rc: false,
            experiments: Vec::new(),
            version: "0.5.1".into(),
            update: Update::UpToDate,
            running: None,
            diagnostics: None,
        };
        let icon = Icon::start(&state, |_| {}).expect("the icon starts");
        assert_eq!(icon.read().unwrap(), model::items(&state));
        assert_eq!(icon.read().unwrap()[0].title, "Check for updates (v0.5.1)");
        let steps: [&dyn Fn(&mut State); 15] = [
            &|s| s.autostart = true,
            &|s| s.rc = true,
            // What is measured (FR-25): a change to items that are there.
            &|s| {
                s.diagnostics = Some(Diagnostics {
                    uptime: Some(std::time::Duration::from_secs(90)),
                    memory: Some(Memory { resident: 50 << 20, private: Some(40 << 20) }),
                    serving: Serving::Now { sessions: Some(Sessions { open: 5, running: 4 }), clients: 2, store: StoreSize::Bytes(3 << 20) },
                })
            },
            &|s| s.diagnostics.as_mut().unwrap().serving = Serving::Stopped,
            &|s| s.experiments = vec!["sample"],
            &|s| s.experiments = Vec::new(),
            &|s| s.update = Update::Checking,
            &|s| s.update = Update::Latest,
            &|s| s.update = Update::UpToDate,
            &|s| s.update = Update::Available("0.5.2".into()),
            &|s| s.update = Update::Announced { version: "0.5.2".into(), seconds: 30 },
            &|s| s.serving = false,
            &|s| s.update = Update::Unavailable,
            &|s| s.autostart = false,
            &|s| (s.serving, s.rc, s.update) = (true, false, Update::UpToDate),
        ];
        for step in steps {
            step(&mut state);
            icon.show(&state);
            let native = icon.read().unwrap();
            assert_eq!(native, model::items(&state), "{state:?}");
            assert_eq!(native.iter().map(|item| item.id).collect::<Vec<_>>(), ItemId::ALL);
            // The submenu for developers: there in Developer mode only (FR-23).
            assert_eq!(icon.read_developer().unwrap(), state.rc.then(|| model::developer_items(&state)), "{state:?}");
            assert_eq!(icon.read_order().unwrap(), model::order(&state), "{state:?}");
        }
        icon.close();
    }
}
