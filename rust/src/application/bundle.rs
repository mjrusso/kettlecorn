use super::{ApplicationBundle, ApplicationSpec};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet, btree_map::Entry};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(super) const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 16_384;

pub(super) type Files = BTreeMap<String, Vec<u8>>;
pub(super) type Applications = BTreeMap<String, Files>;

pub(super) fn private_tempdir() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Compatibility {
    protocol: u32,
    elixir: String,
    otp: String,
}

impl Compatibility {
    fn read_runtime(runtime: &Path) -> Result<Self> {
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
pub(super) struct Installed {
    pub compatibility: Compatibility,
    applications: BTreeSet<String>,
    core: BTreeSet<String>,
    modules: BTreeMap<String, String>,
}

impl Installed {
    pub(super) fn read(runtime: &Path) -> Result<Self> {
        let libraries = fs::read_to_string(runtime.join("launch/libraries"))
            .context("read launch/libraries")?;
        let libraries: BTreeSet<&str> = libraries.lines().collect();
        let mut applications = BTreeSet::new();
        let mut modules = BTreeMap::new();
        let tools = runtime.join("tools");
        let directories = [
            Some(runtime.join("root/lib")),
            tools.is_dir().then_some(tools),
        ];
        for directory in directories.into_iter().flatten() {
            let entries = fs::read_dir(&directory)
                .with_context(|| format!("read {}", directory.display()))?;
            for entry in entries {
                let entry = entry?;
                let Ok(app) = entry.file_name().into_string() else {
                    continue;
                };
                let ebin = entry.path().join("ebin");
                if ebin.is_dir() {
                    for file in fs::read_dir(ebin)? {
                        if let Some(module) = file?.file_name().to_str().and_then(module_name) {
                            modules.insert(module.to_owned(), app.clone());
                        }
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
            compatibility: Compatibility::read_runtime(runtime)?,
            applications,
            core,
            modules,
        })
    }

    pub(super) fn has_application(&self, app: &str) -> bool {
        self.applications.contains(app)
    }

    pub(super) fn module_owner(&self, module: &str) -> Option<&str> {
        self.modules.get(module).map(String::as_str)
    }

    pub(super) fn check_bundle(&self, apps: &Applications) -> Result<()> {
        for (app, files) in apps {
            ensure!(
                !self.core.contains(app),
                "bundle replaces runtime application {app}"
            );
            for name in files.keys() {
                if let Some(module) = name.strip_prefix("ebin/").and_then(module_name)
                    && let Some(owner) = self.module_owner(module)
                {
                    ensure!(
                        !self.core.contains(owner),
                        "module {module} in {app} belongs to runtime application {owner}"
                    );
                }
            }
        }
        Ok(())
    }
}

pub(super) fn application_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
        "invalid application name {name:?}"
    );
    Ok(())
}

pub(super) fn relative_path(path: &str) -> bool {
    path.len() <= 1024
        && !path.contains(['\\', '\0'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && path.split('/').count() <= 32
}

pub(super) fn bounded(files: &Files) -> Result<()> {
    let mut budget = BundleBudget::new();
    for bytes in files.values() {
        budget.add(bytes)?;
    }
    Ok(())
}

struct BundleBudget {
    files: usize,
    bytes: u64,
}

impl BundleBudget {
    fn new() -> Self {
        Self::within(MAX_BYTES)
    }

    fn within(bytes: u64) -> Self {
        Self {
            files: MAX_FILES,
            bytes,
        }
    }

    fn add(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(
            self.files > 0 && bytes.len() as u64 <= self.bytes,
            "application files exceed the size limit"
        );
        self.files -= 1;
        self.bytes -= bytes.len() as u64;
        Ok(())
    }
}

pub(super) fn read_regular(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file(),
        "expected a regular file at {}",
        path.display()
    );
    ensure!(
        metadata.len() <= limit,
        "file is too large: {}",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "file is too large: {}",
        path.display()
    );
    Ok(bytes)
}

pub(super) fn require_directory(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "expected a directory at {}",
        path.display()
    );
    Ok(())
}

pub(super) fn read_tree(directory: &Path) -> Result<Files> {
    read_tree_within(directory, MAX_BYTES)
}

/// Reads the tree, failing once its files hold more than `bytes`.
pub(super) fn read_tree_within(directory: &Path, bytes: u64) -> Result<Files> {
    require_directory(directory)?;
    let mut files = Files::new();
    read_tree_into(directory, "", &mut BundleBudget::within(bytes), &mut files)?;
    Ok(files)
}

fn read_tree_into(
    path: &Path,
    name: &str,
    budget: &mut BundleBudget,
    files: &mut Files,
) -> Result<()> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("read {}", path.display()))?;
    if metadata.is_file() {
        let bytes = read_regular(path, budget.bytes)?;
        budget.add(&bytes)?;
        files.insert(name.to_owned(), bytes);
        return Ok(());
    }
    ensure!(
        metadata.is_dir(),
        "expected a directory or regular file at {}",
        path.display()
    );
    ensure!(budget.files > 0, "too many application paths");
    budget.files -= 1;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let basename = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF-8 path"))?;
        let child = if name.is_empty() {
            basename
        } else {
            format!("{name}/{basename}")
        };
        ensure!(relative_path(&child), "invalid application path {child:?}");
        read_tree_into(&entry.path(), &child, budget, files)?;
    }
    Ok(())
}

pub(super) fn hash_bytes(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

pub(super) fn hash_files(digest: &mut Sha256, files: &Files) {
    digest.update((files.len() as u64).to_be_bytes());
    for (name, bytes) in files {
        hash_bytes(digest, name.as_bytes());
        hash_bytes(digest, bytes);
    }
}

pub(super) fn write_files(directory: &Path, files: &Files) -> Result<()> {
    bounded(files)?;
    for (name, bytes) in files {
        ensure!(relative_path(name), "invalid application path {name:?}");
        let path = directory.join(name);
        fs::create_dir_all(path.parent().unwrap())
            .and_then(|()| fs::write(&path, bytes))
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct BundleImage {
    entry: String,
    applications: Applications,
    config: Vec<u8>,
}

impl BundleImage {
    fn load(dir: &Path, compatibility: &Compatibility) -> Result<Self> {
        let dir = dir.canonicalize()?;
        let actual: Compatibility =
            serde_json::from_slice(&read_regular(&dir.join("kettlecorn.json"), 4096)?)?;
        ensure!(
            &actual == compatibility,
            "incompatible bundle {}",
            dir.display()
        );

        let mut files: Files = read_tree(&dir.join("lib"))?
            .into_iter()
            .map(|(name, bytes)| (format!("lib/{name}"), bytes))
            .collect();
        files.insert("app".into(), read_regular(&dir.join("app"), 1024)?);
        files.insert(
            "sys.config".into(),
            read_regular(&dir.join("sys.config"), MAX_BYTES)?,
        );
        Self::from_files(files)
    }

    /// A bundle from its `app`, `sys.config`, and `lib/<app>/...` files, without
    /// `kettlecorn.json`.
    pub(super) fn from_files(mut files: Files) -> Result<Self> {
        let entry = files.remove("app").context("bundle has no app file")?;
        ensure!(entry.len() <= 1024, "bundle app file is too large");
        let entry = String::from_utf8(entry)?.trim().to_owned();
        application_name(&entry)?;
        let config = files
            .remove("sys.config")
            .context("bundle has no sys.config")?;
        std::str::from_utf8(&config).context("sys.config must be UTF-8")?;
        let mut applications = Applications::new();
        for (name, bytes) in files {
            let (app, path) = name
                .strip_prefix("lib/")
                .and_then(|name| name.split_once('/'))
                .with_context(|| format!("expected lib/<app>/..., found {name}"))?;
            application_name(app)?;
            applications
                .entry(app.to_owned())
                .or_default()
                .insert(path.to_owned(), bytes);
        }
        ensure!(
            applications.contains_key(&entry),
            "bundle entry application {entry} is missing"
        );
        for (name, files) in &applications {
            ensure!(
                files.contains_key(&format!("ebin/{name}.app")),
                "missing {name}.app"
            );
        }
        Ok(Self {
            entry,
            applications,
            config,
        })
    }

    pub(super) fn applications(&self) -> &Applications {
        &self.applications
    }

    /// Replaces the `.beam` files in each application's `ebin/` with `beams`, by file name.
    pub(super) fn replace_beams(&mut self, beams: Applications) {
        for (app, files) in &mut self.applications {
            files.retain(|name, _| name.strip_prefix("ebin/").and_then(module_name).is_none());
            if let Some(replacement) = beams.get(app) {
                files.extend(
                    replacement
                        .iter()
                        .map(|(file, bytes)| (format!("ebin/{file}"), bytes.clone())),
                );
            }
        }
    }

    pub(super) fn into_files(self) -> Files {
        let mut files: Files = self
            .applications
            .into_iter()
            .flat_map(|(app, files)| {
                files
                    .into_iter()
                    .map(move |(name, bytes)| (format!("lib/{app}/{name}"), bytes))
            })
            .collect();
        files.insert("app".into(), format!("{}\n", self.entry).into_bytes());
        files.insert("sys.config".into(), self.config);
        files
    }

    pub(super) fn materialize(self, compatibility: &Compatibility) -> Result<ApplicationBundle> {
        let application = self.entry.clone();
        let mut files = self.into_files();
        files.insert("kettlecorn.json".into(), serde_json::to_vec(compatibility)?);
        let mut digest = Sha256::new();
        hash_files(&mut digest, &files);
        let root = private_tempdir().context("create application bundle")?;
        write_files(root.path(), &files)?;
        Ok(ApplicationBundle {
            application,
            root,
            digest: format!("{:x}", digest.finalize()),
        })
    }
}

pub(super) struct Bundles {
    pub applications: Applications,
    config: Vec<Vec<u8>>,
    entries: Vec<String>,
}

impl Bundles {
    pub(super) fn load(paths: &[PathBuf], installed: &Installed) -> Result<Self> {
        let mut bundles = Self {
            applications: Applications::new(),
            config: Vec::new(),
            entries: Vec::new(),
        };
        let mut budget = BundleBudget::new();
        for path in paths {
            let image = BundleImage::load(path, &installed.compatibility)
                .and_then(|image| installed.check_bundle(&image.applications).map(|()| image))
                .with_context(|| format!("read application bundle {}", path.display()))?;
            for (name, files) in image.applications {
                match bundles.applications.entry(name) {
                    Entry::Vacant(entry) => {
                        for bytes in files.values() {
                            budget.add(bytes)?;
                        }
                        entry.insert(files);
                    }
                    Entry::Occupied(entry) => {
                        ensure!(
                            entry.get() == &files,
                            "conflicting application {}",
                            entry.key()
                        );
                    }
                }
            }
            budget.add(&image.config)?;
            bundles.config.push(image.config);
            bundles.entries.push(image.entry);
        }
        Ok(bundles)
    }

    pub(super) fn beams(&self) -> Applications {
        beams(&self.applications)
    }

    /// Hashes the dependency files and ordered configuration terms used in a source build.
    pub(super) fn hash(&self, digest: &mut Sha256) {
        digest.update((self.applications.len() as u64).to_be_bytes());
        for (name, files) in &self.applications {
            hash_bytes(digest, name.as_bytes());
            hash_files(digest, files);
        }
        digest.update((self.config.len() as u64).to_be_bytes());
        for config in &self.config {
            hash_bytes(digest, config);
        }
    }

    pub(super) fn compose(self) -> Result<BundleImage> {
        ensure!(
            !self.entries.is_empty(),
            "provide at least one application bundle"
        );
        let mut distinct = HashSet::new();
        for entry in &self.entries {
            ensure!(
                distinct.insert(entry),
                "duplicate entry application {entry}"
            );
        }
        let (entry, files) = entry_application(&self.entries);
        self.with_entry(entry, files)
    }

    pub(super) fn with_entry(mut self, entry: String, files: Files) -> Result<BundleImage> {
        ensure!(
            !self.applications.contains_key(&entry),
            "entry application {entry} already exists"
        );
        self.applications.insert(entry.clone(), files);
        module_owners(&self.applications)?;
        Ok(BundleImage {
            entry,
            applications: self.applications,
            config: self.config.join(&b'\n'),
        })
    }
}

/// The `.beam` files in each application's `ebin/`, by file name.
pub(super) fn beams(applications: &Applications) -> Applications {
    applications
        .iter()
        .map(|(app, files)| {
            let beams = files
                .iter()
                .filter_map(|(name, bytes)| {
                    let file = name.strip_prefix("ebin/")?;
                    module_name(file)?;
                    Some((file.to_owned(), bytes.clone()))
                })
                .collect();
            (app.clone(), beams)
        })
        .collect()
}

pub(super) fn module_name(file: &str) -> Option<&str> {
    file.strip_suffix(".beam")
        .filter(|module| !module.contains('/'))
}

pub(super) fn module_owners(apps: &Applications) -> Result<BTreeMap<&str, &str>> {
    let mut owners = BTreeMap::new();
    for (app, files) in apps {
        for name in files.keys() {
            if let Some(module) = name.strip_prefix("ebin/").and_then(module_name)
                && let Some(previous) = owners.insert(module, app.as_str())
            {
                anyhow::bail!("module {module} is defined by {previous} and {app}");
            }
        }
    }
    Ok(owners)
}

pub(super) fn app_resource<'a>(
    spec: &ApplicationSpec,
    modules: impl IntoIterator<Item = &'a str>,
) -> Vec<u8> {
    fn atoms<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
        let quoted: Vec<_> = names.into_iter().map(|name| quote(name, '\'')).collect();
        quoted.join(",")
    }
    let mut properties = vec![
        format!("{{vsn,{}}}", quote(&spec.version, '"')),
        format!("{{modules,[{}]}}", atoms(modules)),
        "{registered,[]}".to_owned(),
        format!(
            "{{applications,[{}]}}",
            atoms(spec.applications.iter().map(String::as_str))
        ),
    ];
    if let Some(module) = &spec.start_module {
        properties.push(format!("{{mod,{{{},[]}}}}", quote(module, '\'')));
    }
    format!(
        "{{application,{},[{}]}}.\n",
        quote(&spec.name, '\''),
        properties.join(",")
    )
    .into_bytes()
}

fn quote(text: &str, delimiter: char) -> String {
    let mut quoted = String::from(delimiter);
    for c in text.chars() {
        match c {
            '\\' => quoted.push_str("\\\\"),
            c if c == delimiter => {
                quoted.push('\\');
                quoted.push(c);
            }
            c if c.is_control() => quoted.push_str(&format!("\\x{{{:x}}}", u32::from(c))),
            c => quoted.push(c),
        }
    }
    quoted.push(delimiter);
    quoted
}

fn entry_application(entries: &[String]) -> (String, Files) {
    let mut digest = Sha256::new();
    for entry in entries {
        hash_bytes(&mut digest, entry.as_bytes());
    }
    let id = format!("{:x}", digest.finalize());
    let spec = ApplicationSpec {
        name: format!("kettlecorn_bundle_{}", &id[..16]),
        version: "1".into(),
        applications: ["kernel", "stdlib"]
            .into_iter()
            .map(String::from)
            .chain(entries.iter().cloned())
            .collect(),
        start_module: None,
    };
    let files = Files::from([(format!("ebin/{}.app", spec.name), app_resource(&spec, []))]);
    (spec.name, files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_resource_quotes_atoms_and_strings() {
        let spec = ApplicationSpec {
            name: "my-app".into(),
            version: r#"1.0"beta"#.into(),
            applications: vec!["kernel".into()],
            start_module: Some("Elixir.It's\\\n".into()),
        };
        let expected = concat!(
            r#"{application,'my-app',[{vsn,"1.0\"beta"},{modules,['Elixir.A','b\'c']},"#,
            r#"{registered,[]},{applications,['kernel']},{mod,{'Elixir.It\'s\\\x{a}',[]}}]}."#,
            "\n",
        );
        let resource = app_resource(&spec, ["Elixir.A", "b'c"]);
        assert_eq!(String::from_utf8(resource).unwrap(), expected);
    }
}
