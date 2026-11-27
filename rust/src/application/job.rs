use super::GuestLimits;
use super::bundle;
use crate::Runtime;
use crate::engine::{
    Cancellation, ExecutionOutcome, GuestOptions, Mode, NetworkAccess, PreparedRuntime,
    RootOptions, streams::Streams,
};
use anyhow::{Context, Result, bail};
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

/// A disposable guest with no host calls or standard streams that runs one guest
/// module's `run/0` over files staged in its workspace.
pub(super) struct Job {
    name: &'static str,
    workspace: &'static str,
    root: TempDir,
    guest: GuestOptions,
    prepared: PreparedRuntime,
}

impl Job {
    pub(super) fn stage(
        runtime: &Runtime,
        (name, module, workspace): (&'static str, &'static str, &'static str),
        limits: &GuestLimits,
        access: Access,
        write: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Self> {
        let root = bundle::private_tempdir().with_context(|| format!("create {name} root"))?;
        let mut guest = GuestOptions {
            framed: false,
            mode: Mode::Tool(module),
            max_memory: Some(limits.max_memory),
            max_lifetime: Some(limits.max_lifetime),
            max_fuel: limits.max_fuel,
            http: access.http,
            ..GuestOptions::new(root.path().join("root"))
        };
        let mut directories = Vec::new();
        for app in access.tools {
            let tool = runtime.directory().join("tools").join(app);
            bundle::require_directory(&tool)
                .with_context(|| format!("the runtime does not include {app}"))?;
            directories.push((tool, format!("/tools/{app}").into()));
            guest.code_paths.push(format!("/tools/{app}/ebin"));
        }
        let root_options = RootOptions {
            directories,
            ..RootOptions::default()
        };
        runtime.populate_root(&guest.root, &root_options)?;
        let directory = guest.root.join(workspace);
        fs::create_dir(&directory)?;
        write(&directory)?;
        let prepared = runtime.prepare(&guest)?;
        Ok(Self {
            name,
            workspace,
            root,
            guest,
            prepared,
        })
    }

    pub(super) async fn run(&self) -> Result<()> {
        let streams = Streams::new(tokio::io::empty(), tokio::io::empty(), tokio::io::empty());
        let name = self.name;
        match self
            .prepared
            .run(self.guest.clone(), streams, Cancellation::new())
            .await
        {
            ExecutionOutcome::Exited { code: 0 } => Ok(()),
            ExecutionOutcome::Timeout => bail!("{name} VM exceeded its lifetime"),
            ExecutionOutcome::OutOfFuel => bail!("{name} VM ran out of fuel"),
            ExecutionOutcome::Failed { error } => Err(error.context(format!("run {name} VM"))),
            other => bail!("{name} VM stopped before completing: {other:?}"),
        }
    }

    /// Verify the workspace is still a directory before reading guest output.
    pub(super) fn workspace(&self) -> Result<PathBuf> {
        let workspace = self.root.path().join("root").join(self.workspace);
        bundle::require_directory(&workspace)?;
        Ok(workspace)
    }
}
