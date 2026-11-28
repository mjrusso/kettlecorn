use super::bundle;
use crate::{Error, Value, Vm, protocol};
use anyhow::{Context, anyhow};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// What [`Vm::reload`] does with processes still running a version of a changed
/// module older than the current one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Purge {
    /// Leave them running and refuse the reload.
    #[default]
    Soft,
    /// Kill them.
    Hard,
}

#[derive(Clone, Debug)]
pub struct ReloadOptions {
    pub purge: Purge,
    /// Registered names of `:sys`-compliant processes, such as `gen_server`s, whose
    /// state to convert. When the reload loads any module, each one is suspended
    /// before the new code loads, its `code_change/3` callback runs with its callback
    /// module's previous `vsn` attribute and `[]`, and it is resumed.
    pub code_change: Vec<String>,
    /// How long to wait for the reply. The guest can continue a reload after
    /// the caller times out.
    pub timeout: Duration,
}

impl Default for ReloadOptions {
    fn default() -> Self {
        Self {
            purge: Purge::Soft,
            code_change: Vec::new(),
            timeout: Duration::from_secs(30),
        }
    }
}

/// The modules a reload loaded and removed, and the processes whose
/// `code_change/3` ran, by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reloaded {
    /// The modules that loaded; empty when only other files, such as `priv/`, changed.
    pub loaded: Vec<String>,
    /// Modules removed because the replacement applications omit them.
    pub removed: Vec<String>,
    /// Number of incoming modules whose loaded code was kept.
    pub unchanged: u64,
    /// Registered names of the processes whose state migrated.
    pub migrated: Vec<String>,
}

impl Vm {
    /// Replaces the code of the applications in `bundle`, a cooked or compiled bundle
    /// for this runtime, while the VM runs. Reloading requires a writable root.
    /// The guest loads new and changed modules together and deletes modules that
    /// left an application's `ebin`. A successful reload also replaces files
    /// such as `priv/` contents, even when no module changed. Each application
    /// moves to a new path in the VM.
    /// Running processes keep their state. A call to `Module.function(...)` enters
    /// the current version of the module. Local calls stay in the version already
    /// running. Set [`ReloadOptions::code_change`] to migrate process state.
    /// New applications are loaded but
    /// not started, and configuration and application specifications do not change
    /// until restart. The files are sent in one request, limited to 8 MiB. A reload
    /// failure reported by the guest returns [`Error::Reload`].
    /// Reason `invalid_modules` includes new or changed modules with `on_load` hooks.
    /// Restart the VM with the new bundle to load those modules.
    /// Reason `module_conflict` names modules that belong to an application the
    /// bundle omits, to the runtime, or to two of the bundle's applications.
    /// The guest checks the request and writes the new files
    /// before it purges or suspends anything. With reason `code_change_failed`, the
    /// new code is loaded, the named processes were resumed with their old state, and
    /// the other processes in [`ReloadOptions::code_change`] were converted. Reason
    /// `not_resumed` replaces any other result when the named processes may still be
    /// suspended. The new code may or may not be loaded. The other failures
    /// leave the current code and application files in place. With
    /// `old_code_in_use`, `not_suspended`, or `not_loaded`, the
    /// guest may already have purged the old versions of changed modules, which with
    /// [`Purge::Hard`] kills the processes running them.
    pub async fn reload(
        &self,
        bundle: impl AsRef<Path>,
        options: ReloadOptions,
    ) -> Result<Reloaded, Error> {
        let bundle = bundle.as_ref().to_path_buf();
        let timeout = options.timeout;
        let request = tokio::task::spawn_blocking(move || request(&bundle, &options))
            .await
            .map_err(|error| Error::Application(error.into()))?
            .map_err(Error::InvalidRequest)?;
        let reply = self
            .call_with_timeout("kettlecorn_reloader", request, timeout)
            .await?;
        decode(reply)
    }
}

fn request(bundle: &Path, options: &ReloadOptions) -> anyhow::Result<Value> {
    let bundle = bundle
        .canonicalize()
        .with_context(|| format!("{} is not an application bundle", bundle.display()))?;
    let json = bundle::read_regular(&bundle.join("kettlecorn.json"), 4096)?;
    // The encoder enforces the frame limit on the whole request.
    let files = bundle::read_tree_within(&bundle.join("lib"), protocol::MAX_FRAME_BYTES as u64)?;
    let mut applications = BTreeMap::<String, Vec<(Value, Value)>>::new();
    for (name, bytes) in files {
        let (app, path) = name.split_once('/').context("expected lib/<app>/...")?;
        applications
            .entry(app.to_owned())
            .or_default()
            .push((Value::from(path), Value::Binary(bytes)));
    }
    let purge = match options.purge {
        Purge::Soft => "soft",
        Purge::Hard => "hard",
    };
    Ok(Value::Tuple(vec![
        Value::atom("reload"),
        Value::map([
            ("kettlecorn".into(), Value::Binary(json)),
            (
                "applications".into(),
                Value::map(
                    applications
                        .into_iter()
                        .map(|(app, files)| (Value::from(app), Value::map(files))),
                ),
            ),
            ("purge".into(), purge.into()),
            (
                "code_change".into(),
                Value::List(
                    options
                        .code_change
                        .iter()
                        .map(|name| name.as_str().into())
                        .collect(),
                ),
            ),
        ]),
    ]))
}

fn decode(reply: Value) -> Result<Reloaded, Error> {
    let invalid = || Error::Protocol(anyhow!("invalid reload reply"));
    let (status, fields) = reply.into_pair().map_err(|_| invalid())?;
    let names = |key: &str| -> Result<Vec<String>, Error> {
        match fields.get_binary(key) {
            Some(Value::List(names)) => names
                .iter()
                .map(|name| name.clone().into_string().ok_or_else(invalid))
                .collect(),
            _ => Err(invalid()),
        }
    };
    match status.as_atom() {
        Some("ok") => Ok(Reloaded {
            loaded: names("loaded")?,
            removed: names("removed")?,
            unchanged: match fields.get_binary("unchanged") {
                Some(Value::Integer(count)) => count.try_into().map_err(|_| invalid())?,
                _ => return Err(invalid()),
            },
            migrated: names("migrated")?,
        }),
        Some("error") => {
            let string = |key| {
                fields
                    .get_binary(key)
                    .and_then(|value| value.clone().into_string())
            };
            let reason = string("reason").ok_or_else(invalid)?;
            let (names, message) = if reason == "not_written" {
                (Vec::new(), Some(string("message").ok_or_else(invalid)?))
            } else {
                (names("names")?, None)
            };
            Err(Error::Reload {
                reason,
                names,
                message,
            })
        }
        _ => Err(invalid()),
    }
}
