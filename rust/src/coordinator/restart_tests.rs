use super::*;
use serde_json::json;

pub(super) fn setup(p: &Persisted, store: bool) -> Rig {
    let mut r = if store { p.rig() } else { rig() };
    r.core.cfg.profiles_path = Some(p.dir.join("profiles.json"));
    r.core.cfg.home = p.dir.clone();
    r.core.cfg.shell.program = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    r.core.cfg.profiles[0].shell = r.core.cfg.shell.clone();
    r.core.cfg.profiles[0].cwd = Some(p.dir.join("project"));
    r.core
        .execute_startup_restore(store.then(|| store::read_store(&p.store())));
    r
}

type Answer = oneshot::Receiver<profile_actions::Result>;

pub(super) fn restart(r: &mut Rig, id: &str, key: Option<&str>, mode: &str) -> Answer {
    let mut body = json!({"session":id, "profile":"alt", "preview":true});
    let preview = r
        .core
        .manage("/profiles/restart", body.clone(), key)
        .unwrap();
    assert_eq!(preview["persistence"], mode);
    body["preview"] = json!(false);
    body["confirmed"] = preview;
    let (reply, answer) = oneshot::channel();
    r.core.handle(Command::Manage {
        op: "/profiles/restart".into(),
        body,
        key: key.map(str::to_owned),
        reply,
    });
    answer
}

fn acquire(r: &mut Rig, id: &str) -> String {
    let Ok(Outcome::Key(key, _)) = r.core.act(
        id,
        None,
        Action::Acquire {
            owner: "me".into(),
            api: false,
        },
    ) else {
        panic!("lock")
    };
    key
}

fn takeover(r: &mut Rig, id: &str) -> String {
    let revision = r
        .core
        .session_mut(id)
        .unwrap()
        .lock
        .as_ref()
        .unwrap()
        .info
        .revision
        .clone();
    let Ok(Outcome::Key(key, _)) = r.core.act(
        id,
        None,
        Action::Takeover {
            owner: "next".into(),
            reason: "resume".into(),
            revision,
        },
    ) else {
        panic!("takeover")
    };
    key
}

#[test]
fn restart_waits_for_exit_and_rejects_stale_events_and_input() {
    let p = Persisted::new();
    let mut r = setup(&p, true);
    std::fs::create_dir(p.dir.join("project")).unwrap();
    let old = r.attach_new();
    let id = old.session();
    let client = old.attached.unwrap().client;
    let group = r
        .core
        .create_group("work", None, std::slice::from_ref(&id))
        .unwrap();
    let key = acquire(&mut r, &id);
    r.output(0, b"kept\x1b]0;left open");
    r.core.session_mut(&id).unwrap().cwd_tracked = true;
    let mut answer = restart(&mut r, &id, Some(&key), "saved");
    p.disk.flush();
    r.pump();
    assert_eq!(r.ops(0, 1), [PtyOp::Kill]);
    assert!(answer.try_recv().is_err());
    r.output(0, b"stale teardown");
    assert!(store::read_store(&p.store()).bindings[&id].profile_pending);
    let (reply, mut update) = oneshot::channel();
    r.core.update_proceed(None, reply);
    assert!(matches!(
        update.try_recv().unwrap(),
        HandoverStep::AlreadyUnderWay
    ));
    r.emit(0, PtyEvent::Exited);
    assert!(answer.try_recv().unwrap().is_ok());
    r.output(0, b"stale");
    r.emit(0, PtyEvent::Exited);
    r.core.ws_input(
        &id,
        client,
        WsInput {
            data: b"late".to_vec(),
            ..Default::default()
        },
    );
    let seat = r.core.session_mut(&id).unwrap();
    assert!(seat.alive && seat.lock.as_ref().unwrap().accepts(Some(&key)));
    assert_eq!(seat.group, group.id);
    assert!(!seat.cwd_tracked);
    assert_eq!(PathBuf::from(&seat.cwd), p.dir.join("project"));
    assert_ne!(seat.binding.assignment, 0);
    assert!(seat.scrollback.starts_with(b"kept"));
    assert!(!seat.scrollback.windows(5).any(|w| w == b"stale"));
    assert!(r.ops(1, 0).is_empty());
    // Were the title the old shell left open read on, this bell would end it.
    r.output(1, b"new\x07");
    assert_eq!(r.list()[0].title, "");
}

#[test]
fn takeover_while_saving_preserves_old_shell_but_during_stop_requires_resume() {
    for during_stop in [false, true] {
        let p = Persisted::new();
        let mut r = setup(&p, true);
        let id = r.attach_new().session();
        let old = acquire(&mut r, &id);
        let mut answer = restart(&mut r, &id, Some(&old), "saved");
        if during_stop {
            p.disk.flush();
            r.pump();
        }
        let next = takeover(&mut r, &id);
        p.disk.flush();
        r.pump();
        if during_stop {
            r.emit(0, PtyEvent::Exited);
        }
        assert!(answer.try_recv().unwrap().is_err());
        if !during_stop {
            assert!(r.ops(0, 0).is_empty());
            assert!(r.list()[0].alive);
            continue;
        }
        p.disk.flush();
        let mut restored = setup(&p, true);
        assert!(!restored.list()[0].alive);
        let body = json!({"session":id,"profile_id":null});
        assert!(restored
            .core
            .manage("/profiles/start", body.clone(), Some(&old))
            .is_err());
        restored
            .core
            .manage("/profiles/start", body, Some(&next))
            .unwrap();
        assert!(restored.list()[0].alive);
    }
}

#[test]
fn blocked_crash_and_unreadable_recovery_hold_only_the_affected_live_sessions() {
    let p = Persisted::new();
    let mut r = setup(&p, true);
    let a = r.attach_new().session();
    let b = r.attach_new().session();
    p.disk.flush();
    let before = std::fs::read(p.index()).unwrap();
    r.core.saves_blocked = true;
    let _request = restart(&mut r, &a, None, "blocked");
    assert_eq!(r.ops(0, 1), [PtyOp::Kill]);
    assert_eq!(std::fs::read(p.index()).unwrap(), before);
    let file = p.dir.join("restart-pending.json");
    assert_eq!(
        serde_json::from_slice::<Json>(&std::fs::read(&file).unwrap()).unwrap(),
        json!([a])
    );
    drop(r);
    let mut recovered = setup(&p, true);
    assert!(
        recovered
            .core
            .session_mut(&a)
            .unwrap()
            .binding
            .profile_pending
    );
    assert!(recovered.core.session_mut(&b).unwrap().alive);
    drop(recovered);
    std::fs::write(&file, b"broken").unwrap();
    let mut held = setup(&p, true);
    assert!(held
        .list()
        .iter()
        .all(|s| !s.alive && s.binding.profile_pending));
    held.core
        .manage(
            "/profiles/start",
            json!({"session":a,"profile_id":null}),
            None,
        )
        .unwrap();
    p.disk.flush();
    let mut after = setup(&p, true);
    assert!(after.core.session_mut(&a).unwrap().alive);
    assert!(!after.core.session_mut(&b).unwrap().alive);
}

#[test]
fn disabled_persistence_restarts_without_creating_store() {
    let p = Persisted::new();
    let mut r = setup(&p, false);
    let id = r.attach_new().session();
    let mut answer = restart(&mut r, &id, None, "disabled");
    r.emit(0, PtyEvent::Exited);
    assert!(answer.try_recv().unwrap().is_ok());
    assert!(!p.index().exists());
    assert_eq!(PathBuf::from(&r.list()[0].cwd), p.dir);
}

#[test]
fn invalid_program_or_failed_barrier_never_stops_the_shell() {
    for blocked in [false, true] {
        let p = Persisted::new();
        let mut r = setup(&p, true);
        let id = r.attach_new().session();
        p.disk.flush();
        let shell = r.core.cfg.profiles[0].shell.clone();
        r.core.cfg.profiles[0].shell.program = "missing-bt-shell-277".into();
        assert!(r
            .core
            .manage(
                "/profiles/restart",
                json!({"session":id,"profile":"alt","preview":true}),
                None
            )
            .is_err());
        r.core.cfg.profiles[0].shell = shell;
        r.core.saves_blocked = blocked;
        let path = if blocked {
            p.dir.join("restart-pending.json")
        } else {
            p.index().with_extension("json.tmp")
        };
        std::fs::create_dir(path).unwrap();
        let mut answer = restart(&mut r, &id, None, if blocked { "blocked" } else { "saved" });
        p.disk.flush();
        r.pump();
        assert!(answer.try_recv().unwrap().is_err());
        assert!(r.ops(0, 0).is_empty());
        assert!(r.list()[0].alive && !r.list()[0].restarting);
    }
}

#[test]
fn blocked_success_preserves_store_and_does_not_reuse_assignment() {
    let p = Persisted::new();
    let mut r = setup(&p, true);
    let id = r.attach_new().session();
    p.disk.flush();
    let before = std::fs::read(p.index()).unwrap();
    r.core.saves_blocked = true;
    let mut answer = restart(&mut r, &id, None, "blocked");
    r.emit(0, PtyEvent::Exited);
    assert!(answer.try_recv().unwrap().is_ok());
    let transient = r.list()[0].binding.assignment.clone();
    p.disk.flush();
    assert_eq!(std::fs::read(p.index()).unwrap(), before);
    assert_eq!(
        std::fs::read(p.dir.join("restart-pending.json")).unwrap(),
        b"[]"
    );
    drop(r);
    let mut restored = setup(&p, true);
    assert!(restored.list()[0].alive);
    assert_eq!(restored.list()[0].binding.assignment, 0);
    let mut again = restart(&mut restored, &id, None, "saved");
    p.disk.flush();
    restored.pump();
    restored.emit(0, PtyEvent::Exited);
    assert!(again.try_recv().unwrap().is_ok());
    assert_ne!(restored.list()[0].binding.assignment, transient);
}

#[test]
fn failed_clear_or_failed_spawn_requires_explicit_resume() {
    for blocked in [true, false] {
        let p = Persisted::new();
        let mut r = setup(&p, true);
        let id = r.attach_new().session();
        p.disk.flush();
        r.core.saves_blocked = blocked;
        let mut answer = restart(&mut r, &id, None, if blocked { "blocked" } else { "saved" });
        p.disk.flush();
        r.pump();
        let tmp = p
            .dir
            .join(format!("restart-pending.json.tmp.{}", std::process::id()));
        if blocked {
            std::fs::create_dir(&tmp).unwrap();
        } else {
            *r.backend.fail_all.lock().unwrap() = true;
        }
        r.emit(0, PtyEvent::Exited);
        assert!(answer.try_recv().unwrap().is_err());
        if blocked {
            assert_eq!(r.ops(1, 1), [PtyOp::Kill]);
            std::fs::remove_dir(tmp).unwrap();
        }
        r.core.reload_catalog();
        r.output(0, b"stale after exit");
        assert!(!r
            .core
            .session_mut(&id)
            .unwrap()
            .scrollback
            .ends_with(b"stale after exit"));
        assert!(!r.list()[0].alive);
        p.disk.flush();
        drop(r);
        let mut restored = setup(&p, true);
        assert!(!restored.list()[0].alive);
        restored
            .core
            .manage(
                "/profiles/start",
                json!({"session":id,"profile_id":null}),
                None,
            )
            .unwrap();
        assert!(restored.list()[0].alive);
    }
}

#[test]
fn interrupted_repair_keeps_barrier_and_can_be_retried() {
    let p = Persisted::new();
    let mut r = setup(&p, true);
    let a = r.attach_new().session();
    let b = r.attach_new().session();
    p.disk.flush();
    drop(r);
    let file = p.dir.join("restart-pending.json");
    std::fs::create_dir(&file).unwrap();
    let mut held = setup(&p, true);
    assert!(held
        .list()
        .iter()
        .all(|s| !s.alive
            && s.binding.profile_pending_reason.as_deref() == Some("recovery_unreadable")));
    let resume = json!({"session":a,"profile_id":null});
    assert!(held
        .core
        .manage("/profiles/start", resume.clone(), None)
        .is_err());
    std::fs::remove_dir(&file).unwrap();
    std::fs::write(&file, b"broken").unwrap();
    let tmp = p
        .dir
        .join(format!("restart-pending.json.tmp.{}", std::process::id()));
    std::fs::create_dir(&tmp).unwrap();
    drop(held);
    let mut again = setup(&p, true);
    assert!(again.list().iter().all(|s| !s.alive));
    assert_eq!(std::fs::read(&file).unwrap(), b"broken");
    std::fs::remove_dir(tmp).unwrap();
    again.core.manage("/profiles/start", resume, None).unwrap();
    assert_eq!(
        serde_json::from_slice::<Json>(&std::fs::read(file).unwrap()).unwrap(),
        json!([b])
    );
}

#[test]
fn cast_to_restarting_target_is_all_or_nothing() {
    let p = Persisted::new();
    let mut r = setup(&p, false);
    let mut a = r.attach_new();
    let b = r.attach_new().session();
    let _answer = restart(&mut r, &b, None, "disabled");
    r.core.ws_input(
        &a.session(),
        a.attached.as_ref().unwrap().client,
        WsInput {
            data: b"late".to_vec(),
            also: vec![b.clone()],
            assignments: Some(HashMap::from([(b, json!(0))])),
            ..Default::default()
        },
    );
    assert!(a.drain().contains(&Outbound::Text(
        r#"{"type":"input-rejected","code":"assignment_mismatch"}"#.into()
    )));
    assert!(r.ops(0, 0).is_empty());
    assert_eq!(r.ops(1, 1), [PtyOp::Kill]);
}

#[test]
fn backup_restore_obeys_recovery_even_for_default_shells() {
    let p = Persisted::new();
    let mut ended = stored_record("done0001", "shell-3", b"inactive");
    ended.alive = false;
    store::save_store(
        &p.store(),
        &[
            stored_record("old00001", "shell-1", b"old"),
            stored_record("old00002", "shell-2", b"old"),
            ended,
        ],
    )
    .unwrap();
    store::save_store(&p.store(), &[stored_record("new00001", "shell-4", b"new")]).unwrap();
    std::fs::write(p.store(), b"corrupt").unwrap();
    std::fs::write(
        p.dir.join("restart-pending.json"),
        br#"["old00001","done0001"]"#,
    )
    .unwrap();
    let mut r = setup(&p, true);
    assert!(
        r.core
            .session_mut("old00001")
            .unwrap()
            .binding
            .profile_pending
    );
    assert!(r.core.session_mut("old00002").unwrap().alive);
    assert!(
        !r.core
            .session_mut("done0001")
            .unwrap()
            .binding
            .profile_pending
    );
}

#[test]
fn confirmation_cannot_cross_a_handover_or_a_change_of_destination() {
    for update in [true, false] {
        let p = Persisted::new();
        let mut r = setup(&p, true);
        let id = r.attach_new().session();
        let mut body = json!({"session":id,"profile":"alt","preview":true});
        body["confirmed"] = r
            .core
            .manage("/profiles/restart", body.clone(), None)
            .unwrap();
        body["preview"] = json!(false);
        let ticket = r.core.ticket();
        let _handover = update.then(|| proceed(&mut r, &ticket));
        if !update {
            std::fs::create_dir(p.dir.join("project")).unwrap();
        }
        let (reply, mut answer) = oneshot::channel();
        r.core.begin_restart(body, None, reply);
        assert!(answer.try_recv().unwrap().is_err());
        assert!(r.ops(0, 0).is_empty());
    }
}

#[test]
fn same_assignment_keeps_cwd_and_drops_old_socket_even_without_a_lock() {
    let p = Persisted::new();
    let mut r = setup(&p, false);
    let old = r.attach_new();
    let id = old.session();
    let here = p.dir.join("here");
    std::fs::create_dir(&here).unwrap();
    r.core.session_mut(&id).unwrap().cwd = here.to_string_lossy().into_owned();
    for profile in [None, Some("alt")] {
        r.core.cfg.profiles[0].cwd = None;
        let mut body = json!({"session":id,"profile":profile,"preview":true});
        body["confirmed"] = r
            .core
            .manage("/profiles/restart", body.clone(), None)
            .unwrap();
        assert_eq!(body["confirmed"]["cwd"], json!(here));
        body["preview"] = json!(false);
        let (reply, mut answer) = oneshot::channel();
        r.core.begin_restart(body.clone(), None, reply);
        r.emit(usize::from(profile.is_some()), PtyEvent::Exited);
        assert!(answer.try_recv().unwrap().is_ok());
        r.core.ws_input(
            &id,
            old.attached.as_ref().unwrap().client,
            WsInput {
                data: b"late".to_vec(),
                ..Default::default()
            },
        );
        assert!(r.ops(usize::from(profile.is_some()) + 1, 0).is_empty());
        assert_eq!(r.list()[0].binding.assignment == 0, profile.is_none());
        let (reply, mut replay) = oneshot::channel();
        r.core.begin_restart(body, None, reply);
        assert!(replay.try_recv().unwrap().is_err());
    }
}

#[cfg(windows)]
#[test]
fn windows_batch_programs_pass_restart_preflight() {
    let p = Persisted::new();
    let mut r = setup(&p, false);
    let id = r.attach_new().session();
    for name in ["tool.cmd", "tool.BAT"] {
        let path = p.dir.join(name);
        std::fs::write(&path, b"@echo off\r\n").unwrap();
        r.core.cfg.shell.program = path.to_string_lossy().into_owned();
        assert!(
            r.core
                .manage(
                    "/profiles/restart",
                    json!({"session":id,"profile_id":null,"preview":true}),
                    None
                )
                .is_ok(),
            "{name}"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_app_execution_alias_passes_restart_preflight_when_installed() {
    use std::os::windows::fs::MetadataExt;
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let apps = PathBuf::from(local).join("Microsoft").join("WindowsApps");
    let Some(alias) = ["winget.exe", "wt.exe", "python.exe", "bash.exe", "wsl.exe"]
        .iter()
        .map(|name| apps.join(name))
        .find(|p| {
            p.symlink_metadata()
                .is_ok_and(|m| m.file_attributes() & 0x400 != 0)
        })
    else {
        return;
    };
    let p = Persisted::new();
    let mut r = setup(&p, false);
    let id = r.attach_new().session();
    r.core.cfg.shell.program = alias.to_string_lossy().into_owned();
    assert!(
        r.core
            .manage(
                "/profiles/restart",
                json!({"session":id,"profile_id":null,"preview":true}),
                None
            )
            .is_ok(),
        "{alias:?}"
    );
}

#[test]
fn empty_store_repairs_damaged_record_only_when_store_is_readable() {
    for readable in [true, false] {
        let p = Persisted::new();
        if readable {
            store::save_store(&p.store(), &[]).unwrap();
        } else {
            std::fs::write(p.store(), b"broken store").unwrap();
        }
        let file = p.dir.join("restart-pending.json");
        std::fs::write(&file, b"broken").unwrap();
        let mut r = setup(&p, true);
        if readable {
            assert_eq!(std::fs::read(&file).unwrap(), b"[]");
            assert!(p
                .files()
                .iter()
                .any(|name| name.starts_with("restart-pending.corrupt-")));
            let id = r.attach_new().session();
            p.disk.flush();
            drop(r);
            assert!(setup(&p, true).core.session_mut(&id).unwrap().alive);
        } else {
            assert_eq!(std::fs::read(&file).unwrap(), b"broken");
        }
        assert!(p
            .audit_lines()
            .iter()
            .any(|line| line.contains("restart-pending.json")));
    }
}

#[test]
fn in_flight_cast_cannot_cross_a_same_assignment_restart() {
    let p = Persisted::new();
    let mut r = setup(&p, false);
    let mut a = r.attach_new();
    let b = r.attach_new().session();
    let mut body = json!({"session":b,"profile_id":null,"preview":true});
    body["confirmed"] = r
        .core
        .manage("/profiles/restart", body.clone(), None)
        .unwrap();
    body["preview"] = json!(false);
    let (reply, mut answer) = oneshot::channel();
    r.core.begin_restart(body, None, reply);
    r.emit(1, PtyEvent::Exited);
    assert!(answer.try_recv().unwrap().is_ok());
    let target = r.core.session_mut(&b).unwrap().info();
    assert_eq!(target.binding.assignment, 0);
    let frame = |versions| WsInput {
        data: b"cast".to_vec(),
        also: vec![b.clone()],
        assignments: Some(HashMap::from([(b.clone(), json!(0))])),
        cast_revisions: Some(versions),
        ..Default::default()
    };
    let client = a.attached.as_ref().unwrap().client;
    r.core.ws_input(&a.session(), client, frame(HashMap::new()));
    assert!(a.drain().contains(&Outbound::Text(
        r#"{"type":"input-rejected","code":"assignment_mismatch"}"#.into()
    )));
    r.core.ws_input(
        &a.session(),
        client,
        frame(HashMap::from([(b.clone(), target.cast_revision.unwrap())])),
    );
    for i in [0, 2] {
        assert_eq!(r.ops(i, 1), [PtyOp::Write(b"cast".to_vec())]);
    }
}

/// BT-005 FR-19 (Issue #400): the server stops between the two shells. The
/// tab gets its new one all the same, and counts meanwhile.
#[test]
fn a_restart_that_was_accepted_goes_on_while_the_server_is_stopped() {
    let p = Persisted::new();
    let mut r = setup(&p, true);
    std::fs::create_dir(p.dir.join("project")).unwrap();
    let id = r.attach_new().session();
    let mut answer = restart(&mut r, &id, None, "saved");
    p.disk.flush();
    r.pump();
    assert_eq!(r.ops(0, 1), [PtyOp::Kill]);
    assert_eq!(r.core.stop_serving(), Some(true));
    // One that is asked for only now is refused.
    let (reply, mut late) = oneshot::channel();
    r.core.begin_restart(json!({"session": id}), None, reply);
    assert!(late.try_recv().unwrap().is_err());
    r.emit(0, PtyEvent::Exited);
    assert!(answer.try_recv().unwrap().is_ok());
    assert!(r.core.sessions[0].alive && !r.core.sessions[0].restarting);
    // (Refused above for the one under way, and now because nobody is served.)
    let (reply, mut late) = oneshot::channel();
    r.core.begin_restart(json!({"session": id}), None, reply);
    assert!(matches!(late.try_recv().unwrap(), Err(crate::profiles::Error::Conflict)));
}
