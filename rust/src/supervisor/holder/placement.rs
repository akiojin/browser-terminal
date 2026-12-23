//! Immutable published binaries. A durable reservation spans the relay,
//! the lifetime of a seat, and the final acknowledgement by a later host.
use super::*;

pub(super) fn confirmed() -> io::Result<(PathBuf, selection::Slot)> {
    let (root, slot) =
        install::current_install().ok_or_else(|| io::Error::other("not installed"))?;
    let root = root.canonicalize()?;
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
fn directory(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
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
    let probe = std::process::Command::new(&target).arg(PROBE).output()?;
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
pub(super) fn launch(
    root: &Path,
    dir: &Path,
    area: &Path,
    seat: &str,
    birth: Uuid,
) -> io::Result<()> {
    let _guard = guard(root)?;
    let (install, slot) = confirmed()?;
    require(install == root, "install changed")?;
    require(!dir.try_exists()?, "seat already reserved")?;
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
        slot: slot.name().into(),
        launcher: install::LaunchInfo::from_env().map(|i| i.launcher_version),
        digest,
        version: build::version().into(),
        protocol: PROTOCOL,
        args: vec![RUN.into()],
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
    match spawn::start_successor(&exe, &spec, &dir.join("relay")) {
        Ok(result) => save(&path, &result),
        Err(e) => {
            save(&path, &json!({"error":e.to_string()}))?;
            Err(io::Error::other(e.to_string()))
        }
    }
}

pub(super) fn release(root: &Path, dir: &Path, intent: &Intent) -> io::Result<()> {
    let _guard = guard(root)?;
    let parent = root.join("holders").join(&intent.digest);
    let lease = parent.join(&intent.birth);
    require(load::<PathBuf>(&lease)? == dir, "wrong reservation")?;
    // An unreadable directory is not evidence that this was the last
    // reservation. Keep our lease until removal succeeds so a transient
    // sharing violation can be retried from the durable final receipt.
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
        fs::remove_file(exe)?;
    }
    fs::remove_file(lease)?;
    if last {
        fs::remove_dir(parent)?;
    }
    for name in [
        "secret",
        "generation",
        "startup",
        "finished",
        "result",
        "intent",
    ] {
        fs::remove_file(dir.join(name))?;
    }
    fs::remove_dir(dir)?;
    let state = dir.parent().unwrap();
    if fs::read_dir(state)?.next().is_none() {
        fs::remove_dir(state)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
                slot: "a".into(),
                launcher: None,
                digest: digest.clone(),
                version: build::version().into(),
                protocol: PROTOCOL,
                args: vec![RUN.into()],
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
        finish(&first);
        release(&root, &first, &one).unwrap();
        assert!(exe.is_file() && parent.join(&two.birth).is_file());
        finish(&second);
        fs::write(&exe, b"unexpected").unwrap();
        assert!(release(&root, &second, &two).is_err());
        assert!(parent.join(&two.birth).is_file() && second.join("finished").is_file());
        fs::copy(&source, &exe).unwrap();
        release(&root, &second, &two).unwrap();
        assert!(!parent.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_controller_cannot_operate_without_the_writer() {
        assert!(Controller::new(&Writer::default()).is_err());
    }
}
