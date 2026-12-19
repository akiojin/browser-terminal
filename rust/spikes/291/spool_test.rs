use super::*;
use std::process::{Command, Stdio};

struct Trial(PathBuf);
impl Trial {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("bt291-spool-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
        Self(p)
    }
}
impl Drop for Trial {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn usage(p: &Path) -> usize {
    let m = fs::symlink_metadata(p).unwrap();
    assert_eq!(m.mode() & 0o777, 0o700);
    fs::read_dir(p)
        .unwrap()
        .map(|e| {
            let f = fs::symlink_metadata(e.unwrap().path()).unwrap();
            assert!(f.is_file());
            assert_eq!(f.uid(), m.uid());
            assert_eq!(f.mode() & 0o777, 0o600);
            f.len() as usize
        })
        .sum()
}
fn fill(q: &mut Spool, id: u8, n: usize) {
    let b = vec![b'a' + id; M];
    for i in (0..n).step_by(M) {
        q.feed([id; 16], &b[..(n - i).min(M)]).unwrap();
    }
}

#[test]
fn limits_before_at_after_oldest_first_and_cleanup() {
    let root = Trial::new();
    let mut q = Spool::new(&root.0, Saving::Enabled).unwrap();
    let path = root.0.join("unsaved");
    fill(&mut q, 1, SEAT - 1);
    assert_eq!(usage(&path), SEAT - 1);
    fill(&mut q, 1, 1);
    assert_eq!(usage(&path), SEAT);
    assert_eq!(q.losses(), []);
    fill(&mut q, 1, 1);
    assert_eq!(usage(&path), SEAT);
    assert_eq!(q.losses(), [([1; 16], 0, 1)]);
    for i in 2..=3 {
        fill(&mut q, i, SEAT);
    }
    fill(&mut q, 4, SEAT - 1);
    assert_eq!(usage(&path), AREA - 1);
    fill(&mut q, 4, 1);
    assert_eq!(usage(&path), AREA);
    fill(&mut q, 5, 1);
    assert_eq!(usage(&path), AREA);
    assert_eq!(q.losses(), [([1; 16], 0, 2)]);
    let saved = q.offer([2; 16]).unwrap();
    assert_eq!(q.read(&saved).unwrap(), vec![b'c'; SEAT]);
    q.confirm(&saved).unwrap();
    assert_eq!(usage(&path), AREA - SEAT);
    fill(&mut q, 6, SEAT);
    assert_eq!(usage(&path), AREA);
    assert_eq!(q.losses(), [([1; 16], 0, 2)]);
    for i in [1, 3, 4, 5, 6] {
        let t = q.offer([i; 16]).unwrap();
        assert_eq!(q.read(&t).unwrap(), vec![b'a' + i; t.end - t.start]);
        q.confirm(&t).unwrap();
    }
    assert_eq!(usage(&path), 0);
    assert_eq!(fs::read_dir(path).unwrap().count(), 0);
}

#[test]
fn two_killed_readers_and_overrun_during_pull() {
    if std::env::var_os("BT291_READ_ONLY").is_some() {
        let mut input = io::stdin().lock();
        let mut chunk = [0; 4096];
        input.read_exact(&mut chunk).unwrap();
        assert_eq!(chunk, [b'b'; 4096]);
        println!("accepted first chunk");
        std::thread::sleep(std::time::Duration::from_secs(15));
        panic!("reader was not interrupted");
    }
    let root = Trial::new();
    let mut q = Spool::new(&root.0, Saving::Enabled).unwrap();
    fill(&mut q, 1, SEAT);
    for i in 1..=2 {
        let offer = q.offer([1; 16]).unwrap();
        let mut p = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env("BT291_READ_ONLY", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        p.stdin
            .take()
            .unwrap()
            .write_all(&q.first(&offer).unwrap()[..4096])
            .unwrap();
        let reader = std::io::BufReader::new(p.stdout.take().unwrap());
        assert!(
            std::io::BufRead::lines(reader).any(|l| l.unwrap().ends_with("accepted first chunk"))
        );
        fill(&mut q, 1, M);
        p.kill().unwrap();
        assert!(!p.wait().unwrap().success());
        assert!(q.confirm(&offer).is_err());
        assert_eq!(q.losses(), [([1; 16], 0, i * M)]);
        assert_eq!(usage(&root.0.join("unsaved")), SEAT);
    }
    let t = q.offer([1; 16]).unwrap();
    assert_eq!(t.start, 2 * M);
    assert_eq!(q.read(&t).unwrap(), vec![b'b'; SEAT]);
    q.confirm(&t).unwrap();
    assert_eq!(usage(&root.0.join("unsaved")), 0);
}

#[test]
fn storage_stop_and_disabled_output_are_memory_only() {
    for policy in [Saving::Stopped, Saving::Disabled] {
        let root = Trial::new();
        let store = root.0.join("sessions.json");
        let backup = root.0.join("sessions.json.bak");
        let saved = root.0.join("unsaved");
        if policy == Saving::Stopped {
            fs::write(&store, b"{").unwrap();
            fs::write(&backup, b"previous").unwrap();
            fs::create_dir(&saved).unwrap();
            fs::write(saved.join("prior"), b"unimported").unwrap();
            // Block both rename and copy even when running as root.
            let now = chrono::Utc::now();
            let blocked = root.0.join(format!(
                "sessions.json.corrupt-{}",
                now.format("%Y-%m-%dT%H-%M-%S-%3fZ")
            ));
            fs::create_dir(&blocked).unwrap();
            assert!(crate::store::quarantine_store(&store, now).is_none());
        }
        let mut q = Spool::new(&root.0, policy).unwrap();
        fill(&mut q, 1, 8 * M + 1);
        assert_eq!(q.memory.lost([1; 16]), 1);
        for i in 2..=8 {
            fill(&mut q, i, 8 * M);
        }
        fill(&mut q, 9, 1);
        assert_eq!(q.memory.lost([1; 16]), 2);
        assert_eq!(
            (1..=9).map(|i| q.memory.pending([i; 16])).sum::<usize>(),
            64 * M
        );
        assert!(q.offer([1; 16]).is_err());
        assert_eq!(q.losses(), [([1; 16], 0, 2)]);
        if policy == Saving::Stopped {
            assert_eq!(fs::read(&store).unwrap(), b"{");
            assert_eq!(fs::read(&backup).unwrap(), b"previous");
            assert_eq!(fs::read(saved.join("prior")).unwrap(), b"unimported");
            assert_eq!(fs::read_dir(saved).unwrap().count(), 1);
        } else {
            assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
        }
    }
}

#[test]
fn write_error_protects_old_data_continues_reading_and_withholds_receipts() {
    let root = Trial::new();
    let mut q = Spool::new(&root.0, Saving::Enabled).unwrap();
    fill(&mut q, 1, M);
    let t = q.offer([1; 16]).unwrap();
    let dir = root.0.join("unsaved");
    let protected = root.0.join("protected");
    fs::rename(&dir, &protected).unwrap();
    fs::write(&dir, b"not a directory").unwrap();
    fill(&mut q, 1, 8 * M + 7);
    assert_eq!(q.memory.pending([1; 16]), 8 * M);
    assert_eq!(q.losses(), [([1; 16], M, M + 7)]);
    assert!(q.confirm(&t).is_err());
    assert_eq!(usage(&protected), M);
    assert_eq!(fs::read(&dir).unwrap(), b"not a directory");
}

#[test]
fn a_split_image_never_enters_any_output_file() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let root = Trial::new();
    let mut q = Spool::new(&root.0, Saving::Enabled).unwrap();
    let body = STANDARD.encode(include_bytes!("../../../assets/tray-icon.png"));
    let raw = format!("start\x1b]1337;File=inline=1:{body}\x07end");
    let split = raw.len() / 2;
    q.feed([1; 16], &raw.as_bytes()[..split]).unwrap();
    assert_eq!(usage(&root.0.join("unsaved")), 5);
    q.feed([1; 16], &raw.as_bytes()[split..]).unwrap();
    let t = q.offer([1; 16]).unwrap();
    let s = String::from_utf8(q.read(&t).unwrap()).unwrap();
    assert!(s.starts_with("start\x1b]7373;") && s.ends_with("end"));
    assert!(!s.contains(&body[..16]));
}

#[test]
fn loss_under_image_load_and_damaged_chunk_never_acknowledged() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let root = Trial::new();
    let mut q = Spool::new(&root.0, Saving::Enabled).unwrap();
    fill(&mut q, 1, SEAT);
    let body = STANDARD.encode(include_bytes!("../../../assets/tray-icon.png"));
    let image = format!("\x1b]1337;File=inline=1:{body}\x07");
    let mid = image.len() / 2;
    q.feed([1; 16], &image.as_bytes()[..mid]).unwrap();
    assert_eq!(usage(&root.0.join("unsaved")), SEAT);
    assert!(q.offer([1; 16]).is_err(), "held until extraction completes");
    q.feed([1; 16], &image.as_bytes()[mid..]).unwrap();
    let t = q.offer([1; 16]).unwrap();
    assert_eq!(usage(&root.0.join("unsaved")), SEAT);
    let bytes = q.read(&t).unwrap();
    let reference = bytes.iter().position(|&b| b == 0x1b).unwrap();
    assert!(bytes[reference..].starts_with(b"\x1b]7373;"));
    assert_eq!(q.losses(), [([1; 16], 0, bytes.len() - reference)]);
    let chunk = q.parts.back().unwrap();
    fs::write(&chunk.path, vec![0; chunk.len]).unwrap();
    assert!(q.confirm(&t).is_err());
    assert_eq!(usage(&root.0.join("unsaved")), SEAT);
}
