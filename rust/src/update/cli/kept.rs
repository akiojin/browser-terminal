//! The terminals that no server has at the moment, when the version is
//! changed back by hand (BT-002 FR-48): that version may not know of them, so
//! they end first.
use crate::{
    audit::{audit_log_path, AuditLog},
    config::{self, Loaded},
    coordinator::{CoreConfig, StoreTarget},
    disk::DiskQueue,
    pty, store,
    supervisor::{
        host::{listed, Aside},
        rollback::{self, Changes, Held, Refused},
        shutdown::RECLAIM_WAIT,
        Writer,
    },
};
use std::{path::Path, sync::Arc};

/// How often other terminals than the ones that were shown are shown again.
const ASKED: usize = 3;
const KEPT: &str = "not switched, and no terminal was asked to end";

/// `Ok(true)`: the user agreed, and nothing of any terminal is left.
pub(super) fn make_way(
    loaded: &Loaded,
    area: &Path,
    writer: &Arc<Writer>,
    ask: impl Fn(&str, &str) -> bool,
    (warning, question): (&str, &str),
) -> Result<bool, String> {
    let cfg = &loaded.cfg;
    let disk = DiskQueue::start();
    let store = store::store_path(area);
    let log = audit_log_path(&loaded.dir, cfg.audit_log.as_deref());
    let audit = AuditLog::new(log, disk.clone());
    let profiles = cfg.profiles.iter();
    let core = CoreConfig {
        profiles_path: Some(area.join("profiles.json")),
        shell: pty::shell_command(cfg.shell.as_deref()),
        scrollback_cap: cfg.scrollback_bytes,
        machine: config::resolve_machine_label(cfg),
        home: config::home_dir(),
        store: cfg
            .persist_sessions
            .then(|| StoreTarget::new(store.clone(), disk.clone())),
        audit: Some(audit.clone()),
        profiles: profiles
            .map(|profile| pty::profile_of(profile, cfg!(windows)))
            .collect(),
    };
    let cannot = |e: std::io::Error| format!("the terminals that are kept cannot be told: {e}");
    let mut seats = Aside::new(writer.clone(), store, core).map_err(cannot)?;
    let epoch = seats.epoch().map_err(cannot)?;
    seats.settle().map_err(cannot)?;
    let then = match cfg.persist_sessions {
        true => "The tabs and their output are kept",
        false => "Nothing of them is saved (persist_sessions is off): the tabs and their output are gone afterwards",
    };
    let mut result = Ok(false);
    for _ in 0..ASKED {
        let agree = |held: &[Held]| {
            if !held.is_empty() {
                println!(
                    "{} The other version does not know them, so they end first, and the work in them ends. {then}:",
                    counted(held.len())
                );
                listed(held).iter().for_each(|line| println!("{line}"));
            }
            println!("{warning}");
            ask(question, "ROLLBACK")
        };
        let lose = |held: &[Held]| {
            println!("What these terminals put out since their last save cannot be saved, and is lost if you go on:");
            listed(held).iter().for_each(|line| println!("{line}"));
            ask("Go on without it?", "LOSE")
        };
        let way = rollback::make_way(area, epoch, &mut seats, RECLAIM_WAIT, agree, lose);
        let say = |ended: &[_]| {
            for line in seats.said(ended) {
                println!("{line}");
                audit.record("rollback", "rollback", &line);
            }
        };
        result = match way {
            Ok(ended) => {
                say(&ended);
                Ok(true)
            }
            Err(Refused::Declined) => Ok(false),
            Err(Refused::Changed(changes)) => {
                println!("No terminal was asked to end: they are not the ones shown any more ({}).", said(&changes));
                result = Err(format!("{KEPT}: they kept changing"));
                continue;
            }
            Err(Refused::Unknown(why) | Refused::NotSaved(why)) => Err(format!("{KEPT}: {why}")),
            Err(Refused::NotAccepted(why)) => Err(format!(
                "{KEPT}: that could not be put on record ({why})"
            )),
            Err(Refused::Left { seats, why, shutdowns }) => {
                say(&shutdowns);
                let seats = seats.iter().map(|(seat, how)| format!("terminal {seat}: {how}"));
                let all: Vec<_> = seats.chain(why).collect();
                Err(format!(
                    "not switched: not every terminal is confirmed to be over. Run this again to go on. {}",
                    all.join("; ")
                ))
            }
            Err(Refused::Remains { why, shutdowns }) => {
                say(&shutdowns);
                Err(format!(
                    "not switched: every terminal has ended, but what is left of them could not be taken away. Run this again to go on. {why}"
                ))
            }
        };
        break;
    }
    if let Ok(true) = result {
        audit.record("rollback", "rollback", "every kept terminal has ended before the switch");
    }
    disk.flush();
    result
}

fn counted(n: usize) -> String {
    match n {
        1 => "1 terminal is kept.".into(),
        n => format!("{n} terminals are kept."),
    }
}

fn said(changes: &Changes) -> String {
    let all = [
        ("new", &changes.new),
        ("ended", &changes.ended),
        ("changed", &changes.other),
    ];
    let all = all.iter().filter(|(_, seats)| !seats.is_empty());
    let all: Vec<_> = all
        .map(|(how, seats)| format!("{how}: {}", seats.join(", ")))
        .collect();
    all.join("; ")
}
