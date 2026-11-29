use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Compatibility {
    protocol: u32,
    elixir: String,
    otp: String,
}

impl Compatibility {
    pub(super) fn read_runtime(runtime: &Path) -> Result<Self> {
        let mut metadata: Self =
            serde_json::from_reader(File::open(runtime.join("manifest.json"))?)?;
        metadata
            .otp
            .truncate(metadata.otp.find('.').unwrap_or(metadata.otp.len()));
        Ok(metadata)
    }
}

/// The runtime's applications in `root/lib` and `tools/` and their modules. Bundles may
/// replace the libraries that `launch/libraries` lists; the other applications are core.
pub(crate) struct RuntimeApplications {
    pub compatibility: Compatibility,
    applications: BTreeSet<String>,
    core: BTreeSet<String>,
    modules: BTreeMap<String, String>,
}

impl RuntimeApplications {
    pub(crate) fn read(
        directories: impl IntoIterator<Item = PathBuf>,
        libraries: &BTreeSet<String>,
        compatibility: Compatibility,
    ) -> Result<Self> {
        let mut applications = BTreeSet::new();
        let mut modules = BTreeMap::new();
        for directory in directories {
            let entries = fs::read_dir(&directory)
                .with_context(|| format!("read {}", directory.display()))?;
            for entry in entries {
                let entry = entry?;
                let Ok(app) = entry.file_name().into_string() else {
                    continue;
                };
                let ebin = entry.path().join("ebin");
                match fs::read_dir(&ebin) {
                    Ok(files) => {
                        for file in files {
                            if let Some(module) = file?.file_name().to_str().and_then(module_name) {
                                modules.insert(module.to_owned(), app.clone());
                            }
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {}
                    Err(error) => {
                        return Err(error).with_context(|| format!("read {}", ebin.display()));
                    }
                }
                applications.insert(app);
            }
        }
        let core = applications
            .iter()
            .filter(|app| !libraries.contains(app.as_str()))
            .cloned()
            .collect();
        Ok(Self {
            compatibility,
            applications,
            core,
            modules,
        })
    }

    pub(crate) fn has_application(&self, app: &str) -> bool {
        self.applications.contains(app)
    }

    pub(crate) fn module_owner(&self, module: &str) -> Option<&str> {
        self.modules.get(module).map(String::as_str)
    }

    pub(crate) fn protects_application(&self, app: &str) -> bool {
        self.core.contains(app)
    }

    pub(crate) fn protected_module_owner(&self, module: &str) -> Option<&str> {
        self.module_owner(module)
            .filter(|owner| self.protects_application(owner))
    }
}

pub(crate) fn module_name(file: &str) -> Option<&str> {
    file.strip_suffix(".beam")
        .filter(|module| !module.contains('/'))
}
