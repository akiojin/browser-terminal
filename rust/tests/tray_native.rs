//! The native menu (BT-005 FR-6, AC-1, AC-3) on a system whose user
//! interface lives on the process's first thread (macOS): the icon is put
//! up for real, taken through a round of every toggle and an update, and
//! read back from the system after each step.
//!
//! This test has no harness — it is its own `main` — because a test under
//! the harness runs on a thread of its own, and there the first thread is
//! the harness's. Here the product's own arrangement is used, as `main`
//! uses it (`tray::with_main_thread`): the work on a second thread, the
//! first one given to the icon.
//!
//! (On Windows the icon has a thread of its own, and the same round is a
//! unit test: `tray::icon`.)

#[cfg(target_os = "macos")]
fn main() {
    use browser_terminal::diagnostics::{Diagnostics, Memory, Serving, Sessions, StoreSize};
    use browser_terminal::tray::model::{self, ItemId, State, Update};
    use browser_terminal::tray::{self, Icon};
    use std::sync::mpsc;

    // The product's thread decides when the process ends, and how: this
    // very program, started again to end in each of the ways.
    match std::env::args().nth(1).as_deref() {
        Some("--the-product-returns") => tray::with_main_thread(|| {}),
        Some("--the-product-panics") => tray::with_main_thread(|| panic!("as a product that fails would")),
        Some("--the-product-exits") => tray::with_main_thread(|| std::process::exit(7)),
        _ => {}
    }
    let ends_with = |how: &str| {
        let ended = std::process::Command::new(std::env::current_exe().unwrap()).arg(how).stderr(std::process::Stdio::null()).status().unwrap();
        ended.code()
    };
    assert_eq!(ends_with("--the-product-returns"), Some(0));
    // No process is left behind with nothing but its first thread.
    assert_eq!(ends_with("--the-product-panics"), Some(101));
    assert_eq!(ends_with("--the-product-exits"), Some(7));

    tray::with_main_thread(|| {
        // Not on the first thread any more — which is the point.
        assert_eq!(std::thread::current().name(), Some("product"));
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
        let (picks, picked) = mpsc::channel();
        let icon = Icon::start(&state, move |id| {
            let _ = picks.send(id);
        })
        .expect("the icon starts");
        assert_eq!(icon.read().unwrap(), model::items(&state));
        // The version that runs is in the update item (Issue #125).
        assert_eq!(icon.read().unwrap()[0].title, "Check for updates (v0.5.1)");
        // One icon at a time.
        assert!(Icon::start(&state, |_| {}).is_err());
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
        // Nothing was picked: showing a state is not a pick.
        assert!(picked.try_recv().is_err());
        icon.close();
        // Taken down, the first thread waits again: the next icon comes up
        // (the tray's Stop and Start keep one icon; a test starts several).
        let again = Icon::start(&state, |_| {}).expect("an icon starts after one was closed");
        assert_eq!(again.read().unwrap(), model::items(&state));
        drop(again);
        println!("tray_native: ok");
        std::process::exit(0);
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("tray_native: nothing to check on this system");
}
