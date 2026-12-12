use super::{
    Checkpoint, Image, PreparedImage,
    live::{self, Cut},
    read_array, root, valid_image_len,
};
use crate::engine::{ComponentSource, GuestOptions, NetworkAccess, Runtime};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::{NamedTempFile, TempDir};

const FORMAT: [u8; 8] = *b"KCSNAP01";
const MAX_BODY_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) type Exported = ([u8; 32], Option<anyhow::Error>);

pub(crate) fn export(path: &Path, identity: [u8; 32], checkpoint: &Checkpoint) -> Result<Exported> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = NamedTempFile::new_in(parent)?;
    let mut output = Body::new(&mut file);
    let cut = &checkpoint.cut;
    output.write_all(&FORMAT)?;
    output.write_all(&checkpoint.last_request.get().to_le_bytes())?;
    output.write_all(&identity)?;
    output.write_all(&cut.image.monotonic_ns.to_le_bytes())?;
    write_optional(&mut output, cut.fuel.map(u64::to_le_bytes))?;
    write_optional(
        &mut output,
        cut.lifetime.map(|time| time.as_nanos().to_le_bytes()),
    )?;
    output.write_all(&(cut.image.bytes.len() as u32).to_le_bytes())?;
    output.write_all(&cut.image.bytes)?;
    let root = checkpoint.root.path().join("root");
    root::write(&root, &mut output)?;
    let (_, digest) = output.finish();
    file.as_file().sync_all()?;
    file.persist_noclobber(path).context("publish checkpoint")?;
    // Once published, the archive needs its digest even if the directory cannot be synced.
    let warning = File::open(parent)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("could not sync archive directory {}", parent.display()))
        .err();
    Ok((digest, warning))
}

pub(crate) fn prepare_import(
    runtime: Runtime,
    mut options: GuestOptions,
    path: &Path,
    expected_digest: [u8; 32],
    template: TempDir,
) -> Result<(PreparedImage, TempDir)> {
    options.checkpoint_transport();
    let source = runtime.component_source(options.http.granted())?;
    let identity = identity(&runtime, &options, &source)?;
    let imported = import(path, expected_digest, &options, template, identity)?;
    runtime.validate(&options)?;
    for (path, guest, _) in options.filesystem.preopens(&options.root) {
        ensure!(
            path.is_dir(),
            "checkpoint root is missing directory {guest}"
        );
    }
    let inputs = Arc::new(live::Inputs::new(identity, options, source)?);
    let image = inputs.prepare(runtime, &imported)?;
    Ok((image, imported.root))
}

fn import(
    path: &Path,
    expected_digest: [u8; 32],
    options: &GuestOptions,
    template: TempDir,
    identity: [u8; 32],
) -> Result<Checkpoint<TempDir>> {
    // Opening a FIFO without O_NONBLOCK blocks until a writer appears; the
    // file-type check below then rejects it.
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = input.metadata()?;
    ensure!(metadata.is_file(), "checkpoint is not a regular file");
    let bytes = metadata.len();
    ensure!(bytes <= MAX_BODY_BYTES, "invalid checkpoint size");
    let mut body = Body::new((&mut input).take(bytes));
    ensure!(
        read_array::<8>(&mut body)? == FORMAT,
        "unsupported checkpoint format"
    );
    let last_request = NonZeroU32::new(u32::from_le_bytes(read_array(&mut body)?))
        .context("checkpoint has no request ID")?;
    ensure!(
        read_array::<32>(&mut body)? == identity,
        "checkpoint runtime or launch settings differ from capture"
    );
    let monotonic_ns = u64::from_le_bytes(read_array(&mut body)?);
    ensure!(
        monotonic_ns <= i64::MAX as u64,
        "invalid checkpoint monotonic time"
    );
    let fuel = read_optional(&mut body)?.map(u64::from_le_bytes);
    let lifetime = read_optional(&mut body)?
        .map(u128::from_le_bytes)
        .map(duration)
        .transpose()?;
    ensure!(
        within_budget(fuel, options.max_fuel) && within_budget(lifetime, options.max_lifetime),
        "invalid checkpoint execution budget"
    );
    let length = u32::from_le_bytes(read_array(&mut body)?) as usize;
    ensure!(
        valid_image_len(length)
            && options.max_memory.is_none_or(|max| length <= max)
            && length as u64 + body.bytes <= bytes,
        "invalid checkpoint image length"
    );
    let mut image = vec![0; length];
    body.read_exact(&mut image)?;
    let directory = template.path().join("root");
    root::read(&directory, &mut body)?;
    ensure!(
        body.finish() == (bytes, expected_digest) && input.read(&mut [0])? == 0,
        "checkpoint payload digest or length differs"
    );
    Ok(Checkpoint {
        root: template,
        cut: Arc::new(Cut {
            image: Image {
                bytes: image,
                monotonic_ns,
            },
            fuel,
            lifetime,
        }),
        last_request,
    })
}

pub(crate) fn identity(
    runtime: &Runtime,
    options: &GuestOptions,
    source: &ComponentSource,
) -> Result<[u8; 32]> {
    #[derive(serde::Serialize)]
    struct Compatibility<'a> {
        format: [u8; 8],
        wasmtime: &'static str,
        runtime: &'a [u8; 32],
        manifest: [u8; 32],
        component: &'a [u8; 32],
        environment: Vec<(String, String)>,
        arguments: &'a [String],
        network: Grant,
        http: Grant,
        preopens: Vec<(String, bool)>,
        max_memory: Option<usize>,
        max_fuel: Option<u64>,
        max_lifetime: Option<std::time::Duration>,
        blocking_filesystem: bool,
    }

    let launch = runtime.guest_settings(options);
    let metadata = Compatibility {
        format: FORMAT,
        wasmtime: crate::engine::WASMTIME_VERSION,
        runtime: &runtime.application.digest,
        manifest: Sha256::digest(runtime.snapshot_manifest()?).into(),
        component: &source.digest,
        environment: launch.environment,
        arguments: &launch.arguments[1..],
        network: network_grant(&options.network),
        http: network_grant(&options.http),
        preopens: options
            .filesystem
            .preopens(&options.root)
            .into_iter()
            .map(|(_, guest, permissions)| {
                (
                    guest,
                    matches!(permissions, wasmtime_wasi::FsPerms::ReadWrite),
                )
            })
            .collect(),
        max_memory: options.max_memory,
        max_fuel: options.max_fuel,
        max_lifetime: options.max_lifetime,
        blocking_filesystem: options.blocking_filesystem,
    };
    Ok(Sha256::digest(serde_json::to_vec(&metadata)?).into())
}

fn within_budget<T: Default + Ord>(remaining: Option<T>, original: Option<T>) -> bool {
    match (remaining, original) {
        (None, None) => true,
        (Some(remaining), Some(original)) => remaining > T::default() && remaining <= original,
        _ => false,
    }
}

fn duration(nanos: u128) -> Result<Duration> {
    let seconds = u64::try_from(nanos / 1_000_000_000)?;
    Ok(Duration::new(seconds, (nanos % 1_000_000_000) as u32))
}

fn write_optional<const N: usize>(output: &mut impl Write, bytes: Option<[u8; N]>) -> Result<()> {
    match bytes {
        Some(bytes) => {
            output.write_all(&[1])?;
            output.write_all(&bytes)?;
        }
        None => output.write_all(&[0])?,
    }
    Ok(())
}

fn read_optional<const N: usize>(input: &mut impl Read) -> Result<Option<[u8; N]>> {
    match read_array(input)? {
        [0] => Ok(None),
        [1] => Ok(Some(read_array(input)?)),
        _ => anyhow::bail!("invalid checkpoint optional field"),
    }
}

struct Body<T> {
    inner: T,
    digest: Sha256,
    bytes: u64,
}

impl<T> Body<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            digest: Sha256::new(),
            bytes: 0,
        }
    }

    fn record(&mut self, bytes: &[u8]) {
        self.digest.update(bytes);
        self.bytes += bytes.len() as u64;
    }

    fn finish(self) -> (u64, [u8; 32]) {
        (self.bytes, self.digest.finalize().into())
    }
}

impl<T: Read> Read for Body<T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(bytes)?;
        self.record(&bytes[..count]);
        Ok(count)
    }
}

impl<T: Write> Write for Body<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.record(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[derive(serde::Serialize)]
#[serde(tag = "policy", content = "rules", rename_all = "snake_case")]
enum Grant {
    Denied,
    Any,
    Only(Vec<String>),
}

fn network_grant(access: &NetworkAccess) -> Grant {
    match access {
        NetworkAccess::Denied => Grant::Denied,
        NetworkAccess::Any => Grant::Any,
        NetworkAccess::Only(rules) => Grant::Only(rules.iter().map(ToString::to_string).collect()),
    }
}
