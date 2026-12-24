use super::shutdown::{Outcome, Reason, Reclaim};
use super::*;
use crate::update::process::ProcessId;
use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap},
    fs,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};

const SHORT: Duration = Duration::from_millis(120);
/// (For seats that do end.)
const LONG: Duration = Duration::from_secs(15);

type Processes = Arc<Mutex<HashMap<Uuid, Child>>>;
/// The end of a made-up holder: it says its word, and exits.
fn end(area: &Path, holders: &Processes, target: &Target) {
    let said = Reclaim { reason: Reason::Saved, outcome: Outcome::Reclaimed, unsaved_bytes: 0, others: None };
    shutdown::reclaimed_by(target.holder, area, target.birth, &said).unwrap();
    kill(holders, target);
}
fn kill(holders: &Processes, target: &Target) {
    let mut child = holders.lock().unwrap().remove(&target.birth).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
}

/// An area with seats. A holder is a process that does nothing.
struct Lab {
    area: PathBuf,
    holders: Processes,
    seats: Vec<Held>,
    /// What becomes of any save after the first.
    late_save: Option<Save>,
    /// Nothing more is to be had of those that ended after the final save.
    nothing_late: bool,
    at_save: Option<Box<dyn FnOnce(&mut Vec<Held>)>>,
    /// What happens between the question and the second look.
    meanwhile: Option<Box<dyn FnOnce(&mut Vec<Held>)>>,
    looks: usize,
    fails_at: usize,
    save: Save,
    /// Nothing can be saved, and that is known before.
    full: bool,
    /// Seats whose output cannot be saved, and whether that is agreed to.
    unsaved: Vec<String>,
    lose: bool,
    at_prepare: Option<Box<dyn FnOnce(&mut Vec<Held>)>>,
    /// The requests that were there before this attempt.
    before: usize,
    /// The seats that end when they are told that the save is over.
    obey: fn(&Target) -> bool,
    calls: Vec<String>,
    release_fails: bool,
    /// The outcome of the save cannot be written.
    spoil: bool,
}
fn state(area: &Path) -> PathBuf {
    area.join(super::super::STATE)
}
impl Lab {
    fn new(n: usize) -> Self {
        let area = std::env::temp_dir().join(format!("bt-rollback-{}", Uuid::new_v4()));
        fs::create_dir_all(&area).unwrap();
        let mut lab = Lab {
            area, holders: Processes::default(), seats: vec![], meanwhile: None, at_save: None, late_save: None, nothing_late: false, looks: 0, fails_at: 0, save: Save::Done, full: false, unsaved: vec![], lose: false, at_prepare: None, before: 0, obey: |_| true, calls: vec![], release_fails: false, spoil: false,
        };
        for i in 0..n {
            let seat = lab.seat(&format!("{i:08x}"));
            lab.seats.push(seat);
        }
        lab
    }
    fn seat(&self, id: &str) -> Held {
        fs::create_dir_all(state(&self.area).join(id)).unwrap();
        let (program, args) = if cfg!(windows) { ("ping", vec!["-n", "120", "127.0.0.1"]) } else { ("sleep", vec!["120"]) };
        let child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
        let holder = ProcessId { pid: child.id(), created: crate::update::process::created_at(child.id()).unwrap() };
        let birth = Uuid::new_v4();
        self.holders.lock().unwrap().insert(birth, child);
        Held { target: Target { seat: id.into(), birth, holder }, lock: None, name: Some("one".into()), ended: false, lost: false }
    }
    fn go(&mut self, answer: bool) -> Result<Vec<Word<Save>>, Refused> {
        self.within(LONG, answer)
    }
    fn within(&mut self, limit: Duration, answer: bool) -> Result<Vec<Word<Save>>, Refused> {
        let area = self.area.clone();
        let asked = Cell::new(0);
        let want = self.seats.clone();
        self.before = shutdown::requests(&area).map_or(0, |found| found.readable.len());
        let (lose, unsaved) = (self.lose, self.unsaved.clone());
        let agree = |shown: &[Held]| {
            asked.set(asked.get() + 1);
            assert_eq!(shown, want, "all of them are shown");
            answer
        };
        let result = make_way(&area, Uuid::new_v4(), self, limit, agree, |shown| {
            assert_eq!(shown.iter().map(|s| s.target.seat.clone()).collect::<Vec<_>>(), unsaved);
            lose
        });
        assert!(asked.get() <= 1);
        self.calls.insert(0, format!("asked {}", asked.get()));
        result.map(|shutdowns| shutdowns.into_iter().map(|s| s.saved).collect())
    }
    /// Nothing was asked of any holder, and every seat is there.
    fn untouched(&self) -> bool {
        self.seats.iter().all(|s| state(&self.area).join(&s.target.seat).exists())
            && !state(&self.area).join("quit").exists()
            && !self.calls.iter().any(|c| c.starts_with("save") || c.starts_with("release"))
    }
}
impl Drop for Lab {
    fn drop(&mut self) {
        for child in self.holders.lock().unwrap().values_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.area);
    }
}
impl Holders for Lab {
    fn seats(&mut self) -> io::Result<Vec<Held>> {
        self.looks += 1;
        if self.looks == self.fails_at {
            return Err(io::Error::other("one does not answer"));
        }
        if self.looks == 2 {
            if let Some(change) = self.meanwhile.take() {
                change(&mut self.seats);
            }
        }
        Ok(self.seats.clone())
    }
    fn prepare(&mut self, seats: &[Held]) -> io::Result<Vec<Held>> {
        assert_eq!(shutdown::requests(&self.area).unwrap().readable.len(), self.before, "before the end is on record");
        if self.full {
            return Err(io::Error::other("no space"));
        }
        if let Some(change) = self.at_prepare.take() {
            change(&mut self.seats);
        }
        Ok(seats.iter().filter(|s| self.unsaved.contains(&s.target.seat)).cloned().collect())
    }
    fn save(&mut self, seats: &[Held]) -> (Save, BTreeSet<Uuid>) {
        // BT-005 FR-21: it is on record before anything is saved.
        let asked = shutdown::requests(&self.area).unwrap().readable;
        let named = |s: &Held| asked.iter().any(|r| r.targets.contains(&s.target));
        assert!(seats.iter().all(named));
        self.calls.push(format!("save {}", seats.len()));
        if self.spoil {
            fs::create_dir_all(state(&self.area).join("quit").join(asked[0].id.to_string()).join("saved").join("x")).unwrap();
        }
        if let Some(change) = self.at_save.take() {
            change(&mut self.seats);
        }
        // The holders, each with its watch.
        for target in seats.iter().map(|s| s.target.clone()).filter(self.obey) {
            let (area, holders) = (self.area.clone(), self.holders.clone());
            std::thread::spawn(move || {
                let mut watch = shutdown::Watch::new(&area, target.birth);
                for _ in 0..3000 {
                    if let Ok(Some(reason)) = watch.poll() {
                        assert_eq!(reason, Reason::Saved);
                        return end(&area, &holders, &target);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
        }
        let first = !self.calls[..self.calls.len() - 1].iter().any(|c| c.starts_with("save"));
        let how = self.late_save.filter(|_| !first).unwrap_or(self.save);
        let none = self.nothing_late && !first;
        (how, seats.iter().filter(|_| !none).map(|s| s.target.birth).collect())
    }
    fn release(&mut self, ended: &Target) -> io::Result<()> {
        self.calls.push(format!("release {}", ended.seat));
        if self.release_fails {
            return Err(io::Error::other("in use"));
        }
        self.seats.retain(|s| s.target != *ended);
        match fs::remove_dir(state(&self.area).join(&ended.seat)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[test]
fn nothing_ends_where_its_output_cannot_be_saved() {
    let mut lab = Lab::new(2);
    lab.full = true;
    assert_eq!(lab.go(true), Err(Refused::NotSaved("no space".into())));
    assert!(lab.untouched());
    lab.full = false;
    assert_eq!(lab.go(true), Ok(vec![Word::Is(Save::Done)]));
}

#[test]
fn every_seat_ends_before_the_record_may_be_swapped() {
    for save in [Save::Done, Save::Failed] {
        let mut lab = Lab::new(2);
        lab.save = save;
        assert_eq!(lab.go(true), Ok(vec![Word::Is(save)]), "a failed save is told, not hidden");
        assert_eq!(lab.calls, ["asked 1", "save 2", "release 00000000", "release 00000001"]);
        assert!(!state(&lab.area).exists(), "the other version would hold its restore back");
    }
    // Nothing held: still asked, for the other consequences.
    let mut lab = Lab::new(0);
    assert_eq!((lab.go(true), lab.go(false)), (Ok(vec![]), Err(Refused::Declined)));
    assert_eq!(lab.calls, ["asked 1", "asked 1"]);
}

#[test]
fn nothing_ends_without_a_yes() {
    let mut lab = Lab::new(2);
    assert_eq!(lab.go(false), Err(Refused::Declined));
    assert!(lab.untouched());
}

/// BT-004 AC-18: a restart under the same id, one more, one less, one for
/// another, another owner.
#[test]
fn seats_other_than_the_agreed_ones_do_not_end() {
    type Change = Box<dyn FnOnce(&mut Vec<Held>)>;
    let (a, b) = ("00000000".to_owned(), "00000001".to_owned());
    let more = Lab::new(1).seats.remove(0);
    let named = |id: &str, seat: &Held| Held { target: Target { seat: id.into(), ..seat.target.clone() }, ..seat.clone() };
    let third = named("00000002", &more);
    let instead = third.clone();
    let cases: Vec<(&str, Change, Changes)> = vec![
        ("restart", Box::new(|s| s[1].target.birth = Uuid::new_v4()), Changes { other: vec![b.clone()], ..Default::default() }),
        ("holder", Box::new(|s| s[0].target.holder.created += 1), Changes { other: vec![a.clone()], ..Default::default() }),
        ("lock", Box::new(|s| s[0].lock = Some("r1".into())), Changes { other: vec![a.clone()], ..Default::default() }),
        ("one more", Box::new(|s| s.push(third)), Changes { new: vec!["00000002".into()], ..Default::default() }),
        ("one less", Box::new(|s| drop(s.remove(0))), Changes { ended: vec![a.clone()], ..Default::default() }),
        ("one for another", Box::new(|s| s[0] = instead), Changes { new: vec!["00000002".into()], ended: vec![a.clone()], ..Default::default() }),
    ];
    for (name, change, want) in cases {
        let mut lab = Lab::new(2);
        lab.meanwhile = Some(change);
        assert_eq!(lab.go(true), Err(Refused::Changed(want)), "{name}");
        assert!(!lab.calls.iter().any(|c| c.starts_with("save")), "{name}");
        assert!(!state(&lab.area).join("quit").exists(), "{name}");
    }
    // Another name, or another order, is not another seat.
    let mut lab = Lab::new(2);
    lab.meanwhile = Some(Box::new(|s| {
        s[0].name = Some("two".into());
        s.reverse();
    }));
    assert!(lab.go(true).is_ok());
}

/// AC-15: what cannot be told is no zero.
#[test]
fn seats_that_cannot_be_told_are_not_ended_and_not_passed_over() {
    for (look, asked) in [(1, "asked 0"), (2, "asked 1")] {
        let mut lab = Lab::new(1);
        lab.fails_at = look;
        assert_eq!(lab.go(true), Err(Refused::Unknown("one does not answer".into())));
        assert!(lab.untouched());
        assert_eq!(lab.calls[0], asked);
    }
    // A shutdown before this one that cannot be read…
    let mut lab = Lab::new(1);
    let old = state(&lab.area).join("quit").join(Uuid::new_v4().to_string());
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("request"), "{").unwrap();
    assert!(matches!(lab.go(true), Err(Refused::Unknown(_))));
    assert_eq!(lab.calls, ["asked 0"]);
    // …or that lost a seat that nobody lists any more.
    let mut lab = Lab::new(2);
    let lost = lab.seats.remove(1);
    shutdown::accept(&lab.area, Uuid::new_v4(), vec![lost.target.clone()]).unwrap();
    assert!(matches!(lab.go(true), Err(Refused::Unknown(why)) if why.contains("00000001")));
    assert_eq!(lab.calls, ["asked 0"]);
    // Once it is confirmed it is in nobody's way.
    end(&lab.area, &lab.holders, &lost.target);
    assert!(lab.go(true).is_ok());
    assert_eq!(shutdown::requests(&lab.area).unwrap(), shutdown::Requests::default());
}

fn left(result: Result<Vec<Word<Save>>, Refused>) -> (Vec<(String, &'static str)>, Vec<Word<Save>>) {
    match result {
        Err(Refused::Left { seats, shutdowns, .. }) => (seats, shutdowns.into_iter().map(|s| s.saved).collect()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_seat_that_is_left_keeps_the_record_as_it_is() {
    let mut lab = Lab::new(3);
    kill(&lab.holders, &lab.seats[1].target);
    lab.obey = |t| t.seat == "00000000";
    lab.save = Save::Failed;
    let open = vec![
        ("00000001".to_owned(), "its holder is gone without a word: its shell may be running"),
        ("00000002".to_owned(), "its holder has not answered"),
    ];
    assert_eq!(left(lab.within(Duration::from_secs(4), true)), (open.clone(), vec![Word::Is(Save::Failed)]));
    assert_eq!(lab.calls, ["asked 1", "save 3", "release 00000000"]);
    assert_eq!(shutdown::requests(&lab.area).unwrap().readable.len(), 1, "the request stands: they go on ending");
    assert!(super::super::check(&lab.area).is_err());
}

/// Whatever stopped it, the next attempt gets there: what ended in between
/// is taken away then, and what became of the first is still told.
#[test]
fn an_attempt_that_was_cut_off_is_gone_on_with() {
    // The seats took longer than they were waited for.
    let mut lab = Lab::new(2);
    lab.obey = |_| false;
    lab.save = Save::Failed;
    assert_eq!(left(lab.within(SHORT, true)).0.len(), 2);
    let ended = lab.seats.remove(0);
    end(&lab.area, &lab.holders, &ended.target);
    lab.obey = |_| true;
    (lab.save, lab.calls) = (Save::Done, vec![]);
    let now = lab.go(true).unwrap();
    assert!(now.contains(&Word::Is(Save::Failed)), "{now:?}");
    assert!(lab.calls.contains(&"release 00000000".to_owned()) && !state(&lab.area).exists());
    // What they left could not be taken away.
    let mut lab = Lab::new(1);
    lab.release_fails = true;
    assert!(matches!(lab.go(true), Err(Refused::Remains { why, shutdowns }) if why == "in use" && shutdowns.len() == 1));
    assert_eq!(shutdown::requests(&lab.area).unwrap().readable.len(), 1, "the only word that it has ended");
    lab.seats.clear();
    assert!(matches!(lab.go(true), Err(Refused::Remains { .. })));
    lab.release_fails = false;
    assert_eq!(lab.go(true), Ok(vec![Word::Is(Save::Done)]));
    assert!(!state(&lab.area).exists());
}

/// Seats that end by themselves, whenever they do: what they have left is
/// saved, they are shown, and they are in nobody's way.
#[test]
fn a_seat_that_ended_by_itself_is_in_nobodys_way() {
    // Before the question; between the two looks; right before the request.
    for when in 0..3 {
        let mut lab = Lab::new(2);
        lab.obey = |t| t.seat == "00000001";
        let end_it: Box<dyn FnOnce(&mut Vec<Held>)> = {
            let holders = lab.holders.clone();
            Box::new(move |seats| {
                kill(&holders, &seats[0].target);
                seats[0].ended = true;
            })
        };
        match when {
            0 => end_it(&mut lab.seats),
            1 => lab.meanwhile = Some(end_it),
            // (Nobody has seen it yet: the look after the wait does.)
            _ => lab.at_save = Some(end_it),
        }
        assert_eq!(lab.go(true), Ok(vec![Word::Is(Save::Done)]), "{when}");
        // Output that came after the final save is saved before it goes.
        let late: &[&str] = if when == 2 { &["save 1"] } else { &[] };
        let calls = [&["asked 1", "save 2"], late, &["release 00000000", "release 00000001"]].concat();
        assert_eq!(lab.calls, calls, "{when}");
        assert!(!state(&lab.area).exists(), "{when}");
    }
}

/// BT-002 FR-48: a holder that has written that all is over is not gone yet.
#[test]
fn a_holder_that_is_still_there_is_left_whatever_it_has_written() {
    let mut lab = Lab::new(2);
    lab.obey = |t| t.seat == "00000001";
    lab.save = Save::Failed;
    lab.seats[0].ended = true;
    let open = vec![("00000000".to_owned(), "its holder has not answered")];
    assert_eq!(left(lab.within(Duration::from_secs(4), true)), (open, vec![Word::Is(Save::Failed)]));
    assert_eq!(lab.calls, ["asked 1", "save 2", "release 00000001"]);
    kill(&lab.holders, &lab.seats[0].target);
    assert_eq!(lab.go(true), Ok(vec![Word::Is(Save::Failed); 2]), "one word for each attempt");
    assert!(!state(&lab.area).exists());
}

/// BT-005 FR-21: a failed save never comes out as a good one, not even
/// where that could not be written down.
#[test]
fn a_failed_save_is_told_where_it_cannot_be_recorded() {
    let mut lab = Lab::new(2);
    (lab.save, lab.spoil, lab.obey) = (Save::Failed, true, |_: &Target| false);
    assert_eq!(left(lab.within(SHORT, true)).1, [Word::Is(Save::Failed)]);
    let ended = lab.seats.remove(0).target;
    end(&lab.area, &lab.holders, &ended);
    // The next attempt saves the other one, and says so of itself only.
    let request = shutdown::requests(&lab.area).unwrap().readable.remove(0);
    fs::remove_dir_all(state(&lab.area).join("quit").join(request.id.to_string()).join("saved")).unwrap();
    (lab.save, lab.spoil) = (Save::Done, false);
    lab.obey = |_| true;
    let words = lab.go(true).unwrap();
    assert!(words.len() == 2 && words.contains(&Word::Is(Save::Done)) && words.contains(&Word::None), "{words:?}");
    // What came after the save, of a seat that ended by itself.
    let mut lab = Lab::new(1);
    lab.obey = |_| false;
    let holders = lab.holders.clone();
    lab.late_save = Some(Save::Failed);
    lab.at_save = Some(Box::new(move |seats| {
        kill(&holders, &seats[0].target);
        seats[0].ended = true;
    }));
    assert_eq!(lab.go(true), Ok(vec![Word::Is(Save::Failed)]));
    assert_eq!(lab.calls, ["asked 1", "save 1", "save 1", "release 00000000"]);
}

/// A word can reach one request and not the other. Nothing of the seat is
/// taken away before all of them know.
#[test]
fn a_seat_that_one_request_takes_for_open_is_not_taken_away() {
    let mut lab = Lab::new(1);
    lab.obey = |_| false;
    let target = lab.seats[0].target.clone();
    assert_eq!(left(lab.within(SHORT, true)).0.len(), 1);
    let first = shutdown::requests(&lab.area).unwrap().readable.remove(0);
    assert_eq!(left(lab.within(SHORT, true)).0.len(), 1);
    // The first one cannot take it up.
    let word = state(&lab.area).join("quit").join(first.id.to_string()).join(target.birth.to_string());
    fs::create_dir_all(word.join("x")).unwrap();
    let said = Reclaim { reason: Reason::Saved, outcome: Outcome::Reclaimed, unsaved_bytes: 0, others: None };
    assert!(shutdown::reclaimed_by(target.holder, &lab.area, target.birth, &said).is_err());
    kill(&lab.holders, &target);
    assert_eq!(left(lab.go(true)).0.len(), 1);
    assert!(state(&lab.area).join("00000000").exists() && !lab.calls.iter().any(|c| c.starts_with("release")));
    fs::remove_dir_all(word).unwrap();
    assert!(lab.go(true).is_ok());
    assert!(!state(&lab.area).exists());
}

/// A request that cannot be read for a moment is not none.
#[test]
fn an_earlier_request_that_cannot_be_read_keeps_the_seats_remains() {
    let mut lab = Lab::new(1);
    lab.obey = |_| false;
    assert_eq!(left(lab.within(SHORT, true)).0.len(), 1);
    let first = shutdown::requests(&lab.area).unwrap().readable.remove(0);
    let file = state(&lab.area).join("quit").join(first.id.to_string()).join("request");
    let good = fs::read(&file).unwrap();
    let (holders, spoiled) = (lab.holders.clone(), file.clone());
    lab.at_save = Some(Box::new(move |seats| {
        kill(&holders, &seats[0].target);
        seats[0].ended = true;
        fs::write(spoiled, "{").unwrap();
    }));
    assert!(matches!(lab.go(true), Err(Refused::Remains { shutdowns, .. }) if shutdowns.len() == 1));
    assert!(!lab.calls.iter().any(|c| c.starts_with("release")), "{:?}", lab.calls);
    fs::write(file, good).unwrap();
    assert!(lab.go(true).is_ok());
    assert!(!state(&lab.area).exists());
}

/// The newest word on the save is the one told, on record or not.
#[test]
fn a_later_word_on_the_save_holds() {
    let mut lab = Lab::new(1);
    lab.obey = |_| false;
    lab.spoil = true;
    lab.late_save = Some(Save::Failed);
    let holders = lab.holders.clone();
    lab.at_save = Some(Box::new(move |seats| {
        kill(&holders, &seats[0].target);
        seats[0].ended = true;
    }));
    // Not even the later word can be written: nothing goes, and it is told.
    assert_eq!(left(lab.go(true)).1, [Word::Is(Save::Failed)]);
    assert!(!lab.calls.iter().any(|c| c.starts_with("release")), "{:?}", lab.calls);
    // The first word could not be written, and the later one can.
    let lab = Lab::new(1);
    let area = lab.area.clone();
    let targets = vec![lab.seats[0].target.clone()];
    let asked = shutdown::accept(&area, Uuid::new_v4(), targets).unwrap();
    let mut way = Way { area: &area, told: [(asked[0].id, (Save::Done, BTreeSet::new()))].into(), asked, saved: vec![] };
    way.record(Save::Failed, &BTreeSet::new()).unwrap();
    assert_eq!(way.standings(&way.asked)[0].saved, Word::Is(Save::Failed));
}

#[test]
fn two_starts_of_one_seat_are_not_taken_for_one() {
    let mut lab = Lab::new(1);
    let twice = lab.seat("00000000");
    lab.seats.push(twice);
    assert!(matches!(lab.go(true), Err(Refused::Unknown(_))));
    assert!(lab.untouched());
}

/// All have ended, but the other version would never restore: not yet.
#[test]
fn what_is_left_of_the_seats_keeps_the_record_as_it_is_too() {
    let mut lab = Lab::new(1);
    fs::write(state(&lab.area).join("mine.txt"), "x").unwrap();
    assert!(matches!(lab.go(true), Err(Refused::Remains { .. })));
    assert!(state(&lab.area).join("mine.txt").exists());
    // Nothing held, and still something there: neither.
    let mut lab = Lab::new(0);
    fs::create_dir_all(state(&lab.area).join("0000000a")).unwrap();
    assert!(matches!(lab.go(true), Err(Refused::Remains { .. })));
}

#[test]
fn an_end_that_cannot_be_put_on_record_ends_nothing() {
    let mut lab = Lab::new(1);
    lab.seats[0].target.holder.created = 0; // (its end could not be told from its life)
    assert!(matches!(lab.go(true), Err(Refused::NotAccepted(_))));
    assert!(lab.untouched());
}

/// Taking their output in takes its time: what ended or was lost meanwhile
/// is not what the user agreed to.
#[test]
fn what_changed_while_the_output_was_taken_in_is_asked_again() {
    for lost in [false, true] {
        let mut lab = Lab::new(2);
        lab.at_prepare = Some(Box::new(move |seats| match lost {
            true => seats[1].lost = true,
            false => drop(seats.pop()),
        }));
        let gone = lab.seats[1].clone();
        let Err(Refused::Changed(changes)) = lab.go(true) else { panic!() };
        assert_eq!(if lost { changes.other } else { changes.ended }, [gone.target.seat.clone()]);
        if !lost {
            lab.seats.push(gone);
        }
        assert!(lab.untouched());
    }
}

#[test]
fn output_that_cannot_be_saved_is_lost_only_for_who_says_so() {
    let mut lab = Lab::new(2);
    lab.unsaved = vec!["00000001".into()];
    assert_eq!(lab.go(true), Err(Refused::Declined));
    assert!(lab.untouched());
    lab.lose = true;
    assert_eq!(lab.go(true), Ok(vec![Word::Is(Save::Done)]));
}

/// The holder went after the request without a word, and its last output with
/// it: the save of the others is as good as it was.
#[test]
fn a_holder_that_goes_without_a_word_takes_only_its_own_output_with_it() {
    let mut lab = Lab::new(2);
    lab.nothing_late = true;
    lab.obey = |t| t.seat == "00000001";
    let holders = lab.holders.clone();
    lab.at_save = Some(Box::new(move |seats| {
        kill(&holders, &seats[0].target);
        seats[0].ended = true;
    }));
    let area = lab.area.clone();
    let ended = make_way(&area, Uuid::new_v4(), &mut lab, LONG, |_| true, |_| false).unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].saved, Word::Is(Save::Done));
    let lost = |seat: &Seat| matches!(seat, Seat::Gone(gone) if gone.evidence == shutdown::LOST);
    let seats: Vec<_> = ended[0].seats.iter().map(|(t, seat)| (t.seat.as_str(), lost(seat))).collect();
    assert_eq!(seats, [("00000000", true), ("00000001", false)]);
}
