//! What a picked menu item leads to (BT-005 FR-3, FR-4).
//!
//! The icon reports a pick and nothing else. Here the pick becomes a
//! request to whoever owns the thing: the coordinator and the update host
//! for sessions and updates — the same calls the local endpoint makes,
//! with the same rules (an update never ends open sessions from here) —,
//! the config file for the channel, the registration for start at login.
//! What the menu shows afterwards is read back from the owner, not
//! assumed from the pick.
//!
//! Start, Stop and Quit are the process's own business and are handled by
//! whoever runs the server (`main`).

use super::model::{self, Asked, ItemId, State, Update};
use super::{desktop, Icon};
use crate::autostart::{self, Place};
use crate::config::{self, Config};
use crate::coordinator::Coordinator;
use crate::update::manifest::Channel;
use crate::update::resident::{self, UpdateHost};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// The server, while it serves.
pub struct Serving {
    pub cfg: Config,
    pub coordinator: Coordinator,
    /// `None`: this copy applies no updates (not an installed copy, or
    /// not the install's host).
    pub update: Option<Arc<UpdateHost>>,
}

pub struct Service {
    cfg_path: PathBuf,
    /// The install this product runs from, if it is an installed copy.
    install: Option<PathBuf>,
    place: Place,
    state: Mutex<State>,
    icon: Mutex<Option<Icon>>,
    picks: mpsc::UnboundedSender<ItemId>,
    /// Said by the icon when its menu is about to open ([`Service::menu_opened`]
    /// is called for each, off the icon's thread).
    opened: std::sync::mpsc::Sender<()>,
    /// DEBUG BUILDS ONLY (`BT_DEBUG_TRAY_SHOWN=<file>`): the title of the
    /// update item is added there, as a line, whenever the menu is sent a
    /// state. This is how a test reads the menu — the last line is what
    /// it says now, the lines before are what it said — there is no icon
    /// where tests run.
    shown: Option<PathBuf>,
}

impl Service {
    /// The service and the stream of picked items. No icon yet.
    pub fn new(cfg_path: PathBuf, install: Option<PathBuf>, place: Place) -> (Arc<Service>, mpsc::UnboundedReceiver<ItemId>) {
        let (picks, picked) = mpsc::unbounded_channel();
        let state = State {
            serving: false,
            has_config: false,
            autostart: false,
            autostart_available: false,
            rc: false,
            version: crate::update::build::version().to_string(),
            update: Update::Unavailable,
        };
        let (opened, menu_opened) = std::sync::mpsc::channel();
        if let Some(file) = std::env::var_os("BT_DEBUG_TRAY_PICKS").filter(|_| cfg!(debug_assertions)) {
            picks_from_file(file.into(), picks.clone(), opened.clone());
        }
        let shown = std::env::var_os("BT_DEBUG_TRAY_SHOWN").filter(|_| cfg!(debug_assertions)).map(PathBuf::from);
        let service =
            Arc::new(Service { cfg_path, install, place, state: Mutex::new(state), icon: Mutex::new(None), picks, opened, shown });
        // The icon says "the menu opens" on its own thread, in the middle
        // of the click; what follows from it is done here, on a thread
        // that may wait for the icon. It ends with the service.
        let weak = Arc::downgrade(&service);
        let _ = std::thread::Builder::new().name("tray-menu".to_string()).spawn(move || {
            while menu_opened.recv().is_ok() {
                match weak.upgrade() {
                    Some(service) => service.menu_opened(),
                    None => break,
                }
            }
        });
        service.read_settings();
        (service, picked)
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// Change what is shown. The icon is sent the state every time, also
    /// an unchanged one: a click flips a check mark by itself, and this
    /// puts it back to what is the case.
    fn change(&self, change: impl FnOnce(&mut State)) {
        let state = {
            let mut state = self.state.lock().unwrap();
            change(&mut state);
            state.clone()
        };
        if let Some(icon) = self.icon.lock().unwrap().as_ref() {
            icon.show(&state);
        }
        if let Some(file) = &self.shown {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
                // One write: two versions say their items here across an update.
                let _ = file.write_all(format!("{}\n", model::items(&state)[0].title).as_bytes());
            }
        }
    }

    /// The menu is being opened (the icon said so). "Up to date" has been
    /// said by then: the menu that opens now still shows it — the icon
    /// takes a new state only when its menu has closed — and the next one
    /// says "Check for updates" again (Issue #125).
    pub fn menu_opened(&self) {
        if self.state().update != Update::Latest {
            return;
        }
        self.change(|state| state.update = model::menu_opened(&state.update));
    }

    /// `alive` sessions are open now. Only the update that waits for the
    /// sessions cares: its item says that number, and with none left the
    /// update is offered as one that nothing is in the way of. Nothing is
    /// applied from here — that takes a pick.
    pub fn sessions_alive(&self, alive: usize) {
        if !matches!(self.state().update, Update::Sessions { alive: shown, .. } if shown != alive) {
            return;
        }
        self.change(|state| {
            if let Update::Sessions { version, .. } = &state.update {
                state.update = if alive == 0 { Update::Available(version.clone()) } else { Update::Sessions { version: version.clone(), alive } };
            }
        });
    }

    /// Count the open sessions again, if the update item says how many
    /// are in the way. The item was right when it was picked; sessions
    /// are closed and opened after that, and the number shown is to be
    /// the one of now whenever the menu is opened.
    pub async fn recount(&self, serving: &Serving) {
        if matches!(self.state().update, Update::Sessions { .. }) {
            let alive = serving.coordinator.list().await.iter().filter(|session| session.alive).count();
            self.sessions_alive(alive);
        }
    }

    /// Read what the settings are — from the config file and from the
    /// registration, not from memory — and show that.
    pub fn read_settings(&self) {
        let cfg = config::load_existing(&self.cfg_path).ok().map(|loaded| loaded.cfg);
        let available = self.install.as_deref().is_some_and(|install| autostart::available(install).is_ok());
        let registered = self
            .install
            .as_deref()
            .is_some_and(|install| matches!(autostart::status(&self.place, install), Ok(autostart::Status::On)));
        self.change(|state| {
            state.has_config = cfg.is_some();
            state.rc = cfg.as_ref().is_some_and(|cfg| cfg.update_channel.as_deref() == Some("rc"));
            state.autostart_available = available;
            state.autostart = registered;
        });
    }

    /// Put the icon up, once. A tray that cannot be shown is said and is
    /// no reason not to serve.
    pub fn show_icon(&self) -> Result<(), String> {
        let mut icon = self.icon.lock().unwrap();
        if icon.is_none() {
            let (picks, opened) = (self.picks.clone(), self.opened.clone());
            *icon = Some(Icon::start_with(
                &self.state(),
                move |id| {
                    let _ = picks.send(id);
                },
                move || {
                    let _ = opened.send(());
                },
            )?);
        }
        Ok(())
    }

    /// Take the icon down (before the process ends).
    pub fn close(&self) {
        if let Some(icon) = self.icon.lock().unwrap().take() {
            icon.close();
        }
    }

    /// The server serves now (`can_update`: it is an install's host).
    pub fn serving(&self, can_update: bool) {
        self.read_settings();
        self.change(|state| {
            state.serving = true;
            state.update = if can_update { Update::UpToDate } else { Update::Unavailable };
        });
    }

    /// The server has stopped; the icon stays.
    pub fn stopped(&self) {
        self.change(|state| {
            state.serving = false;
            state.update = Update::Unavailable;
        });
    }

    /// An update is being handed over to (whoever asked for it).
    pub fn applying(&self, version: &str) {
        self.change(|state| state.update = Update::Applying(version.to_string()));
    }

    /// The handover did not happen: this version serves on.
    pub fn not_applied(&self) {
        self.change(|state| state.update = Update::UpToDate);
    }

    /// Ask the channel, unless that — or an apply — is under way, and
    /// show the answer: the badge and the first item. `asked`: whether
    /// the user asked — only then is "nothing newer" said as "Up to date"
    /// (`model::after_check`).
    pub async fn check(&self, serving: &Serving, asked: Asked) {
        let Some(host) = &serving.update else { return };
        if matches!(self.state().update, Update::Checking | Update::Applying(_)) {
            return;
        }
        self.change(|state| state.update = Update::Checking);
        let (_, answer) = resident::check(host, &serving.cfg).await;
        let update = model::after_check(answer["state"].as_str(), answer["version"].as_str(), asked);
        self.change(|state| state.update = update);
    }

    /// Apply the offered update — as far as that needs no decision the
    /// menu does not take. Open sessions are never ended from here
    /// (BT-004): the item then says what is in the way.
    async fn apply(&self, serving: &Serving, version: String) -> Result<(), String> {
        let Some(host) = &serving.update else { return Ok(()) };
        self.change(|state| state.update = Update::Applying(version.clone()));
        let offered = |version: &str| Update::Available(version.to_string());
        let (_, first) = resident::apply(host, &serving.cfg, &serving.coordinator, &json!({})).await;
        let (update, result) = match first["state"].as_str() {
            Some("confirm") => {
                let version = first["version"].as_str().unwrap_or(&version).to_string();
                let ticket = &first["ticket"];
                let alive = |ticket: &Value| ticket["sessions"].as_array().map_or(0, |sessions| sessions.iter().filter(|s| s["alive"] == true).count());
                if first["fallback_stops"] == true {
                    (Update::Held { version, why: "confirm with: bt update apply".to_string() }, Ok(()))
                } else if ticket["needs_confirmation"] == true {
                    (Update::Sessions { version, alive: alive(ticket) }, Ok(()))
                } else {
                    let go_on = json!({ "version": version, "ticket": ticket["token"] });
                    let (_, second) = resident::apply(host, &serving.cfg, &serving.coordinator, &go_on).await;
                    match second["state"].as_str() {
                        // The server hands over now; it says how that ended.
                        Some("handing_over") => (Update::Applying(version), Ok(())),
                        // A session was opened in between.
                        Some("confirm") => match alive(&second["ticket"]) {
                            0 => (Update::Held { version, why: "end the open sessions first".to_string() }, Ok(())),
                            alive => (Update::Sessions { version, alive }, Ok(())),
                        },
                        _ => (offered(&version), Err(said(&second))),
                    }
                }
            }
            Some("up_to_date") => (Update::UpToDate, Ok(())),
            Some("refused") => (Update::UpToDate, Err(said(&first))),
            _ => (offered(&version), Err(said(&first))),
        };
        self.change(|state| state.update = update);
        result.map_err(|why| format!("the update was not applied: {why}"))
    }

    /// Carry out a pick. `serving`: the server, if it serves.
    pub async fn handle(&self, pick: ItemId, serving: Option<&Serving>) -> Result<(), String> {
        let result = match pick {
            ItemId::Open => match serving {
                Some(serving) => {
                    let address = crate::update::local::address(&serving.cfg.bind, serving.cfg.port);
                    desktop::open(&desktop::page_url(&address, &serving.cfg.token))
                }
                None => Err("the server is stopped".to_string()),
            },
            ItemId::CopyToken => {
                let token = match serving {
                    Some(serving) => Ok(serving.cfg.token.clone()),
                    None => config::load_existing(&self.cfg_path)
                        .map(|loaded| loaded.cfg.token)
                        .map_err(|e| format!("the config cannot be used: {}", e.without_content())),
                };
                token.and_then(|token| desktop::copy(&token))
            }
            ItemId::Autostart => match &self.install {
                Some(install) => {
                    let on = !matches!(autostart::status(&self.place, install), Ok(autostart::Status::On));
                    autostart::set(&self.place, install, on).map(|_| ())
                }
                None => Err("not an installed copy: there is no fixed entry to start at login".to_string()),
            },
            ItemId::Channel => {
                let rc = !self.state().rc;
                let written = config::set_update_channel(&self.cfg_path, rc);
                if written.is_ok() {
                    if let Some(serving) = serving {
                        if let Some(host) = &serving.update {
                            host.set_channel(if rc { Channel::Rc } else { Channel::Stable });
                        }
                        // What is offered depends on the channel.
                        self.read_settings();
                        self.check(serving, Asked::ByItself).await;
                    }
                }
                written
            }
            ItemId::Update => match serving {
                Some(serving) => match self.state().update {
                    Update::Available(version) | Update::Held { version, .. } | Update::Sessions { version, .. } => {
                        self.apply(serving, version).await
                    }
                    Update::UpToDate | Update::Latest => {
                        self.check(serving, Asked::ByUser).await;
                        Ok(())
                    }
                    Update::Unavailable | Update::Checking | Update::Applying(_) => Ok(()),
                },
                None => Ok(()),
            },
            // The process's own: see `main`.
            ItemId::Start | ItemId::Stop | ItemId::Quit => Ok(()),
        };
        // Whatever happened: show what is the case now.
        self.read_settings();
        result
    }
}

/// DEBUG BUILDS ONLY (`BT_DEBUG_TRAY_PICKS=<file>`): every line appended
/// to that file is an item's name, picked as if in the menu. This is how
/// a test picks items — a menu cannot be clicked from a test — also
/// while the server is stopped and answers no request. The line
/// `menu-opened` is the menu being opened, as the icon says it.
fn picks_from_file(file: PathBuf, picks: mpsc::UnboundedSender<ItemId>, opened: std::sync::mpsc::Sender<()>) {
    std::thread::spawn(move || {
        let mut taken = 0;
        loop {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            // Whole lines only: a line still being written waits.
            let whole = text.rfind('\n').map_or(0, |end| end + 1);
            if whole > taken {
                for name in text[taken..whole].lines() {
                    if name.trim() == "menu-opened" {
                        if opened.send(()).is_err() {
                            return;
                        }
                    } else if let Some(id) = ItemId::from_name(name.trim()) {
                        if picks.send(id).is_err() {
                            return;
                        }
                    }
                }
                taken = whole;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
}

/// What an update answer said went wrong.
fn said(answer: &Value) -> String {
    answer["error"].as_str().unwrap_or("no reason was given").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: PathBuf,
        #[cfg(windows)]
        root: String,
        place: Place,
    }

    impl Fixture {
        fn new() -> Fixture {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let dir = std::env::temp_dir().join(format!("bt-tray-service-{id}"));
            std::fs::create_dir_all(dir.join("install")).unwrap();
            std::fs::write(autostart::entry(&dir.join("install")), b"entry").unwrap();
            std::fs::write(dir.join("config.toml"), "port = 18000\ntoken = \"t0ken\"\n").unwrap();
            // A registry key (Windows), a LaunchAgents directory (macOS)
            // of this test's own.
            let root = format!(r"Software\browser-terminal-test-{id}");
            let key = if cfg!(windows) { format!(r"{root}\Run") } else { dir.join("LaunchAgents").to_string_lossy().into_owned() };
            let place = Place { key, value: autostart::VALUE_NAME.to_string() };
            #[cfg(not(windows))]
            let _ = root;
            Fixture {
                dir,
                #[cfg(windows)]
                root,
                place,
            }
        }

        fn service(&self, installed: bool) -> Arc<Service> {
            Service::new(self.dir.join("config.toml"), installed.then(|| self.dir.join("install")), self.place.clone()).0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            #[cfg(windows)]
            autostart::registry::remove_key(&self.root);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The channel toggle writes the config file and shows what the file
    /// says; also while the server is stopped.
    #[tokio::test]
    async fn developer_mode_is_the_configs_channel() {
        let f = Fixture::new();
        let service = f.service(false);
        assert!(service.state().has_config && !service.state().rc);
        service.handle(ItemId::Channel, None).await.unwrap();
        assert!(service.state().rc);
        assert!(std::fs::read_to_string(f.dir.join("config.toml")).unwrap().contains("update_channel = \"rc\""));
        service.handle(ItemId::Channel, None).await.unwrap();
        assert!(!service.state().rc);
        assert_eq!(std::fs::read_to_string(f.dir.join("config.toml")).unwrap(), "port = 18000\ntoken = \"t0ken\"\n");
        // A config that does not read: nothing is written, the reason
        // quotes nothing, and the menu shows that there is no config.
        std::fs::write(f.dir.join("config.toml"), "token = \"t0ken\" trailing\n").unwrap();
        let why = service.handle(ItemId::Channel, None).await.unwrap_err();
        assert!(!why.contains("t0ken"), "{why}");
        assert!(!service.state().has_config);
    }

    /// AC-1 without the icon: the toggle goes to the registration, and
    /// the check mark is what the registration says.
    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    async fn start_at_login_is_what_is_registered() {
        let f = Fixture::new();
        let service = f.service(true);
        assert!(service.state().autostart_available && !service.state().autostart);
        service.handle(ItemId::Autostart, None).await.unwrap();
        assert!(service.state().autostart);
        assert_eq!(autostart::registry::read(&f.place).unwrap().unwrap(), autostart::command(&f.dir.join("install")));
        // Changed from outside (the command line): the next look shows it.
        autostart::set(&f.place, &f.dir.join("install"), false).unwrap();
        service.read_settings();
        assert!(!service.state().autostart);
        service.handle(ItemId::Autostart, None).await.unwrap();
        service.handle(ItemId::Autostart, None).await.unwrap();
        assert!(!service.state().autostart);
        assert_eq!(autostart::registry::read(&f.place), Ok(None));
        // Another program's registration is not removed by a click.
        autostart::registry::write(&f.place, "wscript.exe something.vbs").unwrap();
        service.read_settings();
        assert!(!service.state().autostart);
        service.handle(ItemId::Autostart, None).await.unwrap();
        assert!(service.state().autostart, "turning it on takes the name over");
    }

    #[tokio::test]
    async fn a_copy_that_is_not_installed_offers_no_start_at_login() {
        let f = Fixture::new();
        let service = f.service(false);
        assert!(!service.state().autostart_available);
        assert!(service.handle(ItemId::Autostart, None).await.unwrap_err().contains("not an installed copy"));
        // Stopped: nothing to open, no update to ask for.
        assert!(service.handle(ItemId::Open, None).await.is_err());
        service.handle(ItemId::Update, None).await.unwrap();
        assert_eq!(service.state().update, Update::Unavailable);
    }

    /// The number in "(end N sessions first)" is the number of sessions
    /// open now, not the number when the item was picked: it follows the
    /// sessions, and with none left the update is simply offered.
    #[test]
    fn the_sessions_in_the_way_are_counted_as_they_are_now() {
        let f = Fixture::new();
        let service = f.service(false);
        service.serving(true);
        let held = |alive| Update::Sessions { version: "0.5.1".into(), alive };
        service.change(|state| state.update = held(11));
        service.sessions_alive(11);
        assert_eq!(service.state().update, held(11));
        service.sessions_alive(3);
        assert_eq!(service.state().update, held(3));
        let running = crate::update::build::version();
        assert_eq!(
            model::items(&service.state())[0].title,
            format!("Update available: v0.5.1 (v{running} → v0.5.1, end 3 sessions first)")
        );
        // One more was opened meanwhile.
        service.sessions_alive(4);
        assert_eq!(service.state().update, held(4));
        // The last one is closed: nothing is in the way any more.
        service.sessions_alive(0);
        assert_eq!(service.state().update, Update::Available("0.5.1".into()));
        assert_eq!(model::items(&service.state())[0].title, format!("Update available: v0.5.1 (v{running} → v0.5.1)"));
        // Only that state is the sessions' business.
        for other in [
            Update::Unavailable,
            Update::UpToDate,
            Update::Checking,
            Update::Latest,
            Update::Available("0.5.1".into()),
            Update::Held { version: "0.5.1".into(), why: "confirm with: bt update apply".into() },
            Update::Applying("0.5.1".into()),
        ] {
            service.change(|state| state.update = other.clone());
            service.sessions_alive(0);
            service.sessions_alive(5);
            assert_eq!(service.state().update, other);
        }
    }

    /// Issue #125: the item says the version that runs from the first
    /// moment on, and "Up to date" goes back to "Check for updates" when
    /// the menu has been opened — said by the icon, on its own thread.
    #[test]
    fn up_to_date_is_said_until_the_icon_says_that_its_menu_was_opened() {
        let f = Fixture::new();
        let service = f.service(false);
        let running = crate::update::build::version();
        let said = || model::items(&service.state())[0].title.clone();
        assert_eq!(service.state().version, running);
        assert_eq!(said(), format!("Check for updates (v{running})"));
        service.serving(true);
        assert_eq!(said(), format!("Check for updates (v{running})"));
        // The user asked, and there is nothing newer.
        service.change(|state| state.update = Update::Latest);
        assert_eq!(said(), format!("Up to date (v{running})"));
        // The icon's word reaches the service from another thread.
        service.opened.send(()).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while service.state().update == Update::Latest && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(service.state().update, Update::UpToDate);
        assert_eq!(said(), format!("Check for updates (v{running})"));
        // Opening the menu changes no other state.
        for other in [Update::Checking, Update::Available("9.9.9".into()), Update::Applying("9.9.9".into()), Update::Unavailable] {
            service.change(|state| state.update = other.clone());
            service.menu_opened();
            assert_eq!(service.state().update, other);
        }
    }

    #[test]
    fn the_server_state_reaches_the_menu() {
        let f = Fixture::new();
        let service = f.service(false);
        assert!(!service.state().serving);
        service.serving(true);
        assert_eq!((service.state().serving, service.state().update), (true, Update::UpToDate));
        service.applying("0.5.1");
        assert_eq!(service.state().update, Update::Applying("0.5.1".into()));
        service.not_applied();
        assert_eq!(service.state().update, Update::UpToDate);
        service.stopped();
        assert_eq!((service.state().serving, service.state().update), (false, Update::Unavailable));
        service.serving(false);
        assert_eq!(service.state().update, Update::Unavailable);
    }
}
