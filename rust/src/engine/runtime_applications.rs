use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Compatibility {
    protocol: u32,
    elixir: String,
    otp: String,
}

impl Compatibility {
    pub(crate) fn new(protocol: u32, elixir: String, mut otp: String) -> Self {
        otp.truncate(otp.find('.').unwrap_or(otp.len()));
        Self {
            protocol,
            elixir,
            otp,
        }
    }
}

pub(crate) struct ApplicationAssets {
    pub digest: [u8; 32],
    pub compatibility: Compatibility,
    libraries: BTreeSet<String>,
    tools: PathBuf,
    installed: OnceLock<RuntimeApplications>,
}

impl ApplicationAssets {
    pub(super) fn read(directory: &Path, compatibility: Compatibility) -> Result<Self> {
        let launch = directory.join("launch");
        let libraries = fs::read_to_string(launch.join("libraries"))
            .context("read launch/libraries")?
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();
        let hex = fs::read_to_string(launch.join("application-digest"))
            .context("read launch/application-digest")?;
        let hex = hex.trim();
        ensure!(
            super::store::sha256_hex(hex),
            "invalid launch/application-digest"
        );
        let mut digest = [0; 32];
        for (index, byte) in digest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16)?;
        }
        Ok(Self {
            digest,
            compatibility,
            libraries,
            tools: directory.join("tools"),
            installed: OnceLock::new(),
        })
    }

    pub(crate) fn tool(&self, name: &str) -> PathBuf {
        self.tools.join(name)
    }

    pub(super) fn installed(&self, root: &Path) -> Result<&RuntimeApplications> {
        if let Some(installed) = self.installed.get() {
            return Ok(installed);
        }
        let directories = std::iter::once(root.join("root/lib"))
            .chain(self.tools.is_dir().then(|| self.tools.clone()));
        let installed =
            RuntimeApplications::read(directories, &self.libraries, self.compatibility.clone())?;
        Ok(self.installed.get_or_init(|| installed))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Protected {
        applications: BTreeSet<String>,
        modules: BTreeSet<String>,
    }

    #[test]
    fn guest_reload_and_host_compilation_protect_the_same_runtime_assets() {
        let Some(directory) = std::env::var_os("KETTLECORN_TEST_RUNTIME") else {
            return;
        };
        let directory = Path::new(&directory);
        let runtime = crate::Runtime::load(directory).unwrap();
        let installed = runtime.runtime_applications().unwrap();
        let json = fs::read(directory.join("root/protected-reload.json")).unwrap();
        let protected: Protected = serde_json::from_slice(&json).unwrap();

        let modules: BTreeSet<_> = installed
            .modules
            .keys()
            .filter(|module| installed.protected_module_owner(module).is_some())
            .cloned()
            .collect();
        assert_eq!(protected.applications, installed.core);
        assert_eq!(protected.modules, modules);
    }
}
