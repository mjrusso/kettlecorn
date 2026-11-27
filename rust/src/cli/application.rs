use crate::{
    ApplicationCache, ApplicationSpec, CallReport, CompileDiagnostic, CompileOptions,
    CompileOutcome, CompileRequest, GuestLimits, LockOutcome, ProjectOptions, ProjectRequest,
    Runtime,
};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "kettlecorn-launcher")]
struct Tool {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Compile an application from a JSON request in a disposable guest
    Compile {
        #[arg(long)]
        runtime: PathBuf,
        /// JSON file with the application, sources, dependencies, limits, and cache
        #[arg(long)]
        request: PathBuf,
        /// New directory for the compiled bundle
        #[arg(long)]
        output: PathBuf,
    },
    /// Compile a Mix project and the Hex packages its lock pins in disposable guests
    CompileProject {
        #[arg(long)]
        runtime: PathBuf,
        /// JSON file with the project directory, limits, caches, and download policy
        #[arg(long)]
        request: PathBuf,
        /// New directory for the compiled bundle
        #[arg(long)]
        output: PathBuf,
    },
    /// Resolve a Mix project's Hex dependencies into a new mix.lock in disposable guests
    LockProject {
        #[arg(long)]
        runtime: PathBuf,
        /// JSON file with the project directory, limits, and package cache
        #[arg(long)]
        request: PathBuf,
    },
    /// Combine cooked or compiled bundles into one
    Compose {
        #[arg(long)]
        runtime: PathBuf,
        /// New directory for the combined bundle
        #[arg(long)]
        output: PathBuf,
        /// Bundle directories, in configuration order
        #[arg(required = true)]
        bundles: Vec<PathBuf>,
    },
    /// Report imports, literal function references, and selected instructions in a bundle
    Calls {
        #[arg(long)]
        runtime: PathBuf,
        /// The reader's linear memory cap in bytes
        #[arg(long)]
        max_memory: usize,
        /// The reader's lifetime in milliseconds
        #[arg(long)]
        lifetime_ms: u64,
        /// The reader's fuel; unlimited if omitted
        #[arg(long)]
        fuel: Option<u64>,
        bundle: PathBuf,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    application: ApplicationSpec,
    sources: BTreeMap<String, String>,
    dependencies: Vec<PathBuf>,
    max_memory: usize,
    max_lifetime_ms: u64,
    max_fuel: Option<u64>,
    #[serde(default)]
    calls: bool,
    cache: ApplicationCache,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    project: PathBuf,
    max_memory: usize,
    max_lifetime_ms: u64,
    max_fuel: Option<u64>,
    calls: bool,
    cache: ApplicationCache,
    #[serde(default)]
    reuse_package_builds: bool,
    package_directory: Option<PathBuf>,
    packages: ApplicationCache,
    download: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    project: PathBuf,
    max_memory: usize,
    max_lifetime_ms: u64,
    max_fuel: Option<u64>,
    packages: ApplicationCache,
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
    Inspected {
        calls: Vec<CallReport>,
    },
}

/// Prints a JSON report on stdout and returns the exit status. Errors go to stderr.
pub fn main(arguments: Vec<OsString>) -> i32 {
    let tool = match Tool::try_parse_from(arguments) {
        Ok(tool) => tool,
        Err(error) => {
            let _ = error.print();
            return error.exit_code();
        }
    };
    let report = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start Tokio")
        .and_then(|tokio| tokio.block_on(run(tool.command)));
    match report.and_then(|report| Ok(serde_json::to_string(&report)?)) {
        Ok(json) => {
            println!("{json}");
            0
        }
        Err(error) => {
            eprintln!("{error:#}");
            1
        }
    }
}

async fn run(command: Command) -> Result<Report> {
    match command {
        Command::Compile {
            runtime,
            request,
            output,
        } => {
            let request: Request = serde_json::from_slice(
                &std::fs::read(&request).with_context(|| format!("read {}", request.display()))?,
            )
            .context("parse compile request")?;
            let options = CompileOptions {
                limits: GuestLimits {
                    max_memory: request.max_memory,
                    max_lifetime: Duration::from_millis(request.max_lifetime_ms),
                    max_fuel: request.max_fuel,
                },
                calls: request.calls,
                cache: request.cache,
            };
            let request = CompileRequest {
                application: request.application,
                sources: request
                    .sources
                    .into_iter()
                    .map(|(path, source)| (path, source.into_bytes()))
                    .collect(),
                dependencies: request.dependencies,
            };
            Ok(
                match Runtime::load(runtime)?.compile(request, options).await? {
                    CompileOutcome::Compiled {
                        bundle,
                        diagnostics,
                        calls,
                    } => {
                        let digest = bundle.digest().to_owned();
                        bundle.persist(output)?;
                        Report::Compiled {
                            digest,
                            diagnostics,
                            calls,
                        }
                    }
                    CompileOutcome::Failed { diagnostics } => Report::Failed { diagnostics },
                },
            )
        }
        Command::CompileProject {
            runtime,
            request,
            output,
        } => {
            let request: Project = serde_json::from_slice(
                &std::fs::read(&request).with_context(|| format!("read {}", request.display()))?,
            )
            .context("parse project request")?;
            let options = ProjectOptions {
                limits: GuestLimits {
                    max_memory: request.max_memory,
                    max_lifetime: Duration::from_millis(request.max_lifetime_ms),
                    max_fuel: request.max_fuel,
                },
                calls: request.calls,
                cache: request.cache,
                reuse_package_builds: request.reuse_package_builds,
                package_directory: request.package_directory,
                packages: request.packages,
                download: request.download,
            };
            let project = ProjectRequest::from_directory(&request.project)?;
            Ok(
                match Runtime::load(runtime)?
                    .compile_project(project, options)
                    .await?
                {
                    CompileOutcome::Compiled {
                        bundle,
                        diagnostics,
                        calls,
                    } => {
                        let digest = bundle.digest().to_owned();
                        bundle.persist(output)?;
                        Report::Compiled {
                            digest,
                            diagnostics,
                            calls,
                        }
                    }
                    CompileOutcome::Failed { diagnostics } => Report::Failed { diagnostics },
                },
            )
        }
        Command::LockProject { runtime, request } => {
            let request: Lock = serde_json::from_slice(
                &std::fs::read(&request).with_context(|| format!("read {}", request.display()))?,
            )
            .context("parse lock request")?;
            let options = ProjectOptions {
                limits: GuestLimits {
                    max_memory: request.max_memory,
                    max_lifetime: Duration::from_millis(request.max_lifetime_ms),
                    max_fuel: request.max_fuel,
                },
                packages: request.packages,
                ..ProjectOptions::default()
            };
            let project = ProjectRequest::from_directory(&request.project)?;
            Ok(
                match Runtime::load(runtime)?
                    .lock_project(project, options)
                    .await?
                {
                    LockOutcome::Locked { lock } => Report::Locked {
                        lock: String::from_utf8(lock).context("mix.lock is not UTF-8")?,
                    },
                    LockOutcome::Failed { diagnostics } => Report::Failed { diagnostics },
                },
            )
        }
        Command::Compose {
            runtime,
            output,
            bundles,
        } => {
            let bundle = Runtime::load(runtime)?.compose_bundles(bundles).await?;
            let digest = bundle.digest().to_owned();
            bundle.persist(output)?;
            Ok(Report::Composed { digest })
        }
        Command::Calls {
            runtime,
            max_memory,
            lifetime_ms,
            fuel,
            bundle,
        } => {
            let limits = GuestLimits {
                max_memory,
                max_lifetime: Duration::from_millis(lifetime_ms),
                max_fuel: fuel,
            };
            let calls = Runtime::load(runtime)?.calls(bundle, limits).await?;
            Ok(Report::Inspected { calls })
        }
    }
}
