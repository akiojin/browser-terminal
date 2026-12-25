//! A command on a terminal: everything it showed, and its end was seen.
use browser_terminal::pty::{self, PtyEvent, PtyOp, PtyWorker, SpawnSpec};
use std::{
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

/// `None`: it is asked, and not answered.
pub fn on_a_terminal(cwd: &Path, program: &str, args: Vec<String>, prompt: &str, answer: Option<&str>) -> String {
    let (tx, rx) = mpsc::channel();
    let spec = SpawnSpec {
        program: program.into(),
        args,
        cwd: cwd.to_path_buf(),
        env: vec![],
        unset: vec!["BROWSER_TERMINAL_SESSION".into()],
        cols: 200,
        rows: 24,
    };
    let sink: pty::EventSink = Box::new(move |event| drop(tx.send(event)));
    let terminal = PtyWorker::start(pty::native_backend().spawn(&spec, sink).unwrap());
    let (mut shown, mut asked) = (String::new(), false);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(PtyEvent::Output(bytes)) => shown += &String::from_utf8_lossy(&bytes),
            Ok(PtyEvent::Exited) => break,
            Ok(_) => {}
            Err(e) => {
                terminal.end();
                panic!("{e}: {shown}");
            }
        }
        // The console of Windows asks its terminal where the cursor is.
        if shown.contains("\x1b[6n") {
            shown = shown.replace("\x1b[6n", "");
            terminal.send(PtyOp::Write(b"\x1b[1;1R".to_vec()));
        }
        // (A console draws the space behind it as a move of the cursor.)
        if !asked && shown.contains(prompt) {
            asked = true;
            if let Some(answer) = answer {
                terminal.send(PtyOp::Write(format!("{answer}\r").into_bytes()));
            }
        }
    }
    assert!(asked, "{shown}");
    shown
}
