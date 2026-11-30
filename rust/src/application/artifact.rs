use super::bundle::{self, BundleImage, Files, Policy};
use super::{
    ApplicationCache, CallReport, Compilation, CompileDiagnostic, GuestLimits, blocking, inspect,
};
use crate::engine::ArtifactStore;
use crate::engine::runtime_applications::{Compatibility, RuntimeApplications};
use crate::{Error, Runtime};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::io::Read;

pub(super) struct Built {
    pub image: BundleImage,
    pub diagnostics: Vec<CompileDiagnostic>,
}

#[derive(Clone)]
pub(super) struct CacheSlot {
    store: ArtifactStore,
    key: String,
}

const MAX_METADATA: usize = 64 * 1024 * 1024;
const MAX_CACHE_ENTRY: u64 =
    bundle::MAX_BYTES + MAX_METADATA as u64 + (bundle::MAX_FILES as u64 * 1030) + 4;

#[derive(Serialize, Deserialize)]
struct Reports {
    diagnostics: Vec<CompileDiagnostic>,
    calls: Option<Vec<CallReport>>,
}

impl CacheSlot {
    pub(super) fn new(
        store: ArtifactStore,
        runtime_digest: &[u8; 32],
        kind: &[u8],
        flags: &[u8],
        inputs: impl FnOnce(&mut Sha256),
    ) -> Self {
        let mut digest = Sha256::new();
        bundle::hash_bytes(&mut digest, kind);
        bundle::hash_bytes(&mut digest, flags);
        bundle::hash_bytes(&mut digest, runtime_digest);
        inputs(&mut digest);
        Self {
            store,
            key: format!("{:x}", digest.finalize()),
        }
    }

    pub(super) fn read<T: DeserializeOwned>(&self) -> Option<(Files, T)> {
        let entry = self.store.read(&self.key, MAX_CACHE_ENTRY).ok()?;
        unpack(&entry).ok()
    }

    pub(super) fn write(&self, files: &Files, metadata: &impl Serialize) {
        if let Ok(bytes) = pack(files, metadata) {
            let _ = self.store.write(&self.key, &bytes);
        }
    }

    fn compiled(&self, installed: &RuntimeApplications, policy: Policy) -> Option<Compilation> {
        let (files, reports): (_, Reports) = self.read()?;
        let image = BundleImage::from_files(files).ok()?;
        if !image.conflicts(installed, policy).is_empty() {
            return None;
        }
        Some(Compilation {
            bundle: image.materialize(&installed.compatibility).ok()?,
            diagnostics: reports.diagnostics,
            calls: reports.calls,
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

pub(super) struct CompileCache {
    pub location: ApplicationCache,
    pub version: &'static [u8],
    pub policy: Policy,
    pub calls: bool,
}

impl Runtime {
    pub(super) async fn compile_cached<T: Send + 'static>(
        &self,
        config: CompileCache,
        limits: &GuestLimits,
        prepare: impl FnOnce(&RuntimeApplications) -> Result<T, Error> + Send + 'static,
        hash: impl FnOnce(&T, &mut Sha256) + Send + 'static,
        build: impl AsyncFnOnce(T) -> Result<Built, Error>,
    ) -> Result<Compilation, Error> {
        limits.check()?;
        let CompileCache {
            location,
            version,
            policy,
            calls,
        } = config;
        let runtime = self.clone();
        let (input, cache, cached) = blocking(move || {
            let installed = runtime.runtime_applications()?;
            let store = location.applications()?;
            let digest = &runtime.application.digest;
            let input = prepare(installed)?;
            let cache = store.map(|store| {
                CacheSlot::new(store, digest, version, &[u8::from(calls)], |key| {
                    hash(&input, key);
                })
            });
            let cached = cache
                .as_ref()
                .and_then(|slot| slot.compiled(installed, policy));
            Ok::<_, Error>((input, cache, cached))
        })
        .await??;
        if let Some(outcome) = cached {
            return Ok(outcome);
        }
        let installed = self.runtime_applications()?;
        let built = build(input).await?;
        let conflicts = built.image.conflicts(installed, policy);
        if !conflicts.is_empty() {
            return Err(Error::compile(
                conflicts
                    .into_iter()
                    .map(|conflict| CompileDiagnostic::error(None, conflict.to_string()))
                    .chain(built.diagnostics)
                    .collect(),
            ));
        }
        self.finish(built, installed.compatibility.clone(), calls, limits, cache)
            .await
    }

    /// With calls, the bundle holds exactly the stripped `.beam` files the reports describe.
    async fn finish(
        &self,
        built: Built,
        compatibility: Compatibility,
        calls: bool,
        limits: &GuestLimits,
        cache: Option<CacheSlot>,
    ) -> Result<Compilation, Error> {
        let Built {
            mut image,
            diagnostics,
        } = built;
        let reports = if calls {
            let inspection =
                inspect::inspect(self, bundle::inspection_files(image.applications()), limits)
                    .await?;
            image.replace_beams(inspection.stripped);
            Some(inspection.reports)
        } else {
            None
        };
        blocking(move || {
            let files = cache.as_ref().map(|_| image.clone().into_files());
            let bundle = image.materialize(&compatibility)?;
            if let Some((cache, files)) = cache.zip(files) {
                cache.write(
                    &files,
                    &Reports {
                        diagnostics: diagnostics.clone(),
                        calls: reports.clone(),
                    },
                );
            }
            Ok::<_, anyhow::Error>(Compilation {
                bundle,
                diagnostics,
                calls: reports,
            })
        })
        .await?
        .map_err(Error::Application)
    }
}
