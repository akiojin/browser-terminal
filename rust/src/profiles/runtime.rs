//! BT-011: keep only a reference and applied version in the session store.
use super::{canonical, Catalog, Error};
use crate::pty::{Profile, ShellCommand};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const MARKER: &str = "BROWSER_TERMINAL_MANAGED";

#[derive(Debug, Clone, PartialEq)]
pub enum Choice {
    Named(String),
    Config(String),
    Managed(String),
    Invalid,
}
impl From<&str> for Choice {
    fn from(s: &str) -> Self {
        Self::Named(s.to_string())
    }
}
impl From<String> for Choice {
    fn from(s: String) -> Self {
        Self::Named(s)
    }
}

pub fn parse(body: &Value) -> Result<Option<Choice>, Error> {
    let field = |k| body.get(k);
    if field("env").is_some()
        || field("unset").is_some()
        || field("profile").is_some() && field("profile_id").is_some()
    {
        return Err(Error::Invalid);
    }
    let source = field("profile_source");
    let selected = field("profile_id").or_else(|| field("profile"));
    match selected {
        None | Some(Value::Null) if source.is_none() => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(if source.is_none() {
            if field("profile_id").is_some() {
                Choice::Managed(s.clone())
            } else {
                Choice::Named(s.clone())
            }
        } else if source.and_then(Value::as_str) == Some("config") && field("profile").is_some() {
            Choice::Config(s.clone())
        } else {
            return Err(Error::Invalid);
        })),
        _ => Err(Error::Invalid),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", content = "key", rename_all = "lowercase")]
pub enum Reference {
    Config(String),
    Managed(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    pub profile_ref: Option<Reference>,
    pub launch_revision: Option<String>,
    pub assignment: Value,
    pub profile_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_pending_reason: Option<String>,
}
impl Default for Binding {
    fn default() -> Self {
        Self {
            profile_ref: None,
            launch_revision: None,
            assignment: Value::from(0),
            profile_pending: false,
            profile_pending_reason: None,
        }
    }
}
impl Binding {
    pub fn managed_id(&self) -> Option<&str> {
        if let Some(Reference::Managed(id)) = &self.profile_ref {
            Some(id)
        } else {
            None
        }
    }
    pub fn accepts(&self, expected: Option<&Value>) -> bool {
        match expected {
            None => self.assignment == 0,
            Some(n) => n == &self.assignment,
        }
    }
    pub fn choice(&self, legacy: Option<&str>) -> Option<Choice> {
        match &self.profile_ref {
            Some(Reference::Config(name)) => Some(Choice::Config(name.clone())),
            Some(Reference::Managed(id)) => Some(Choice::Managed(id.clone())),
            None => legacy.map(|name| Choice::Config(name.to_string())),
        }
    }
    pub fn applied(&self, launch: Option<&Launch>) -> Self {
        let profile_ref = launch.map(|l| l.reference.clone());
        let launch_revision = launch.map(|l| l.revision.clone());
        let changed = self.profile_ref != profile_ref || self.launch_revision != launch_revision;
        let assignment = if changed {
            Value::String(Uuid::new_v4().to_string())
        } else {
            self.assignment.clone()
        };
        Self {
            profile_ref,
            launch_revision,
            assignment,
            profile_pending: false,
            profile_pending_reason: None,
        }
    }
    pub fn initial(launch: Option<&Launch>) -> Self {
        Self {
            assignment: Value::from(0),
            ..Self::default().applied(launch)
        }
    }
}

pub struct Launch {
    pub profile: Profile,
    pub reference: Reference,
    pub revision: String,
    pub env: Vec<(String, String)>,
    pub unset: Vec<String>,
}

pub fn resolve(
    request: &Choice,
    config: &[Profile],
    db: Option<&Catalog>,
    default: &ShellCommand,
) -> Option<Launch> {
    let configured = match request {
        Choice::Named(n) | Choice::Config(n) => config.iter().find(|p| &p.name == n),
        _ => None,
    };
    if let (Choice::Named(n), Some(catalog)) = (request, db) {
        if catalog
            .definitions()
            .filter(|p| &p.name == n)
            .nth(1)
            .is_some()
        {
            return None;
        }
    }
    let managed = db.and_then(|d| match request {
        Choice::Named(n) => d.definitions().find(|p| &p.name == n),
        Choice::Managed(id) => d.get(id),
        _ => None,
    });
    if let Some(p) = configured {
        if managed.is_some() {
            return None;
        }
        let identity = serde_json::to_vec(&(&p.shell.program, &p.shell.args)).ok()?;
        return Some(Launch {
            profile: p.clone(),
            reference: Reference::Config(p.name.clone()),
            revision: format!("{:x}", sha2_hash(&identity)),
            env: vec![],
            unset: vec![],
        });
    }
    let p = managed?;
    let shell = match &p.program {
        None => default.clone(),
        Some(program) => {
            crate::pty::profile_of(
                &crate::config::ProfileConfig {
                    name: p.name.clone(),
                    program: program.clone(),
                    args: p.args.clone(),
                    cwd: p.cwd.clone(),
                },
                cfg!(windows),
            )
            .shell
        }
    };
    let mut env: Vec<_> = p
        .variables()
        .map(|(k, v, _)| (k.to_owned(), v.to_owned()))
        .collect();
    env.push((MARKER.into(), "1".into()));
    if cfg!(windows) {
        // The selected shell can itself start wsl. Never inherit permission
        // to forward an unselected override, even in that second hop.
        let base =
            if let Some((_, value, _)) = p.variables().find(|(k, _, _)| canonical(k) == "WSLENV") {
                value.to_owned()
            } else if p.unset.iter().any(|k| canonical(k) == "WSLENV") {
                String::new()
            } else {
                std::env::var("WSLENV").unwrap_or_default()
            };
        let mut names: Vec<String> = base
            .split(':')
            .filter(|s| {
                let name = canonical(s.split('/').next().unwrap_or(""));
                !name.is_empty()
                    && name != MARKER
                    && !p.variables().any(|(k, _, _)| canonical(k) == name)
                    && !p.unset.iter().any(|k| canonical(k) == name)
            })
            .map(str::to_owned)
            .collect();
        names.extend(
            p.variables()
                .filter(|v| v.2 && canonical(v.0) != "WSLENV")
                .map(|(k, _, _)| format!("{k}/u")),
        );
        names.push(format!("{MARKER}/u"));
        env.retain(|(k, _)| canonical(k) != "WSLENV");
        env.push(("WSLENV".into(), names.join(":")));
    }
    Some(Launch {
        profile: Profile {
            name: p.name.clone(),
            shell,
            cwd: p.cwd.as_ref().map(Into::into),
        },
        reference: Reference::Managed(p.id.clone()),
        revision: p.launch_revision.clone(),
        env,
        unset: p.unset.clone(),
    })
}

#[test]
#[cfg(windows)]
fn wsl_environment_includes_only_opt_ins_and_the_managed_marker() {
    let path = std::env::temp_dir().join(format!("bt-wsl-{}.json", Uuid::new_v4()));
    let mut db = Catalog::load(&path).unwrap();
    let id = db
        .edit(
            serde_json::json!({
                "revision":0, "name":"linux", "program":"wsl", "unset":["WSLENV"],
                "env":[{"name":"PUBLIC","mode":"private","value":"test","wsl":true},
                       {"name":"LOCAL","mode":"private","value":"test"}]
            }),
            &[],
        )
        .unwrap();
    std::fs::remove_file(path).unwrap();
    let shell = ShellCommand {
        program: "default".into(),
        args: vec![],
    };
    let launch = resolve(&Choice::Managed(id), &[], Some(&db), &shell).unwrap();
    let list = launch.env.iter().find(|(k, _)| k == "WSLENV").unwrap();
    assert_eq!(list.1, format!("PUBLIC/u:{MARKER}/u"));
}

fn sha2_hash(bytes: &[u8]) -> impl std::fmt::LowerHex {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
}
