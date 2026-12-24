use super::{open, writer, TempDir};
use crate::split::recovery::{Batch, History, Saving, Seat};
use crate::split::{index_path, Snapshot};
use crate::supervisor::replay::{Decoder, Point};
use crate::update::process::ProcessId;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;

const PREFIX: &[u8] = b"history before this PTY\n";
const ID: &str = "seat-7";

fn seat() -> Seat {
    Seat {
        area: [1; 16],
        boot: [2; 16],
        holder: ProcessId {
            pid: 42,
            created: 123,
        },
        id: ID.into(),
        birth: [3; 16],
        assignment: json!(0),
        launch_revision: None,
        lock_revision: None,
        history_start: PREFIX.len() as u64,
    }
}

fn save(dir: &TempDir, at: u64, bytes: &[u8]) {
    let mut writer = writer(dir).0;
    let snapshot = Snapshot {
        open: vec![open(ID, 0, at, bytes)],
        ..Snapshot::default()
    };
    writer.save(&snapshot).unwrap();
}

fn batch<'a>(before: &'a Point, after: &'a Point, bytes: &'a [u8]) -> Batch<'a> {
    Batch {
        before,
        after,
        bytes,
        proof: before.proof(before.out, bytes),
    }
}

fn fixture(dir: &TempDir) -> (History, Decoder, Point) {
    save(dir, 0, PREFIX);
    let live = seat();
    let decoder = Decoder::new(live.birth, 100);
    let zero = decoder.checkpoint().unwrap();
    let h = History {
        store: dir.store(),
        records: dir.0.join("records"),
        live,
        saving: Saving::Enabled,
    };
    fs::create_dir(&h.records).unwrap();
    h.initialize(&zero).unwrap();
    assert!(h.initialize(&zero).is_err(), "there is a record");
    (h, decoder, zero)
}

fn only_record(h: &History) -> std::path::PathBuf {
    let files: Vec<_> = fs::read_dir(&h.records)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    files[0].clone()
}

#[test]
fn four_interruptions_keep_one_copy_and_gate_the_saved_receipt() {
    let dir = TempDir::new();
    let (history, mut decoder, zero) = fixture(&dir);
    let mut raw = vec![b'a'; 96 * 1024];
    raw.extend_from_slice(b"private tail");
    let bytes = decoder.feed(0, &raw).unwrap();
    let end = decoder.checkpoint().unwrap();
    let transfer = batch(&zero, &end, &bytes);
    let path = only_record(&history);
    let initial = fs::read(&path).unwrap();
    assert_eq!(history.remaining(&transfer).unwrap(), bytes);
    assert!(history.confirm(&transfer).is_err());

    // Crash after a partial append, then after the complete append. The
    // index still names the old end. Compare the entire overlap.
    let file = dir.history("open-seat-7.log");
    let append = |b: &[u8]| {
        fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(b)
            .unwrap()
    };
    append(&bytes[..70000]);
    assert_eq!(history.remaining(&transfer).unwrap(), &bytes[70000..]);
    append(&bytes[70000..]);
    assert!(history.remaining(&transfer).unwrap().is_empty());
    assert!(history.confirm(&transfer).is_err());
    assert_eq!(fs::read(&path).unwrap(), initial);

    // Index replaced. Re-open the same files as the next host would.
    save(&dir, PREFIX.len() as u64, &bytes);
    let index = fs::read(index_path(&history.store)).unwrap();
    assert!(history.remaining(&transfer).unwrap().is_empty());
    let receipt = history.confirm(&transfer).unwrap();
    assert_eq!(
        (receipt.birth, receipt.raw, receipt.out),
        (seat().birth, end.raw, end.out)
    );
    let record = fs::read_to_string(&path).unwrap();
    assert!(!record.contains("private tail"));
    assert!(record.len() < 2048);
    let disk: Value = serde_json::from_str(&record).unwrap();
    assert_eq!(disk["version"], 1);
    assert_eq!(
        disk["tail_sha256"],
        json!(crate::split::sha256_hex(&bytes[bytes.len() - 65536..]))
    );

    // Record published but notification lost. Re-delivery must not append.
    assert!(history.remaining(&transfer).unwrap().is_empty());
    assert_eq!(history.confirm(&transfer).unwrap(), receipt);
    assert_eq!(fs::read(&path).unwrap(), record.as_bytes());
    assert_eq!(fs::read(index_path(&history.store)).unwrap(), index);

    // After notification only later bytes are eligible.
    let next = decoder.feed(end.raw, b"next").unwrap();
    let point = decoder.checkpoint().unwrap();
    let live = batch(&end, &point, &next);
    assert_eq!(history.remaining(&live).unwrap(), b"next");
    save(&dir, PREFIX.len() as u64 + end.out, &next);
    history.confirm(&live).unwrap();
    assert!(history.confirm(&transfer).is_err());
    assert_eq!(
        dir.read().plan.sessions[0].scrollback,
        [PREFIX, &bytes, &next].concat()
    );
}

#[test]
fn a_sender_proof_alone_cannot_hide_a_mismatched_append_outside_the_last_64_kib() {
    let dir = TempDir::new();
    let (h, mut d, zero) = fixture(&dir);
    let bytes = d.feed(0, &vec![b'x'; 65537]).unwrap();
    let next = d.checkpoint().unwrap();
    save(&dir, PREFIX.len() as u64, &bytes);
    let mut wrong = bytes.clone();
    wrong[0] = b'y';
    let transfer = batch(&zero, &next, &wrong);
    next.verify_append(&zero, &wrong, &transfer.proof).unwrap();
    let path = only_record(&h);
    let initial = fs::read(&path).unwrap();
    assert!(h.remaining(&transfer).is_err());
    assert!(h.confirm(&transfer).is_err());
    assert_eq!(fs::read(path).unwrap(), initial);
    h.confirm(&batch(&zero, &next, &bytes)).unwrap();
}

#[test]
fn changed_identity_unknown_record_or_stopped_saving_cannot_release_output() {
    let dir = TempDir::new();
    let (mut h, mut d, zero) = fixture(&dir);
    let bytes = d.feed(0, b"kept").unwrap();
    let point = d.checkpoint().unwrap();
    save(&dir, PREFIX.len() as u64, &bytes);
    let t = batch(&zero, &point, &bytes);
    let path = only_record(&h);
    let original = fs::read(&path).unwrap();
    for change in [
        (|s: &mut Seat| s.area = [9; 16]) as fn(&mut Seat),
        |s| s.boot = [9; 16],
        |s| s.holder.pid += 1,
        |s| s.holder.created += 1,
        |s| s.id = "other".into(),
        |s| s.birth = [4; 16],
        |s| s.assignment = json!("new"),
        |s| s.launch_revision = Some("other".into()),
        |s| s.lock_revision = Some("other".into()),
        |s| s.history_start += 1,
    ] {
        h.live = seat();
        change(&mut h.live);
        assert!(h.confirm(&t).is_err());
    }
    h.live = seat();
    for mode in [Saving::Disabled, Saving::Stopped] {
        h.saving = mode;
        assert!(h.confirm(&t).is_err());
        assert!(h.initialize(&zero).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    h.saving = Saving::Enabled;
    assert!(h.initialize(&zero).is_err());
    let mut record: Value = serde_json::from_slice(&original).unwrap();
    record["version"] = json!(2);
    fs::write(&path, record.to_string()).unwrap();
    assert!(h.confirm(&t).is_err());
    fs::write(&path, b"{").unwrap();
    assert!(h.confirm(&t).is_err());
    fs::remove_file(&path).unwrap();
    assert!(h.confirm(&t).is_err());
    assert!(!path.exists());
}

#[test]
fn the_history_holds_the_image_reference_once_and_the_record_only_names_positions() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let dir = TempDir::new();
    let (h, mut d, zero) = fixture(&dir);
    let data = STANDARD.encode(include_bytes!("../../../../assets/tray-icon.png"));
    let raw = format!("first\x1b]1337;File=inline=1:{data}\x07last");
    let cut = raw.len() / 2;
    let mut bytes = d.feed(0, &raw.as_bytes()[..cut]).unwrap();
    assert!(d.checkpoint().is_none());
    bytes.extend(d.feed(cut as u64, &raw.as_bytes()[cut..]).unwrap());
    let after = d.checkpoint().unwrap();
    assert_eq!(after.last_id, 101);
    let transfer = batch(&zero, &after, &bytes);
    save(&dir, PREFIX.len() as u64, &bytes);
    let saved = h.confirm(&transfer).unwrap();
    assert_eq!(
        (saved.raw, saved.out),
        (raw.len() as u64, bytes.len() as u64)
    );
    assert_ne!(saved.raw, saved.out);
    assert!(h.remaining(&transfer).unwrap().is_empty());
    let restored = dir.read();
    let text = std::str::from_utf8(&restored.plan.sessions[0].scrollback).unwrap();
    assert_eq!(text.matches("\x1b]7373;bt;image;101;").count(), 1);
    assert!(!text.contains(&data));
    let disk = fs::read_to_string(only_record(&h)).unwrap();
    assert!(!disk.contains("first") && !disk.contains(&data));
    assert!(!disk.contains(&STANDARD.encode(&bytes)));
}

#[test]
fn wrong_index_or_changed_tail_is_a_hold_even_after_a_saved_receipt() {
    let dir = TempDir::new();
    let (h, mut d, zero) = fixture(&dir);
    let bytes = d.feed(0, b"hello").unwrap();
    let p = d.checkpoint().unwrap();
    save(&dir, PREFIX.len() as u64, &bytes);
    h.confirm(&batch(&zero, &p, &bytes)).unwrap();
    let t = batch(&p, &p, b"");
    let index = index_path(&h.store);
    let original = fs::read(&index).unwrap();
    let saved = fs::read(only_record(&h)).unwrap();
    for change in [
        (|v: &mut Value| v["version"] = json!(2)) as fn(&mut Value),
        |v| v["sessions"][0]["history"]["end"] = json!(0),
        |v| v["sessions"][0]["history"]["file"] = json!("../other.log"),
        |v| v["sessions"][0]["history"]["from"] = json!(1),
        |v| v["sessions"][0]["alive"] = json!(false),
        |v| v["sessions"][0]["binding"] = json!({"assignment":"new","profile_pending":false}),
        |v| v["sessions"] = json!([v["sessions"][0], v["sessions"][0]]),
    ] {
        let mut value: Value = serde_json::from_slice(&original).unwrap();
        change(&mut value);
        fs::write(&index, value.to_string()).unwrap();
        assert!(h.confirm(&t).is_err());
    }
    fs::write(index, original).unwrap();
    assert!(h.remaining(&t).unwrap().is_empty());
    let file = dir.history("open-seat-7.log");
    let mut b = fs::read(&file).unwrap();
    *b.last_mut().unwrap() ^= 1;
    fs::write(&file, b).unwrap();
    assert!(h.confirm(&t).is_err());
    assert_eq!(fs::read(only_record(&h)).unwrap(), saved);
}

#[test]
fn saving_is_suppressed_even_before_the_first_record_and_after_a_write_error() {
    let dir = TempDir::new();
    let (mut h, mut d, zero) = fixture(&dir);
    fs::remove_file(only_record(&h)).unwrap();
    for mode in [Saving::Stopped, Saving::Disabled] {
        h.saving = mode;
        assert!(h.initialize(&zero).is_err());
        assert_eq!(fs::read_dir(&h.records).unwrap().count(), 0);
    }
    h.saving = Saving::Enabled;
    h.initialize(&zero).unwrap();
    let out = d.feed(0, b"text").unwrap();
    let p = d.checkpoint().unwrap();
    save(&dir, PREFIX.len() as u64, &out);
    let t = batch(&zero, &p, &out);
    let record = only_record(&h);
    let old = fs::read(&record).unwrap();
    fs::remove_file(&record).unwrap();
    fs::create_dir(&record).unwrap();
    assert!(h.confirm(&t).is_err());
    fs::remove_dir(record.clone()).unwrap();
    fs::write(&record, old).unwrap();
    assert_eq!(h.confirm(&t).unwrap().out, 4);
}

#[test]
fn rebuild_the_point_from_the_saved_tail_and_a_live_witness_before_decoding_again() {
    let dir = TempDir::new();
    let (h, mut decoder, zero) = fixture(&dir);
    let bytes = decoder.feed(0, &vec![b'x'; 100_000]).unwrap();
    let before = decoder.checkpoint().unwrap();
    save(&dir, PREFIX.len() as u64, &bytes);
    h.confirm(&batch(&zero, &before, &bytes)).unwrap();
    let witness = before.witness();
    let expected_tail = before.tail.clone();
    drop(decoder);
    drop(before);
    // The file may contain a subsequent append. Do not move the
    // decoder to EOF, or read back the whole open tab.
    let file = dir.history("open-seat-7.log");
    fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(b"more")
        .unwrap();
    let mut other = witness;
    other[0] ^= 1;
    assert!(h.resume(other).is_err());
    let restored = h.resume(witness).unwrap();
    assert_eq!(restored.tail.len(), 65536);
    assert_eq!(restored.tail, expected_tail);
    let mut d = Decoder::resume(h.live.birth, &restored).unwrap();
    let out = d.feed(restored.raw, b"more and more").unwrap();
    let next = d.checkpoint().unwrap();
    let t = batch(&restored, &next, &out);
    assert_eq!(h.remaining(&t).unwrap(), b" and more");
    save(&dir, PREFIX.len() as u64 + restored.out, &out);
    h.confirm(&t).unwrap();
    assert!(h.resume(witness).is_err());
    let path = only_record(&h);
    let valid: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for change in [
        (|v: &mut Value| v["raw"] = json!(1)) as fn(&mut Value),
        |v| v["history_end"] = json!(u64::MAX),
        |v| v["out"] = json!(u64::MAX),
        |v| v["last_id"] = json!(0),
        |v| v["tail_sha256"] = json!("incorrect"),
        |v| v["seat"]["holder"]["created"] = json!(1),
    ] {
        let mut invalid = valid.clone();
        change(&mut invalid);
        fs::write(&path, invalid.to_string()).unwrap();
        assert!(h.resume(next.witness()).is_err());
    }
}

/// Each child dies without unwinding. The test process represents the
/// surviving holder. No child gets the previous writer's in-memory state.
#[test]
fn the_holder_releases_output_only_after_the_fourth_writer_sends_the_receipt() {
    use crate::supervisor::replay::Memory;
    use std::process::{self, Command, Stdio};
    const PHASE: &str = "BT_TEST_RECOVERY_EXIT";
    const PAYLOAD: &[u8] = b"output before the crash\n";
    if let Ok(phase) = std::env::var(PHASE) {
        let root = std::env::current_dir().unwrap();
        assert!(root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("bt-split-test-"));
        // Only the parent owns cleanup, including on an assertion failure.
        let dir = std::mem::ManuallyDrop::new(TempDir(root));
        let h = History {
            store: dir.store(),
            records: dir.0.join("records"),
            live: seat(),
            saving: Saving::Enabled,
        };
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut bytes).unwrap();
        let mut decoder = Decoder::new(h.live.birth, 100);
        let before = decoder.checkpoint().unwrap();
        let out = decoder.feed(0, &bytes).unwrap();
        let end = decoder.checkpoint().unwrap();
        let t = batch(&before, &end, &out);
        let needed = h.remaining(&t).unwrap();
        match phase.as_str() {
            "append" => {
                assert_eq!(needed, PAYLOAD);
                let mut f = fs::OpenOptions::new()
                    .append(true)
                    .open(dir.history("open-seat-7.log"))
                    .unwrap();
                f.write_all(needed).unwrap();
                f.sync_all().unwrap();
            }
            "index" => {
                assert!(needed.is_empty());
                assert!(h.confirm(&t).is_err());
                save(&dir, PREFIX.len() as u64, &out);
            }
            "record" | "notify" => {
                assert!(needed.is_empty());
                let ack = h.confirm(&t).unwrap();
                if phase == "notify" {
                    let mut pipe = std::io::stdout().lock();
                    writeln!(pipe, "\nreceipt {}", json!([ack.birth, ack.raw, ack.out])).unwrap();
                    pipe.flush().unwrap();
                }
            }
            _ => panic!("unexpected interruption"),
        }
        process::exit(77);
    }

    let dir = TempDir::new();
    let (h, _, _) = fixture(&dir);
    let mut held = Memory::default();
    held.push(h.live.birth, PAYLOAD);
    for phase in ["append", "index", "record", "notify"] {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(PHASE, phase)
            .current_dir(&dir.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let bytes = held.read(h.live.birth, 0, PAYLOAD.len()).unwrap();
        child.stdin.take().unwrap().write_all(&bytes).unwrap();
        let result = child.wait_with_output().unwrap();
        assert_eq!(result.status.code(), Some(77), "{phase}");
        let stdout = String::from_utf8(result.stdout).unwrap();
        let receipts: Vec<_> = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("receipt "))
            .collect();
        assert_eq!(receipts.len(), usize::from(phase == "notify"));
        if let Some(receipt) = receipts.first() {
            let (birth, raw, out): ([u8; 16], u64, u64) = serde_json::from_str(receipt).unwrap();
            assert_eq!(
                (birth, raw, out),
                (h.live.birth, PAYLOAD.len() as u64, PAYLOAD.len() as u64)
            );
            assert!(held.release(birth, raw));
        }
        assert_eq!(
            held.pending(h.live.birth),
            if phase == "notify" { 0 } else { PAYLOAD.len() }
        );
        assert_eq!(
            dir.read().plan.sessions[0].scrollback,
            [PREFIX, PAYLOAD].concat()
        );
    }
}
