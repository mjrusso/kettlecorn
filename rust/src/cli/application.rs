use crate::{
    ApplicationSpec, CallReport, Compilation, CompileDiagnostic, CompileOptions, CompileRequest,
    Error, GuestLimits, LockOptions, ProjectOptions, ProjectRequest, Runtime,
};
use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "kettlecorn-launcher")]
struct Tool {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
pub(super) enum Command {
    /// Compile an application from source in a disposable guest
    Compile(OutputArgs),
    /// Compile a Mix project and the Hex packages its lock pins
    CompileProject(OutputArgs),
    /// Resolve a Mix project's Hex dependencies into a new mix.lock
    LockProject(RequestArgs),
    /// Combine cooked or compiled bundles into one
    Compose(OutputArgs),
    /// Report imports, literal function references, and selected instructions
    Calls(RequestArgs),
    /// Validate and read a bundle for a host reload
    ReloadRequest(OutputArgs),
}

pub(super) fn help() -> clap::builder::StyledStr {
    let commands = Command::augment_subcommands(clap::Command::new("application"));
    let names = commands
        .get_subcommands()
        .map(clap::Command::get_name)
        .collect::<Vec<_>>();
    clap::builder::StyledStr::from(format!(
        "Application subcommands: {}. Pass --help after a subcommand for its options.",
        names.join(", ")
    ))
}

#[derive(Args)]
pub(super) struct RequestArgs {
    #[arg(long)]
    runtime: PathBuf,
    /// JSON request file
    #[arg(long)]
    request: PathBuf,
}

#[derive(Args)]
pub(super) struct OutputArgs {
    #[command(flatten)]
    input: RequestArgs,
    /// Output file or bundle directory (must not already exist)
    #[arg(long)]
    output: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    application: ApplicationSpec,
    sources: BTreeMap<String, String>,
    #[serde(default)]
    dependencies: Vec<PathBuf>,
    #[serde(default)]
    options: CompileOptions,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    project: PathBuf,
    #[serde(default)]
    options: ProjectOptions,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    project: PathBuf,
    #[serde(default)]
    options: LockOptions,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reload {
    bundle: PathBuf,
    purge: crate::Purge,
    code_change: Vec<String>,
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Calls {
    bundle: PathBuf,
    #[serde(
        default = "GuestLimits::project",
        deserialize_with = "GuestLimits::deserialize_project"
    )]
    limits: GuestLimits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Compose {
    bundles: Vec<PathBuf>,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Report {
    Compiled {
        digest: String,
        diagnostics: Vec<CompileDiagnostic>,
        calls: Option<Vec<CallReport>>,
    },
    Locked {
        lock: String,
    },
    Failed {
        diagnostics: Vec<CompileDiagnostic>,
    },
    Composed {
        digest: String,
    },
    Error {
        message: String,
    },
    ReloadRequest,
    ReloadRejected {
        reason: &'static str,
        details: Vec<String>,
    },
    Inspected {
        calls: Vec<CallReport>,
    },
}

/// Application command errors go to stdout as JSON reports.
pub fn main(arguments: Vec<OsString>) -> i32 {
    let tool = match Tool::try_parse_from(arguments) {
        Ok(tool) => tool,
        Err(error) if error.use_stderr() => {
            return print_error(error.to_string(), error.exit_code());
        }
        Err(help) => {
            let _ = help.print();
            return 0;
        }
    };
    let report = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start Tokio")
        .and_then(|tokio| tokio.block_on(run(tool.command)));
    let result = report.and_then(|report| Ok(serde_json::to_string(&report)?));
    match result {
        Ok(json) => {
            println!("{json}");
            0
        }
        Err(error) => print_error(format!("{error:#}"), 1),
    }
}

fn print_error(message: String, status: i32) -> i32 {
    if let Ok(json) = serde_json::to_string(&Report::Error { message }) {
        println!("{json}");
    }
    status
}

fn request<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let data = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&data).with_context(|| format!("parse {}", path.display()))
}

fn publish(result: Result<Compilation, Error>, output: PathBuf) -> Result<Report> {
    match result {
        Ok(Compilation {
            bundle,
            diagnostics,
            calls,
        }) => {
            let digest = bundle.digest().to_owned();
            bundle.persist(output)?;
            Ok(Report::Compiled {
                digest,
                diagnostics,
                calls,
            })
        }
        Err(Error::Compile { diagnostics }) => Ok(Report::Failed { diagnostics }),
        Err(error) => Err(error.into()),
    }
}

async fn run(command: Command) -> Result<Report> {
    match command {
        Command::Compile(OutputArgs { input, output }) => {
            let wire: Request = request(&input.request)?;
            let request = CompileRequest {
                application: wire.application,
                sources: wire
                    .sources
                    .into_iter()
                    .map(|(path, source)| (path, source.into_bytes()))
                    .collect(),
                dependencies: wire.dependencies,
            };
            publish(
                Runtime::load(input.runtime)?
                    .compile(request, wire.options)
                    .await,
                output,
            )
        }
        Command::CompileProject(OutputArgs { input, output }) => {
            let wire: Project = request(&input.request)?;
            let project = ProjectRequest::from_directory(&wire.project)?;
            publish(
                Runtime::load(input.runtime)?
                    .compile_project(project, wire.options)
                    .await,
                output,
            )
        }
        Command::LockProject(input) => {
            let wire: Lock = request(&input.request)?;
            let project = ProjectRequest::from_directory(&wire.project)?;
            match Runtime::load(input.runtime)?
                .lock_project(project, wire.options)
                .await
            {
                Ok(lock) => Ok(Report::Locked {
                    lock: String::from_utf8(lock).context("mix.lock is not UTF-8")?,
                }),
                Err(Error::Compile { diagnostics }) => Ok(Report::Failed { diagnostics }),
                Err(error) => Err(error.into()),
            }
        }
        Command::Compose(OutputArgs { input, output }) => {
            let wire: Compose = request(&input.request)?;
            let bundle = Runtime::load(input.runtime)?
                .compose_bundles(wire.bundles)
                .await?;
            let digest = bundle.digest().to_owned();
            bundle.persist(output)?;
            Ok(Report::Composed { digest })
        }
        Command::ReloadRequest(OutputArgs { input, output }) => {
            use crate::protocol;
            let wire: Reload = request(&input.request)?;
            let runtime = Runtime::load(input.runtime)?;
            let bundle =
                match runtime.reload_bundle(&wire.bundle, protocol::MAX_HOST_FRAME_BYTES as u64) {
                    Ok(bundle) => bundle,
                    Err(Error::Reload(crate::ReloadFailure::Rejected { reason, names })) => {
                        return Ok(Report::ReloadRejected {
                            reason: reason.as_str(),
                            details: names,
                        });
                    }
                    Err(error) => return Err(error.into()),
                };
            let payload = bundle.into_request(wire.purge, wire.code_change);
            let bytes =
                protocol::host_call_payload("kettlecorn_reloader", payload, wire.timeout_ms)?;
            use std::io::Write;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&output)
                .and_then(|mut file| file.write_all(&bytes))
                .with_context(|| format!("write {}", output.display()))?;
            Ok(Report::ReloadRequest)
        }
        Command::Calls(input) => {
            let wire: Calls = request(&input.request)?;
            match Runtime::load(input.runtime)?
                .calls(wire.bundle, wire.limits)
                .await
            {
                Ok(calls) => Ok(Report::Inspected { calls }),
                Err(Error::Compile { diagnostics }) => Ok(Report::Failed { diagnostics }),
                Err(error) => Err(error.into()),
            }
        }
    }
}
