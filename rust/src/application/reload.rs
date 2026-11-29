use super::bundle;
use crate::engine::runtime_applications::RuntimeApplications;
use crate::{Error, Runtime, Value, Vm, protocol};
use anyhow::anyhow;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

/// What [`Vm::reload`] does with processes still running a version of a changed
/// module older than the current one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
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
    /// Modules loaded by this request.
    pub loaded: Vec<String>,
    /// Modules removed because the replacement applications omit them.
    pub removed: Vec<String>,
    /// Number of incoming modules whose loaded code was kept.
    pub unchanged: u64,
    /// Registered names of the processes whose state migrated.
    pub migrated: Vec<String>,
}

macro_rules! reload_reasons {
    ($($name:ident => $wire:literal),+ $(,)?) => {
        /// Reason the launcher or guest rejected a reload.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[non_exhaustive]
        pub enum ReloadReason { $($name),+ }

        impl ReloadReason {
            pub(crate) fn as_str(self) -> &'static str {
                match self { $(Self::$name => $wire),+ }
            }

            fn parse(reason: &str) -> Option<Self> {
                match reason {
                    $($wire => Some(Self::$name),)+
                    _ => None,
                }
            }
        }
    };
}

reload_reasons! {
    InvalidRequest => "invalid_request",
    IncompatibleBundle => "incompatible_bundle",
    ModuleConflict => "module_conflict",
    ProtectedApplication => "protected_application",
    NoProcess => "no_process",
    InvalidModules => "invalid_modules",
    OldCodeInUse => "old_code_in_use",
    NotSuspended => "not_suspended",
    NotLoaded => "not_loaded",
    CodeChangeFailed => "code_change_failed",
    NotResumed => "not_resumed",
}

/// Details of a rejected reload.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReloadFailure {
    NotWritten {
        message: String,
    },
    Rejected {
        reason: ReloadReason,
        names: Vec<String>,
    },
}

impl std::fmt::Display for ReloadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotWritten { message } => write!(f, "not_written: {message}"),
            Self::Rejected { reason, names } => {
                f.write_str(reason.as_str())?;
                if !names.is_empty() {
                    write!(f, ": {}", names.join(", "))?;
                }
                Ok(())
            }
        }
    }
}

pub(crate) struct ReloadBundle {
    pub(crate) compatibility: String,
    pub(crate) applications: bundle::Applications,
}

impl Runtime {
    pub(crate) fn reload_bundle(&self, path: &Path, limit: u64) -> Result<ReloadBundle, Error> {
        let installed = self.runtime_applications()?;
        let expected = &installed.compatibility;
        let path = bundle::compatible_directory(path, expected)
            .map_err(Error::InvalidRequest)?
            .ok_or_else(|| {
                Error::Reload(ReloadFailure::Rejected {
                    reason: ReloadReason::IncompatibleBundle,
                    names: Vec::new(),
                })
            })?;
        let applications =
            bundle::read_applications(&path, &mut bundle::BundleBudget::within(limit))
                .map_err(Error::InvalidRequest)?;
        check_reload(installed, &applications)?;
        Ok(ReloadBundle {
            compatibility: serde_json::to_string(expected)
                .map_err(|error| Error::InvalidRequest(error.into()))?,
            applications,
        })
    }
}

fn check_reload(
    installed: &RuntimeApplications,
    applications: &bundle::Applications,
) -> Result<(), Error> {
    let mut protected = Vec::new();
    let mut conflicts = BTreeSet::new();
    for conflict in bundle::conflicts(applications, installed, None) {
        match conflict {
            bundle::Conflict::ProtectedApplication(app) => protected.push(app.to_owned()),
            bundle::Conflict::DuplicateModule { module, .. }
            | bundle::Conflict::RuntimeModule { module, .. } => {
                conflicts.insert(module);
            }
        }
    }
    if !protected.is_empty() {
        return Err(Error::Reload(ReloadFailure::Rejected {
            reason: ReloadReason::ProtectedApplication,
            names: protected,
        }));
    }
    if !conflicts.is_empty() {
        return Err(Error::Reload(ReloadFailure::Rejected {
            reason: ReloadReason::ModuleConflict,
            names: conflicts.into_iter().map(str::to_owned).collect(),
        }));
    }
    Ok(())
}

impl Vm {
    /// Replaces the code of the applications in `bundle`, a cooked or compiled bundle
    /// for this runtime, while the VM runs. Reloading requires a writable root.
    ///
    /// The first reload loads all modules in the bundle. Later reloads skip modules
    /// that match code installed by an earlier reload. The guest loads the modules
    /// as a group and removes modules omitted from the applications it replaces.
    /// A successful reload also replaces files such as `priv/` contents and moves
    /// each application to a new path.
    ///
    /// Running processes keep their state. A call to `Module.function(...)` enters
    /// the current version of the module. Local calls stay in the version already
    /// running. Set [`ReloadOptions::code_change`] to migrate process state.
    ///
    /// Start newly loaded applications explicitly. Restart with the new bundle
    /// to apply configuration and application specification changes. The reload
    /// request, including the bundle files, is limited to 8 MiB.
    ///
    /// Reload rejections use [`Error::Reload`]. If a module to be
    /// loaded declares an `on_load` hook, the guest returns `invalid_modules`.
    /// Restart the VM with the new bundle to load it.
    /// Reason `module_conflict` names modules that belong to an application the
    /// bundle omits, to the runtime, or to two of the bundle's applications.
    /// The guest validates and stages files before purging old code or suspending
    /// processes. With reason `code_change_failed`, the
    /// new code is loaded, the named processes were resumed with their old state, and
    /// the other processes in [`ReloadOptions::code_change`] were converted. Reason
    /// `not_resumed` replaces any other result when the named processes may still be
    /// suspended. The new code may or may not be loaded. Further requests naming
    /// an affected process in `code_change` return the same error until that process
    /// restarts. If the reloader exits during installation or migration, the VM
    /// exits.
    ///
    /// On `old_code_in_use`, `not_suspended`, or `not_loaded`, the current code
    /// and files stay in place. The guest may already have purged older code.
    /// With [`Purge::Hard`], purging kills processes still running that code.
    pub async fn reload(
        &self,
        bundle: impl AsRef<Path>,
        options: ReloadOptions,
    ) -> Result<Reloaded, Error> {
        let bundle = bundle.as_ref().to_path_buf();
        let timeout = options.timeout;
        let runtime = self.runtime.clone();
        let request = tokio::task::spawn_blocking(move || {
            let bundle = runtime.reload_bundle(&bundle, protocol::MAX_FRAME_BYTES as u64)?;
            Ok::<_, Error>(bundle.into_request(options.purge, options.code_change))
        })
        .await
        .map_err(|error| Error::Application(error.into()))??;
        let reply = self
            .call_with_timeout("kettlecorn_reloader", request, timeout)
            .await?;
        decode(reply)
    }
}

impl ReloadBundle {
    pub(crate) fn into_request(self, purge: Purge, code_change: Vec<String>) -> Value {
        let purge = match purge {
            Purge::Soft => "soft",
            Purge::Hard => "hard",
        };
        Value::Tuple(vec![
            Value::atom("reload"),
            Value::map([
                ("kettlecorn".into(), self.compatibility.into()),
                (
                    "applications".into(),
                    Value::map(self.applications.into_iter().map(|(app, files)| {
                        (
                            Value::from(app),
                            Value::map(
                                files
                                    .into_iter()
                                    .map(|(path, bytes)| (Value::from(path), Value::Binary(bytes))),
                            ),
                        )
                    })),
                ),
                ("purge".into(), purge.into()),
                (
                    "code_change".into(),
                    Value::List(code_change.into_iter().map(Value::from).collect()),
                ),
            ]),
        ])
    }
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
            let reason = fields
                .get_binary("reason")
                .and_then(|value| value.clone().into_string())
                .ok_or_else(invalid)?;
            let failure = if reason == "not_written" {
                let message = fields
                    .get_binary("message")
                    .and_then(|value| value.clone().into_string())
                    .ok_or_else(invalid)?;
                ReloadFailure::NotWritten { message }
            } else {
                ReloadFailure::Rejected {
                    reason: ReloadReason::parse(&reason).ok_or_else(invalid)?,
                    names: names("details")?,
                }
            };
            Err(Error::Reload(failure))
        }
        _ => Err(invalid()),
    }
}
