//! Updates and restarts while the terminals are kept (BT-004 FR-28, BT-002
//! FR-46/47, BT-001 AC-5, BT-006 AC-33): the real thing, as in the rest of
//! this file.
use super::*;

const KEEP: (&str, &str) = ("BT_DEBUG_KEEP_TERMINALS", "1");

struct Kept(World);
impl Kept {
    /// The programs that were started, ever.
    fn shells(&self) -> Vec<u32> {
        self.0.shell_starts();
        let lines = fs::read_to_string(&self.0.count).unwrap();
        lines
            .lines()
            .map(|l| l.split(' ').next().unwrap().parse().unwrap())
            .collect()
    }
    fn state(&self) -> PathBuf {
        self.0.config_dir.join("pty-supervisor")
    }
    fn holders(&self) -> usize {
        let copies = fs::read_dir(self.0.install.join("holders"))
            .into_iter()
            .flatten();
        copies.count()
    }
    /// The tabs `before`, with the same programs, which still listen.
    fn goes_on(&self, before: &[(String, String, bool)], shells: &[u32], word: &str) {
        let world = &self.0;
        assert_eq!(world.sessions(), before, "{}", world.trial_log());
        assert_eq!(self.shells(), shells, "{}", world.trial_log());
        assert!(shells.iter().all(|pid| stub_runs(*pid)));
        assert_eq!(world.markers(), [0, 0]);
        for (id, _, _) in before {
            world.type_line(id, word);
            let text = world.transcript(id);
            assert_eq!(text.matches(&format!("got: {word}")).count(), 1, "{text}");
            assert_eq!(text.matches("stub shell for").count(), 1, "{text}");
        }
    }
    /// bt has gone and nothing is kept any more; otherwise what is there.
    fn goes(&self, host: &Host) {
        let deadline = Instant::now() + Duration::from_secs(40);
        while self.0.who().is_some() || self.state().exists() {
            if Instant::now() > deadline {
                let mut there = vec![self.state()];
                let mut left = format!("{:?}\n", self.0.who());
                while let Some(path) = there.pop() {
                    match fs::read_dir(&path) {
                        Ok(entries) => there.extend(entries.flatten().map(|entry| entry.path())),
                        Err(_) => {
                            let text = fs::read(&path).unwrap_or_default();
                            // (Some hold what a program has printed, or a secret.)
                            let shown = match path.starts_with(self.state().join("quit")) {
                                true => String::from_utf8_lossy(&text).into_owned(),
                                false => format!("{} bytes", text.len()),
                            };
                            left += &format!("{}: {shown}\n", path.strip_prefix(self.state()).unwrap().display());
                        }
                    }
                }
                let audit = fs::read_to_string(self.0.config_dir.join("audit.log")).unwrap_or_default();
                panic!("not everything has gone\n{left}{audit}\n{}\n{}", host.output(), self.0.trial_log());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    fn close(&self) {
        for id in self.0.tab_order() {
            let _ = self.0.request("DELETE", &format!("/sessions/{id}"), None);
        }
        wait_for("the holders to go", Duration::from_secs(20), || {
            !self.state().exists()
        });
    }
}
impl Drop for Kept {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for pid in fs::read_to_string(&self.0.count).iter().flat_map(|t| {
                t.lines()
                    .filter_map(|l| l.split(' ').next()?.parse::<u32>().ok())
            }) {
                if stub_runs(pid) {
                    ProcessId {
                        pid,
                        created: browser_terminal::update::process::created_at(pid)
                            .unwrap_or_default(),
                    }
                    .kill();
                }
            }
        }
    }
}

#[test]
fn updates_in_a_row_end_nothing_that_is_kept() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (mut host, before) = world.host_with_two_tabs(&[KEEP]);
    let shells = kept.shells();
    assert_eq!(shells.len(), 2);
    let page = world.attach(&before[0].0);
    for version in ["0.5.1", "0.5.2"] {
        world.releases.publish(version, Wrong::Nothing);
        // What is said beforehand is what happens.
        let listed = world.cli(&["apply", "--confirm"], &[]);
        let text = String::from_utf8_lossy(&listed.stdout).into_owned();
        assert_eq!(listed.status.code(), Some(3), "{text}");
        assert!(
            text.contains("2 sessions keep running") && !text.contains("ended"),
            "{text}"
        );
        let ticket = text.lines().last().unwrap().rsplit(' ').next().unwrap();
        let applied = world.cli(&["apply", "--end-sessions", ticket], &[]);
        let said = String::from_utf8_lossy(&applied.stdout).into_owned();
        assert_eq!(applied.status.code(), Some(0), "{said}\n{}", host.output());
        world.wait_serving(version);
        world.wait_headline(&format!("updated to {version}"));
        kept.goes_on(&before, &shells, &format!("after {version}"));
    }
    wait_for("the page to be closed", Duration::from_secs(10), || {
        page.closed()
    });
    assert_eq!(
        host.exit_code(Duration::from_secs(20)),
        Some(0),
        "{}",
        host.output()
    );
    // (Nobody was missing for long enough to speak of it.)
    let audit = fs::read_to_string(world.config_dir.join("audit.log")).unwrap();
    assert!(!audit.contains("was not there from"), "{audit}");
    // Everything that was said is there once.
    for (id, _, _) in &before {
        let text = world.transcript(id);
        let first = ["cargo build", "tail -f log"].map(|line| format!("got: {line}"));
        assert_eq!(first.iter().filter(|line| text.contains(*line)).count(), 1);
        for line in ["after 0.5.1", "after 0.5.2"] {
            assert_eq!(text.matches(&format!("got: {line}")).count(), 1, "{text}");
        }
    }
    // The copy that the holders run is that of the first version, and goes
    // with them.
    assert_eq!(kept.holders(), 1);
    kept.close();
    assert_eq!(kept.holders(), 0);
    assert!(!shells.iter().any(|pid| stub_runs(*pid)));
}

/// The candidate does not come up: the old version has the same terminals
/// again, and they take what is typed.
#[test]
fn an_update_that_is_not_applied_ends_nothing_that_is_kept() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (host, before) =
        world.host_with_two_tabs(&[KEEP, ("BT_DEBUG_UPDATE_DIE_AT", "candidate:ready")]);
    let shells = kept.shells();
    world.releases.publish("0.5.1", Wrong::Nothing);
    for n in 1..=2 {
        let (code, answer) = world.apply();
        assert_eq!(code, 202, "{answer}");
        wait_for("the port to be given up", Duration::from_secs(60), || {
            host.output().matches("handing over").count() == n
        });
        wait_for("the old version again", Duration::from_secs(90), || {
            host.output().matches("service resumed").count() == n
        });
        world.wait_serving(OLD);
        kept.goes_on(&before, &shells, &format!("attempt {n}"));
    }
    kept.close();
}

/// The next version is lost right after the commit, and nobody serves. What
/// starts then goes on with everything.
#[test]
fn a_next_version_that_is_lost_leaves_what_is_kept_to_the_start_after_it() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (mut host, before) =
        world.host_with_two_tabs(&[KEEP, ("BT_DEBUG_UPDATE_DIE_AT", "candidate:before-restore")]);
    let shells = kept.shells();
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0));
    world.wait_nobody_answers();
    assert!(shells.iter().all(|pid| stub_runs(*pid)));
    let _next = world.start_host(&[KEEP]);
    world.wait_serving("0.5.1");
    kept.goes_on(&before, &shells, "after the loss");
    kept.close();
}

/// A holder that the next version cannot ask is a reason not to go on with it
/// (BT-002 FR-47): everything stays with the old one.
#[cfg(unix)]
#[test]
fn an_update_waits_for_a_holder_that_does_not_answer() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (host, before) = world.host_with_two_tabs(&[KEEP]);
    let shells = kept.shells();
    let result = fs::read(kept.state().join(&before[1].0).join("result")).unwrap();
    let result: Value = serde_json::from_slice(&result).unwrap();
    let holder = result["started"]["pid"].to_string();
    let signal = |what: &str| {
        let done = Command::new("kill").args([what, &holder]).status();
        assert!(done.unwrap().success());
    };
    world.releases.publish("0.5.1", Wrong::Nothing);
    signal("-STOP");
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for("the old version again", Duration::from_secs(120), || {
        host.output().contains("service resumed")
    });
    signal("-CONT");
    assert_eq!(world.wait_serving(OLD), host.child.id());
    assert_eq!(world.selection(), (Slot::A, None));
    // It says which tab is the reason, and what is wrong with it.
    let why = || world.get("/update/status").json().unwrap().to_string();
    let named = format!(r#"tab \"{}\": the process that keeps"#, before[1].1);
    assert!(why().contains(&named), "{}\n{}", why(), host.output());
    kept.goes_on(&before, &shells, "still there");
    // So does the next version, where that is what refuses.
    let strange = kept.state().join("strange");
    fs::create_dir(&strange).unwrap();
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for("the old version again", Duration::from_secs(120), || {
        host.output().matches("service resumed").count() == 2
    });
    assert!(
        why().contains(r#"among them: \"strange\" in pty-supervisor"#),
        "{}",
        why()
    );
    fs::remove_dir(&strange).unwrap();
    kept.goes_on(&before, &shells, "here too");
    // And then it goes.
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    world.wait_serving("0.5.1");
    kept.goes_on(&before, &shells, "handed over");
    kept.close();
}

/// The second audit of #402, N1: an update that is refused before anything was
/// let go leaves every tab as it was, also those that nothing is wrong with.
#[cfg(unix)]
#[test]
fn a_refused_update_leaves_every_tab_as_it_was() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (host, before) = world.host_with_two_tabs(&[KEEP]);
    let shells = kept.shells();
    let result = fs::read(kept.state().join(&before[1].0).join("result")).unwrap();
    let result: Value = serde_json::from_slice(&result).unwrap();
    let holder = result["started"]["pid"].to_string();
    let signal = |what: &str| {
        let done = Command::new("kill").args([what, &holder]).status();
        assert!(done.unwrap().success());
    };
    world.releases.publish("0.5.1", Wrong::Nothing);
    signal("-STOP");
    let line = world.exec_line(&before[1].0, "not taken yet");
    assert_eq!(line.status, 200);
    for n in 1..=2 {
        let (code, answer) = world.apply();
        assert_eq!(code, 202, "{answer}");
        wait_for("the old version again", Duration::from_secs(60), || {
            host.output().matches("service resumed").count() == n
        });
        let why = world.get("/update/status").json().unwrap().to_string();
        assert!(why.contains("has not read"), "{why}\n{}", host.output());
        // The other tab does not wait for this one.
        let word = format!("refused {n}");
        world.type_line(&before[0].0, &word);
        wait_for("the other tab", Duration::from_secs(5), || {
            world
                .transcript(&before[0].0)
                .contains(&format!("got: {word}"))
        });
    }
    signal("-CONT");
    kept.goes_on(&before, &shells, "both again");
    let text = world.transcript(&before[1].0);
    assert_eq!(text.matches("got: not taken yet").count(), 1, "{text}");
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    world.wait_serving("0.5.1");
    kept.goes_on(&before, &shells, "handed over");
    kept.close();
}

/// The audit of #402, R2: a tab that is held is not used by the host, so
/// nothing of it changes when an update fails. That is no reason against the
/// next one.
#[test]
fn a_held_tab_stops_no_update_after_one_that_failed() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let fails = [KEEP, ("BT_DEBUG_UPDATE_DIE_AT", "candidate:ready")];
    let (mut host, before) = world.host_with_two_tabs(&fails);
    let shells = kept.shells();
    // Both are saved, and one is not whole at the next start.
    let history = |id: &str| world.config_dir.join(format!("history/open-{id}.log"));
    wait_for("the save", Duration::from_secs(20), || {
        before.iter().all(|(id, _, _)| {
            fs::read_to_string(history(id)).is_ok_and(|text| text.contains("got: "))
        })
    });
    // (On Windows the process that was started is not the server itself.)
    let pid = world.wait_serving(OLD);
    let created = browser_terminal::update::process::created_at(pid).unwrap();
    ProcessId { pid, created }.kill();
    host.child.wait().unwrap();
    world.wait_nobody_answers();
    fs::remove_file(history(&before[1].0)).unwrap();
    let host = world.start_host(&fails);
    world.wait_serving(OLD);
    let held = || {
        let tabs = world.get("/sessions").json().unwrap();
        let held = tabs
            .as_array()
            .unwrap()
            .iter()
            .filter(|tab| tab["held"].is_string());
        held.count()
    };
    assert_eq!(held(), 1);
    world.releases.publish("0.5.1", Wrong::Nothing);
    for n in 1..=2 {
        let (code, answer) = world.apply();
        assert_eq!(code, 202, "{answer}");
        wait_for("the old version again", Duration::from_secs(90), || {
            host.output().matches("service resumed").count() == n
        });
        // (That it got as far as the trial is what counts.)
        let tried = host.output().matches("the candidate ended while").count();
        assert_eq!(tried, n, "{}", host.output());
    }
    assert_eq!((held(), kept.shells()), (1, shells.clone()));
    assert!(shells.iter().all(|pid| stub_runs(*pid)));
    kept.close();
}

/// The audit of #402, recommendation 3: a tab that was closed just before is
/// over, also if its program is slow to go.
#[cfg(unix)]
#[test]
fn a_tab_closed_just_before_an_update_does_not_come_back() {
    let kept = Kept(World::with_shell(Some("/bin/sh".into())));
    let world = &kept.0;
    let _host = world.start_host(&[KEEP]);
    world.wait_serving(OLD);
    let (stays, goes) = (world.create_session("stays"), world.create_session("goes"));
    let stubborn = "trap '' HUP; echo rea''dy; while :; do sleep 1; done";
    assert_eq!(world.exec_line(&goes, stubborn).status, 200);
    wait_for("the trap", Duration::from_secs(20), || {
        world.transcript(&goes).contains("ready")
    });
    world.releases.publish("0.5.1", Wrong::Nothing);
    let path = format!("/sessions/{goes}");
    let _ = world.request("DELETE", &path, None);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    world.wait_serving("0.5.1");
    assert_eq!(world.tab_order(), [stays], "{}", world.trial_log());
    kept.close();
}

/// The audit of #402, R1: what was typed belongs to the terminal, also when
/// its program reads it only after the update. So it does after one that was
/// not applied.
#[cfg(unix)]
#[test]
fn what_a_program_has_not_read_yet_is_there_after_an_update() {
    not_read_yet("candidate:ready", |kept, host, fails| {
        let world = &kept.0;
        world.releases.publish("0.5.1", Wrong::Nothing);
        let (code, answer) = world.apply();
        assert_eq!(code, 202, "{answer}");
        if fails {
            wait_for("the old version again", Duration::from_secs(90), || {
                host.output().contains("service resumed")
            });
        } else {
            world.wait_serving("0.5.1");
        }
    });
}

#[cfg(unix)]
#[test]
fn what_a_program_has_not_read_yet_is_there_after_a_restart() {
    not_read_yet("successor:before-ready", |kept, _, fails| {
        let (said, code) = restart(&kept.0);
        assert_eq!(code, i32::from(fails), "{said}");
    });
}

#[cfg(unix)]
fn not_read_yet(point: &str, change: impl Fn(&Kept, &Host, bool)) {
    for fails in [false, true] {
        let kept = Kept(World::with_shell(Some("/bin/sh".into())));
        let world = &kept.0;
        let die = ("BT_DEBUG_UPDATE_DIE_AT", point);
        let env = [KEEP, die];
        let host = world.start_host(&env[..if fails { 2 } else { 1 }]);
        world.wait_serving(OLD);
        let id = world.create_session("busy");
        let go = world.config_dir.join("go");
        let reads = format!(
            "stty raw -echo; perl -e '$|=1; print \"bu\", \"sy\"; select(undef,undef,undef,.05) until -e \"{}\"; \
             while (length($d) < 200200) {{ sysread(STDIN, $d, 65536, length $d) or last }} \
             $n = 0; for (split /[\\r\\n]/, $d) {{ last unless $_ eq sprintf(\"%04d\", $n) . \"x\" x 996; $n++ }} print \"<\", $n, \">\"'; stty sane",
            go.display()
        );
        assert_eq!(world.exec_line(&id, &reads).status, 200);
        wait_for("the program", Duration::from_secs(20), || {
            world.transcript(&id).contains("busy")
        });
        for n in 0..200 {
            let line = format!("{n:04}{}", "x".repeat(996));
            assert_eq!(world.exec_line(&id, &line).status, 200);
        }
        change(&kept, &host, fails);
        fs::write(&go, "").unwrap();
        wait_for("the program to have read", Duration::from_secs(30), || {
            let text = world.transcript(&id);
            text.split('<').any(|t| {
                t.split_once('>')
                    .is_some_and(|(n, _)| n.parse::<u32>().is_ok())
            })
        });
        let text = world.transcript(&id);
        assert!(text.contains("<200>"), "{text}\n{}", host.output());
        kept.close();
    }
}

/// A program that prints `<1>`, `<2>` and so on until it is told to stop, so
/// that how fast a machine starts programs (each of its turns starts one, which
/// a busy Mac does slowly) decides nothing.
#[cfg(unix)]
struct Counts<'a> {
    world: &'a World,
    id: &'a str,
    enough: PathBuf,
}
#[cfg(unix)]
impl<'a> Counts<'a> {
    fn start(world: &'a World, id: &'a str) -> Self {
        let enough = world.root.join("enough");
        let count = format!(
            "n=0; while [ ! -e '{}' ]; do n=$((n+1)); echo \"<$n>\"; sleep 0.003; done; echo \"all $n.\"",
            enough.display()
        );
        assert_eq!(world.exec_line(id, &count).status, 200);
        let counts = Self { world, id, enough };
        counts.wait_past(100);
        counts
    }
    fn wait_past(&self, n: u32) {
        wait_for(&format!("number {n}"), Duration::from_secs(30), || {
            self.world.transcript(self.id).contains(&format!("<{n}>"))
        });
    }
    /// How far it is.
    fn now(&self) -> u32 {
        // (A server that has just come has nothing of it for a moment.)
        let mut last = None;
        wait_for("a number", Duration::from_secs(30), || {
            last = numbers(&self.world.transcript(self.id)).last().copied();
            last.is_some()
        });
        last.unwrap()
    }
    /// It printed on up to here, goes on, and ends when it is told to: every
    /// number is there, once and in its order.
    fn finish(self, host: &Host) -> String {
        self.wait_past(self.now() + 100);
        fs::write(&self.enough, []).unwrap();
        let mut last = None;
        wait_for("the rest", Duration::from_secs(30), || {
            let text = self.world.transcript(self.id);
            last = text
                .split("all ")
                .find_map(|t| t.split_once('.')?.0.parse().ok());
            last.is_some()
        });
        let text = self.world.transcript(self.id);
        let said = numbers(&text);
        assert!(
            said.iter().copied().eq(1..=last.unwrap()),
            "{last:?} {said:?}\n{}",
            host.output()
        );
        text
    }
}
#[cfg(unix)]
fn numbers(text: &str) -> Vec<u32> {
    text.split('<')
        .filter_map(|t| t.split_once('>')?.0.parse().ok())
        .collect()
}

/// What a program prints while nobody serves is there afterwards, once and in
/// its order; saved or not.
#[cfg(unix)]
#[test]
fn a_program_prints_on_while_an_update_is_applied() {
    for persist in [true, false] {
        let kept = Kept(World::with_shell(Some("/bin/sh".into())));
        let world = &kept.0;
        if !persist {
            let config = fs::read_to_string(&world.config).unwrap();
            let off = config.replace("persist_sessions = true", "persist_sessions = false");
            assert_ne!(config, off);
            fs::write(&world.config, off).unwrap();
        }
        let host = world.start_host(&[KEEP]);
        world.wait_serving(OLD);
        let id = world.create_session("build");
        let counts = Counts::start(world, &id);
        world.releases.publish("0.5.1", Wrong::Nothing);
        let (code, answer) = world.apply();
        assert_eq!(code, 202, "{answer}");
        world.wait_serving("0.5.1");
        let text = counts.finish(&host);
        assert!(!text.contains("restored"));
        kept.close();
    }
}

/// BT-002 FR-31: the old version has handed over and takes longer to leave
/// than it may. Whoever would have come next waits for that, so that there is
/// a bt again for what is kept.
#[test]
fn an_old_version_that_leaves_late_does_not_leave_what_is_kept_alone() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let gate = world.root.join("gate");
    fs::write(&gate, []).unwrap();
    let (mut host, before) = world.host_with_two_tabs(&[
        KEEP,
        ("BT_DEBUG_UPDATE_GATE", gate.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_WAIT_AT", "predecessor:after-permit"),
    ]);
    let shells = kept.shells();
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for("the old version to be late", Duration::from_secs(55), || {
        world.trial_log().contains("to leave all the same")
    });
    fs::remove_file(&gate).unwrap();
    assert!(host.exit_code(Duration::from_secs(30)).is_some());
    wait_for("the old version again", Duration::from_secs(60), || {
        world
            .trial_log()
            .contains("the confirmed version answers again")
    });
    world.wait_serving(OLD);
    assert_eq!(world.selection(), (Slot::A, None), "{}", world.trial_log());
    kept.goes_on(&before, &shells, "after that");
    kept.close();
}

/// BT-002 FR-49: what is kept is not left without a bt.
#[test]
fn a_quit_during_an_update_ends_what_is_kept() {
    for when in [Quit::Trying, Quit::HandedOver, Quit::Alone, Quit::Committed] {
        quits_during_an_update(when, &[KEEP]);
    }
    #[cfg(unix)]
    quits_during_an_update(Quit::Starting, &[KEEP]);
}

/// The same where Windows leaves 5 seconds for it.
#[cfg(windows)]
#[test]
fn a_window_that_is_closed_during_an_update_ends_what_is_kept() {
    for when in [Quit::Trying, Quit::HandedOver] {
        quits_during_an_update(when, &[KEEP, WINDOW_CLOSES]);
    }
}

/// BT-005 FR-21: it had let go of what it keeps when it was asked, and has what
/// was printed since then too before it ends that.
#[cfg(unix)]
#[test]
fn a_quit_during_an_update_has_what_was_printed_meanwhile() {
    let kept = Kept(World::with_shell(Some("/bin/sh".into())));
    let world = &kept.0;
    let picks = world.picks();
    // (The trial must not be over before the program has printed enough.)
    let env = [KEEP, ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()), ("BT_DEBUG_UPDATE_HANG_AT", "candidate:ready")];
    let mut host = world.start_host(&env);
    world.wait_serving(OLD);
    let old = world.who().unwrap().1;
    let id = world.create_session("build");
    let seen = world.root.join("seen");
    let count = format!("n=0; while :; do n=$((n+1)); echo \"<$n>\"; echo $n > '{}'; sleep 0.003; done", seen.display());
    assert_eq!(world.exec_line(&id, &count).status, 200);
    let now = || fs::read_to_string(&seen).ok()?.trim().parse::<u32>().ok();
    wait_for("the program to print", Duration::from_secs(30), || now() > Some(100));
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for("the trial", Duration::from_secs(60), || world.trial_log().contains("on trial"));
    let let_go = now();
    wait_for("more of it", Duration::from_secs(30), || now() > let_go.map(|n| n + 200));
    let mut printed = None;
    wait_for("a number", Duration::from_secs(5), || {
        printed = now();
        printed.is_some()
    });
    world.pick(&format!("quit@{old}"));
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    kept.goes(&host);
    let _next = world.start_host(&[KEEP]);
    world.wait_serving(OLD);
    let said = numbers(&world.transcript(&id));
    let last = said.last().copied();
    assert!(last >= printed && said.iter().copied().eq(1..=last.unwrap()), "{printed:?} {last:?}\n{}", host.output());
    kept.close();
}

/// BT-005 FR-22: the login ends while an update is being tried, and with it bt
/// is asked to end. The programs have gone, and the tabs are open tabs still.
#[test]
fn a_login_that_ends_during_an_update_closes_no_tab() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let picks = world.picks();
    // (The old version is still the one to decide, however fast this is.)
    let gate = world.root.join("gate");
    fs::write(&gate, []).unwrap();
    let env = [
        KEEP,
        ("BT_DEBUG_WATCH_LOGIN", "1"),
        ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_GATE", gate.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_WAIT_AT", "predecessor:before-permit"),
    ];
    let (mut host, before) = world.host_with_two_tabs(&env);
    let (old, shells) = (world.who().unwrap().1, kept.shells());
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for("the trial", Duration::from_secs(60), || world.trial_log().contains("waiting at predecessor:before-permit"));
    let ends = world.config_dir.join("login-ends");
    fs::write(&ends, []).unwrap();
    wait_for("the programs to end", Duration::from_secs(20), || !shells.iter().any(|pid| stub_runs(*pid)));
    // (Until the old version would have seen that a holder has gone.)
    std::thread::sleep(Duration::from_secs(1));
    world.pick(&format!("quit@{old}"));
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    kept.goes(&host);
    fs::remove_file(&ends).unwrap();
    let _next = world.start_host(&[KEEP]);
    world.wait_serving(OLD);
    assert_eq!(world.sessions(), before, "{}\n{}", host.output(), world.trial_log());
    wait_for("a new shell for each tab", Duration::from_secs(20), || kept.shells().len() == 4);
    kept.close();
}

/// The same where the old version has left, and only the next one is there: a
/// system ends that too, or tells it to end. Neither is one that brings bt
/// back, and what comes with the next login has every tab.
fn a_login_ends_with_the_next_version_alone(point: &str, killed: bool) {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (picks, gate) = (world.picks(), world.root.join("gate"));
    fs::write(&gate, []).unwrap();
    let gate_name = gate.to_str().unwrap();
    let mut env = vec![KEEP, ("BT_DEBUG_WATCH_LOGIN", "1"), ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()), ("BT_DEBUG_UPDATE_GATE", gate_name)];
    let waits = match point {
        "before the commit" => {
            env.push(("BT_DEBUG_UPDATE_WAIT_AT", "candidate:before-commit"));
            "waiting at candidate:before-commit"
        }
        "after the commit" => {
            env.push(("BT_DEBUG_UPDATE_WAIT_AFTER_COMMIT", gate_name));
            "waiting after commit"
        }
        _ => "now serving as v0.5.1",
    };
    let (mut host, before) = world.host_with_two_tabs(&env);
    let (old, shells) = (world.who().unwrap().1, kept.shells());
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for(waits, Duration::from_secs(60), || world.trial_log().contains(waits));
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    let next = world.who().unwrap().1;
    assert_ne!(next, old);
    let next = ProcessId { pid: next, created: browser_terminal::update::process::created_at(next).unwrap() };

    let ends = world.config_dir.join("login-ends");
    fs::write(&ends, []).unwrap();
    wait_for("the programs to end", Duration::from_secs(20), || !shells.iter().any(|pid| stub_runs(*pid)));
    std::thread::sleep(Duration::from_secs(1));
    if killed {
        next.kill();
    } else {
        world.pick(&format!("quit@{}", next.pid));
        // (It looks for each by itself.)
        std::thread::sleep(Duration::from_millis(500));
        fs::remove_file(&gate).unwrap();
    }
    wait_for("the next version to end", Duration::from_secs(60), || !next.is_running());
    // Nobody comes back, and no shell is started, until the next login.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!((world.who(), kept.shells().len()), (None, 2), "{}", world.trial_log());
    let _ = fs::remove_file(&gate);
    fs::remove_file(&ends).unwrap();

    let committed = world.selection().0 == Slot::B;
    assert_eq!(committed, !(killed && point == "before the commit"), "{}", world.trial_log());
    let _next = world.start_host(&[KEEP]);
    world.wait_serving(if committed { "0.5.1" } else { OLD });
    assert_eq!(world.sessions(), before, "{}", world.trial_log());
    wait_for("a new shell for each tab", Duration::from_secs(20), || kept.shells().len() == 4);
    kept.close();
}

#[test]
fn a_login_that_ends_before_the_commit_closes_no_tab() {
    for killed in [true, false] {
        a_login_ends_with_the_next_version_alone("before the commit", killed);
    }
}

#[test]
fn a_login_that_ends_after_the_commit_closes_no_tab() {
    for killed in [true, false] {
        a_login_ends_with_the_next_version_alone("after the commit", killed);
    }
}

#[test]
fn a_login_that_ends_just_after_an_update_closes_no_tab() {
    for killed in [true, false] {
        a_login_ends_with_the_next_version_alone("serving", killed);
    }
}

/// The same where the old version had taken too long to leave: the next one is
/// not confirmed then, and doesn't bring bt back for programs that are ending.
#[test]
fn a_login_that_ends_after_a_late_handover_brings_nothing_back() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (picks, gate) = (world.picks(), world.root.join("gate"));
    fs::write(&gate, []).unwrap();
    let env = [
        KEEP,
        ("BT_DEBUG_WATCH_LOGIN", "1"),
        ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_GATE", gate.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_WAIT_AT", "predecessor:after-permit"),
    ];
    let (mut host, before) = world.host_with_two_tabs(&env);
    let (old, shells) = (world.who().unwrap().1, kept.shells());
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    wait_for("the old version to be late", Duration::from_secs(55), || {
        world.trial_log().contains("to leave all the same")
    });
    let ends = world.config_dir.join("login-ends");
    fs::write(&ends, []).unwrap();
    world.pick(&format!("quit@{old}"));
    assert_eq!(host.exit_code(Duration::from_secs(60)), Some(0), "{}", host.output());
    wait_for("the end of the trial", Duration::from_secs(20), || world.trial_log().contains("not confirmed: it was asked to end"));
    // (Their files are for the next bt to clear away.)
    wait_for("the programs to end", Duration::from_secs(20), || !shells.iter().any(|pid| stub_runs(*pid)));
    std::thread::sleep(Duration::from_secs(4));
    assert!(world.who().is_none() && !world.trial_log().contains("answers again"), "{}", world.trial_log());
    for file in [&ends, &gate] {
        fs::remove_file(file).unwrap();
    }
    let _next = world.start_host(&[KEEP]);
    world.wait_serving(OLD);
    assert_eq!(world.sessions(), before, "{}\n{}", host.output(), world.trial_log());
    kept.close();
}

/// Only the next version is asked, and nothing is its own yet: the old one
/// goes on.
#[test]
fn a_next_version_that_is_asked_to_end_leaves_everything_to_the_old_one() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let picks = world.picks();
    let env = [KEEP, ("BT_DEBUG_TRAY_PICKS", picks.to_str().unwrap())];
    let (host, before) = world.host_with_two_tabs(&env);
    let (old, shells) = (world.who().unwrap().1, kept.shells());
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    let mut next = 0;
    wait_for("the next version", Duration::from_secs(60), || {
        let (version, pid) = world.who().unwrap_or_default();
        next = pid;
        version == "0.5.1"
    });
    world.pick(&format!("quit@{next}"));
    wait_for("the old version again", Duration::from_secs(60), || {
        host.output().contains("service resumed")
    });
    assert_eq!(world.wait_serving(OLD), old);
    assert_eq!(world.selection(), (Slot::A, None));
    let why = world.get("/update/status").json().unwrap().to_string();
    assert!(why.contains("it was asked to end"), "{why}");
    kept.goes_on(&before, &shells, "still here");
    kept.close();
}

/// `browser-terminal restart` and what it says.
fn restart(world: &World) -> (String, i32) {
    let product = layout::product_path(&world.install, world.selection().0);
    let out = Command::new(product)
        .args(["restart", "--config"])
        .arg(&world.config)
        .envs(world.env())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].map(|b| String::from_utf8_lossy(&b).into_owned());
    (text.concat(), out.status.code().unwrap())
}

/// A page that shows the terminal's state says the same back.
#[cfg(unix)]
fn shows(page: &Page) {
    let state = || {
        let texts = page.texts.lock().unwrap();
        texts.iter().rev().find(|t| t.contains(r#""type":"terminal_state""#)).cloned()
    };
    wait_for("the state of the terminal", Duration::from_secs(20), || state().is_some());
    page.say(&serde_json::from_str(&state().unwrap()).unwrap());
}

/// Answers every question to the terminal that `page` has been sent, as if it
/// was a real one that shows nothing after it (BT-009 FR-53): the first ESC of
/// `CSI 6n` and `CSI 5n` that it has seen is named by the server's count.
#[cfg(unix)]
fn answer_all(page: &Page, word: &str) {
    let bytes = page.bytes.lock().unwrap().clone();
    let hello: Value = serde_json::from_str(&page.texts.lock().unwrap()[0]).unwrap();
    let sent = hello["replay_bytes"].as_u64().unwrap() as usize;
    let escapes = |bytes: &[u8]| bytes.iter().filter(|b| **b == 0x1b).count() as i64;
    let begins = hello["escapes"].as_i64().unwrap() - escapes(&bytes[..sent]);
    for at in 0..bytes.len() {
        if bytes[at..].starts_with(b"\x1b[6n") || bytes[at..].starts_with(b"\x1b[5n") {
            let asked = begins + escapes(&bytes[..=at]);
            page.say(&json!({ "type": "input", "data": word, "auto": true, "asked": asked }));
        }
    }
}

/// BT-009 FR-53 (Issue #417): a program that waits for its terminal's answer
/// as the server is replaced gets it from the next one, and once. What was
/// answered before is not answered again.
#[cfg(unix)]
#[test]
fn a_program_that_waits_for_its_terminal_gets_the_answer_after_an_update() {
    // (Without saving, the holder keeps 8 MiB of what was printed for the next
    // server. What it no longer has does not hold the answers up.)
    for (saves, restarts, prints) in
        [(true, false, 0), (true, true, 0), (false, false, 0), (false, true, 12_000_000)]
    {
        let kept = Kept(World::with_shell(Some("/bin/sh".into())));
        let world = &kept.0;
        if !saves {
            let config = fs::read_to_string(&world.config).unwrap();
            let off = config.replace("persist_sessions = true", "persist_sessions = false");
            fs::write(&world.config, off).unwrap();
        }
        let host = world.start_host(&[KEEP]);
        world.wait_serving(OLD);
        let id = world.create_session("asks");
        let much = format!("perl -e 'print \"\\e[1mmuch\\r\\n\" x {}'; ", prints / 10);
        let asks = "stty raw -echo; perl -e '$|=1; for (6, 5) { print \"q$_\\e[${_}n\"; sysread(STDIN, $a, 99); print \"<$_ $a>\" } \
             $r = \"\"; vec($r, 0, 1) = 1; $n = select($r, undef, undef, 2); print \"<then $n>\"'; stty sane";
        assert_eq!(world.exec_line(&id, &format!("{much}{asks}")).status, 200);
        let says = |word: &str| {
            wait_for(word, Duration::from_secs(20), || world.transcript(&id).contains(word));
        };
        let page = world.attach(&id);
        wait_for("the first question", Duration::from_secs(20), || {
            page.bytes.lock().unwrap().ends_with(b"\x1b[6n")
        });
        answer_all(&page, "old");
        says("<6 old>");
        wait_for("the second question", Duration::from_secs(20), || {
            page.bytes.lock().unwrap().ends_with(b"\x1b[5n")
        });
        if restarts {
            let (said, code) = restart(world);
            assert_eq!(code, 0, "{said}\n{}", host.output());
        } else {
            world.releases.publish("0.5.1", Wrong::Nothing);
            let (code, answer) = world.apply();
            assert_eq!(code, 202, "{answer}");
            world.wait_serving("0.5.1");
        }
        // Two pages, and both answer all that they see.
        wait_for("the page to be closed", Duration::from_secs(20), || page.closed());
        wait_for("the output to be there", Duration::from_secs(20), || {
            world.transcript(&id).contains("q5")
        });
        if !saves {
            // Nobody knows what the terminal was like: it is reset (FR-52).
            let page = world.attach(&id);
            wait_for("the history", Duration::from_secs(20), || !page.texts.lock().unwrap().is_empty());
            page.say(&json!({ "type": "terminal_reset" }));
            // (As the page does, it answers every state that it is sent: when
            // another one follows, the first says nothing any more.)
            let mut answered = 0;
            wait_for("input to be taken", Duration::from_secs(20), || {
                let texts = page.texts.lock().unwrap().clone();
                let states = texts.iter().filter(|t| t.contains(r#""type":"terminal_state""#));
                for state in states.skip(answered) {
                    page.say(&serde_json::from_str(state).unwrap());
                    answered += 1;
                }
                answered > 0 && texts.iter().any(|t| t.contains("terminal_hold") && t.contains("null"))
            });
        }
        let pages = [world.attach(&id), world.attach(&id)];
        for page in &pages {
            wait_for("the history", Duration::from_secs(20), || {
                page.bytes.lock().unwrap().ends_with(b"\x1b[5n")
            });
        }
        pages.iter().for_each(shows);
        pages.iter().for_each(|page| answer_all(page, "new"));
        says("<5 new>");
        wait_for("its end", Duration::from_secs(20), || {
            world.transcript(&id).split("<5 new>").nth(1).unwrap().contains(">")
        });
        let text = world.transcript(&id);
        assert!(text.contains("<5 new><then 0>"), "{saves} {restarts} {prints}: {text}\n{}", host.output());
        kept.close();
    }
}

/// An explicit restart is no update: another process of the same version, the
/// same programs, and nothing selected.
#[test]
fn restarts_in_a_row_end_nothing_that_is_kept() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (mut host, before) = world.host_with_two_tabs(&[KEEP]);
    let (shells, selection) = (kept.shells(), world.selection());
    let page = world.attach(&before[0].0);
    // (On Windows that is not the process that was started, but its child.)
    let mut pid = world.wait_serving(OLD);
    for n in 1..=2 {
        let (said, code) = restart(world);
        assert_eq!(code, 0, "{said}\n{}", host.output());
        let next = world.wait_serving(OLD);
        assert_ne!(next, pid);
        assert!(said.contains(&format!("PID {pid} has handed over to PID {next}")), "{said}");
        pid = next;
        kept.goes_on(&before, &shells, &format!("after restart {n}"));
    }
    wait_for("the page to be closed", Duration::from_secs(10), || page.closed());
    assert_eq!(host.exit_code(Duration::from_secs(20)), Some(0), "{}", host.output());
    assert_eq!(world.selection(), selection);
    assert_eq!(kept.holders(), 1);
    for (id, _, _) in &before {
        let text = world.transcript(id);
        for line in ["after restart 1", "after restart 2"] {
            assert_eq!(text.matches(&format!("got: {line}")).count(), 1, "{text}");
        }
    }
    // An update after it is the usual one.
    world.releases.publish("0.5.1", Wrong::Nothing);
    let (code, answer) = world.apply();
    assert_eq!(code, 202, "{answer}");
    world.wait_serving("0.5.1");
    kept.goes_on(&before, &shells, "after the update");
    kept.close();
}

/// The successor does not come up: the same server has the same terminals.
#[test]
fn a_restart_that_fails_ends_nothing_that_is_kept() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (host, before) = world.host_with_two_tabs(&[KEEP, ("BT_DEBUG_UPDATE_DIE_AT", "successor:before-ready")]);
    let (shells, pid) = (kept.shells(), world.wait_serving(OLD));
    for n in 1..=2 {
        let (said, code) = restart(world);
        assert!(code == 1 && said.contains("goes on as before"), "{said}");
        assert_eq!(world.wait_serving(OLD), pid, "{}", host.output());
        kept.goes_on(&before, &shells, &format!("attempt {n}"));
    }
    kept.close();
}

/// A holder that does not answer cannot be handed over, and beside something
/// unknown the next server would open none of the tabs.
#[cfg(unix)]
#[test]
fn a_restart_does_not_leave_a_terminal_that_nobody_would_have() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (host, before) = world.host_with_two_tabs(&[KEEP]);
    let shells = kept.shells();
    let result = fs::read(kept.state().join(&before[1].0).join("result")).unwrap();
    let result: Value = serde_json::from_slice(&result).unwrap();
    let holder = result["started"]["pid"].to_string();
    let signal = |what: &str| assert!(Command::new("kill").args([what, &holder]).status().unwrap().success());
    signal("-STOP");
    let (said, code) = restart(world);
    signal("-CONT");
    let named = format!(r#"tab "{}": the process that keeps"#, before[1].1);
    assert!(code == 1 && said.contains(&named) && said.contains("goes on as before"), "{said}");
    kept.goes_on(&before, &shells, "still there");
    // Nor can what was typed, before it has been taken. Nothing is given up
    // then: every tab takes the next key as before, and gets this one.
    signal("-STOP");
    assert_eq!(world.exec_line(&before[1].0, "meanwhile").status, 200);
    let (said, code) = restart(world);
    signal("-CONT");
    let named = format!(r#"tab "{}": its program has not read what was typed into it yet"#, before[1].1);
    assert!(code == 1 && said.contains(&named) && said.contains("goes on as before"), "{said}");
    kept.goes_on(&before, &shells, "as before");
    assert!(world.transcript(&before[1].0).contains("got: meanwhile"));
    let strange = kept.state().join("strange");
    fs::create_dir(&strange).unwrap();
    let (said, code) = restart(world);
    fs::remove_dir(&strange).unwrap();
    assert!(code == 1 && said.contains(r#"something unknown is among them: "strange""#), "{said}");
    assert_eq!(world.wait_serving(OLD), host.child.id());
    kept.goes_on(&before, &shells, "here too");
    let (said, code) = restart(world);
    assert_eq!(code, 0, "{said}");
    kept.goes_on(&before, &shells, "handed over");
    kept.close();
}

/// Whoever ends everything while the server hands over is heard: nothing
/// runs on, nobody serves, and the tabs are there at the next start.
#[cfg(unix)]
#[test]
fn a_quit_during_a_restart_ends_what_is_kept() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let (mut host, before) = world.host_with_two_tabs(&[KEEP]);
    let shells = kept.shells();
    assert_eq!(world.post("/restart", json!({})).status, 202);
    let order = world.install.join("update/restart.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !order.exists() {
        assert!(Instant::now() < deadline, "{}", host.output());
        std::thread::sleep(Duration::from_millis(1));
    }
    let done = Command::new("kill").arg(host.child.id().to_string()).status();
    assert!(done.unwrap().success());
    assert_eq!(host.exit_code(Duration::from_secs(30)), Some(0), "{}", host.output());
    wait_for("the programs to end", Duration::from_secs(40), || {
        !shells.iter().any(|pid| stub_runs(*pid)) && !kept.state().exists()
    });
    world.wait_nobody_answers();
    let _next = world.start_host(&[KEEP]);
    world.wait_serving(OLD);
    assert_eq!(world.sessions(), before);
    // (The server answers before the shells are there.)
    wait_for("a new shell for each tab", Duration::from_secs(20), || kept.shells().len() == 4);
    kept.close();
}

/// The system does not leave it the time for that: it is killed while its
/// successor is being started. The successor knows what it was asked for.
#[cfg(unix)]
#[test]
fn a_quit_during_a_restart_is_known_also_if_the_server_is_killed_then() {
    let kept = Kept(World::new());
    let world = &kept.0;
    let gate = world.root.join("gate");
    fs::write(&gate, []).unwrap();
    let (mut host, before) = world.host_with_two_tabs(&[
        KEEP,
        ("BT_DEBUG_UPDATE_GATE", gate.to_str().unwrap()),
        ("BT_DEBUG_UPDATE_WAIT_AT", "successor:before-ready"),
    ]);
    let shells = kept.shells();
    assert_eq!(world.post("/restart", json!({})).status, 202);
    wait_for("the successor", Duration::from_secs(20), || world.trial_log().contains("waiting at successor:before-ready"));
    let signal = |what: &str| assert!(Command::new("kill").args([what, &host.child.id().to_string()]).status().unwrap().success());
    signal("-TERM");
    let noted = world.install.join("update/restart.quit.json");
    wait_for("the request to be on record", Duration::from_secs(20), || noted.exists());
    signal("-KILL");
    assert_eq!(host.exit_code(Duration::from_secs(10)), None, "{}", host.output());
    fs::remove_file(&gate).unwrap();
    wait_for("the programs to end", Duration::from_secs(40), || {
        !shells.iter().any(|pid| stub_runs(*pid)) && !kept.state().exists()
    });
    world.wait_nobody_answers();
    let _next = world.start_host(&[KEEP]);
    world.wait_serving(OLD);
    assert_eq!(world.sessions(), before);
    // (The server answers before the shells are there.)
    wait_for("a new shell for each tab", Duration::from_secs(20), || kept.shells().len() == 4);
    kept.close();
}

/// What a program prints while nobody serves, as at an update.
#[cfg(unix)]
#[test]
fn a_program_prints_on_over_a_restart() {
    let kept = Kept(World::with_shell(Some("/bin/sh".into())));
    let world = &kept.0;
    let host = world.start_host(&[KEEP]);
    world.wait_serving(OLD);
    let id = world.create_session("build");
    let counts = Counts::start(world, &id);
    let (said, code) = restart(world);
    assert_eq!(code, 0, "{said}\n{}", host.output());
    counts.finish(&host);
    kept.close();
}
