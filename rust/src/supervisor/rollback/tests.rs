use super::*;
use crate::update::process::ProcessId;
use std::{cell::Cell, fs, path::PathBuf};

const SHORT: Duration = Duration::from_millis(120);

/// An area with seats whose holders are made up: the processes they are
/// said to be are gone (or, for a holder that hangs, this one).
struct Lab {
    area: PathBuf,
    seats: Vec<Held>,
    /// What happens between the question and the second look.
    meanwhile: Option<Box<dyn FnOnce(&mut Vec<Held>)>>,
    looks: usize,
    fails_at: usize,
    save: Save,
    /// The seats that say they are done.
    obey: fn(&Held) -> bool,
    calls: Vec<String>,
    release_fails: bool,
}
fn state(area: &Path) -> PathBuf {
    area.join(super::super::STATE)
}
impl Lab {
    fn new(n: usize) -> Self {
        let area = std::env::temp_dir().join(format!("bt-rollback-{}", Uuid::new_v4()));
        fs::create_dir_all(&area).unwrap();
        let mut lab = Lab {
            area, seats: vec![], meanwhile: None, looks: 0, fails_at: 0, save: Save::Done, obey: |_| true, calls: vec![], release_fails: false,
        };
        for i in 0..n {
            let seat = lab.seat(&format!("{i:08x}"));
            lab.seats.push(seat);
        }
        lab
    }
    fn seat(&self, id: &str) -> Held {
        fs::create_dir_all(state(&self.area).join(id)).unwrap();
        // (A number no process has, and a time: gone.)
        let holder = ProcessId { pid: u32::MAX - 1, created: 1 };
        Held { target: Target { seat: id.into(), birth: Uuid::new_v4(), holder }, lock: None, name: Some("one".into()) }
    }
    fn go(&mut self, answer: bool) -> Result<Ended, Refused> {
        let area = self.area.clone();
        let asked = Cell::new(0);
        let want = self.seats.clone();
        let result = make_way(&area, Uuid::new_v4(), self, SHORT, |shown| {
            asked.set(asked.get() + 1);
            assert_eq!(shown, want, "all of them are shown");
            answer
        });
        assert!(asked.get() <= 1);
        self.calls.insert(0, format!("asked {}", asked.get()));
        result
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
        let _ = fs::remove_dir_all(&self.area);
    }
}
impl Holders for Lab {
    fn held(&mut self) -> io::Result<Vec<Held>> {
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
    fn save(&mut self, seats: &[Held]) -> Save {
        // BT-005 FR-21: it is on record before anything is saved.
        let asked = shutdown::requests(&self.area).unwrap().readable;
        let named = |s: &Held| asked.iter().any(|r| r.targets.contains(&s.target));
        assert!(seats.iter().all(named));
        self.calls.push(format!("save {}", seats.len()));
        for seat in seats.iter().filter(|s| (self.obey)(s)) {
            shutdown::gone(&self.area, seat.target.birth, "made up").unwrap();
        }
        self.save
    }
    fn release(&mut self, seat: &Held) -> io::Result<()> {
        self.calls.push(format!("release {}", seat.target.seat));
        if self.release_fails {
            return Err(io::Error::other("in use"));
        }
        fs::remove_dir(state(&self.area).join(&seat.target.seat))
    }
}

#[test]
fn every_seat_ends_before_the_record_may_be_swapped() {
    for save in [Save::Done, Save::Failed] {
        let mut lab = Lab::new(2);
        lab.save = save;
        assert_eq!(lab.go(true), Ok(Some(save)), "a failed save is told, not hidden");
        assert_eq!(lab.calls, ["asked 1", "save 2", "release 00000000", "release 00000001"]);
        assert!(!state(&lab.area).exists(), "the other version would hold its restore back");
    }
    // Nothing held: still asked, for the other consequences.
    let mut lab = Lab::new(0);
    assert_eq!((lab.go(true), lab.go(false)), (Ok(None), Err(Refused::Declined)));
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
    assert_eq!(lab.go(true), Ok(Some(Save::Done)));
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
    let earlier = shutdown::accept(&lab.area, Uuid::new_v4(), vec![lost.target.clone()]).unwrap();
    assert!(matches!(lab.go(true), Err(Refused::Unknown(why)) if why.contains("00000001")));
    assert_eq!(lab.calls, ["asked 0"]);
    // Once it is confirmed it is in nobody's way.
    shutdown::gone(&lab.area, lost.target.birth, "looked").unwrap();
    fs::remove_dir(state(&lab.area).join("00000001")).unwrap();
    assert_eq!(lab.go(true), Ok(Some(Save::Done)));
    assert_eq!(shutdown::requests(&lab.area).unwrap(), shutdown::Requests::default(), "{earlier:?}");
}

#[test]
fn a_seat_that_is_left_keeps_the_record_as_it_is() {
    let mut lab = Lab::new(3);
    lab.seats[2].target.holder = ProcessId::current();
    lab.obey = |s| s.target.seat == "00000000";
    lab.save = Save::Failed;
    let left = vec![
        ("00000001".to_owned(), "its holder is gone without a word: its shell may be running"),
        ("00000002".to_owned(), "its holder has not answered"),
    ];
    assert_eq!(lab.go(true), Err(Refused::Left { seats: left, saved: Save::Failed }));
    assert_eq!(lab.calls, ["asked 1", "save 3", "release 00000000"]);
    assert_eq!(shutdown::requests(&lab.area).unwrap().readable.len(), 1, "the request stands: they go on ending");
    assert!(super::super::check(&lab.area).is_err());
    // Asked again once their holders have done it: the rest of the way.
    lab.seats.remove(0);
    lab.seats.remove(1);
    lab.obey = |_| true;
    assert!(matches!(lab.go(true), Err(Refused::Unknown(why)) if why.contains("00000002")), "not while one is out of sight");
}

/// All have ended, but the other version would never restore: not yet.
#[test]
fn what_is_left_of_the_seats_keeps_the_record_as_it_is_too() {
    let mut lab = Lab::new(1);
    lab.release_fails = true;
    assert_eq!(lab.go(true), Err(Refused::Remains { why: "in use".into(), saved: Save::Done }));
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
