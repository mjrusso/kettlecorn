use super::bundle;
use super::{CompileDiagnostic, GuestLimits, blocking};
use crate::engine::{
    Cancellation, ExecutionOutcome, GuestOptions, Mode, NetworkAccess, PreparedRuntime,
    RootOptions, Usage, streams::Streams,
};
use crate::{Error, NetworkRules, Runtime};
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

const WORKSPACE: &str = "job";

pub(super) trait Operation: Send + Sized + 'static {
    const KIND: Kind;
    type Report: DeserializeOwned;
    type Output: Send + 'static;

    fn stage(&self, workspace: &Path) -> Result<Vec<u8>>;
    fn collect(self, workspace: &Path, report: Self::Report) -> Result<Self::Output, Error>;
}

#[derive(Clone, Copy)]
pub(super) struct Kind {
    name: &'static str,
    job: &'static str,
    tools: &'static [&'static str],
    hex: bool,
    report_limit: u64,
    diagnostic_file: Option<&'static str>,
}

impl Kind {
    pub const COMPILE: Self = Self {
        name: "compiler",
        job: "compile",
        report_limit: 1024 * 1024,
        diagnostic_file: None,
        tools: &[],
        hex: false,
    };
    pub const PROJECT: Self = Self {
        name: "project compiler",
        job: "compile_project",
        tools: &["mix"],
        ..Self::COMPILE
    };
    pub const REQUIREMENTS: Self = Self {
        job: "requirements",
        ..Self::PROJECT
    };
    pub const PACKAGE_PLAN: Self = Self {
        name: "packages",
        job: "plan_packages",
        diagnostic_file: Some("mix.lock"),
        ..Self::COMPILE
    };
    pub const PACKAGE_DOWNLOAD: Self = Self {
        job: "download_packages",
        hex: true,
        ..Self::PACKAGE_PLAN
    };
    pub const PACKAGE_RESOLVE: Self = Self {
        job: "resolve_packages",
        tools: &["hex_core", "hex_solver"],
        ..Self::PACKAGE_DOWNLOAD
    };
    pub const INSPECT: Self = Self {
        name: "reader",
        job: "inspect",
        report_limit: 16 * 1024 * 1024,
        ..Self::COMPILE
    };
}

/// Runs one operation in a disposable guest without host calls or standard streams.
pub(super) struct Job {
    root: TempDir,
    usage: Arc<Usage>,
    prepared: PreparedRuntime,
}

impl Job {
    pub(super) async fn execute<O: Operation>(
        runtime: &Runtime,
        limits: &GuestLimits,
        operation: O,
    ) -> Result<O::Output, Error> {
        let runtime = runtime.clone();
        let limits = limits.clone();
        let kind = O::KIND;
        let (job, operation) = blocking(move || {
            let job = Self::stage(&runtime, &limits, &operation)?;
            Ok::<_, Error>((job, operation))
        })
        .await??;
        let Self {
            root,
            usage,
            prepared,
        } = job;
        Self::run(prepared, &usage, kind.name)
            .await
            .map_err(Error::Execution)?;
        blocking(move || {
            let workspace = root.path().join("root").join(WORKSPACE);
            bundle::require_directory(&workspace).map_err(Error::Application)?;
            let bytes = bundle::read_regular(&workspace.join("report.json"), kind.report_limit)
                .map_err(Error::Application)?;
            let context = || format!("parse {} report", kind.name);
            let report: serde_json::Value = serde_json::from_slice(&bytes)
                .with_context(context)
                .map_err(Error::Application)?;
            if let Some(error) = report.get("error") {
                let error = error
                    .as_str()
                    .context("report error must be a string")
                    .with_context(context)
                    .map_err(Error::Application)?;
                return Err(Error::compile(vec![CompileDiagnostic::error(
                    kind.diagnostic_file.map(str::to_owned),
                    error.to_owned(),
                )]));
            }
            let report = serde_json::from_value(report)
                .with_context(context)
                .map_err(Error::Application)?;
            operation.collect(&workspace, report)
        })
        .await?
    }

    fn stage<O: Operation>(
        runtime: &Runtime,
        limits: &GuestLimits,
        operation: &O,
    ) -> Result<Self, Error> {
        let kind = O::KIND;
        let root = bundle::private_tempdir()
            .with_context(|| format!("create {} root", kind.name))
            .map_err(Error::Preparation)?;
        let mut guest = GuestOptions {
            framed: false,
            mode: Mode::Job(kind.job),
            max_memory: Some(limits.max_memory),
            max_lifetime: Some(limits.max_lifetime),
            max_fuel: limits.max_fuel,
            http: if kind.hex {
                NetworkAccess::Only(
                    NetworkRules::new(["repo.hex.pm:443".parse().expect("valid rule")])
                        .expect("one rule"),
                )
            } else {
                NetworkAccess::Denied
            },
            ..GuestOptions::new(root.path().join("root"))
        };
        let mut directories = Vec::new();
        for app in kind.tools {
            let tool = runtime.application.tool(app);
            bundle::require_directory(&tool)
                .with_context(|| format!("the runtime does not include {app}"))
                .map_err(Error::Preparation)?;
            directories.push((tool, format!("/tools/{app}").into()));
            guest.code_paths.push(format!("/tools/{app}/ebin"));
        }
        let root_options = RootOptions {
            directories,
            ..RootOptions::default()
        };
        runtime
            .populate_root(&guest.root, &root_options)
            .map_err(Error::Preparation)?;
        let directory = guest.root.join(WORKSPACE);
        (|| {
            fs::create_dir(&directory)?;
            let request = operation.stage(&directory)?;
            Ok(fs::write(directory.join("request.json"), request)?)
        })()
        .map_err(Error::Preparation)?;
        let usage = guest.usage.clone();
        let prepared = runtime.prepare(guest)?;
        Ok(Self {
            root,
            usage,
            prepared,
        })
    }

    async fn run(prepared: PreparedRuntime, usage: &Usage, name: &str) -> Result<()> {
        let streams = Streams::new(tokio::io::empty(), tokio::io::empty(), tokio::io::empty());
        match prepared.run(streams, Cancellation::new()).await {
            ExecutionOutcome::Exited { code: 0 } => Ok(()),
            ExecutionOutcome::Exited { code } if usage.memory_growth_denied() => {
                bail!("{name} VM exited with status {code}. Linear memory growth was denied.")
            }
            ExecutionOutcome::Timeout => bail!("{name} VM exceeded its lifetime"),
            ExecutionOutcome::OutOfFuel => bail!("{name} VM ran out of fuel"),
            ExecutionOutcome::Failed { error } => Err(error.context(format!("run {name} VM"))),
            other => bail!("{name} VM stopped before completing: {other:?}"),
        }
    }
}
