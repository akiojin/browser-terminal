//! `GET /sessions/<id>/history` and `/history.txt` (Issue #140): the
//! built product, started on a store whose history file holds far more
//! than memory keeps, gives the older parts of the history to a page that
//! asks for them, and the whole of it as a text file.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "history-e2e-0123456789abcdef0123456789abcdef";

struct Product {
    child: Child,
    dir: PathBuf,
}

impl Drop for Product {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim().to_string())
        })
    }
}

fn get(port: u16, path: &str, token: Option<&str>) -> Option<Answer> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
    let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: close\r\n\r\n").ok()?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).ok()?;
    let split = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&answer[..split]).into_owned();
    let status = head.split_whitespace().nth(1)?.parse().ok()?;
    let mut body = answer[split + 4..].to_vec();
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        body = unchunked(&body)?;
    }
    Some(Answer { status, head, body })
}

/// The body of an answer that came in chunks.
fn unchunked(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = rest.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(std::str::from_utf8(&rest[..line]).ok()?.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[line + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

/// The product, started on a store with one tab that had ended (no shell
/// is started for it), whose history file holds 3 MiB of lines; memory
/// kept the last 200 KiB or so. With it: the port, the history, and
/// where memory's history began.
fn product_with_a_long_history(tag: &str, user_name: &str) -> (Product, u16, Vec<u8>, usize) {
    let dir = std::env::temp_dir().join(format!("bt-history-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("history")).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::fs::write(
        dir.join("config.toml"),
        format!("port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\ntray_enabled = false\npersist_sessions = true\n"),
    )
    .unwrap();
    let mut all = Vec::new();
    let mut n = 0;
    while all.len() < 3 * 1024 * 1024 {
        n += 1;
        all.extend_from_slice(format!("\x1b[32m{n:07}\x1b[0m compiling module::path::item\r\n").as_bytes());
    }
    let start = all.len() - 200 * 1024;
    let start = start + all[start..].iter().position(|&b| b == b'\n').unwrap() + 1;
    let mut file = b"BTHIST1\n".to_vec();
    file.extend_from_slice(&0u64.to_le_bytes());
    file.extend_from_slice(&all);
    std::fs::write(dir.join("history").join("open-aaaa1111.log"), &file).unwrap();
    std::fs::write(
        dir.join("sessions.index.json"),
        format!(
            r#"{{"version":{},"migrated_from":null,"sessions":[{{"id":"aaaa1111","name":"shell-1","user_name":{},"cwd":null,"created_at":null,"alive":false,"history":{{"file":"open-aaaa1111.log","from":0,"start":{start},"end":{}}}}}],"past_sessions":[]}}"#,
            browser_terminal::split::FORMAT,
            serde_json::to_string(user_name).unwrap(),
            all.len()
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_browser-terminal"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("USERPROFILE", &dir)
        .env("BT_NO_TRAY", "1")
        .env_remove("BT_PERF_STAGES")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the product");
    let product = Product { child, dir };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !matches!(get(port, "/sessions", Some(TOKEN)), Some(Answer { status: 200, .. })) {
        assert!(Instant::now() < deadline, "the product did not start serving");
        std::thread::sleep(Duration::from_millis(50));
    }
    (product, port, all, start)
}

#[test]
fn a_page_is_given_the_older_parts_of_a_history_down_to_its_first_byte() {
    let (_product, port, all, start) = product_with_a_long_history("parts", "a tab");

    let history = |query: &str| get(port, &format!("/sessions/aaaa1111/history?{query}"), Some(TOKEN)).expect("an answer");
    // From where memory's history began, a megabyte at a time (the
    // default), down to the first byte.
    let mut before = start as u64;
    let mut parts: Vec<Vec<u8>> = Vec::new();
    loop {
        let answer = history(&format!("before={before}"));
        assert_eq!(answer.status, 200, "{}", answer.head);
        let from: u64 = answer.header("X-BT-History-From").expect("where the part begins").parse().unwrap();
        assert_eq!(answer.header("X-BT-History-To").as_deref(), Some(before.to_string().as_str()));
        assert_eq!(answer.header("Content-Length").as_deref(), Some(answer.body.len().to_string().as_str()));
        assert_eq!(answer.header("Content-Type").as_deref(), Some("application/octet-stream"));
        assert!(from < before && before - from <= 1024 * 1024, "{from}..{before}");
        assert!(answer.body == all[from as usize..before as usize], "the part {from}..{before} is not that of the history");
        let more = answer.header("X-BT-History-More").expect("whether there is more");
        assert_eq!(more, if from > 0 { "1" } else { "0" });
        if from > 0 {
            assert_eq!(all[from as usize - 1], b'\n', "the part begins inside a line");
        }
        parts.push(answer.body);
        before = from;
        if more == "0" {
            break;
        }
    }
    assert_eq!((before, parts.len()), (0, 3), "{} parts", parts.len());
    // `max` is the page's to say.
    let answer = history(&format!("before={start}&max=65536"));
    assert!(answer.status == 200 && answer.body.len() <= 65536 && answer.body.len() > 60000, "{} bytes", answer.body.len());
    // Nothing older than the first byte; a place the history does not
    // reach; a session that is not there; no token; no place.
    assert_eq!(history("before=0").status, 410);
    assert_eq!(history(&format!("before={}", all.len() + (1 << 20))).status, 409);
    assert_eq!(get(port, "/sessions/nobody00/history?before=10", Some(TOKEN)).unwrap().status, 404);
    assert_eq!(get(port, "/sessions/aaaa1111/history?before=10", None).unwrap().status, 401);
    assert_eq!(history("max=10").status, 400);
    assert_eq!(history("before=ten").status, 400);
}

/// The product, started on `dir` (its config is there), once it serves.
fn started(dir: &std::path::Path, port: u16) -> Product {
    let child = Command::new(env!("CARGO_BIN_EXE_browser-terminal"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("BT_NO_TRAY", "1")
        .env_remove("BT_PERF_STAGES")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the product");
    let product = Product { child, dir: dir.to_path_buf() };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !matches!(get(port, "/sessions", Some(TOKEN)), Some(Answer { status: 200, .. })) {
        assert!(Instant::now() < deadline, "the product did not start serving");
        std::thread::sleep(Duration::from_millis(50));
    }
    product
}

/// A history of which a stretch was not kept (the disk was short of
/// space meanwhile — Issue #140, decision 1): the page is given what the
/// store holds on both sides of it, and between them the stretch's
/// range, with no bytes.
#[test]
fn a_page_is_told_the_stretch_that_was_not_kept_and_given_what_lies_in_front_of_it() {
    let dir = std::env::temp_dir().join(format!("bt-history-gap-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("history")).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::fs::write(
        dir.join("config.toml"),
        format!("port = {port}\ntoken = \"{TOKEN}\"\nbind = \"127.0.0.1\"\ntray_enabled = false\npersist_sessions = true\n"),
    )
    .unwrap();
    // 2 MiB of lines: the first 1 MiB is in an earlier piece, the next
    // 400 KiB or so were not kept, and the file holds the rest, of which
    // memory kept the last 100 KiB or so.
    let mut all = Vec::new();
    let mut n = 0;
    while all.len() < 2 * 1024 * 1024 {
        n += 1;
        all.extend_from_slice(format!("{n:07} compiling module::path::item\r\n").as_bytes());
    }
    let line_after = |at: usize| at + all[at..].iter().position(|&b| b == b'\n').unwrap() + 1;
    let (piece_end, origin, start) = (line_after(1 << 20), line_after((1 << 20) + 400 * 1024), line_after(all.len() - 100 * 1024));
    let file = |from: usize, end: usize| {
        let mut file = b"BTHIST1\n".to_vec();
        file.extend_from_slice(&(from as u64).to_le_bytes());
        file.extend_from_slice(&all[from..end]);
        file
    };
    let piece = format!("open-bbbb2222.0-{piece_end}.log");
    std::fs::write(dir.join("history").join(&piece), file(0, piece_end)).unwrap();
    std::fs::write(dir.join("history").join("open-bbbb2222.log"), file(origin, all.len())).unwrap();
    std::fs::write(
        dir.join("sessions.index.json"),
        format!(
            r#"{{"version":{},"migrated_from":null,"sessions":[{{"id":"bbbb2222","name":"shell-1","user_name":null,"cwd":null,"created_at":null,"alive":false,"history":{{"file":"open-bbbb2222.log","from":{origin},"start":{start},"end":{},"earlier":[{{"file":"{piece}","from":0,"end":{piece_end}}}]}}}}],"past_sessions":[]}}"#,
            browser_terminal::split::FORMAT,
            all.len()
        ),
    )
    .unwrap();
    let _product = started(&dir, port);

    let history = |before: usize| get(port, &format!("/sessions/bbbb2222/history?before={before}"), Some(TOKEN)).expect("an answer");
    let from_of = |answer: &Answer| answer.header("X-BT-History-From").expect("where the part begins").parse::<usize>().unwrap();
    // What the file holds, down to its first byte: there is more.
    let mut before = start;
    while before > origin {
        let answer = history(before);
        let from = from_of(&answer);
        assert!(answer.status == 200 && answer.header("X-BT-History-Gap").is_none() && answer.body == all[from..before], "{}", answer.head);
        assert_eq!(answer.header("X-BT-History-More").as_deref(), Some("1"));
        before = from;
    }
    assert_eq!(before, origin);
    // The stretch that was not kept: its range, and no bytes.
    let answer = history(before);
    assert_eq!((answer.status, answer.body.len(), from_of(&answer)), (200, 0, piece_end), "{}", answer.head);
    assert_eq!(answer.header("X-BT-History-Gap"), Some(format!("{piece_end}-{origin}")));
    assert_eq!(answer.header("X-BT-History-More").as_deref(), Some("1"));
    // What lies in front of it, down to the first byte of the history.
    before = piece_end;
    while before > 0 {
        let answer = history(before);
        let from = from_of(&answer);
        assert!(answer.status == 200 && answer.header("X-BT-History-Gap").is_none() && answer.body == all[from..before], "{}", answer.head);
        assert_eq!(answer.header("X-BT-History-More").as_deref(), Some(if from > 0 { "1" } else { "0" }));
        before = from;
    }
    assert_eq!(history(0).status, 410);
    // A place inside the stretch: what was not kept from there down.
    let inside = line_after(piece_end + 1000);
    let answer = history(inside);
    assert_eq!((answer.status, answer.body.len(), answer.header("X-BT-History-Gap")), (200, 0, Some(format!("{piece_end}-{inside}"))));
}

/// The whole history as a text file: every line of the 3 MiB, without
/// the colours, under the tab's name — streamed, and a megabyte of it is
/// not what memory keeps.
#[test]
fn the_whole_history_is_downloaded_as_plain_text_under_the_tabs_name() {
    let (_product, port, all, _) = product_with_a_long_history("text", "ビルド 1");
    let answer = get(port, &format!("/sessions/aaaa1111/history.txt?token={TOKEN}"), None).expect("an answer");
    assert_eq!(answer.status, 200, "{}", answer.head);
    assert_eq!(answer.header("Content-Type").as_deref(), Some("text/plain; charset=utf-8"));
    assert_eq!(
        answer.header("Content-Disposition").as_deref(),
        Some("attachment; filename=\"___-1-history.txt\"; filename*=UTF-8''%E3%83%93%E3%83%AB%E3%83%89-1-history.txt")
    );
    assert!(answer.header("Content-Length").is_none(), "the answer is not made before it is sent: {}", answer.head);
    let text = String::from_utf8(answer.body).expect("UTF-8");
    let lines = all.iter().filter(|&&b| b == b'\n').count();
    let mut expected = String::with_capacity(all.len());
    for n in 1..=lines {
        expected.push_str(&format!("{n:07} compiling module::path::item\n"));
    }
    assert!(text.starts_with(&expected), "{} bytes of text, {} expected; it begins {:?}", text.len(), expected.len(), &text[..80.min(text.len())]);
    // What follows is what the restore put behind the history: its marker.
    let rest = &text[expected.len()..];
    assert!(rest.len() < 400 && !rest.contains('\x1b'), "{rest:?}");

    assert_eq!(get(port, "/sessions/nobody00/history.txt", Some(TOKEN)).unwrap().status, 404);
    assert_eq!(get(port, "/sessions/aaaa1111/history.txt", None).unwrap().status, 401);
}

/// The end of the history as text (`?tail=<bytes>`; Issue #183): no more
/// than was asked for, from the start of a line, and the answer says
/// whether there was more in front of it.
#[test]
fn the_end_of_the_history_is_given_as_text_from_the_start_of_a_line() {
    let (_product, port, _all, _) = product_with_a_long_history("tail", "shell-1");
    let text_of = |query: &str| {
        let answer = get(port, &format!("/sessions/aaaa1111/history.txt?{query}token={TOKEN}"), None).expect("an answer");
        assert_eq!(answer.status, 200, "{query}: {}", answer.head);
        assert_eq!(answer.header("Content-Type").as_deref(), Some("text/plain; charset=utf-8"));
        let cut = answer.header("X-BT-History-Cut");
        let saved = answer.header("Content-Disposition");
        (String::from_utf8(answer.body).expect("UTF-8"), cut, saved)
    };
    let (whole, cut, saved) = text_of("");
    assert!(cut.is_none() && saved.is_some(), "the whole history is a file to save, as it was");
    // The last 4096 bytes: less than that, by less than a line.
    let (tail, cut, saved) = text_of("tail=4096&");
    assert_eq!(cut.as_deref(), Some("1"));
    assert!(saved.is_none(), "the end of a history is read by the page, not saved: {saved:?}");
    assert!(tail.len() <= 4096 && tail.len() > 4096 - 80, "{} bytes", tail.len());
    assert!(whole.ends_with(&tail), "{:?}", &tail[..80]);
    assert_eq!(whole.as_bytes()[whole.len() - tail.len() - 1], b'\n', "it begins where a line begins");
    assert!(tail.starts_with(|c: char| c.is_ascii_digit()), "{:?}", &tail[..40]);
    // More than there is (the most that is given is 4 MiB): all of it, and it is not cut.
    let (tail, cut, _) = text_of("tail=999999999&");
    assert_eq!(cut.as_deref(), Some("0"));
    assert_eq!(tail.len(), whole.len());
    assert!(tail == whole);
    // What is not a number of bytes.
    for query in ["tail=abc&", "tail=&", "tail=-1&", "tail=0&"] {
        let answer = get(port, &format!("/sessions/aaaa1111/history.txt?{query}token={TOKEN}"), None).expect("an answer");
        assert_eq!(answer.status, 400, "{query}");
    }
    assert_eq!(get(port, "/sessions/nobody00/history.txt?tail=100", Some(TOKEN)).unwrap().status, 404);
    assert_eq!(get(port, "/sessions/aaaa1111/history.txt?tail=100", None).unwrap().status, 401);
}
