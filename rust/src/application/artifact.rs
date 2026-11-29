use super::bundle::{self, BundleImage, Files};
use super::{
    CallReport, CompileDiagnostic, CompileOutcome, DiagnosticSeverity, GuestLimits, blocking,
    inspect,
};
use crate::engine::runtime_applications::RuntimeApplications;
use crate::engine::{read_artifact, write_artifact};
use crate::{Error, Runtime};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// A compiler's bundle and diagnostics, before [`Runtime::finish`] checks, reads,
/// caches, and publishes it.
pub(super) struct Built {
    pub image: BundleImage,
    pub diagnostics: Vec<CompileDiagnostic>,
}

/// Where a compiled bundle is cached. The key covers whether calls were requested.
pub(super) struct CacheEntry {
    pub directory: PathBuf,
    pub key: String,
}

/// A published bundle's files, as cached.
#[derive(Serialize, Deserialize)]
struct Artifact {
    files: Files,
    diagnostics: Vec<CompileDiagnostic>,
    calls: Option<Vec<CallReport>>,
}

impl CacheEntry {
    /// Revalidate a cached bundle against the current runtime before publishing it.
    pub(super) fn read(&self, installed: &RuntimeApplications) -> Option<CompileOutcome> {
        let artifact: Artifact =
            serde_json::from_slice(&read_artifact(&self.directory, &self.key)?).ok()?;
        let image = BundleImage::from_files(artifact.files).ok()?;
        check(&image, installed).ok()?;
        Some(CompileOutcome::Compiled {
            bundle: image.materialize(&installed.compatibility).ok()?,
            diagnostics: artifact.diagnostics,
            calls: artifact.calls,
        })
    }
}

impl Runtime {
    /// Checks a compiled bundle against the runtime, reads every application's
    /// calls if `calls` is set, caches it, and publishes it. With calls, the bundle
    /// holds exactly the stripped `.beam` files the reports describe.
    pub(super) async fn finish(
        &self,
        built: Built,
        installed: Arc<RuntimeApplications>,
        calls: bool,
        limits: &GuestLimits,
        cache: Option<CacheEntry>,
    ) -> Result<CompileOutcome, Error> {
        let Built {
            mut image,
            diagnostics,
        } = built;
        if let Err(error) = check(&image, &installed) {
            let refusal = CompileDiagnostic {
                severity: DiagnosticSeverity::Error,
                file: None,
                line: None,
                column: None,
                message: format!("{error:#}"),
            };
            return Ok(CompileOutcome::Failed {
                diagnostics: std::iter::once(refusal).chain(diagnostics).collect(),
            });
        }
        let reports = if calls {
            let inspection = inspect::inspect(self, bundle::beams(image.applications()), limits)
                .await
                .map_err(Error::Execution)?;
            if !inspection.refused.is_empty() {
                return Ok(CompileOutcome::Failed {
                    diagnostics: inspection.refused.into_iter().map(super::refused).collect(),
                });
            }
            image.replace_beams(inspection.stripped);
            Some(inspection.reports)
        } else {
            None
        };
        blocking(move || {
            if let Some(cache) = &cache {
                let artifact = Artifact {
                    files: image.clone().into_files(),
                    diagnostics: diagnostics.clone(),
                    calls: reports.clone(),
                };
                if let Ok(bytes) = serde_json::to_vec(&artifact) {
                    write_artifact(&cache.directory, &cache.key, &bytes);
                }
            }
            Ok(CompileOutcome::Compiled {
                bundle: image.materialize(&installed.compatibility)?,
                diagnostics,
                calls: reports,
            })
        })
        .await?
        .map_err(Error::Application)
    }
}

/// The runtime applications and modules a bundle may not replace, and modules
/// defined by more than one application.
fn check(image: &BundleImage, installed: &RuntimeApplications) -> Result<()> {
    installed.check_bundle(image.applications())?;
    bundle::module_owners(image.applications())?;
    Ok(())
}
