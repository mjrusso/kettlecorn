use crate::{CompileDiagnostic, ReloadFailure, Value};
use std::fmt;

/// Errors returned by runtime discovery and installation, VM startup,
/// requests, application builds, reloads, and checkpoints.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// No runtime is installed at this path.
    RuntimeNotFound(std::path::PathBuf),
    /// The runtime directory or its manifest is missing, unreadable, or
    /// incompatible with this crate.
    InvalidRuntime(anyhow::Error),
    /// The runtime manifest requires a different Wasmtime version than the
    /// one this crate embeds.
    IncompatibleEngine {
        /// The Wasmtime version recorded in the runtime's manifest.
        required: String,
        /// The Wasmtime version this crate embeds.
        embedded: &'static str,
    },
    /// Downloading, verifying, or unpacking a runtime archive failed.
    InstallRuntime(anyhow::Error),
    /// The VM or build options are invalid.
    InvalidOptions(anyhow::Error),
    /// Preparing the runtime failed, for example while compiling a component.
    Preparation(anyhow::Error),
    /// The guest failed to boot.
    Boot(anyhow::Error),
    /// The VM did not finish preparation and startup within `VmOptions::boot_timeout`.
    BootDeadline,
    /// A checkpoint capture, export, import, or restore failed.
    Checkpoint(anyhow::Error),
    /// The VM rejected the request because a checkpoint is in progress or the
    /// VM is paused.
    CheckpointInProgress,
    /// The checkpoint deadline expired while earlier requests (evals, calls, or
    /// casts) were pending.
    RequestsUnsettled,
    /// The request is invalid, for example because its payload cannot be
    /// encoded or exceeds a size limit.
    InvalidRequest(anyhow::Error),
    /// The request timed out while waiting for a request slot or queue
    /// capacity.
    Backpressure,
    /// The VM has used every request ID. Start a new VM.
    RequestIdsExhausted,
    /// The guest did not reply, or a checkpoint capture or resume did not finish,
    /// before its deadline.
    Deadline,
    /// The VM has stopped.
    Stopped,
    /// The guest stopped with an error, including fuel exhaustion and lifetime
    /// expiry.
    Execution(anyhow::Error),
    /// Reading, writing, or checking an application bundle failed.
    Application(anyhow::Error),
    /// The compiler or BEAM inspector rejected the build.
    Compile {
        /// Messages from the compiler or inspector, with source locations when available.
        diagnostics: Vec<CompileDiagnostic>,
    },
    /// The guest sent a malformed or unexpected reply.
    Protocol(anyhow::Error),
    /// The guest process returned an error for a call, such as `noproc`.
    GuestCall(Value),
    /// A reload was rejected during preflight or by the guest. See the
    /// [reload protocol](https://github.com/mjrusso/kettlecorn/blob/main/PROTOCOL.md#reloading-application-code)
    /// for the reason codes and their details.
    Reload(ReloadFailure),
}

impl Error {
    pub(crate) fn compile(diagnostics: Vec<CompileDiagnostic>) -> Self {
        Self::Compile { diagnostics }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeNotFound(path) => write!(
                formatter,
                "no runtime installed at {}. Install it or set KETTLECORN_RUNTIME",
                path.display()
            ),
            Self::InvalidRuntime(error) => contextual(formatter, "invalid runtime: ", error),
            Self::IncompatibleEngine { required, embedded } => write!(
                formatter,
                "runtime requires Wasmtime {required}, this build embeds {embedded}"
            ),
            Self::InstallRuntime(error) => {
                contextual(formatter, "runtime installation failed: ", error)
            }
            Self::InvalidOptions(error) => contextual(formatter, "invalid VM options: ", error),
            Self::Preparation(error) => {
                contextual(formatter, "runtime preparation failed: ", error)
            }
            Self::Boot(error) => contextual(formatter, "guest boot failed: ", error),
            Self::BootDeadline => formatter.write_str("guest boot deadline exceeded"),
            Self::Checkpoint(error) => contextual(formatter, "VM checkpoint failed: ", error),
            Self::CheckpointInProgress => {
                formatter.write_str("guest requests are closed during a checkpoint")
            }
            Self::RequestsUnsettled => {
                formatter.write_str("guest requests did not settle before the checkpoint deadline")
            }
            Self::InvalidRequest(error) => contextual(formatter, "invalid request: ", error),
            Self::Backpressure => formatter.write_str("guest request capacity deadline exceeded"),
            Self::RequestIdsExhausted => {
                formatter.write_str("guest request IDs exhausted; start a new VM")
            }
            Self::Deadline => formatter.write_str("guest reply deadline exceeded"),
            Self::Stopped => formatter.write_str("guest is stopped"),
            Self::Execution(error) => contextual(formatter, "guest execution failed: ", error),
            Self::Application(error) => {
                contextual(formatter, "guest application operation failed: ", error)
            }
            Self::Compile { diagnostics } => {
                formatter.write_str("compilation failed")?;
                for diagnostic in diagnostics {
                    write!(formatter, "\n{diagnostic}")?;
                }
                Ok(())
            }
            Self::Protocol(error) => contextual(formatter, "guest protocol error: ", error),
            Self::Reload(failure) => write!(formatter, "reload failed: {failure}"),
            Self::GuestCall(reason) => write!(
                formatter,
                "guest call failed: {}",
                reason.as_atom().unwrap_or("guest process exited")
            ),
        }
    }
}

fn contextual(
    formatter: &mut fmt::Formatter<'_>,
    prefix: &str,
    error: &anyhow::Error,
) -> fmt::Result {
    if formatter.alternate() {
        write!(formatter, "{prefix}{error:#}")
    } else {
        write!(formatter, "{prefix}{error}")
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidRuntime(error)
            | Self::InstallRuntime(error)
            | Self::InvalidOptions(error)
            | Self::Preparation(error)
            | Self::Boot(error)
            | Self::Checkpoint(error)
            | Self::InvalidRequest(error)
            | Self::Execution(error)
            | Self::Application(error)
            | Self::Protocol(error) => error.source(),
            _ => None,
        }
    }
}
