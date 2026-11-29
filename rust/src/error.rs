use crate::{CompileDiagnostic, Value};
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
    InvalidRequest(anyhow::Error),
    Backpressure,
    RequestIdsExhausted,
    Deadline,
    Stopped,
    Execution(anyhow::Error),
    Application(anyhow::Error),
    /// A guest job produced more files or bytes than the launcher can collect.
    ApplicationOutputLimit(anyhow::Error),
    Compile {
        diagnostics: Vec<CompileDiagnostic>,
    },
    Protocol(anyhow::Error),
    GuestCall(Value),
    /// The guest reported a reload error. See the
    /// [reload protocol](https://github.com/mjrusso/kettlecorn/blob/main/PROTOCOL.md#reloading-application-code)
    /// for the reason codes and their details.
    Reload {
        reason: String,
        names: Vec<String>,
        message: Option<String>,
    },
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
            Self::InvalidRequest(error) => contextual(formatter, "invalid request: ", error),
            Self::Backpressure => formatter.write_str("guest request capacity deadline exceeded"),
            Self::RequestIdsExhausted => {
                formatter.write_str("guest request IDs exhausted; start a new VM")
            }
            Self::Deadline => formatter.write_str("guest reply deadline exceeded"),
            Self::Stopped => formatter.write_str("guest is stopped"),
            Self::Execution(error) => contextual(formatter, "guest execution failed: ", error),
            Self::ApplicationOutputLimit(error) => contextual(formatter, "", error),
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
            Self::Reload {
                reason,
                message: Some(message),
                ..
            } => {
                write!(formatter, "reload failed: {reason}: {message}")
            }
            Self::Reload { reason, names, .. } if names.is_empty() => {
                write!(formatter, "reload failed: {reason}")
            }
            Self::Reload { reason, names, .. } => {
                write!(formatter, "reload failed: {reason}: {}", names.join(", "))
            }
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
            | Self::InvalidRequest(error)
            | Self::Execution(error)
            | Self::Application(error)
            | Self::ApplicationOutputLimit(error)
            | Self::Protocol(error) => error.source(),
            _ => None,
        }
    }
}
