//! pty-portable <session> <out-prefix> [--answer-dsr]: the fixed session on
//! the `portable-pty` crate, used as the crate offers it (its ConPTY creation
//! flags are hard-coded inside the crate).

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use s5::Pty;
use std::io::Write;

struct Portable {
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    child: Box<dyn Child + Send + Sync>,
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }
}

impl Pty for Portable {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let w = self.writer.as_mut().expect("writer");
        w.write_all(bytes)?;
        w.flush()
    }
    fn resize(&mut self, cols: u16, rows: u16) -> std::io::Result<()> {
        self.master.as_ref().expect("master").resize(pty_size(cols, rows)).map_err(|e| std::io::Error::other(format!("{e}")))
    }
    fn try_exit(&mut self) -> Option<u32> {
        self.child.try_wait().ok().flatten().map(|s| s.exit_code())
    }
    fn close(&mut self) {
        self.writer = None;
        self.master = None;
    }
    fn kill(&mut self) {
        let _ = self.child.kill();
    }
    fn pid(&self) -> u32 {
        self.child.process_id().unwrap_or(0)
    }
    fn facts(&self) -> String {
        "portable-pty 0.9.0, native_pty_system(); creation flags are the crate's own (see RESULTS.md)".into()
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let answer = a.iter().any(|x| x == "--answer-dsr");
    s5::run("pty-portable", &a[1], &a[2], answer, |cols, rows| {
        let pair = native_pty_system().openpty(pty_size(cols, rows)).expect("openpty");
        let mut cmd = CommandBuilder::new("pwsh.exe");
        cmd.arg("-NoProfile");
        cmd.cwd(std::env::current_dir().expect("cwd"));
        let child = pair.slave.spawn_command(cmd).expect("spawn pwsh");
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().expect("reader");
        let writer = pair.master.take_writer().expect("writer");
        (Box::new(Portable { master: Some(pair.master), writer: Some(writer), child }), reader)
    });
}
