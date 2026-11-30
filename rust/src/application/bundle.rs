use super::{ApplicationBundle, ApplicationSpec};
use crate::engine::runtime_applications::{Compatibility, RuntimeApplications, module_name};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet, btree_map::Entry};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(super) const MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(super) const MAX_FILES: usize = 16_384;

pub(super) type Files = BTreeMap<String, Vec<u8>>;
pub(super) type Applications = BTreeMap<String, Files>;

pub(super) fn private_tempdir() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

#[derive(Clone, Copy)]
pub(super) enum Policy {
    Source,
    Bundle,
}

pub(super) enum Conflict<'a> {
    ProtectedApplication(&'a str),
    RuntimeModule {
        module: &'a str,
        owner: &'a str,
    },
    DuplicateModule {
        module: &'a str,
        first: &'a str,
        second: &'a str,
    },
}

impl std::fmt::Display for Conflict<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProtectedApplication(app) => {
                write!(f, "bundle replaces runtime application {app}")
            }
            Self::RuntimeModule { module, owner } => write!(
                f,
                "module {module} is already defined by runtime application {owner}"
            ),
            Self::DuplicateModule {
                module,
                first,
                second,
            } => write!(f, "module {module} is defined by {first} and {second}"),
        }
    }
}

pub(super) fn conflicts<'a>(
    apps: &'a Applications,
    installed: &'a RuntimeApplications,
    source: Option<&str>,
) -> Vec<Conflict<'a>> {
    let mut conflicts = Vec::new();
    let mut owners = BTreeMap::new();
    for (app, files) in apps {
        if installed.protects_application(app) {
            conflicts.push(Conflict::ProtectedApplication(app));
        }
        for module in beam_modules(files) {
            let owner = if source == Some(app) {
                installed.module_owner(module)
            } else {
                installed.protected_module_owner(module)
            };
            if let Some(owner) = owner {
                conflicts.push(Conflict::RuntimeModule { module, owner });
            }
            if let Some(first) = owners.insert(module, app.as_str()) {
                conflicts.push(Conflict::DuplicateModule {
                    module,
                    first,
                    second: app,
                });
            }
        }
    }
    conflicts
}

fn check_conflicts(conflicts: Vec<Conflict<'_>>) -> Result<()> {
    if conflicts.is_empty() {
        return Ok(());
    }
    let messages: Vec<_> = conflicts.iter().map(ToString::to_string).collect();
    anyhow::bail!("{}", messages.join("\n"));
}

fn beam_file(path: &str) -> Option<(&str, &str)> {
    let file = path.strip_prefix("ebin/")?;
    Some((file, module_name(file)?))
}

pub(super) fn beam_modules(files: &Files) -> impl Iterator<Item = &str> {
    files
        .keys()
        .filter_map(|name| beam_file(name).map(|(_, module)| module))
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
    let mut directories = HashSet::new();
    budget.add(&[])?;
    for (path, bytes) in files {
        ensure!(relative_path(path), "invalid application path {path:?}");
        budget.add(bytes)?;
        let mut child = path.as_str();
        while let Some((parent, _)) = child.rsplit_once('/') {
            ensure!(
                !files.contains_key(parent),
                "{parent} is both a file and a directory"
            );
            if !directories.insert(parent) {
                break;
            }
            budget.add(&[])?;
            child = parent;
        }
    }
    Ok(())
}

pub(super) struct BundleBudget {
    files: usize,
    bytes: u64,
}

#[derive(Debug)]
pub(super) struct OutputLimit(pub(super) String);

impl std::fmt::Display for OutputLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for OutputLimit {}

impl BundleBudget {
    pub(super) fn new() -> Self {
        Self::within(MAX_BYTES)
    }

    pub(super) fn within(bytes: u64) -> Self {
        Self {
            files: MAX_FILES,
            bytes,
        }
    }

    pub(super) fn read_file(&mut self, path: &Path, limit: u64) -> Result<Vec<u8>> {
        self.require_path()?;
        let bytes = read_regular(path, limit.min(self.bytes))?;
        self.add(&bytes)?;
        Ok(bytes)
    }

    fn require_path(&self) -> Result<()> {
        if self.files == 0 {
            return Err(OutputLimit("too many application paths".into()).into());
        }
        Ok(())
    }

    fn add(&mut self, bytes: &[u8]) -> Result<()> {
        self.require_path()?;
        if bytes.len() as u64 > self.bytes {
            return Err(OutputLimit("application files exceed the size limit".into()).into());
        }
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
    let too_large = || OutputLimit(format!("file is too large: {}", path.display()));
    if metadata.len() > limit {
        return Err(too_large().into());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large().into());
    }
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

pub(super) fn metadata_if_present(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

pub(super) fn read_tree(directory: &Path) -> Result<Files> {
    require_directory(directory)?;
    let mut files = Files::new();
    read_tree_into(directory, "", &mut BundleBudget::new(), &mut files)?;
    Ok(files)
}

pub(super) fn read_tree_into(
    path: &Path,
    name: &str,
    budget: &mut BundleBudget,
    files: &mut Files,
) -> Result<()> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("read {}", path.display()))?;
    if metadata.is_file() {
        let bytes = budget.read_file(path, MAX_BYTES)?;
        files.insert(name.to_owned(), bytes);
        return Ok(());
    }
    ensure!(
        metadata.is_dir(),
        "expected a directory or regular file at {}",
        path.display()
    );
    budget.add(&[])?;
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

pub(super) fn read_applications(dir: &Path, budget: &mut BundleBudget) -> Result<Applications> {
    let lib = dir.join("lib");
    require_directory(&lib)?;
    let mut applications = Applications::new();
    for entry in fs::read_dir(&lib)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF-8 application name"))?;
        application_name(&name)?;
        let path = entry.path();
        require_directory(&path)?;
        let prefix = format!("lib/{name}");
        let mut paths = Files::new();
        read_tree_into(&path, &prefix, budget, &mut paths)?;
        let files = paths
            .into_iter()
            .map(|(path, bytes)| {
                let relative = path
                    .strip_prefix(&prefix)
                    .and_then(|path| path.strip_prefix('/'))
                    .context("expected an application directory")?;
                Ok((relative.to_owned(), bytes))
            })
            .collect::<Result<Files>>()?;
        require_resource(&name, &files)?;
        applications.insert(name, files);
    }
    ensure!(!applications.is_empty(), "bundle contains no applications");
    Ok(applications)
}

fn require_resource(name: &str, files: &Files) -> Result<()> {
    ensure!(
        files.contains_key(&format!("ebin/{name}.app")),
        "missing {name}.app"
    );
    Ok(())
}

pub(super) fn hash_bytes(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

pub(super) fn file_digest(files: &Files) -> String {
    let mut digest = Sha256::new();
    hash_files(&mut digest, files);
    format!("{:x}", digest.finalize())
}

pub(super) fn hash_files<'a, I>(digest: &mut Sha256, files: I)
where
    I: IntoIterator<Item = (&'a String, &'a Vec<u8>)>,
    I::IntoIter: Clone,
{
    let files = files.into_iter();
    digest.update((files.clone().count() as u64).to_be_bytes());
    for (name, bytes) in files {
        hash_bytes(digest, name.as_bytes());
        hash_bytes(digest, bytes);
    }
}

pub(super) fn write_files(directory: &Path, files: &Files) -> Result<()> {
    bounded(files)?;
    for (name, bytes) in files {
        let path = directory.join(name);
        fs::create_dir_all(path.parent().unwrap())
            .and_then(|()| fs::write(&path, bytes))
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

pub(super) fn compatible_directory(
    dir: &Path,
    expected: &Compatibility,
) -> Result<Option<PathBuf>> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("{} is not an application bundle", dir.display()))?;
    let actual = serde_json::from_slice(&read_regular(&dir.join("kettlecorn.json"), 4096)?).ok();
    Ok((actual.as_ref() == Some(expected)).then_some(dir))
}

#[derive(Clone)]
pub(super) struct BundleImage {
    entry: String,
    applications: Applications,
    config: Vec<u8>,
}

impl BundleImage {
    fn load(dir: &Path, compatibility: &Compatibility) -> Result<Self> {
        let verified = compatible_directory(dir, compatibility)?
            .with_context(|| format!("incompatible bundle {}", dir.display()))?;
        Self::read_image(&verified)
    }

    pub(super) fn read_image(dir: &Path) -> Result<Self> {
        let mut budget = BundleBudget::new();
        let entry = budget.read_file(&dir.join("app"), 1024)?;
        let config = budget.read_file(&dir.join("sys.config"), MAX_BYTES)?;
        Self::new(entry, config, read_applications(dir, &mut budget)?)
    }

    /// A bundle from its `app`, `sys.config`, and `lib/<app>/...` files, without
    /// `kettlecorn.json`.
    pub(super) fn from_files(mut files: Files) -> Result<Self> {
        let entry = files.remove("app").context("bundle has no app file")?;
        let config = files
            .remove("sys.config")
            .context("bundle has no sys.config")?;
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
        for (name, files) in &applications {
            require_resource(name, files)?;
        }
        Self::new(entry, config, applications)
    }

    fn new(entry: Vec<u8>, config: Vec<u8>, applications: Applications) -> Result<Self> {
        ensure!(entry.len() <= 1024, "bundle app file is too large");
        let entry = String::from_utf8(entry)?.trim().to_owned();
        application_name(&entry)?;
        std::str::from_utf8(&config).context("sys.config must be UTF-8")?;
        ensure!(
            applications.contains_key(&entry),
            "bundle entry application {entry} is missing"
        );
        Ok(Self {
            entry,
            applications,
            config,
        })
    }

    pub(super) fn into_applications(self) -> Applications {
        self.applications
    }

    pub(super) fn conflicts<'a>(
        &'a self,
        installed: &'a RuntimeApplications,
        policy: Policy,
    ) -> Vec<Conflict<'a>> {
        let source = matches!(policy, Policy::Source).then_some(self.entry.as_str());
        conflicts(&self.applications, installed, source)
    }

    pub(super) fn applications(&self) -> &Applications {
        &self.applications
    }

    /// Replaces the `.beam` files in each application's `ebin/` with `beams`, by file name.
    pub(super) fn replace_beams(&mut self, beams: Applications) {
        for (app, files) in &mut self.applications {
            files.retain(|name, _| beam_file(name).is_none());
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
        let digest = file_digest(&files);
        let root = private_tempdir().context("create application bundle")?;
        write_files(root.path(), &files)?;
        Ok(ApplicationBundle {
            application,
            root,
            digest,
        })
    }
}

pub(super) struct Bundles {
    pub applications: Applications,
    config: Vec<Vec<u8>>,
    entries: Vec<String>,
}

impl Bundles {
    pub(super) fn load(paths: &[PathBuf], installed: &RuntimeApplications) -> Result<Self> {
        let mut bundles = Self {
            applications: Applications::new(),
            config: Vec::new(),
            entries: Vec::new(),
        };
        let mut budget = BundleBudget::new();
        for path in paths {
            let image = BundleImage::load(path, &installed.compatibility)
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
        check_conflicts(conflicts(&bundles.applications, installed, None))?;
        Ok(bundles)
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

    pub(super) fn compose(self, installed: &RuntimeApplications) -> Result<BundleImage> {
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
        // The generated name can collide with an app in a custom runtime.
        ensure!(
            !installed.protects_application(&entry),
            "protected application {entry}"
        );
        self.with_entry(entry, files)
    }

    pub(super) fn with_entry(mut self, entry: String, files: Files) -> Result<BundleImage> {
        ensure!(
            !self.applications.contains_key(&entry),
            "entry application {entry} already exists"
        );
        self.applications.insert(entry.clone(), files);
        Ok(BundleImage {
            entry,
            applications: self.applications,
            config: self.config.join(&b'\n'),
        })
    }
}

pub(super) fn inspection_files(applications: &Applications) -> Applications {
    applications
        .iter()
        .map(|(app, files)| {
            let resource = format!("{app}.app");
            let mut inputs: Files = files
                .iter()
                .filter_map(|(path, bytes)| {
                    let (file, _) = beam_file(path)?;
                    Some((file.to_owned(), bytes.clone()))
                })
                .collect();
            if let Some(bytes) = files.get(&format!("ebin/{resource}")) {
                inputs.insert(resource, bytes.clone());
            }
            (app.clone(), inputs)
        })
        .collect()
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
    fn bundle_budget_counts_directories_before_publication() {
        let files = (0..MAX_FILES / 2)
            .map(|index| (format!("lib/app/priv/{index}/file"), Vec::new()))
            .collect();
        assert!(bounded(&files).unwrap_err().is::<OutputLimit>());
    }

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
