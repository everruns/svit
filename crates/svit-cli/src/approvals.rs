//! Grants a person approved for one instance with `svit grant`.
//!
//! Approvals live next to the instance database, outside the process, so no
//! script, model, or snapshot can add one: only a person running `svit grant`
//! (or editing the file) can. `send` and `serve` read them on every start,
//! and a running `serve` restarts when the file changes.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use svit::{HttpAllowlist, HttpSecrets};

/// The approved grants of one instance.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Approvals {
    /// HTTP(S) roots scripts may reach.
    #[serde(default)]
    pub http: Vec<String>,
    /// `<name>=<ENV_VAR>@<url>` secrets; values stay in the environment.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// `<name>=<command> [args]` MCP servers.
    #[serde(default)]
    pub mcp: Vec<String>,
}

/// `grants.json` beside the instance database; the instance ID is
/// validated first, so it cannot name a path outside the home.
pub(crate) fn path(home: &Path, instance: &str) -> Result<PathBuf, String> {
    let (_, database) = crate::instance_paths(home, instance)?;
    Ok(database.with_file_name("grants.json"))
}

impl Approvals {
    pub(crate) fn load(home: &Path, instance: &str) -> Result<Self, String> {
        let path = path(home, instance)?;
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| format!("invalid {}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!("cannot read {}: {error}", path.display())),
        }
    }

    fn save(&self, home: &Path, instance: &str) -> Result<(), String> {
        let path = path(home, instance)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        // Write then rename, so a running `serve` never reads half a file.
        let partial = path.with_extension("json.partial");
        std::fs::write(&partial, bytes)
            .and_then(|()| std::fs::rename(&partial, &path))
            .map_err(|error| format!("cannot write grants: {error}"))
    }

    /// The approved HTTP roots, including each approved secret's scope.
    pub(crate) fn allowlist(&self) -> Option<HttpAllowlist> {
        let roots: Vec<&str> = self
            .http
            .iter()
            .map(String::as_str)
            .chain(self.secrets.iter().filter_map(|spec| secret_scope(spec)))
            .collect();
        (!roots.is_empty()).then(|| {
            roots
                .into_iter()
                .fold(HttpAllowlist::new(), |allowlist, root| {
                    allowlist.allow(root)
                })
        })
    }

    fn list(&mut self, kind: &str) -> Result<&mut Vec<String>, String> {
        match kind {
            "http" => Ok(&mut self.http),
            "secret" => Ok(&mut self.secrets),
            "mcp" => Ok(&mut self.mcp),
            other => Err(format!(
                "unknown grant kind {other}; expected http, secret, or mcp"
            )),
        }
    }
}

fn secret_scope(spec: &str) -> Option<&str> {
    spec.split_once('=')?.1.split_once('@').map(|(_, url)| url)
}

/// Checks one approval before it is stored, so a typo fails now rather than
/// at the next start.
fn validate(kind: &str, value: &str) -> Result<(), String> {
    match kind {
        "http" => {
            let url = url::Url::parse(value).map_err(|_| format!("invalid URL {value}"))?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                return Err(format!("invalid URL {value}"));
            }
            Ok(())
        }
        "secret" => {
            let Some((name, rest)) = value.split_once('=') else {
                return Err(format!("expected <name>=<ENV_VAR>@<url>, got {value}"));
            };
            let Some((var, url)) = rest.split_once('@') else {
                return Err(format!("expected <name>=<ENV_VAR>@<url>, got {value}"));
            };
            if var.is_empty() {
                return Err(format!("expected <name>=<ENV_VAR>@<url>, got {value}"));
            }
            // The value is read at use; a placeholder checks the name and scope.
            HttpSecrets::new()
                .with(name, "placeholder", url)
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
        "mcp" => match value.split_once('=') {
            Some((name, command)) if !name.is_empty() && !command.trim().is_empty() => Ok(()),
            _ => Err(format!("expected <name>=<command> [args], got {value}")),
        },
        _ => Ok(()),
    }
}

/// `svit grant <kind> <value>`: approves one grant for the instance.
pub(crate) fn grant(
    home: &Path,
    instance: &str,
    kind: &str,
    value: &str,
    out: &mut dyn std::io::Write,
) -> Result<(), String> {
    let mut approvals = Approvals::load(home, instance)?;
    let list = approvals.list(kind)?;
    validate(kind, value)?;
    if !list.iter().any(|existing| existing == value) {
        list.push(value.to_owned());
    }
    approvals.save(home, instance)?;
    show(&approvals, out)
}

/// `svit revoke <kind> <value>`: removes one approved grant.
pub(crate) fn revoke(
    home: &Path,
    instance: &str,
    kind: &str,
    value: &str,
    out: &mut dyn std::io::Write,
) -> Result<(), String> {
    let mut approvals = Approvals::load(home, instance)?;
    let list = approvals.list(kind)?;
    let before = list.len();
    list.retain(|existing| existing != value);
    if list.len() == before {
        return Err(format!("no {kind} grant {value}"));
    }
    approvals.save(home, instance)?;
    show(&approvals, out)
}

/// `svit grants`: prints the instance's approved grants.
pub(crate) fn show(approvals: &Approvals, out: &mut dyn std::io::Write) -> Result<(), String> {
    let line = json!({"type": "grants", "http": approvals.http, "secrets": approvals.secrets, "mcp": approvals.mcp});
    writeln!(out, "{line}").map_err(|error| error.to_string())
}
