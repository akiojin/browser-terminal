//! What a picked menu item leads to (BT-005 FR-3, FR-4).
//!
//! The icon reports a pick and nothing else. Here the pick becomes a
//! request to whoever owns the thing: the coordinator and the update host
//! for sessions and updates — the same calls the local endpoint makes,
//! with the same rules —,
//! the config file for the channel, the registration for start at login.
//! What the menu shows afterwards is read back from the owner, not
//! assumed from the pick.
//!
//! Start, Stop and Quit are the process's own business and are handled by
//! whoever runs the server (`main`).

use super::model::{self, Asked, ItemId, State, Update};
use super::{desktop, Icon};
use crate::{applog, bundle};
use crate::autostart::{self, Place};
use crate::config::{self, Config};
use crate::coordinator::{Coordinator, Running};
use crate::diagnostics;
use crate::experiments;
use crate::update::manifest::Channel;
use crate::update::resident::{self, UpdateHost};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};

/// The server, while it serves.
pub struct Serving {
    pub cfg: Config,
    pub coordinator: Coordinator,
    /// `None`: this copy applies no updates (not an installed copy, or
    /// not the install's host).
    pub update: Option<Arc<UpdateHost>>,
    /// What is measured for the submenu for developers (FR-25).
    pub diagnostics: diagnostics::Server,
}

pub struct Service {
    cfg_path: PathBuf,
    /// The install this product runs from, if it is an installed copy.
    install: Option<PathBuf>,
    /// This program's own file: a loose copy can be what the login starts.
    program: Option<PathBuf>,
    place: Place,
    state: Mutex<State>,
    icon: Mutex<Option<Icon>>,
    picks: mpsc::UnboundedSender<ItemId>,
    /// The number of the last look for an update that began: the answer
    /// of an earlier one is not shown.
    checks: std::sync::atomic::AtomicU64,
    /// Said by the icon when its menu is about to open ([`Service::menu_opened`]
    /// is called for each, off the icon's thread).
    opened: std::sync::mpsc::Sender<()>,
    /// Whoever measures ([`Service::keep_measured`]) is to look again now.
    measure: tokio::sync::Notify,
    /// DEBUG BUILDS ONLY (`BT_DEBUG_TRAY_SHOWN=<file>`): the title of the
    /// update item is added there, as a line, whenever the menu is sent a
    /// state. This is how a test reads the menu — the last line is what
    /// it says now, the lines before are what it said — there is no icon
    /// where tests run.
    shown: Option<PathBuf>,
    /// DEBUG BUILDS ONLY (`BT_DEBUG_TRAY_DEVELOPER=<file>`): the titles of
    /// the submenu for developers, a line each, whenever the menu is sent
    /// a state; an empty file while the submenu is not in the menu.
    developer_shown: Option<PathBuf>,
    /// DEBUG BUILDS ONLY (`BT_DEBUG_TRAY_SERVER=<file>`): the titles of Start
    /// and Quit, a line each, whenever the menu is sent a state.
    server_shown: Option<PathBuf>,
    /// The experiments that are on ([`Service::experiments`]).
    experiments: watch::Sender<Vec<&'static str>>,
    /// Held while the settings are read and shown: of two readings at
    /// once, what is shown last is what was read last.
    reading: Mutex<()>,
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
            experiments: Vec::new(),
            version: crate::update::build::version().to_string(),
            update: Update::Unavailable,
            running: None,
            diagnostics: None,
        };
        let (opened, menu_opened) = std::sync::mpsc::channel();
        if let Some(file) = std::env::var_os("BT_DEBUG_TRAY_PICKS").filter(|_| cfg!(debug_assertions)) {
            picks_from_file(file.into(), picks.clone(), opened.clone());
        }
        let shown = std::env::var_os("BT_DEBUG_TRAY_SHOWN").filter(|_| cfg!(debug_assertions)).map(PathBuf::from);
        let developer_shown = std::env::var_os("BT_DEBUG_TRAY_DEVELOPER").filter(|_| cfg!(debug_assertions)).map(PathBuf::from);
        let server_shown = std::env::var_os("BT_DEBUG_TRAY_SERVER").filter(|_| cfg!(debug_assertions)).map(PathBuf::from);
        let service = Arc::new(Service {
            cfg_path,
            install,
            program: std::env::current_exe().ok(),
            place,
            state: Mutex::new(state),
            icon: Mutex::new(None),
            picks,
            checks: Default::default(),
            opened,
            measure: Default::default(),
            shown,
            developer_shown,
            server_shown,
            experiments: watch::channel(Vec::new()).0,
            reading: Mutex::new(()),
        });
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

    /// The experiments that are on, as they change. The server tells its
    /// pages; nobody but the tray and the config file turns one on.
    pub fn experiments(&self) -> watch::Receiver<Vec<&'static str>> {
        self.experiments.subscribe()
    }

    /// Change what is shown. The icon is sent the state every time, also
    /// an unchanged one: a click flips a check mark by itself, and this
    /// puts it back to what is the case. One change at a time, from the
    /// state to the icon: what the icon is sent last is what is the case.
    fn change(&self, change: impl FnOnce(&mut State)) {
        let icon = self.icon.lock().unwrap();
        let state = {
            let mut state = self.state.lock().unwrap();
            change(&mut state);
            state.clone()
        };
        if let Some(icon) = icon.as_ref() {
            icon.show(&state);
        }
        if let Some(file) = &self.shown {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
                // One write: two versions say their items here across an update.
                let _ = file.write_all(format!("{}\n", model::items(&state)[0].title).as_bytes());
            }
        }
        if let Some(file) = &self.developer_shown {
            let items = if model::shows_developer(&state) { model::developer_items(&state) } else { Vec::new() };
            let _ = std::fs::write(file, items.iter().map(|item| format!("{}\n", item.title)).collect::<String>());
        }
        if let Some(file) = &self.server_shown {
            let items = model::items(&state).into_iter().filter(|item| matches!(item.id, ItemId::Start | ItemId::Quit));
            let _ = std::fs::write(file, items.map(|item| format!("{}\n", item.title)).collect::<String>());
        }
    }

    /// Keep saying how many terminals go on without the server.
    pub async fn follow_running(&self, mut running: watch::Receiver<Option<Running>>) -> std::convert::Infallible {
        loop {
            let now = *running.borrow_and_update();
            if self.state().running != now {
                self.change(|state| state.running = now);
            }
            if running.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// The directory of the config file.
    fn config_dir(&self) -> &std::path::Path {
        self.cfg_path.parent().unwrap_or(std::path::Path::new("."))
    }

    /// The menu is being opened (the icon said so). "Up to date" has been
    /// said by then: the menu that opens now still shows it — the icon
    /// takes a new state only when its menu has closed — and the next one
    /// says "Check for updates" again (Issue #125). (The same goes for
    /// what is measured now.)
    pub fn menu_opened(&self) {
        self.measure_now();
        if self.state().update != Update::Latest {
            return;
        }
        self.change(|state| state.update = model::menu_opened(&state.update));
    }

    /// What the update host has announced, whoever asked it to (this
    /// menu, the command line): shown while it is announced, and offered
    /// again when it was taken back. (One that is applied is said by
    /// [`Service::applying`].)
    pub fn announced(&self, notice: Option<&resident::Notice>) {
        self.change(|state| match (notice, &state.update) {
            (Some(_), Update::Unavailable | Update::RestorePending) => {}
            (Some(notice), _) => state.update = Update::Announced { version: notice.version.clone(), seconds: notice.seconds },
            (None, Update::Announced { version, .. }) => state.update = Update::Available(version.clone()),
            (None, _) => {}
        });
    }

    /// Read what the settings are — from the config file and from the
    /// registration, not from memory — and show that.
    pub fn read_settings(&self) {
        let _one = self.reading.lock().unwrap();
        let cfg = config::load_existing(&self.cfg_path).ok().map(|loaded| loaded.cfg);
        let available = self.install.as_deref().is_some_and(|install| autostart::available(install).is_ok());
        // A loose copy cannot change the registration, but the check mark
        // says what is the case: the login may start this very program
        // (Issue #249).
        let registered = match (&self.install, &self.program) {
            (Some(install), _) => matches!(autostart::status(&self.place, install), Ok(autostart::Status::On)),
            (None, Some(program)) => autostart::starts(&self.place, program),
            (None, None) => false,
        };
        let experiments = cfg.as_ref().map(experiments::on).unwrap_or_default();
        self.experiments.send_if_modified(|on| std::mem::replace(on, experiments.clone()) != experiments);
        self.change(|state| {
            state.has_config = cfg.is_some();
            state.experiments = experiments;
            state.rc = cfg.as_ref().is_some_and(Config::developer_mode);
            state.autostart_available = available;
            state.autostart = registered;
            // (Together with what is shown: the two never say different things.)
            applog::set_debug(state.rc);
            if !state.rc {
                state.diagnostics = None;
            }
        });
        self.measure_now();
    }

    /// Have what the submenu for developers shows measured now, not when
    /// its time comes. Nothing happens while Developer mode is off.
    fn measure_now(&self) {
        if model::shows_developer(&self.state()) {
            self.measure.notify_one();
        }
    }

    /// Whether to measure: Developer mode is on, somebody sees the menu,
    /// and it is the server's state — serving or not — that is shown.
    fn measures(&self, serving: bool) -> bool {
        let state = self.state();
        model::shows_developer(&state)
            && state.serving == serving
            && (self.developer_shown.is_some() || self.icon.lock().unwrap().is_some())
    }

    /// Keep what the submenu for developers shows up to date (FR-25):
    /// measured every [`diagnostics::REFRESH_EVERY`], and at once when
    /// Developer mode is switched on or the menu is about to open. While
    /// there is nothing to measure for, this waits and looks at nothing.
    /// `server`: the server while it serves, `None` while it is stopped;
    /// whoever runs the one or the other drops this when that ends.
    pub async fn keep_measured(&self, server: Option<&diagnostics::Server>) -> std::convert::Infallible {
        loop {
            if !self.measures(server.is_some()) {
                self.measure.notified().await;
                continue;
            }
            let measured = diagnostics::measure(server).await;
            self.change(|state| {
                // (Developer mode may have been left meanwhile.)
                if model::shows_developer(state) && state.serving == server.is_some() {
                    state.diagnostics = Some(measured);
                }
            });
            let _ = tokio::time::timeout(diagnostics::REFRESH_EVERY, self.measure.notified()).await;
        }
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
        drop(icon);
        self.measure_now();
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
            state.diagnostics = None;
        });
        self.measure_now();
    }

    /// Keep Open, Stop and Quit available while explaining why sessions
    /// cannot be used. An update check must not overwrite the reason.
    pub fn restore_pending(&self) {
        self.read_settings();
        self.change(|state| {
            state.serving = true;
            state.update = Update::RestorePending;
            state.diagnostics = None;
        });
        self.measure_now();
    }

    /// The server has stopped; the icon stays.
    pub fn stopped(&self) {
        self.change(|state| {
            state.serving = false;
            state.update = Update::Unavailable;
            if let Some(measured) = &mut state.diagnostics {
                measured.serving = diagnostics::Serving::Stopped;
            }
        });
        self.measure_now();
    }

    /// An update is being handed over to (whoever asked for it).
    pub fn applying(&self, version: &str) {
        self.change(|state| state.update = Update::Applying(version.to_string()));
    }

    /// The handover did not happen: this version serves on.
    pub fn not_applied(&self) {
        self.change(|state| state.update = Update::UpToDate);
    }

    /// Ask the channel, unless that — or an announced update, or an
    /// apply — is under way (`model::can_check`), and show the answer:
    /// the badge and the first item. `asked`: whether the user asked —
    /// only then is "nothing newer" said as "Up to date"
    /// (`model::after_check`). The product asks every ten minutes
    /// (Issue #238): what the item became while the channel was asked —
    /// an update announced from the command line — is not written over.
    pub async fn check(&self, serving: &Serving, asked: Asked) {
        let Some(host) = &serving.update else { return };
        let Some((look, before)) = self.begin_check() else { return };
        let (_, answer) = resident::check(host, &serving.cfg).await;
        crate::log_debug!(
            "update: looked for a newer version: {} {}",
            answer["state"].as_str().unwrap_or("no answer"),
            answer["error"].as_str().or(answer["version"].as_str()).unwrap_or_default()
        );
        self.end_check(look, model::after_check(answer["state"].as_str(), answer["version"].as_str(), asked, &before));
    }

    /// A look begins, if one can: the item says "Checking". Its number,
    /// and what the item was.
    fn begin_check(&self) -> Option<(u64, Update)> {
        let mut begun = None;
        self.change(|state| {
            if model::can_check(&state.update) {
                let look = self.checks.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                begun = Some((look, std::mem::replace(&mut state.update, Update::Checking)));
            }
        });
        begun
    }

    /// A look has its answer. It is shown if the item still says
    /// "Checking" for this look: not over an update that was announced
    /// meanwhile, and not for a look that a later one — which began after
    /// the announcement was taken back — has replaced.
    fn end_check(&self, look: u64, update: Update) {
        self.change(|state| {
            if state.update == Update::Checking && self.checks.load(std::sync::atomic::Ordering::Acquire) == look {
                state.update = update;
            }
        });
    }

    /// Apply the offered update, the way the command line does (BT-004
    /// FR-22 – FR-24): open tabs are no reason not to. `now`: at once;
    /// otherwise it is announced first if something runs in a session.
    /// The one thing the menu does not take is the consent to an update
    /// after which there is no way back: the item then says who does.
    /// (`now` is that consent — BT-005 FR-17, version 5: the host applies
    /// it and prints what was not asked.)
    async fn apply(&self, serving: &Serving, version: String, now: bool) -> Result<(), String> {
        let Some(host) = &serving.update else { return Ok(()) };
        self.change(|state| state.update = Update::Applying(version.clone()));
        let offered = |version: &str| Update::Available(version.to_string());
        let body = json!({ "mode": if now { "now" } else { "apply" } });
        let (_, answer) = resident::apply(host, &serving.cfg, &serving.coordinator, &body).await;
        let version = answer["version"].as_str().unwrap_or(&version).to_string();
        let (update, result) = match answer["state"].as_str() {
            // The server hands over now; it says how that ended.
            Some("handing_over") => (Update::Applying(version), Ok(())),
            Some("announced") => (Update::Announced { version, seconds: answer["seconds"].as_u64().unwrap_or_default() }, Ok(())),
            Some("needs_consent") => (Update::Held { version, why: "needs: bt update apply --accept-store-format".to_string() }, Ok(())),
            Some("up_to_date") => (Update::UpToDate, Ok(())),
            Some("refused") => (Update::UpToDate, Err(said(&answer))),
            _ => (offered(&version), Err(said(&answer))),
        };
        self.change(|state| state.update = update);
        result.map_err(|why| format!("the update was not applied: {why}"))
    }

    /// Take back the update that is announced.
    async fn cancel(&self, serving: &Serving) -> Result<(), String> {
        let Some(host) = &serving.update else { return Ok(()) };
        let (_, answer) = resident::cancel(host, &serving.coordinator).await;
        match answer["state"].as_str() {
            // (The item follows the host: `Service::announced`.)
            Some("cancelled") | Some("nothing_announced") => Ok(()),
            _ => Err(format!("the update was not cancelled: {}", said(&answer))),
        }
    }

    /// Write the diagnostics file and show the folder it is in (FR-26).
    async fn export_diagnostics(&self, serving: Option<&Serving>) -> Result<(), String> {
        let server = match serving {
            None => bundle::Server::Stopped,
            Some(_) if self.state().update == Update::RestorePending => bundle::Server::RestorePending,
            // A server that hangs is one to write this file about: it is
            // not waited for long.
            Some(serving) => match tokio::time::timeout(std::time::Duration::from_secs(5), serving.coordinator.list_if_answered()).await {
                Ok(Some(list)) => bundle::Server::Serving(list),
                // (Also one that is gone: it has no list, not an empty one.)
                Ok(None) | Err(_) => bundle::Server::Silent,
            },
        };
        let asked = bundle::Asked {
            config_file: self.cfg_path.clone(),
            running: serving.map(|serving| serving.cfg.clone()),
            server,
            measured: diagnostics::measure(serving.map(|serving| &serving.diagnostics)).await,
            install: self.install.clone(),
        };
        let written = tokio::task::spawn_blocking(move || bundle::export(asked)).await.unwrap_or_else(|e| Err(e.to_string()));
        let path = written.map_err(|why| format!("the diagnostics were not exported: {why}"))?;
        crate::log_info!("diagnostics: written to {}", path.display());
        desktop::open_path(path.parent().unwrap_or(&path)).map_err(|why| format!("the diagnostics are written, but their folder was not opened: {why}"))
    }

    /// Carry out a pick. `serving`: the server, if it serves.
    pub async fn handle(&self, pick: ItemId, serving: Option<&Serving>) -> Result<(), String> {
        crate::log_debug!("tray: {} was picked", pick.name());
        // What is there for developers is there in Developer mode only,
        // however the pick came.
        if pick.for_developers() && !model::shows_developer(&self.state()) {
            return Err(format!("{} needs Developer mode", pick.name()));
        }
        let result = match pick {
            // To be read, not picked.
            ItemId::Uptime | ItemId::Sessions | ItemId::Store | ItemId::Memory | ItemId::Clients => Ok(()),
            ItemId::OpenLog => desktop::open_path(&applog::file(self.config_dir())),
            ItemId::OpenLogFolder => desktop::open_path(&applog::dir(self.config_dir())),
            ItemId::ExportDiagnostics => self.export_diagnostics(serving).await,
            // (Read back below: the pages are told by what the file says.)
            ItemId::Experiment(_) => {
                let on = !self.state().experiments.contains(&pick.name());
                config::set_experiment(&self.cfg_path, pick.name(), on)
            }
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
                None => Err(crate::install::why_this_is_not_installed()),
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
                        self.change(|state| state.update = model::channel_changed(&state.update));
                        self.check(serving, Asked::ByItself).await;
                    }
                }
                written
            }
            ItemId::Update => match serving {
                Some(serving) => match self.state().update {
                    Update::Available(version) | Update::Held { version, .. } => self.apply(serving, version, false).await,
                    Update::Announced { .. } => self.cancel(serving).await,
                    Update::UpToDate | Update::Latest => {
                        self.check(serving, Asked::ByUser).await;
                        Ok(())
                    }
                    Update::Unavailable | Update::RestorePending | Update::Checking | Update::Applying(_) => Ok(()),
                },
                None => Ok(()),
            },
            // At once: while an update is offered or announced.
            ItemId::UpdateNow => match (serving, self.state().update) {
                (Some(serving), Update::Available(version) | Update::Announced { version, .. }) => self.apply(serving, version, true).await,
                _ => Ok(()),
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
/// `menu-opened` is the menu being opened, as the icon says it. With
/// `@<pid>` behind it a line is for that process only.
fn picks_from_file(file: PathBuf, picks: mpsc::UnboundedSender<ItemId>, opened: std::sync::mpsc::Sender<()>) {
    std::thread::spawn(move || {
        let mut taken = 0;
        loop {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            // Whole lines only: a line still being written waits.
            let whole = text.rfind('\n').map_or(0, |end| end + 1);
            if whole > taken {
                for line in text[taken..whole].lines() {
                    let (name, only) = line.split_once('@').unwrap_or((line, ""));
                    if !only.is_empty() && only.trim() != std::process::id().to_string() {
                        continue;
                    }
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
        /// (These tests turn Developer mode on and off, and the log with it.)
        _switch: std::sync::MutexGuard<'static, ()>,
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
                _switch: applog::switch_for_tests(),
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

    /// FR-23 (Issue #222): a pick for developers counts in Developer mode
    /// only, and the log is the one beside this config.
    #[tokio::test]
    async fn the_log_is_opened_in_developer_mode_only() {
        let f = Fixture::new();
        let service = f.service(false);
        for &pick in model::DEVELOPER {
            assert_eq!(service.handle(pick, None).await.unwrap_err(), format!("{} needs Developer mode", pick.name()));
        }
        assert!(!bundle::dir(&f.dir).exists(), "a pick that does not count writes nothing");
        service.handle(ItemId::Channel, None).await.unwrap();
        // (There is no log here: nothing is opened, and the reason names it.)
        let why = service.handle(ItemId::OpenLog, None).await.unwrap_err();
        assert_eq!(why, format!("{} is not there", f.dir.join("logs").join("bt.log").display()));
        let why = service.handle(ItemId::OpenLogFolder, None).await.unwrap_err();
        assert_eq!(why, format!("{} is not there", f.dir.join("logs").display()));
        // Off again: as before.
        service.handle(ItemId::Channel, None).await.unwrap();
        assert!(service.handle(ItemId::OpenLog, None).await.is_err_and(|why| why.contains("needs Developer mode")));
    }

    /// FR-25 (Issue #223): without Developer mode nothing is measured, nor
    /// with it where no menu is shown; what was measured goes with the
    /// mode. (That the values appear: `tests/diagnostics_e2e.rs`.)
    #[tokio::test]
    async fn nothing_is_measured_for_nobody() {
        let f = Fixture::new();
        let service = f.service(false);
        let a_while = std::time::Duration::from_millis(300);
        assert!(!service.measures(false));
        service.handle(ItemId::Channel, None).await.unwrap();
        assert!(!service.measures(false), "there is no icon");
        assert!(tokio::time::timeout(a_while, service.keep_measured(None)).await.is_err());
        assert_eq!(service.state().diagnostics, None);
        // As if it had been measured while the server served.
        service.serving(false);
        let sessions = Some(diagnostics::Sessions { open: 1, running: 1 });
        let serving = diagnostics::Serving::Now { sessions, clients: 1, store: diagnostics::StoreSize::Off };
        service.change(|state| state.diagnostics = Some(diagnostics::Diagnostics { serving, ..Default::default() }));
        service.stopped();
        assert_eq!(service.state().diagnostics.unwrap().serving, diagnostics::Serving::Stopped);
        // Picked, an item that is to be read does nothing.
        service.handle(ItemId::Memory, None).await.unwrap();
        service.handle(ItemId::Channel, None).await.unwrap();
        assert_eq!(service.state().diagnostics, None);
        assert!(service.handle(ItemId::Memory, None).await.is_err_and(|why| why.contains("needs Developer mode")));
    }

    /// FR-27 (Issue #225): an experiment is switched by its item, in
    /// Developer mode only; what is on is said by the config, and to who
    /// tells the pages.
    #[tokio::test]
    async fn an_experiment_is_switched_in_developer_mode_only() {
        let f = Fixture::new();
        let service = f.service(false);
        let told = service.experiments();
        let config = || std::fs::read_to_string(f.dir.join("config.toml")).unwrap();
        let on = || {
            assert_eq!(*told.borrow(), service.state().experiments);
            told.borrow().clone()
        };
        let none: [&str; 0] = [];
        let (sample, other) = (ItemId::from_name("sample").unwrap(), ItemId::from_name("only-in-tests").unwrap());
        assert_eq!(service.handle(sample, None).await.unwrap_err(), "sample needs Developer mode");
        assert_eq!(config(), "port = 18000\ntoken = \"t0ken\"\n");
        // Developer mode alone turns none on.
        service.handle(ItemId::Channel, None).await.unwrap();
        assert_eq!(on(), none);
        service.handle(other, None).await.unwrap();
        service.handle(sample, None).await.unwrap();
        assert_eq!(on(), ["sample", "only-in-tests"]);
        // Developer mode off: none is on. The config still names them, and
        // on again they are back.
        service.handle(ItemId::Channel, None).await.unwrap();
        assert_eq!(on(), none);
        assert!(service.handle(sample, None).await.is_err());
        assert_eq!(config(), "port = 18000\ntoken = \"t0ken\"\nexperiments = [\"only-in-tests\", \"sample\"]\n");
        service.handle(ItemId::Channel, None).await.unwrap();
        assert_eq!(on(), ["sample", "only-in-tests"]);
        service.handle(other, None).await.unwrap();
        assert_eq!(on(), ["sample"]);
        service.handle(sample, None).await.unwrap();
        assert_eq!(on(), none);
        assert_eq!(config(), "port = 18000\ntoken = \"t0ken\"\nupdate_channel = \"rc\"\n");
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

    /// Issue #249: a loose copy that serves says so — Stop can be picked,
    /// Start cannot —, and offers no update.
    #[test]
    fn a_loose_copy_that_serves_shows_a_running_server() {
        let f = Fixture::new();
        let service = f.service(false);
        service.serving(false);
        let enabled = |id: ItemId| model::items(&service.state()).into_iter().find(|item| item.id == id).unwrap().enabled;
        assert!(enabled(ItemId::Stop) && !enabled(ItemId::Start));
        assert!(!enabled(ItemId::Update) && !enabled(ItemId::UpdateNow) && !enabled(ItemId::Autostart));
        service.stopped();
        assert!(!enabled(ItemId::Stop) && enabled(ItemId::Start));
    }

    /// Issue #249: … and when the login starts that very program, the
    /// check mark says so, although the item cannot be picked.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_loose_copy_the_login_starts_is_shown_as_started_at_login() {
        let f = Fixture::new();
        let service = f.service(false);
        assert!(!service.state().autostart);
        let program = std::env::current_exe().unwrap();
        let command = if cfg!(windows) { format!("\"{}\"", program.display()) } else { program.display().to_string() };
        autostart::registry::write(&f.place, &command).unwrap();
        service.read_settings();
        assert!(service.state().autostart && !service.state().autostart_available);
        // Another program under the name is not this one.
        autostart::registry::write(&f.place, "/elsewhere/browser-terminal").unwrap();
        service.read_settings();
        assert!(!service.state().autostart);
    }

    /// Issue #238: the answer of a look is shown by the look the item
    /// says "Checking" for.
    #[test]
    fn the_answer_of_a_look_is_shown_only_while_the_item_waits_for_that_look() {
        let f = Fixture::new();
        let service = f.service(false);
        service.serving(true);
        let offered = |version: &str| Update::Available(version.to_string());
        let notice = resident::Notice { version: "0.5.2".into(), seconds: 30 };

        // The ordinary look.
        let (look, before) = service.begin_check().unwrap();
        assert_eq!((before, service.state().update), (Update::UpToDate, Update::Checking));
        // Not twice at once.
        assert!(service.begin_check().is_none());
        service.end_check(look, offered("0.5.2"));
        assert_eq!(service.state().update, offered("0.5.2"));

        // Announced while the channel was asked: the announcement stays,
        // and no look begins over it.
        let (look, before) = service.begin_check().unwrap();
        assert_eq!(before, offered("0.5.2"));
        service.announced(Some(&notice));
        service.end_check(look, offered("0.5.2"));
        assert_eq!(service.state().update, Update::Announced { version: "0.5.2".into(), seconds: 30 });
        assert!(service.begin_check().is_none());
        service.announced(None);

        // Announced and taken back while look A waits; then look B
        // begins. A's answer is not B's: the last look decides.
        let (a, _) = service.begin_check().unwrap();
        service.announced(Some(&notice));
        service.announced(None);
        let (b, _) = service.begin_check().unwrap();
        service.end_check(a, offered("0.5.2-rc.1"));
        assert_eq!(service.state().update, Update::Checking);
        service.end_check(b, Update::UpToDate);
        assert_eq!(service.state().update, Update::UpToDate);
        // … also when B is answered first.
        let (a, _) = service.begin_check().unwrap();
        service.announced(Some(&notice));
        service.announced(None);
        let (b, _) = service.begin_check().unwrap();
        service.end_check(b, Update::UpToDate);
        service.end_check(a, offered("0.5.2-rc.1"));
        assert_eq!(service.state().update, Update::UpToDate);
    }

    /// Issue #129: what the update host announces is what the item says,
    /// whoever asked for it; taken back, the update is offered again.
    #[test]
    fn what_the_host_announces_is_what_the_item_says() {
        let f = Fixture::new();
        let service = f.service(false);
        service.serving(true);
        let running = crate::update::build::version();
        let notice = resident::Notice { version: "0.5.1".into(), seconds: 30 };
        service.announced(Some(&notice));
        assert_eq!(service.state().update, Update::Announced { version: "0.5.1".into(), seconds: 30 });
        let menu = model::items(&service.state());
        assert_eq!(menu[0].title, format!("Updating in 30 s — pick to cancel (v{running} → v0.5.1)"));
        assert!(menu[0].enabled && menu[1].enabled, "it can be cancelled, and applied at once");
        service.announced(None);
        assert_eq!(service.state().update, Update::Available("0.5.1".into()));
        // Nothing announced, nothing taken back: the item is as it was.
        for other in [Update::UpToDate, Update::Checking, Update::Latest, Update::Available("0.5.1".into()), Update::Applying("0.5.1".into())] {
            service.change(|state| state.update = other.clone());
            service.announced(None);
            assert_eq!(service.state().update, other);
        }
        // A server that is stopped announces nothing.
        service.stopped();
        service.announced(Some(&notice));
        assert_eq!(service.state().update, Update::Unavailable);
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
