use super::bundle;
use super::{CompileDiagnostic, GuestLimits, blocking};
use crate::engine::{
    Cancellation, ExecutionOutcome, GuestOptions, Mode, NetworkAccess, PreparedRuntime,
    RootOptions, streams::Streams,
};
use crate::{Error, Runtime};
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// What a job's guest gets beyond its workspace: by default nothing.
#[derive(Default)]
pub(super) struct Access {
    pub http: NetworkAccess,
    /// Applications from the runtime's `tools/`, each at `/tools/<app>` on the code path.
    pub tools: &'static [&'static str],
}

#[derive(Clone, Copy)]
pub(super) struct Kind {
    name: &'static str,
    module: &'static str,
    workspace: &'static str,
    report_limit: u64,
    diagnostic_file: Option<&'static str>,
}

impl Kind {
    pub const COMPILE: Self = Self {
        name: "compiler",
        module: "Elixir.Kettlecorn.Compiler",
        workspace: "compile",
        report_limit: 1024 * 1024,
        diagnostic_file: None,
    };
    pub const PROJECT: Self = Self {
        name: "project compiler",
        module: "Elixir.Kettlecorn.ProjectCompiler",
        workspace: "project",
        ..Self::COMPILE
    };
    pub const PACKAGES: Self = Self {
        name: "packages",
        module: "Elixir.Kettlecorn.Packages",
        workspace: "packages",
        diagnostic_file: Some("mix.lock"),
        ..Self::COMPILE
    };
    pub const INSPECT: Self = Self {
        name: "reader",
        module: "Elixir.Kettlecorn.Inspector",
        workspace: "inspect",
        report_limit: 16 * 1024 * 1024,
        ..Self::COMPILE
    };
}

/// A disposable guest with no host calls or standard streams that runs one guest
/// module's `run/0` over files staged in its workspace.
pub(super) struct Job {
    kind: Kind,
    root: TempDir,
    guest: GuestOptions,
    prepared: PreparedRuntime,
}

impl Job {
    pub(super) async fn execute<T, R>(
        runtime: &Runtime,
        kind: Kind,
        limits: &GuestLimits,
        access: Access,
        write: impl FnOnce(&Path) -> Result<Vec<u8>> + Send + 'static,
        read: impl FnOnce(&Path, T) -> Result<R, Error> + Send + 'static,
    ) -> Result<R, Error>
    where
        T: DeserializeOwned,
        R: Send + 'static,
    {
        let runtime = runtime.clone();
        let limits = limits.clone();
        let job = blocking(move || Self::stage(&runtime, kind, &limits, access, write)).await??;
        job.run().await.map_err(Error::Execution)?;
        blocking(move || {
            let workspace = job.workspace().map_err(Error::Application)?;
            let kind = job.kind;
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
            let report = if kind.workspace == "packages" {
                report
                    .get("ok")
                    .cloned()
                    .context("expected a packages reply")
                    .map_err(Error::Application)?
            } else {
                report
            };
            let report = serde_json::from_value(report)
                .with_context(context)
                .map_err(Error::Application)?;
            read(&workspace, report)
        })
        .await?
        .map_err(|error| match error {
            Error::Application(error) if error.is::<bundle::OutputLimit>() => {
                Error::ApplicationOutputLimit(error)
            }
            error => error,
        })
    }

    fn stage(
        runtime: &Runtime,
        kind: Kind,
        limits: &GuestLimits,
        access: Access,
        write: impl FnOnce(&Path) -> Result<Vec<u8>>,
    ) -> Result<Self, Error> {
        let root = bundle::private_tempdir()
            .with_context(|| format!("create {} root", kind.name))
            .map_err(Error::Preparation)?;
        let mut guest = GuestOptions {
            framed: false,
            mode: Mode::Tool(kind.module),
            max_memory: Some(limits.max_memory),
            max_lifetime: Some(limits.max_lifetime),
            max_fuel: limits.max_fuel,
            http: access.http,
            ..GuestOptions::new(root.path().join("root"))
        };
        let mut directories = Vec::new();
        for app in access.tools {
            let tool = runtime.tool(app);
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
        let directory = guest.root.join(kind.workspace);
        (|| {
            fs::create_dir(&directory)?;
            let request = write(&directory)?;
            Ok(fs::write(directory.join("request.json"), request)?)
        })()
        .map_err(Error::Preparation)?;
        let prepared = runtime.prepare(&guest)?;
        Ok(Self {
            kind,
            root,
            guest,
            prepared,
        })
    }

    async fn run(&self) -> Result<()> {
        let streams = Streams::new(tokio::io::empty(), tokio::io::empty(), tokio::io::empty());
        let name = self.kind.name;
        match self
            .prepared
            .run(self.guest.clone(), streams, Cancellation::new())
            .await
        {
            ExecutionOutcome::Exited { code: 0 } => Ok(()),
            ExecutionOutcome::Exited { code } if self.guest.usage.memory_growth_denied() => {
                bail!("{name} VM exited with status {code}. Linear memory growth was denied.")
            }
            ExecutionOutcome::Timeout => bail!("{name} VM exceeded its lifetime"),
            ExecutionOutcome::OutOfFuel => bail!("{name} VM ran out of fuel"),
            ExecutionOutcome::Failed { error } => Err(error.context(format!("run {name} VM"))),
            other => bail!("{name} VM stopped before completing: {other:?}"),
        }
    }

    /// Verify the workspace is still a directory before reading guest output.
    fn workspace(&self) -> Result<PathBuf> {
        let workspace = self.root.path().join("root").join(self.kind.workspace);
        bundle::require_directory(&workspace)?;
        Ok(workspace)
    }
}
