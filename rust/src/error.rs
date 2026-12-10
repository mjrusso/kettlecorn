use crate::{CompileDiagnostic, ReloadFailure, Value};
use std::fmt;

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    RuntimeNotFound(std::path::PathBuf),
    InvalidRuntime(anyhow::Error),
    IncompatibleEngine {
        required: String,
        embedded: &'static str,
    },
    InstallRuntime(anyhow::Error),
    InvalidOptions(anyhow::Error),
    Preparation(anyhow::Error),
    Boot(anyhow::Error),
    BootDeadline,
    /// A checkpoint capture, export, import, or restore failed.
    Checkpoint(anyhow::Error),
    /// The VM rejected the request because a checkpoint is in progress or the
    /// VM is paused.
    CheckpointInProgress,
    /// The checkpoint deadline expired while earlier calls to the guest were
    /// pending.
    RequestsUnsettled,
    InvalidRequest(anyhow::Error),
    Backpressure,
    RequestIdsExhausted,
    Deadline,
    Stopped,
    Execution(anyhow::Error),
    Application(anyhow::Error),
    Compile {
        diagnostics: Vec<CompileDiagnostic>,
    },
    Protocol(anyhow::Error),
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
