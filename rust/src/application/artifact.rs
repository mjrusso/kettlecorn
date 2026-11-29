use super::bundle::{self, BundleImage, Files};
use super::{
    CallReport, CompileDiagnostic, CompileOutcome, DiagnosticSeverity, GuestLimits, blocking,
    inspect,
};
use crate::engine::runtime_applications::RuntimeApplications;
use crate::engine::{read_artifact, write_artifact};
use crate::{Error, Runtime};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::Read;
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

const MAX_METADATA: usize = 64 * 1024 * 1024;
#[derive(Serialize, Deserialize)]
struct Reports {
    diagnostics: Vec<CompileDiagnostic>,
    calls: Option<Vec<CallReport>>,
}

impl CacheEntry {
    /// Revalidate a cached bundle against the current runtime before publishing it.
    pub(super) fn read(&self, installed: &RuntimeApplications) -> Option<CompileOutcome> {
        let (files, artifact): (_, Reports) =
            unpack(&read_artifact(&self.directory, &self.key)?).ok()?;
        let image = BundleImage::from_files(files).ok()?;
        check(&image, installed).ok()?;
        Some(CompileOutcome::Compiled {
            bundle: image.materialize(&installed.compatibility).ok()?,
            diagnostics: artifact.diagnostics,
            calls: artifact.calls,
        })
    }
}

// Each entry starts with a length-prefixed JSON report, followed by raw file
// records. Each file has a u16 path length and a u32 payload length.
fn pack(files: &Files, metadata: &impl Serialize) -> Result<Vec<u8>> {
    bundle::bounded(files)?;
    let metadata = serde_json::to_vec(metadata)?;
    ensure!(metadata.len() <= MAX_METADATA, "cached report too large");
    let mut bytes = Vec::new();
    bytes.extend(u32::try_from(metadata.len())?.to_be_bytes());
    bytes.extend(metadata);
    for (path, data) in files {
        bytes.extend(u16::try_from(path.len())?.to_be_bytes());
        bytes.extend(u32::try_from(data.len())?.to_be_bytes());
        bytes.extend(path.as_bytes());
        bytes.extend(data);
    }
    Ok(bytes)
}

fn unpack<T: DeserializeOwned>(mut bytes: &[u8]) -> Result<(Files, T)> {
    let mut length = [0; 4];
    bytes.read_exact(&mut length)?;
    let size = u32::from_be_bytes(length) as usize;
    ensure!(size <= MAX_METADATA, "cached report too large");
    let (metadata, mut bytes) = bytes
        .split_at_checked(size)
        .context("truncated cached report")?;
    let mut files = Files::new();
    let mut remaining = bundle::MAX_BYTES as usize;
    while !bytes.is_empty() {
        ensure!(files.len() < bundle::MAX_FILES, "too many cached files");
        let mut name_length = [0; 2];
        bytes.read_exact(&mut name_length)?;
        bytes.read_exact(&mut length)?;
        let (name, rest) = bytes
            .split_at_checked(usize::from(u16::from_be_bytes(name_length)))
            .context("truncated cached path")?;
        let path = std::str::from_utf8(name)?;
        ensure!(bundle::relative_path(path), "invalid cached path");
        let size = u32::from_be_bytes(length) as usize;
        remaining = remaining
            .checked_sub(size)
            .context("cached files too large")?;
        let (data, rest) = rest
            .split_at_checked(size)
            .context("truncated cached file")?;
        ensure!(
            files.insert(path.to_owned(), data.to_vec()).is_none(),
            "duplicate cached path"
        );
        bytes = rest;
    }
    bundle::bounded(&files)?;
    Ok((files, serde_json::from_slice(metadata)?))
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
                let artifact = Reports {
                    diagnostics: diagnostics.clone(),
                    calls: reports.clone(),
                };
                if let Ok(bytes) = pack(&image.clone().into_files(), &artifact) {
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
