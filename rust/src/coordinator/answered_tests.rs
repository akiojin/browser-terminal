// What programs ask their terminals, over an update (BT-009 FR-53, Issue #417).
use super::super::kept_tests::{updating, Holder};
use crate::pty::Answered;

/// What a page answers: which question, and what.
fn answers(rig: &mut Rig, id: &str, page: &Page, asked: i64, data: &str) {
    let input = WsInput {
        data: data.into(),
        auto: true,
        asked: Some(asked),
        ..Default::default()
    };
    rig.core.ws_input(id, page.number(), input);
}
/// The host has let everything go for the next one.
fn let_go(rig: &Rig) {
    rig.backend.leave().unwrap();
    for holder in rig.backend.holders.lock().unwrap().iter() {
        if let Some(says) = holder.says.lock().unwrap().take() {
            *holder.note.lock().unwrap() = says;
        }
        *holder.away.lock().unwrap() = Some(crate::pty::Away {
            since: std::time::SystemTime::now(),
            let_go: true,
            over: false,
        });
    }
}
fn note(holder: &Holder) -> Answered {
    holder.note.lock().unwrap().clone().unwrap()
}
/// Two tabs, and a page on the first.
fn asking(p: &Persisted, saving: bool) -> (Rig, Page, String) {
    let mut rig = started(p);
    if !saving {
        rig.core.cfg.store = None;
    }
    let id = rig.attach_new().session();
    rig.attach_new();
    let page = Page::opens(&mut rig, &id);
    (rig, page, id)
}
/// A page of the next host, that is let type. Without saving nobody knows what
/// the terminal is like: the person resets it (FR-52).
fn next_page(rig: &mut Rig, id: &str) -> Page {
    if held(rig, id).is_some() {
        let mut page = Page::opens(rig, id);
        page.resets(rig, id, None);
        page.is_asked(rig, id);
        page.answers(rig, id);
        assert_eq!(held(rig, id), None);
    }
    let mut page = Page::opens(rig, id);
    page.is_asked(rig, id);
    page.answers(rig, id);
    page
}
fn written(rig: &Rig, count: usize) -> Vec<String> {
    let text = |op: PtyOp| match op {
        PtyOp::Write(data) => Some(String::from_utf8(data).unwrap()),
        _ => None,
    };
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let all: Vec<_> = rig.ops(0, 0).into_iter().filter_map(text).collect();
        if all.len() >= count || Instant::now() > until {
            return all;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}
/// Behind all that was written so far.
fn typed(rig: &mut Rig, id: &str, page: &Page) {
    let data = b"typed".to_vec();
    rig.core.ws_input(id, page.number(), WsInput { data, ..Default::default() });
}

/// Who still waits for an answer when an update comes gets it from the next
/// version. Who had it does not get another one.
#[test]
fn a_question_that_is_open_as_an_update_comes_is_answered_after_it() {
    for (killed, saving) in [(false, true), (false, false), (true, true)] {
        let p = Persisted::new();
        let (mut rig, page, id) = asking(&p, saving);
        writes(&mut rig, 0, b"\x1b[32m$ \x1b[6n");
        answers(&mut rig, &id, &page, 2, "first");
        writes(&mut rig, 0, b"x\x1b[c\x1b[6n");
        answers(&mut rig, &id, &page, 4, "second");
        assert_eq!(written(&rig, 2), ["first", "second"]);
        let _answer = updating(&p, &mut rig);
        // It is too late for this one, and nobody has read the other.
        answers(&mut rig, &id, &page, 3, "refused");
        holder(&rig, 0).output.lock().unwrap().push(b"\x1b[5n");
        let_go(&rig);
        if killed {
            // (Of a host that was lost it is not known what it did after that.)
            let holder = holder(&rig, 0);
            holder.away.lock().unwrap().as_mut().unwrap().let_go = false;
        }
        let mut rig = after(&p, rig, here);
        // (No other host can take it for its own.)
        assert_eq!(holder(&rig, 0).note.lock().unwrap().is_some(), killed);
        let page = next_page(&mut rig, &id);
        // Without a store all of it came once more, and was counted again.
        let end = if saving { 0 } else { 4 };
        assert_eq!(page.escapes, Some(end + 1), "{killed} {saving}");
        for asked in -2..=1 {
            answers(&mut rig, &id, &page, end + asked, &asked.to_string());
            answers(&mut rig, &id, &page, end + asked, "twice");
        }
        typed(&mut rig, &id, &page);
        let open = if killed { &["1", "typed"][..] } else { &["-1", "1", "typed"] };
        assert_eq!(written(&rig, open.len()), open, "{killed} {saving}");
        let after = page.hello["answer_after"].as_i64().unwrap();
        assert_eq!(after < end - 1, !killed);
    }
}

/// The same with saving off and more output than a holder keeps: what is lost of
/// it does not hold the answers up, and nothing in front of it is answered.
#[test]
fn a_question_is_answered_after_an_update_that_lost_output() {
    // (Where the last place of the host before is: in front of what is new,
    // or in the middle of what is lost.)
    for new in [0, 300] {
        let p = Persisted::new();
        let (mut rig, page, id) = asking(&p, false);
        let seat = holder(&rig, 0);
        let mut small = LIMITS;
        (small.memory, small.disk, small.part) = (64, 128, 16);
        *seat.output.lock().unwrap() =
            Output::new(seat.birth.into_bytes(), 0, small, Keep::Memory);
        for _ in 0..50 {
            writes(&mut rig, 0, b"\x1b[32mmuch\x1b[m");
        }
        writes(&mut rig, 0, b"\x1b[6n$ \x1b[c");
        answers(&mut rig, &id, &page, 101, "first");
        let _answer = updating(&p, &mut rig);
        seat.output.lock().unwrap().push(&vec![b'x'; new]);
        seat.output.lock().unwrap().push(b"\x1b[5n");
        let_go(&rig);
        let until = note(&seat);
        assert_eq!((until.before, &until.since[..]), (-102, &[-1][..]));
        let mut rig = after(&p, rig, here);
        let session = rig.core.session_mut(&id).unwrap();
        assert!(session.again.is_none(), "{new}");
        let before = session.asked_before;
        let page = next_page(&mut rig, &id);
        let end = page.escapes.unwrap();
        for asked in (end - 12)..=end {
            answers(&mut rig, &id, &page, asked, &format!("{}", asked - end));
        }
        typed(&mut rig, &id, &page);
        // The one that was open, and the one that nobody had read. (A colour
        // that is not lost was never answered either.)
        let open = if new > 0 { &["0", "typed"][..] } else { &["-1", "0", "typed"] };
        let colours = if new > 0 { 0 } else { (end - 3 - before).min(10) as usize };
        let sent = written(&rig, colours + open.len());
        assert_eq!(&sent[colours..], open, "{new}");
    }
}

/// What was said of output that comes again is not passed on while another
/// update is under way: that one's next host still has the question open.
#[test]
fn an_answer_that_waits_goes_to_nobody_once_input_is_refused() {
    let p = Persisted::new();
    let (mut rig, page, id) = asking(&p, true);
    writes(&mut rig, 0, b"\x1b[6n");
    save(&mut rig, &p);
    let session = rig.core.session_mut(&id).unwrap();
    let until = Answered {
        raw: 8,
        out: 8,
        at: Some(8),
        before: -2,
        since: vec![],
    };
    session.was_answered(until.clone(), 4);
    // More than are kept: the oldest go, and none counts twice.
    let kept = ANSWERED_KEPT as i64;
    for asked in (2 - kept)..=2 {
        answers(&mut rig, &id, &page, asked, "held");
        answers(&mut rig, &id, &page, asked, "twice");
    }
    let session = rig.core.session_mut(&id).unwrap();
    let said = &session.again.as_ref().unwrap().said;
    assert_eq!((said.len() as i64, said.last().unwrap().0), (kept, 2));
    let _answer = updating(&p, &mut rig);
    assert_eq!(*holder(&rig, 0).says.lock().unwrap(), Some(Some(until)));
    writes(&mut rig, 0, b"\x1b[5n");
    let session = rig.core.session_mut(&id).unwrap();
    assert!(session.again.is_none() && session.answered.is_empty());
    assert!(written(&rig, 0).is_empty());
}

/// While output comes once more, a page takes what it reads for new. What it
/// answers then waits until the server knows which of it is.
#[test]
fn what_is_answered_while_output_comes_again_is_sorted_out() {
    let p = Persisted::new();
    let (mut rig, page, id) = asking(&p, true);
    writes(&mut rig, 0, b"\x1b[6n$ \x1b[c\x1b[5n");
    answers(&mut rig, &id, &page, 1, "first");
    answers(&mut rig, &id, &page, 3, "third");
    let _answer = updating(&p, &mut rig);
    let_go(&rig);
    let all = holder(&rig, 0).output.lock().unwrap().origin().clone();
    let seat = holder(&rig, 0);
    let until = note(&seat);
    let now = (until.raw, until.out, until.at, until.before);
    assert_eq!((now, &until.since[..]), ((13, 13, Some(13), -3), &[-2, 0][..]));
    let mut rig = after(&p, rig, here);
    // As if it had been from an older record. (An image of 5 bytes is among
    // what the program wrote, and is not passed on.)
    let session = rig.core.session_mut(&id).unwrap();
    (session.escapes, session.asked_before) = (0, 0);
    session.answered.clear();
    session.kept.as_mut().unwrap().at = Some(0);
    session.was_answered(Answered { raw: 18, ..until }, 0);
    let page = next_page(&mut rig, &id);
    assert!(page.hello["answer_after"].as_i64().unwrap() < -1000);
    let generation = seat.identity().birth;
    let comes = |rig: &mut Rig, data: &[u8], raw| {
        let mut end = all.clone();
        (end.raw, end.out) = (raw, raw);
        let waiting = OutputWaiting::default().hold(vec![]);
        rig.core.pty_output(&id, generation, data.to_vec(), Some((end, None, waiting)));
    };
    comes(&mut rig, b"\x1b[6n$ \x1b[c", 9);
    answers(&mut rig, &id, &page, 1, "first again");
    answers(&mut rig, &id, &page, 2, "second");
    assert!(written(&rig, 0).is_empty(), "nobody knows yet");
    // (Typed input does not wait.)
    typed(&mut rig, &id, &page);
    comes(&mut rig, b"\x1b[5nnew\x1b[6n", 25);
    answers(&mut rig, &id, &page, 3, "third again");
    answers(&mut rig, &id, &page, 4, "live");
    assert_eq!(written(&rig, 3), ["typed", "second", "live"]);
}

/// The place where the host before let go is found also where the last thing in
/// front of it shows nothing.
#[test]
fn what_shows_nothing_ends_the_wait_too() {
    let p = Persisted::new();
    let (mut rig, page, id) = asking(&p, true);
    writes(&mut rig, 0, b"\x1b[6n");
    save(&mut rig, &p);
    let session = rig.core.session_mut(&id).unwrap();
    let until = Answered {
        raw: 40,
        out: 4,
        at: Some(4),
        before: -1,
        since: vec![],
    };
    session.was_answered(until, 4);
    answers(&mut rig, &id, &page, 1, "answer");
    let seat = holder(&rig, 0);
    let mut end = seat.output.lock().unwrap().origin().clone();
    (end.raw, end.out) = (40, 4);
    let waiting = OutputWaiting::default().hold(vec![]);
    rig.core
        .pty_output(&id, seat.identity().birth, vec![], Some((end, None, waiting)));
    assert!(rig.core.session_mut(&id).unwrap().again.is_none());
    assert_eq!(written(&rig, 1), ["answer"]);
}

/// Neither host knew how much had been lost before its record. The holder says
/// it with what is lost next.
#[test]
fn a_loss_after_a_record_says_where_the_host_before_was() {
    let p = Persisted::new();
    let (mut rig, _page, id) = asking(&p, true);
    writes(&mut rig, 0, b"\x1b[6n");
    save(&mut rig, &p);
    let seat = holder(&rig, 0);
    let session = rig.core.session_mut(&id).unwrap();
    session.kept.as_mut().unwrap().at = None;
    // That host was 20 bytes on, and all it was asked had an answer.
    let until = Answered {
        raw: 24,
        out: 24,
        at: None,
        before: 0,
        since: vec![],
    };
    session.was_answered(until, 4);
    // Of 30 bytes 20 are lost (the holder counts 1000 more than was passed on).
    let mut end = seat.output.lock().unwrap().origin().clone();
    (end.raw, end.out) = (34, 18);
    let loss = Loss {
        from: 1004,
        evicted_to: 1024,
        resume: 1024,
    };
    let data = [CLOSED, b"new \x1b[5n--"].concat();
    let waiting = OutputWaiting::default().hold(vec![]);
    rig.core
        .pty_output(&id, seat.identity().birth, data, Some((end, Some(loss), waiting)));
    let session = rig.core.session_mut(&id).unwrap();
    assert!(session.again.is_none());
    let last = session.escapes as i64;
    assert!(!session.first_to_answer(last - 1));
    assert!(session.first_to_answer(last), "it came after that host");
}

/// A host that is replaced before it has come to where the one before let go
/// says where that is as it counts itself: its record is what the next has.
#[test]
fn a_host_on_its_way_says_the_place_in_its_own_count() {
    let p = Persisted::new();
    let (mut rig, _page, id) = asking(&p, true);
    writes(&mut rig, 0, b"\x1b[6n");
    save(&mut rig, &p);
    let session = rig.core.session_mut(&id).unwrap();
    // 4 bytes were passed on to this host, and 156 lost.
    session.kept.as_mut().unwrap().at = Some(160);
    let until = Answered {
        raw: 219,
        out: 219,
        at: Some(219),
        before: -3,
        since: vec![-1],
    };
    session.was_answered(until.clone(), 160);
    let expected = Answered { out: 63, ..until };
    assert_eq!(session.answered(), Some(expected));
}

/// A host that cannot go on with a tab answers nothing in it. What the one
/// before had noted is there for the next.
#[test]
fn what_was_noted_outlives_a_host_that_holds_the_tab() {
    let p = Persisted::new();
    let (mut rig, page, id) = asking(&p, true);
    writes(&mut rig, 0, b"\x1b[6n\x1b[5n");
    answers(&mut rig, &id, &page, 1, "first");
    let _answer = updating(&p, &mut rig);
    let_go(&rig);
    let seat = holder(&rig, 0);
    let noted = note(&seat);
    seat.refuses.store(true, Ordering::Relaxed);
    let mut rig = after(&p, rig, here);
    assert!(rig.core.session_mut(&id).unwrap().held.is_some());
    assert!(seat.note.lock().unwrap().is_none(), "it was read");
    let (reply, _answer) = oneshot::channel();
    rig.core
        .handle(Command::UpdateProceed { token: None, reply });
    p.disk.flush();
    rig.pump();
    let_go(&rig);
    assert_eq!(note(&seat), noted);
    seat.refuses.store(false, Ordering::Relaxed);
    let mut rig = after(&p, rig, here);
    let page = next_page(&mut rig, &id);
    for asked in -1..=0 {
        answers(&mut rig, &id, &page, asked, &asked.to_string());
    }
    typed(&mut rig, &id, &page);
    assert_eq!(written(&rig, 2), ["0", "typed"]);
}
