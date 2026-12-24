//! BT-011: managed definitions. Only the disk representation contains values.
//! Writes are serialized by the owner of Catalog. Never return parser diagnostics.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Error {
    Invalid,
    Conflict,
    DuplicateName,
    Missing,
    Unavailable,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Variable {
    name: String,
    value: String,
    #[serde(default, deserialize_with = "read_mode")]
    mode: Mode,
    #[serde(default)]
    wsl: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Visible,
    #[default]
    Private,
}

fn read_mode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Mode, D::Error> {
    Ok(if Value::deserialize(d)?.as_str() == Some("visible") {
        Mode::Visible
    } else {
        Mode::Private
    })
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub id: String,
    pub name: String,
    pub launch_revision: String,
    #[serde(default)]
    launch_hash: Option<[u8; 32]>,
    pub program: Option<String>,
    pub args: Option<Vec<String>>,
    pub cwd: Option<String>,
    env: Vec<Variable>,
    pub unset: Vec<String>,
}

fn canonical(name: &str) -> String {
    if cfg!(windows) {
        name.to_uppercase()
    } else {
        name.to_owned()
    }
}

impl Definition {
    // These checksums never leave the protected file. The launch version
    // visible to clients is independently random, even after a manual edit.
    fn launch_hash(&self) -> [u8; 32] {
        digest(
            &serde_json::to_vec(&(
                &self.program,
                &self.args,
                &self.unset,
                self.variables().collect::<Vec<_>>(),
            ))
            .unwrap(),
        )
    }

    fn validate(&self) -> Result<(), Error> {
        if self.id.is_empty()
            || self.launch_revision.is_empty()
            || self.name.trim() != self.name
            || self.name.is_empty()
            || self.name.chars().count() > crate::config::MAX_PROFILE_NAME
            || self.name.chars().any(char::is_control)
            || self.program.is_none() && self.args.is_some()
            || self
                .program
                .iter()
                .chain(&self.cwd)
                .any(|s| s.trim().is_empty() || s.contains('\0'))
            || self.args.iter().flatten().any(|s| s.contains('\0'))
            || self
                .env
                .iter()
                .any(|v| v.value.contains('\0') || v.wsl && v.name.contains([':', '/']))
        {
            return Err(Error::Invalid);
        }
        let mut names = HashSet::new();
        for name in self.env.iter().map(|v| &v.name).chain(&self.unset) {
            let key = canonical(name);
            if key.is_empty()
                || key.contains('=')
                || key.chars().any(char::is_control)
                || key == "TERM"
                || key.starts_with("BROWSER_TERMINAL_")
                || key.starts_with("BT_LAUNCH")
                || !names.insert(key)
            {
                return Err(Error::Invalid);
            }
        }
        Ok(())
    }

    pub fn variables(&self) -> impl Iterator<Item = (&str, &str, bool)> {
        self.env
            .iter()
            .map(|v| (v.name.as_str(), v.value.as_str(), v.wsl))
    }

    fn metadata(&self) -> Value {
        let env: Vec<_> = self
            .env
            .iter()
            .map(|v| json!({"name":v.name,"mode":v.mode,"wsl":v.wsl}))
            .collect();
        json!({"id":self.id,"name":self.name,"launch_revision":self.launch_revision,
               "program":self.program,"args":self.args,"cwd":self.cwd,"env":env,"unset":self.unset})
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    checksum: Option<[u8; 32]>,
    version: u32,
    revision: u64,
    profiles: Vec<Definition>,
    #[serde(default)]
    deleted: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    revision: u64,
    id: Option<String>,
    name: String,
    program: Option<String>,
    args: Option<Vec<String>>,
    cwd: Option<String>,
    env: Vec<Input>,
    unset: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    name: String,
    mode: Mode,
    #[serde(default)]
    wsl: bool,
    #[serde(default)]
    fresh: bool,
    #[serde(default, deserialize_with = "explicit_value")]
    value: Option<String>,
}
fn explicit_value<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

pub struct Catalog {
    path: PathBuf,
    data: File,
    fingerprint: Option<[u8; 32]>,
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

/// The values that are never shown (FR-4), for whoever has to make sure
/// that a text holds none of them (BT-006 FR-34). Unlike [`Catalog::load`]
/// this only reads. No file: no values.
pub fn private_values(path: &Path) -> Result<Vec<String>, Error> {
    let env = Catalog::read(path)?.data.profiles.into_iter().flat_map(|p| p.env);
    Ok(env.filter(|v| v.mode == Mode::Private).map(|v| v.value).collect())
}

impl Catalog {
    // Called by the serving host only, never by a trial candidate.
    pub fn load(path: &Path) -> Result<Self, Error> {
        Self::clean_temp(path)?;
        let mut db = Self::read(path)?;
        if db.fingerprint.is_some() {
            let mut checked = db.data.clone();
            let checksum = checked.checksum.take();
            if checksum != Some(digest(&serde_json::to_vec(&checked).unwrap())) {
                for p in &mut checked.profiles {
                    if p.launch_hash != Some(p.launch_hash()) {
                        p.launch_revision = Uuid::new_v4().to_string();
                    }
                }
                db.publish(checked)?;
            }
        }
        Ok(db)
    }

    fn clean_temp(path: &Path) -> Result<(), Error> {
        let Some(dir) = path.parent() else {
            return Ok(());
        };
        let prefix = format!(
            "{}.tmp.",
            path.file_stem().ok_or(Error::Invalid)?.to_string_lossy()
        );
        for entry in fs::read_dir(dir).map_err(|_| Error::Unavailable)? {
            let entry = entry.map_err(|_| Error::Unavailable)?;
            let name = entry.file_name();
            let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
                continue;
            };
            if Uuid::parse_str(suffix).is_ok() && entry.file_type().is_ok_and(|ty| ty.is_file()) {
                fs::remove_file(entry.path()).map_err(|_| Error::Unavailable)?;
            }
        }
        Ok(())
    }

    fn read(path: &Path) -> Result<Self, Error> {
        let (data, fingerprint) = match fs::read(path) {
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && fs::symlink_metadata(path).is_err() =>
            {
                (
                    File {
                        checksum: None,
                        version: 1,
                        revision: 0,
                        profiles: vec![],
                        deleted: Default::default(),
                    },
                    None,
                )
            }
            Err(_) => return Err(Error::Unavailable),
            Ok(bytes) => {
                let file: File = serde_json::from_slice(&bytes).map_err(|_| Error::Unavailable)?;
                let mut ids = HashSet::new();
                if file.version != 1
                    || file.profiles.iter().any(|p| {
                        p.validate().is_err()
                            || file.deleted.contains_key(&p.id)
                            || !ids.insert(&p.id)
                    })
                {
                    return Err(Error::Unavailable);
                }
                (file, Some(digest(&bytes)))
            }
        };
        Ok(Self {
            path: path.to_owned(),
            data,
            fingerprint,
        })
    }

    pub fn get(&self, id: &str) -> Option<&Definition> {
        self.data.profiles.iter().find(|p| p.id == id)
    }
    pub fn definitions(&self) -> impl Iterator<Item = &Definition> {
        self.data.profiles.iter()
    }
    pub fn deleted_name(&self, id: &str) -> Option<&str> {
        self.data.deleted.get(id).map(String::as_str)
    }
    pub fn list(&self) -> Value {
        json!({"revision":self.data.revision,"profiles":self.definitions().map(Definition::metadata).collect::<Vec<_>>()})
    }
    pub fn reveal(&self, id: &str, name: &str) -> Option<&str> {
        self.get(id)?
            .env
            .iter()
            .find(|v| v.mode == Mode::Visible && v.name == name)
            .map(|v| v.value.as_str())
    }

    // Full replacement. "fresh" explicitly removes an old row and adds a new one.
    pub fn edit(&mut self, body: Value, config: &[&str]) -> Result<String, Error> {
        let edit: Edit = serde_json::from_value(body).map_err(|_| Error::Invalid)?;
        if edit.revision != self.data.revision {
            return Err(Error::Conflict);
        }
        let old = match &edit.id {
            Some(id) => Some(self.get(id).ok_or(Error::Missing)?),
            None => None,
        };
        let id = edit.id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let name = edit.name.trim().to_owned();
        if old.is_none_or(|before| before.name != name)
            && (config.contains(&name.as_str())
                || self.definitions().any(|p| p.id != id && p.name == name))
        {
            return Err(Error::DuplicateName);
        }
        let mut env = vec![];
        for input in edit.env {
            let previous = old
                .and_then(|p| {
                    p.env
                        .iter()
                        .find(|v| canonical(&v.name) == canonical(&input.name))
                })
                .filter(|_| !input.fresh);
            if previous.is_some_and(|v| v.mode == Mode::Private) && input.mode == Mode::Visible {
                return Err(Error::Invalid);
            }
            let value = input
                .value
                .or_else(|| previous.map(|v| v.value.clone()))
                .ok_or(Error::Invalid)?;
            env.push(Variable {
                name: input.name,
                value,
                mode: input.mode,
                wsl: input.wsl,
            });
        }
        let mut p = Definition {
            id: id.clone(),
            name,
            launch_revision: Uuid::new_v4().to_string(),
            launch_hash: None,
            env,
            unset: edit
                .unset
                .unwrap_or_else(|| old.map(|p| p.unset.clone()).unwrap_or_default()),
            program: edit.program,
            args: edit.args,
            cwd: edit.cwd,
        };
        p.validate()?;
        p.env.sort_by(|a, b| a.name.cmp(&b.name));
        p.unset.sort();
        if let Some(o) = old {
            if p.program == o.program
                && p.args == o.args
                && p.unset == o.unset
                && p.variables().eq(o.variables())
            {
                p.launch_revision = o.launch_revision.clone();
            }
        }
        let mut next = self.data.clone();
        if let Some(existing) = next.profiles.iter_mut().find(|d| d.id == id) {
            *existing = p;
        } else {
            next.profiles.push(p);
        }
        self.publish(next)?;
        Ok(id)
    }

    pub fn delete(&mut self, id: &str, revision: u64, referenced: bool) -> Result<(), Error> {
        if revision != self.data.revision {
            return Err(Error::Conflict);
        }
        let old = self.get(id).ok_or(Error::Missing)?;
        let mut next = self.data.clone();
        if referenced {
            next.deleted.insert(old.id.clone(), old.name.clone());
        }
        next.profiles.retain(|p| p.id != id);
        self.publish(next)
    }

    pub fn prune_deleted(&mut self, referenced: impl Fn(&str) -> bool) -> Result<bool, Error> {
        if self.data.deleted.keys().all(|id| referenced(id)) {
            return Ok(false);
        }
        let mut next = self.data.clone();
        next.deleted.retain(|id, _| referenced(id));
        self.publish(next)?;
        Ok(true)
    }

    fn publish(&mut self, mut next: File) -> Result<(), Error> {
        Self::clean_temp(&self.path)?;
        if Self::read(&self.path)?.fingerprint != self.fingerprint {
            return Err(Error::Conflict);
        }
        next.revision = next.revision.checked_add(1).ok_or(Error::Unavailable)?;
        for p in &mut next.profiles {
            p.launch_hash = Some(p.launch_hash());
        }
        next.checksum = None;
        next.checksum = Some(digest(&serde_json::to_vec(&next).unwrap()));
        let bytes = serde_json::to_vec(&next).map_err(|_| Error::Unavailable)?;
        let tmp = self.path.with_extension(format!("tmp.{}", Uuid::new_v4()));
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp).map_err(|_| Error::Unavailable)?;
        let result = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        if result.and_then(|_| fs::rename(&tmp, &self.path)).is_err() {
            let _ = fs::remove_file(tmp);
            return Err(Error::Unavailable);
        }
        if let Some(dir) = self.path.parent().and_then(|p| fs::File::open(p).ok()) {
            let _ = dir.sync_all();
        }
        self.fingerprint = Some(digest(&bytes));
        self.data = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file() -> PathBuf {
        std::env::temp_dir().join(format!("bt-profiles-{}.json", uuid::Uuid::new_v4()))
    }
    fn create(env: Value) -> Value {
        json!({"revision":0,"name":"project","env":env})
    }
    #[test]
    fn invalid_stored_visibility_is_private_and_deletion_forgets_values() {
        let path = file();
        let mut db = Catalog::load(&path).unwrap();
        let id=db.edit(create(json!([{"name":"ONE","value":"marker1","mode":"visible"},{"name":"TWO","value":"marker2","mode":"visible"}])),&[]).unwrap();
        let mut data: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let vars = data["profiles"][0]["env"].as_array_mut().unwrap();
        vars[0].as_object_mut().unwrap().remove("mode");
        vars[1]["mode"] = json!(true);
        fs::write(&path, data.to_string()).unwrap();
        let mut db = Catalog::load(&path).unwrap();
        for name in ["ONE", "TWO"] {
            assert_eq!(db.reveal(&id, name), None);
        }
        assert_eq!(db.delete(&id, 0, true), Err(Error::Conflict));
        db.delete(&id, db.list()["revision"].as_u64().unwrap(), true)
            .unwrap();
        let mut db = Catalog::load(&path).unwrap();
        assert_eq!(db.deleted_name(&id), Some("project"));
        assert!(db.get(&id).is_none());
        assert!(!fs::read_to_string(&path).unwrap().contains("marker"));
        let next = db
            .edit(
                json!({"revision":db.list()["revision"],"name":"project","env":[]}),
                &[],
            )
            .unwrap();
        assert_ne!(next, id);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn external_edit_refreshes_versions_without_breaking_ids() {
        let path = file();
        let mut db = Catalog::load(&path).unwrap();
        let id = db
            .edit(
                create(json!([{"name":"A","value":"v","mode":"private"}])),
                &[],
            )
            .unwrap();
        let other = db
            .edit(
                json!({"name":"other","revision":1,"env":[],"unset":["C"]}),
                &[],
            )
            .unwrap();
        let mut file: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        file["profiles"][0]["env"][0]["value"] = json!("new");
        file["profiles"][1]["name"] = json!("project");
        fs::write(&path, file.to_string()).unwrap();
        let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4()));
        fs::write(&tmp, "old").unwrap();
        let mut changed = Catalog::load(&path).unwrap();
        assert!(!tmp.exists());
        assert_ne!(
            changed.get(&id).unwrap().launch_revision,
            db.get(&id).unwrap().launch_revision
        );
        assert_eq!(
            changed.get(&other).unwrap().launch_revision,
            db.get(&other).unwrap().launch_revision
        );
        assert_ne!(changed.list()["revision"], db.list()["revision"]);
        let edit =
            json!({"id":other,"name":"project","revision":changed.list()["revision"],"env":[]});
        changed.edit(edit, &["project"]).unwrap();
        assert_eq!(changed.get(&other).unwrap().unset, ["C"]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn profile_edit_conflicts_and_redaction_survive_reload() {
        let path = file();
        let mut db = Catalog::load(&path).unwrap();
        let input = create(
            json!([{"name":"KEY","value":"secret-marker","mode":"private"},{"name":"REGION","value":"public-marker","mode":"visible"}]),
        );
        assert_eq!(
            db.edit(input.clone(), &["project"]),
            Err(Error::DuplicateName)
        );
        let id = db.edit(input.clone(), &[]).unwrap();
        assert_eq!(db.edit(input, &[]), Err(Error::Conflict));
        let mut db = Catalog::load(&path).unwrap();
        assert!(!db.list().to_string().contains("marker"));
        assert_eq!(db.reveal(&id, "REGION"), Some("public-marker"));
        assert_eq!(db.reveal(&id, "KEY"), None);
        let launch = db.get(&id).unwrap().launch_revision.clone();
        let change = json!({"revision":1,"id":id,"name":"renamed","cwd":"elsewhere","env":[{"name":"KEY","mode":"private"},{"name":"REGION","mode":"private"}]});
        assert_eq!(db.edit(change, &[]).unwrap(), id);
        assert_eq!(db.get(&id).unwrap().launch_revision, launch);
        let mut db = Catalog::load(&path).unwrap();
        assert_eq!(db.reveal(&id, "REGION"), None);
        for env in [
            json!([{"name":"KEY","mode":"visible"}]),
            json!([{"name":"KEY","mode":"visible","value":"replace"}]),
            json!([{"name":"RENAMED","mode":"visible"}]),
        ] {
            assert_eq!(
                db.edit(json!({"revision":2,"id":id,"name":"x","env":env}), &[]),
                Err(Error::Invalid)
            );
        }
        db.edit(json!({"revision":2,"id":id,"name":"x","env":[{"name":"KEY","mode":"visible","fresh":true,"value":""}]}),&[]).unwrap();
        assert_eq!(db.reveal(&id, "KEY"), Some(""));
        assert_ne!(db.get(&id).unwrap().launch_revision, launch);
        assert!(!fs::read_to_string(&path).unwrap().contains("marker"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn bad_inputs_and_damaged_files_are_not_published() {
        let path = file();
        let mut db = Catalog::load(&path).unwrap();
        for name in [
            "",
            "=",
            "X\n",
            "TERM",
            "BROWSER_TERMINAL_SESSION",
            "BT_LAUNCHER_VERSION",
        ] {
            assert_eq!(
                db.edit(
                    create(json!([{"name":name,"mode":"private","value":"x"}])),
                    &[]
                ),
                Err(Error::Invalid)
            );
        }
        for var in [
            json!({"name":"A","value":"x"}),
            json!({"name":"A","value":"x","mode":1}),
            json!({"name":"A","value":"\0","mode":"private"}),
        ] {
            assert_eq!(db.edit(create(json!([var])), &[]), Err(Error::Invalid));
        }
        let mut clash = create(json!([{"name":"A","value":"x","mode":"visible"}]));
        clash["unset"] = json!(["A"]);
        assert_eq!(db.edit(clash, &[]), Err(Error::Invalid));
        assert!(!path.exists());
        fs::write(&path, "broken private-marker").unwrap();
        assert!(matches!(Catalog::load(&path), Err(Error::Unavailable)));
        assert!(db.edit(create(json!([])), &[]).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "broken private-marker");
        fs::remove_file(path).unwrap();
    }
}
pub mod runtime;
