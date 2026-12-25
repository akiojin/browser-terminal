//! Immutable published binaries. A durable reservation spans the relay,
//! the lifetime of a seat, and the final acknowledgement by a later host.
use super::*;

pub(super) fn own_install() -> io::Result<(PathBuf, selection::Slot)> {
    let (root, slot) =
        install::current_install().ok_or_else(|| io::Error::other("not installed"))?;
    Ok((root.canonicalize()?, slot))
}
pub(super) fn confirmed() -> io::Result<(PathBuf, selection::Slot)> {
    let (root, slot) = own_install()?;
    require(
        selection::read(&root).is_ok_and(|s| s.confirmed() == slot),
        "not the confirmed product",
    )?;
    Ok((root, slot))
}
fn hash(path: &Path) -> io::Result<String> {
    require(path.symlink_metadata()?.is_file(), "not a regular file")?;
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}
pub(super) fn directory(dir: &Path) -> io::Result<()> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        let mut builder = builder;
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
        builder
    };
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            require(dir.symlink_metadata()?.is_dir(), "invalid holder directory")
        }
        Err(e) => Err(e),
    }
}
fn guard(root: &Path) -> io::Result<File> {
    let update = root.join(UPDATE_DIR);
    directory(&update)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(update.join(permit::SELECTION_LOCK))?;
    lock.lock()?;
    Ok(lock)
}
fn publish(source: &Path, parent: &Path, digest: &str) -> io::Result<PathBuf> {
    let target = parent.join(layout::PRODUCT_FILE);
    if !target.try_exists()? {
        let tmp = parent.join(Uuid::new_v4().to_string());
        let published = (|| {
            fs::copy(source, &tmp)?;
            require(hash(&tmp)? == digest, "source changed during copy")?;
            fs::hard_link(&tmp, &target)
        })();
        let _ = fs::remove_file(tmp);
        published?;
    }
    require(hash(&target)? == digest, "holder digest mismatch")?;
    // (Another terminal that is being started has the copy open for a moment,
    // as its child inherits what was open. Some systems do not run it then.)
    let until = Instant::now() + Duration::from_secs(2);
    let probe = loop {
        let probe = std::process::Command::new(&target).arg(PROBE).output();
        let busy = matches!(&probe, Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy);
        if !busy || Instant::now() > until {
            break probe?;
        }
        thread::sleep(Duration::from_millis(10));
    };
    require(
        probe.status.success()
            && String::from_utf8_lossy(&probe.stdout).trim()
                == format!("{} {PROTOCOL}", build::version()),
        "holder compatibility mismatch",
    )?;
    Ok(target)
}
pub(super) fn verify_launch(intent: &Intent, exe: &Path) -> io::Result<()> {
    let parent = exe
        .parent()
        .ok_or_else(|| io::Error::other("missing holder directory"))?;
    require(
        parent.ends_with(Path::new("holders").join(&intent.digest))
            && exe.file_name() == Some(layout::PRODUCT_FILE.as_ref())
            && build::version() == intent.version
            && hash(exe)? == intent.digest
            && load::<PathBuf>(&parent.join(&intent.birth))?
                == env::current_dir()?.canonicalize()?,
        "invalid holder launch",
    )
}
pub(super) fn free(dir: &Path, area: &Path, seat: &str) -> io::Result<()> {
    require(
        !dir.try_exists()? && !receipt(area, seat).try_exists()?,
        "seat already reserved",
    )
}
/// `open`: asked when it is this one's turn, which can take long.
pub(super) fn launch(
    open: &impl Fn() -> bool,
    root: &Path,
    dir: &Path,
    area: &Path,
    seat: &str,
    birth: Uuid,
) -> io::Result<()> {
    let _guard = guard(root)?;
    require(open(), CLOSING)?;
    let (install, slot) = confirmed()?;
    require(install == root, "install changed")?;
    free(dir, area, seat)?;
    let exe = env::current_exe()?;
    let digest = hash(&exe)?;
    let holders = root.join("holders");
    directory(&holders)?;
    let parent = holders.join(&digest);
    directory(&parent)?;
    let birth = birth.to_string();
    let reservation = parent.join(&birth);
    require(!reservation.try_exists()?, "duplicate PTY birth")?;
    let program = publish(&exe, &parent, &digest)?;
    let state = area.join(super::super::STATE);
    directory(&state)?;
    // An empty or incomplete reservation also prevents a second launch.
    fs::create_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let intent = Intent {
        area: area.to_owned(),
        seat: seat.to_string(),
        birth: birth.clone(),
        host: ProcessId::current(),
        boot: super::super::identity::boot()?,
        slot: slot.name().into(),
        launcher: install::LaunchInfo::from_env().map(|i| i.launcher_version),
        digest,
        version: build::version().into(),
        protocol: PROTOCOL,
        args: vec![RUN.into()],
        watch_login: super::super::watches_login(),
    };
    save(&dir.join("intent"), &intent)?;
    save(&dir.join("secret"), &Uuid::new_v4().to_string())?;
    save(&reservation, &dir)?;
    let spec = spawn::Spec {
        program: program
            .to_str()
            .ok_or_else(|| io::Error::other("invalid holder path"))?
            .to_owned(),
        args: intent.args,
        env: env::vars_os()
            .filter_map(|(k, v)| {
                let key = k.to_str()?;
                matches!(
                    key.to_ascii_uppercase().as_str(),
                    "PATH"
                        | "SYSTEMROOT"
                        | "WINDIR"
                        | "TEMP"
                        | "TMP"
                        | "TMPDIR"
                        | "LANG"
                        | "USERPROFILE"
                        | "COMSPEC"
                        | "HOME"
                )
                .then(|| (key.to_owned(), v.to_string_lossy().into_owned()))
            })
            .collect(),
        current_dir: dir
            .to_str()
            .ok_or_else(|| io::Error::other("invalid seat path"))?
            .to_owned(),
    };
    let path = dir.join("result");
    #[cfg(all(feature = "supervisor-lab", debug_assertions))]
    fixture::slow(area, "slow-launch");
    match spawn::start_successor(&exe, &spec, &dir.join("relay")) {
        Ok(result) => save(&path, &result),
        Err(e) => {
            save(&path, &json!({"error":e.to_string()}))?;
            Err(io::Error::other(e.to_string()))
        }
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_REMOVE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// How long whoever has a file open is waited for.
const RELEASED: Duration = Duration::from_secs(2);

// Windows can still deny delete sharing just after process exit. Retry
// only the blocked operation, never replay Stop or the whole release.
fn remove_released<'a>(path: &'a Path, remove: fn(&'a Path) -> io::Result<()>) -> io::Result<()> {
    remove_until(path, remove, Instant::now() + RELEASED)
}
/// Tried once at least.
#[cfg_attr(not(windows), allow(unused_variables))]
fn remove_until<'a>(path: &'a Path, remove: fn(&'a Path) -> io::Result<()>, until: Instant) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_REMOVE.with(|p| p.borrow().as_deref() == Some(path)) {
        return Err(io::Error::other("injected removal failure"));
    }
    let result = remove(path);
    #[cfg(windows)]
    let result = {
        use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
        let mut result = result;
        while result
            .as_ref()
            .is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
            && Instant::now() < until
        {
            thread::sleep(Duration::from_millis(25));
            result = remove(path);
        }
        result
    };
    result.map_err(|e| io::Error::new(e.kind(), format!("removing {}: {e}", path.display())))
}

// Keep the final acknowledgement outside both directories being removed.
// Only a verified shutdown and reservation may create this record. It
// fences reuse of this seat until the very last removal succeeds.
const RECEIPT: &str = ".pty-supervisor-release-";
fn receipt(area: &Path, seat: &str) -> PathBuf {
    area.join(format!("{RECEIPT}{seat}"))
}
/// The seats whose removal was interrupted.
pub(super) fn receipts(area: &Path) -> io::Result<Vec<String>> {
    let mut seats = vec![];
    for entry in fs::read_dir(area)? {
        let name = entry?.file_name();
        if let Some(seat) = name.to_str().and_then(|n| n.strip_prefix(RECEIPT)) {
            if seat_dir(area, seat).is_ok() {
                seats.push(seat.to_owned());
            }
        }
    }
    Ok(seats)
}

pub(super) fn resume(
    root: &Path,
    area: &Path,
    seat: &str,
    birth: Option<&str>,
) -> io::Result<Option<Status>> {
    let path = receipt(area, seat);
    if !path.try_exists()? {
        return Ok(None);
    }
    let _guard = guard(root)?;
    let (install, intent, done): (PathBuf, Intent, Status) = load(&path)?;
    let dir = seat_dir(area, seat)?;
    intent.check(&dir)?;
    require(
        install == root
            && done.birth == intent.birth
            && birth.is_none_or(|birth| birth == intent.birth)
            && done.exited,
        "wrong release receipt",
    )?;
    finish_release(root, &dir, &intent, &path)?;
    Ok(Some(done))
}

pub(super) fn release(root: &Path, dir: &Path, intent: &Intent, done: &Status) -> io::Result<()> {
    let _guard = guard(root)?;
    let parent = root.join("holders").join(&intent.digest);
    let lease = parent.join(&intent.birth);
    require(load::<PathBuf>(&lease)? == dir, "wrong reservation")?;
    let path = receipt(&intent.area, &intent.seat);
    require(!path.try_exists()?, "release already pending")?;
    say_login_end(dir, intent);
    save(&path, &(root, intent, done))?;
    finish_release(root, dir, intent, &path)
}

/// Nobody reads it after this: the folder goes.
fn say_login_end(dir: &Path, intent: &Intent) {
    if let Ok(note) = load::<Note>(&dir.join(LOGIN_END)) {
        match note {
            Note::Ended { how, reaped: true } => {
                crate::log_info!("terminal {}: ended with its login ({how})", intent.seat)
            }
            Note::Ended { how, reaped: false } => {
                crate::log_warn!("terminal {}: its login ended ({how}), its program not in time", intent.seat)
            }
            Note::Lost(why) => {
                crate::log_warn!("terminal {}: the end of its login was not watched to the end: {why}", intent.seat)
            }
        }
    }
}

/// Of a seat whose holder is gone, or never came, and of which nothing runs:
/// the caller has made sure of that.
pub(super) fn abandon(
    root: &Path,
    dir: &Path,
    intent: &Intent,
    holder: ProcessId,
    shell: ProcessId,
) -> io::Result<()> {
    let _guard = guard(root)?;
    say_login_end(dir, intent);
    let path = receipt(&intent.area, &intent.seat);
    let done = Status {
        holder,
        shell,
        birth: intent.birth.clone(),
        bytes: 0,
        ready: None,
        exited: true,
    };
    save(&path, &(root, intent, done))?;
    #[cfg(unix)]
    {
        let birth = Uuid::parse_str(&intent.birth).map_err(io::Error::other)?;
        transport::cleanup(Endpoint::Seat(birth));
        transport::cleanup(Endpoint::Output(birth));
        transport::cleanup(Endpoint::Typing(birth));
    }
    finish_release(root, dir, intent, &path)
}

/// Not while a seat is being made in it.
pub(super) fn tidy(root: &Path, state: &Path) {
    if let Ok(_guard) = guard(root) {
        let _ = remove_if_empty(state);
    }
}

/// Whoever looks into a folder with the Finder or the Explorer leaves files
/// there. They are not what keeps it.
///
/// A link is not followed: what is behind it is somebody's (BT-001 FR-17).
pub(in super::super) fn forget_visitors(dir: &Path) {
    if !dir.symlink_metadata().is_ok_and(|there| there.is_dir()) {
        return;
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if visitor(&entry.file_name().to_string_lossy()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub(super) fn visitor(name: &str) -> bool {
    [".DS_Store", "Thumbs.db", "desktop.ini"].contains(&name) || name.starts_with("._")
}

/// Files that bt does not know hold up nothing, and are not bt's to remove.
fn put_aside(dir: &Path, intent: &Intent) -> io::Result<()> {
    if fs::read_dir(dir)?.next().is_some() {
        let name = format!("{}-other-files-{}", super::super::STATE, intent.birth);
        let to = intent.area.join(name);
        fs::rename(dir, &to)?;
        crate::log_warn!(
            "terminal {}: files that are not of it were put into {}",
            intent.seat,
            to.display()
        );
    }
    Ok(())
}

fn remove_if_empty(dir: &Path) -> io::Result<()> {
    forget_visitors(dir);
    if dir.try_exists()? && fs::read_dir(dir)?.next().transpose()?.is_none() {
        remove_released(dir, fs::remove_dir)?;
    }
    Ok(())
}

/// What was recorded of a start of which nothing is left: the states of its
/// terminal, which hold what its screen showed, and its recovery record. The
/// newest were written a moment ago, and on Windows another program (a virus
/// scanner) may have one open just then: nobody comes back for it before the
/// next host. An error: the record is still there, as far as can be told.
pub(in super::super) fn forget_records(records: &Path, birth: Uuid) -> io::Result<()> {
    let until = Instant::now() + RELEASED;
    let stays = |e| crate::log_warn!("what was recorded of a terminal stays for now: {e}");
    let (prefix, record) = (format!("{birth}."), format!("{birth}.json"));
    let names = fs::read_dir(records).into_iter().flatten().flatten().map(|entry| entry.file_name());
    // (All of them first: the directory changes below.)
    let names: Vec<_> = names.filter(|name| name.to_str().is_some_and(|n| n.starts_with(&prefix) && n != record)).collect();
    for name in names {
        let _ = missing_is_fine(remove_until(&records.join(name), fs::remove_file, until)).map_err(stays);
    }
    let done = missing_is_fine(remove_until(&records.join(record), fs::remove_file, until));
    forget_visitors(records);
    // (Not where there is anything of another start.)
    if fs::read_dir(records).is_ok_and(|mut left| left.next().is_none()) {
        let removed = missing_is_fine(remove_until(records, fs::remove_dir, until));
        let _ = removed.or_else(|e| if e.kind() == io::ErrorKind::DirectoryNotEmpty { Ok(()) } else { Err(e) }).map_err(stays);
    }
    done
}
fn missing_is_fine(removed: io::Result<()>) -> io::Result<()> {
    removed.or_else(|e| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
}

/// What a seat's folder holds beside the unsaved output, in the order in which
/// it goes.
const FILES: [&str; 12] = [
    "secret",
    "generation",
    "startup",
    NOT_STARTED,
    LOGIN_END,
    left::SHELL,
    left::LOCK,
    left::ANSWERED,
    left::RUNNING,
    "finished",
    "result",
    "intent",
];
/// What a writer that ended in the middle of its work left in a seat's folder:
/// a file before it got its name, or the errand of the mediator.
pub(super) fn cut_off(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = vec![];
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let text = name.to_string_lossy();
        let relay = |name: &str| ["relay", "relay.result"].contains(&name);
        if match text.split_once(".tmp.") {
            Some((of, _)) => FILES.contains(&of) || relay(of),
            None => relay(&text),
        } {
            found.push(dir.join(name));
        }
    }
    Ok(found)
}

fn finish_release(root: &Path, dir: &Path, intent: &Intent, path: &Path) -> io::Result<()> {
    let parent = root.join("holders").join(&intent.digest);
    let lease = parent.join(&intent.birth);
    if lease.try_exists()? {
        require(load::<PathBuf>(&lease)? == dir, "wrong reservation")?;
        // While interrupted another seat may have acquired or released
        // the same copy. Re-evaluate only while we still own a lease.
        forget_visitors(&parent);
        let exe = parent.join(layout::PRODUCT_FILE);
        let mut last = true;
        for entry in fs::read_dir(&parent)? {
            let path = entry?.path();
            if path != lease && path != exe {
                last = false;
                break;
            }
        }
        if last && exe.try_exists()? {
            require(hash(&exe)? == intent.digest, "holder digest changed")?;
            remove_released(&exe, fs::remove_file)?;
        }
        remove_released(&lease, fs::remove_file)?;
    }
    remove_if_empty(&parent)?;
    for name in FILES {
        let entry = dir.join(name);
        if entry.try_exists()? {
            remove_released(&entry, fs::remove_file)?;
        }
    }
    crate::update::build::die_at("clear:half");
    // The holder is gone, and with it whatever these were kept for.
    let output = dir.join(super::files::DIR);
    if output.try_exists()? {
        remove_released(&output, fs::remove_dir_all)?;
    }
    if dir.try_exists()? {
        for entry in cut_off(dir)? {
            remove_released(&entry, fs::remove_file)?;
        }
        forget_visitors(dir);
        put_aside(dir, intent)?;
    }
    if dir.try_exists()? {
        remove_released(dir, fs::remove_dir)?;
    }
    remove_if_empty(dir.parent().unwrap())?;
    remove_released(path, fs::remove_file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn release_waits_for_a_windows_handle_that_denies_deletion() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let path = env::temp_dir().join(Uuid::new_v4().to_string());
        fs::write(&path, b"busy").unwrap();
        let handle = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();
        assert_eq!(fs::remove_file(&path).unwrap_err().raw_os_error(), Some(32));
        let closer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(handle);
        });
        remove_released(&path, fs::remove_file).unwrap();
        closer.join().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn what_was_recorded_of_a_start_goes_and_that_of_another_stays() {
        let root = env::temp_dir().join(Uuid::new_v4().to_string());
        let records = root.join("records");
        let (over, other) = (Uuid::new_v4(), Uuid::new_v4());
        forget_records(&records, over).unwrap(); // (there never was one)
        fs::create_dir_all(&records).unwrap();
        for name in ["json", "tmp", "7-9.state", "7-9.state.tmp"] {
            fs::write(records.join(format!("{over}.{name}")), b"").unwrap();
        }
        let its = records.join(format!("{other}.json"));
        fs::write(&its, b"").unwrap();
        // Another program has the state open, and lets nobody remove it.
        #[cfg(windows)]
        let closer = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
            let path = records.join(format!("{over}.7-9.state"));
            let held = File::options().read(true).share_mode(FILE_SHARE_READ).open(path).unwrap();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                drop(held);
            })
        };
        forget_records(&records, over).unwrap();
        #[cfg(windows)]
        closer.join().unwrap();
        let left: Vec<_> = fs::read_dir(&records).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(left, [its]);
        forget_records(&records, other).unwrap();
        assert!(!records.exists());
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn only_a_record_that_stays_is_an_error() {
        let records = env::temp_dir().join(Uuid::new_v4().to_string());
        let birth = Uuid::new_v4();
        let of = |name| records.join(format!("{birth}.{name}"));
        for (stays, goes) in [("json", "7-9.state"), ("7-9.state", "json")] {
            fs::create_dir_all(&records).unwrap();
            fs::write(of(stays), b"").unwrap();
            fs::write(of(goes), b"").unwrap();
            FAIL_REMOVE.set(Some(of(stays)));
            assert_eq!(forget_records(&records, birth).is_err(), stays == "json");
            FAIL_REMOVE.set(None);
            assert_eq!((of(stays).exists(), of(goes).exists()), (true, false));
            forget_records(&records, birth).unwrap();
            assert!(!records.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_removed_behind_a_link() {
        let root = env::temp_dir().join(Uuid::new_v4().to_string());
        let (theirs, link) = (root.join("photos"), root.join("records"));
        fs::create_dir_all(&theirs).unwrap();
        fs::write(theirs.join("._photo.jpg"), b"").unwrap();
        std::os::unix::fs::symlink(&theirs, &link).unwrap();
        forget_visitors(&link);
        assert!(theirs.join("._photo.jpg").exists());
        forget_visitors(&theirs);
        assert!(!theirs.join("._photo.jpg").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unverified_existing_copy_is_never_run_or_replaced() {
        let parent = env::temp_dir().join(Uuid::new_v4().to_string());
        directory(&parent).unwrap();
        let source = parent.join("source");
        fs::write(&source, b"confirmed").unwrap();
        let target = parent.join(layout::PRODUCT_FILE);
        fs::write(&target, b"unexpected").unwrap();
        assert_eq!(
            publish(&source, &parent, &hash(&source).unwrap())
                .unwrap_err()
                .to_string(),
            "holder digest mismatch"
        );
        assert_eq!(fs::read(&target).unwrap(), b"unexpected");
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn an_unstarted_reservation_keeps_the_binary_and_a_failed_release_can_retry() {
        let root = env::temp_dir().join(Uuid::new_v4().to_string());
        directory(&root).unwrap();
        let source = root.join("source");
        fs::write(&source, b"original").unwrap();
        let digest = hash(&source).unwrap();
        let parent = root.join("holders").join(&digest);
        fs::create_dir_all(&parent).unwrap();
        let exe = parent.join(layout::PRODUCT_FILE);
        fs::copy(&source, &exe).unwrap();
        let reserve = |seat: &str| {
            let dir = seat_dir(&root, seat).unwrap();
            fs::create_dir_all(&dir).unwrap();
            let intent = Intent {
                area: root.clone(),
                seat: seat.into(),
                birth: Uuid::new_v4().to_string(),
                host: ProcessId::current(),
                boot: [0; 16],
                slot: "a".into(),
                launcher: None,
                digest: digest.clone(),
                version: build::version().into(),
                protocol: PROTOCOL,
                args: vec![RUN.into()],
                watch_login: false,
            };
            save(&parent.join(&intent.birth), &dir).unwrap();
            (dir, intent)
        };
        let (first, one) = reserve("00000001");
        let (second, two) = reserve("00000002");
        let finish = |dir: &Path| {
            for name in [
                "secret",
                "generation",
                "startup",
                "finished",
                "result",
                "intent",
            ] {
                fs::write(dir.join(name), []).unwrap();
            }
        };
        let done = |intent: &Intent| Status {
            holder: intent.host,
            shell: intent.host,
            birth: intent.birth.clone(),
            bytes: 0,
            ready: None,
            exited: true,
        };
        finish(&first);
        release(&root, &first, &one, &done(&one)).unwrap();
        assert!(exe.is_file() && parent.join(&two.birth).is_file());
        finish(&second);
        fs::write(&exe, b"unexpected").unwrap();
        assert!(release(&root, &second, &two, &done(&two)).is_err());
        assert!(parent.join(&two.birth).is_file() && second.join("finished").is_file());
        fs::copy(&source, &exe).unwrap();
        // Another seat can reserve this copy before the retry. Even
        // if it finishes first, the pending lease still protects it.
        let (third, three) = reserve("00000003");
        finish(&third);
        FAIL_REMOVE.with(|p| p.replace(Some(parent.join(&two.birth))));
        assert!(resume(&root, &root, &two.seat, Some(&two.birth)).is_err());
        FAIL_REMOVE.with(|p| p.replace(None));
        assert!(exe.is_file());
        release(&root, &third, &three, &done(&three)).unwrap();
        assert!(exe.is_file());
        assert!(resume(&root, &root, &two.seat, Some(&two.birth))
            .unwrap()
            .is_some());
        assert!(!parent.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stop_resumes_after_every_interrupted_removal() {
        let mut failures = Vec::new();
        for step in [
            "output",
            "secret",
            "generation",
            "startup",
            LOGIN_END,
            left::SHELL,
            left::LOCK,
            left::ANSWERED,
            left::RUNNING,
            "finished",
            "result",
            "intent",
            "seat",
            "state",
            "binary",
            "lease",
            "digest",
            "receipt",
        ] {
            let root = env::temp_dir().join(Uuid::new_v4().to_string());
            let seat = "a1000001";
            let dir = seat_dir(&root, seat).unwrap();
            fs::create_dir_all(&dir).unwrap();
            let binary = root.join("source");
            fs::write(&binary, b"confirmed").unwrap();
            let digest = hash(&binary).unwrap();
            let parent = root.join("holders").join(&digest);
            fs::create_dir_all(&parent).unwrap();
            let exe = parent.join(layout::PRODUCT_FILE);
            fs::copy(&binary, &exe).unwrap();
            let birth = Uuid::new_v4().to_string();
            let lease = parent.join(&birth);
            save(&lease, &dir).unwrap();
            let dead = ProcessId {
                pid: u32::MAX,
                created: 1,
            };
            save(
                &dir.join("intent"),
                &Intent {
                    area: root.clone(),
                    seat: seat.into(),
                    birth: birth.clone(),
                    host: dead,
                    boot: [0; 16],
                    slot: "a".into(),
                    launcher: None,
                    digest,
                    version: build::version().into(),
                    protocol: PROTOCOL,
                    args: vec![RUN.into()],
                    watch_login: false,
                },
            )
            .unwrap();
            save(
                &dir.join("result"),
                &spawn::RelayResult {
                    mediator: dead,
                    started: Some(dead),
                    error: None,
                },
            )
            .unwrap();
            save(
                &dir.join("finished"),
                &Status {
                    holder: dead,
                    shell: dead,
                    birth: birth.clone(),
                    bytes: 123,
                    ready: None,
                    exited: true,
                },
            )
            .unwrap();
            for name in ["secret", "generation", "startup", LOGIN_END, left::SHELL, left::LOCK, left::ANSWERED, left::RUNNING] {
                fs::write(dir.join(name), []).unwrap();
            }
            for name in ["relay", "relay.result", "result.tmp.77", "relay.tmp.8"] {
                fs::write(dir.join(name), b"half").unwrap();
            }
            let state = dir.parent().unwrap();
            for place in [&dir, state, &parent] {
                fs::write(place.join(".DS_Store"), b"the Finder's").unwrap();
            }
            let other = step == "secret";
            if other {
                fs::write(dir.join("notes.txt"), b"somebody's").unwrap();
            }
            fs::create_dir(dir.join(super::super::files::DIR)).unwrap();
            fs::write(dir.join(super::super::files::DIR).join("0"), b"unsaved").unwrap();
            let target = match step {
                "binary" => exe,
                "lease" => lease,
                "digest" => parent.clone(),
                "seat" => dir.clone(),
                "state" => dir.parent().unwrap().to_owned(),
                "receipt" => receipt(&root, seat),
                name => dir.join(name),
            };
            let stop = |id: &str| {
                let writer = Writer::default();
                // The one before it is gone. But a program that another test
                // starts just now has its lock too, until it is itself.
                let until = Instant::now() + Duration::from_secs(10);
                while let Err(why) = writer.acquire(&root) {
                    assert!(Instant::now() < until, "{why}");
                    thread::sleep(Duration::from_millis(5));
                }
                let epoch = writer.ownership.write().unwrap().current().unwrap();
                Controller {
                    epoch,
                    writer: &writer,
                    area: &root,
                    install: root.clone(),
                }
                .stop(seat, id)
            };
            FAIL_REMOVE.with(|p| p.replace(Some(target)));
            assert_eq!(
                stop(&birth).unwrap_err().to_string(),
                "injected removal failure",
                "{step}"
            );
            FAIL_REMOVE.with(|p| p.replace(None));
            assert!(stop(&Uuid::new_v4().to_string()).is_err());
            match stop(&birth) {
                Ok(done) => {
                    assert!(!receipt(&root, seat).exists());
                    assert_eq!(done.bytes, 123);
                    assert_eq!(done.birth, birth);
                    assert!(!parent.exists() && !dir.parent().unwrap().exists());
                    let aside = root.join(format!("pty-supervisor-other-files-{birth}"));
                    let kept = fs::read(aside.join("notes.txt"));
                    assert_eq!(kept.is_ok_and(|text| text == b"somebody's"), other);
                }
                Err(e) => failures.push(format!("{step}: {e}")),
            }
            fs::remove_dir_all(root).unwrap();
        }
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[test]
    fn the_controller_cannot_operate_without_the_writer() {
        assert!(Controller::new(&Writer::default()).is_err());
        assert!(Controller::take_over(&Writer::default(), &[]).is_err());
    }
}
