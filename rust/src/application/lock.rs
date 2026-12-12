use super::bundle::Files;
use super::job::{Job, Kind, Operation};
use super::packages::Requirement;
use super::project::{ProjectRequest, check_files, stage_sources};
use super::{ApplicationCache, GuestLimits};
use crate::{Error, Runtime};
use anyhow::anyhow;
use serde::Deserialize;
use std::path::Path;

/// Limits and package cache used by [`Runtime::lock_project`].
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LockOptions {
    /// Resource limits for the resolver guests.
    #[serde(deserialize_with = "GuestLimits::deserialize_project")]
    pub limits: GuestLimits,
    /// The package cache for downloaded Hex tarballs. Use the same value as
    /// `ProjectOptions::packages`.
    pub packages: ApplicationCache,
}

impl Default for LockOptions {
    fn default() -> Self {
        Self {
            limits: GuestLimits::project(),
            packages: ApplicationCache::default(),
        }
    }
}

#[derive(Deserialize)]
struct Requirements {
    requirements: Vec<Requirement>,
}

impl Runtime {
    /// Resolves a Mix project's production dependencies against the signed Hex registry.
    ///
    /// One guest reads `mix.exs` with no grants. A separate guest with HTTP access
    /// limited to repo.hex.pm resolves the requirements and downloads the packages
    /// for caching. It runs no project or package code.
    ///
    /// Returns the contents of `mix.lock` for the caller to write. To build offline,
    /// use [`Runtime::compile_project`] with a lockfile and downloads disabled.
    pub async fn lock_project(
        &self,
        request: ProjectRequest,
        options: LockOptions,
    ) -> Result<Vec<u8>, Error> {
        options.limits.check()?;
        let files = request.files;
        check_files(&files).map_err(Error::InvalidRequest)?;
        let lock = files.get("mix.lock").cloned();
        let requirements = Job::execute(self, &options.limits, RequirementsJob(files)).await?;
        self.resolve_packages(&options.limits, options.packages, requirements, lock)
            .await
    }
}

struct RequirementsJob(Files);

impl Operation for RequirementsJob {
    const KIND: Kind = Kind::REQUIREMENTS;
    type Report = Requirements;
    type Output = Vec<Requirement>;

    fn stage(&self, workspace: &Path) -> anyhow::Result<Vec<u8>> {
        stage_sources(workspace, &self.0)?;
        Ok(b"{}".to_vec())
    }

    fn collect(self, _: &Path, report: Requirements) -> Result<Self::Output, Error> {
        if report.requirements.len() > 1024 {
            return Err(Error::InvalidRequest(anyhow!("too many dependencies")));
        }
        report
            .requirements
            .iter()
            .try_for_each(Requirement::validate)
            .map_err(Error::InvalidRequest)?;
        Ok(report.requirements)
    }
}
