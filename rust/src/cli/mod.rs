mod allocator;
mod application;
mod checkpoint;
mod fd;
mod live_checkpoint;
mod terminal;

use crate::engine::digest_hex;
use crate::engine::{
    CacheLocation, Cancellation, ExecutionOutcome, Filesystem, GuestOptions, Mode, NetworkAccess,
    NetworkRules, Preload, RootOptions, Runtime, Usage, snapshot::RestoreGeneration,
    streams::Streams,
};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, Ordering},
};
use std::time::Duration;

struct CheckpointImport {
    path: PathBuf,
    digest: [u8; 32],
    generation: RestoreGeneration,
}

#[derive(Clone)]
enum MemoryLimit {
    Bytes(usize),
    Unlimited,
}

#[derive(Parser)]
#[command(
    name = "kettlecorn-launcher",
    version,
    about = "Run a Kettlecorn guest with the bundled Wasmtime engine",
    after_help = application::help()
)]
struct Args {
    /// Platform runtime directory containing the launcher and guest files
    #[arg(long)]
    runtime: PathBuf,
    /// Private writable guest root; a new destination with --prepare-root
    #[arg(long)]
    root: PathBuf,
    /// Populate a new private guest root and exit without running a guest
    #[arg(long)]
    prepare_root: bool,
    /// Copy a cooked application into the new root at /app
    #[arg(long, requires = "prepare_root")]
    app_dir: Option<PathBuf>,
    /// Copy this PEM bundle to the runtime-defined guest certificate path
    #[arg(long, requires = "prepare_root")]
    certificates: Option<PathBuf>,
    /// Copy a host directory to an absolute guest path in the new root
    #[arg(long, num_args = 2, value_names = ["SOURCE", "GUEST_PATH"], requires = "prepare_root")]
    copy_dir: Vec<PathBuf>,
    /// Copy a host file to an absolute guest path in the new root
    #[arg(long, num_args = 2, value_names = ["SOURCE", "GUEST_PATH"], requires = "prepare_root")]
    copy_file: Vec<PathBuf>,
    /// Save a booted VM to a new archive and print its SHA-256 digest
    #[arg(long, conflicts_with_all = ["prepare_root", "restore_checkpoint", "framed", "iex", "args"])]
    save_checkpoint: Option<PathBuf>,
    /// Time for boot, capture, archive writing, and digest delivery (default: 30s; requires --save-checkpoint)
    #[arg(long, value_parser = humantime::parse_duration)]
    checkpoint_timeout: Option<Duration>,
    /// Accept checkpoint commands on this private Unix socket
    #[arg(long, requires_all = ["framed", "output_socket"], conflicts_with = "prepare_root")]
    live_control: Option<PathBuf>,
    /// Restore a VM from a checkpoint archive
    #[arg(long, requires_all = ["checkpoint_digest", "checkpoint_generation"], conflicts_with_all = ["prepare_root", "iex", "args"])]
    restore_checkpoint: Option<PathBuf>,
    /// Time for the restore command, including archive import, image preparation, guest
    /// execution, and output draining; unlimited if omitted. The restored guest also stops when
    /// the lifetime that remained at capture runs out
    #[arg(long, requires = "restore_checkpoint", conflicts_with = "live_control", value_parser = humantime::parse_duration)]
    restore_timeout: Option<Duration>,
    /// Trusted SHA-256 of the checkpoint archive, as 64 hexadecimal digits
    #[arg(long, requires = "restore_checkpoint", value_parser = parse_digest)]
    checkpoint_digest: Option<[u8; 32]>,
    /// Restore generation not used before in the archive's lineage (0 to 4194303)
    #[arg(long, requires = "restore_checkpoint", value_parser = parse_generation)]
    checkpoint_generation: Option<RestoreGeneration>,
    /// Use the framed host protocol; closing stdin cancels the guest
    #[arg(long, conflicts_with = "iex")]
    framed: bool,
    /// Write launcher diagnostics here and termination JSON to this path with a .stopped suffix
    #[arg(long)]
    stderr: Option<PathBuf>,
    /// Create this file and keep the fuel and memory the guest has used in it
    #[arg(long)]
    stats: Option<PathBuf>,
    /// Deliver guest output over bounded records on a private Unix socket
    #[arg(long, requires = "framed")]
    output_socket: Option<PathBuf>,
    /// Maximum WebAssembly linear memory in bytes or 'unlimited'. Defaults to 128 MiB for
    /// checkpoints and unlimited otherwise
    #[arg(long, value_name = "BYTES|unlimited", value_parser = parse_memory_limit)]
    max_memory: Option<MemoryLimit>,
    /// Execution budget in Wasmtime fuel units, including guest boot; unlimited if omitted
    #[arg(long)]
    fuel: Option<u64>,
    /// VM lifetime in milliseconds. Use this as an alternative to --timeout.
    /// On restore, pass the value used at capture
    #[arg(long)]
    lifetime_ms: Option<u64>,
    /// VM lifetime, such as 2s or 500ms, unlimited if omitted. For ordinary runs, the
    /// limit includes component preparation, boot, and output draining. On restore,
    /// pass the value used at capture. The restored guest runs on the remaining
    /// lifetime. Use --restore-timeout to limit import, image preparation, and the restored run
    #[arg(long, conflicts_with = "lifetime_ms", value_parser = humantime::parse_duration)]
    timeout: Option<Duration>,
    /// Allow TCP/UDP sockets and DNS to any reachable destination, including loopback, internal,
    /// and metadata addresses (`--network-allow public` allows public addresses only)
    #[arg(long, conflicts_with = "network_allow")]
    network: bool,
    /// Allow sockets and DNS only for this destination (repeatable): a host name,
    /// `*.domain`, an address or CIDR range (IPv6 in brackets), or `public`, with
    /// an optional `:port`
    #[arg(long, value_name = "RULE")]
    network_allow: Vec<crate::NetworkRule>,
    /// Allow outgoing HTTP to any reachable destination using compiled Mozilla roots
    #[arg(long, conflicts_with = "http_allow")]
    http: bool,
    /// Allow outgoing HTTP only to this destination (repeatable): a host name,
    /// `*.domain`, an address or CIDR range (IPv6 in brackets), or `public`, with
    /// an optional `:port`
    #[arg(long, value_name = "RULE")]
    http_allow: Vec<crate::NetworkRule>,
    /// Make the guest root read-only
    #[arg(long, conflicts_with = "prepare_root", overrides_with = "read_only")]
    read_only: bool,
    /// Grant writes to a missing or empty guest directory in read-only mode (repeatable)
    #[arg(long = "writable-dir", value_name = "PATH", requires = "read_only")]
    writable_dirs: Vec<PathBuf>,
    /// Start an interactive guest IEx session
    #[arg(long)]
    iex: bool,
    /// Number of guest BEAM schedulers; all share one execution thread
    #[arg(long, default_value_t = 1)]
    schedulers: usize,
    /// Set a guest environment variable as NAME=value; may be repeated
    #[arg(long = "env", value_parser = environment)]
    env: Vec<(String, String)>,
    /// Preload modules on the boot-time code path (on), or also stop the guest
    /// on a later on-demand load (strict)
    #[arg(long, value_parser = preload)]
    preload: Option<Preload>,
    /// Start an extra application at boot; may be repeated
    #[arg(long = "app")]
    apps: Vec<String>,
    /// Add a path already inside the guest root to its code path; may be repeated
    #[arg(long = "code-path")]
    code_paths: Vec<String>,
    /// Add an emulator argument with a dash in place of erl's plus sign; may be repeated
    #[arg(long = "emulator-arg", allow_hyphen_values = true)]
    emulator_flags: Vec<String>,
    /// Do not read or write the persistent cache of compiled components and
    /// checkpoint images
    #[arg(long)]
    no_cache: bool,
    /// Use this private directory for compiled components and checkpoint images
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    /// Guest Elixir arguments, such as -e CODE or a script path
    #[arg(last = true)]
    args: Vec<String>,
}

enum ExecutionMode {
    Run,
    Live {
        socket: PathBuf,
        import: Option<CheckpointImport>,
    },
    Save {
        path: PathBuf,
        timeout: Duration,
    },
    Restore {
        import: CheckpointImport,
        timeout: Option<Duration>,
    },
}

impl ExecutionMode {
    fn framed(&self) -> bool {
        matches!(self, Self::Save { .. } | Self::Restore { .. })
    }

    fn checkpoints(&self) -> bool {
        !matches!(self, Self::Run)
    }

    fn restores(&self) -> bool {
        matches!(
            self,
            Self::Restore { .. }
                | Self::Live {
                    import: Some(_),
                    ..
                }
        )
    }
}

impl Args {
    fn execution_mode(&mut self) -> Result<ExecutionMode> {
        anyhow::ensure!(
            self.checkpoint_timeout.is_none() || self.save_checkpoint.is_some(),
            "--checkpoint-timeout requires --save-checkpoint"
        );
        anyhow::ensure!(
            self.restore_checkpoint.is_none() || !self.framed || self.live_control.is_some(),
            "framed checkpoint restores require --live-control"
        );
        let import = self
            .restore_checkpoint
            .take()
            .map(|path| -> Result<CheckpointImport> {
                Ok(CheckpointImport {
                    path,
                    digest: self
                        .checkpoint_digest
                        .context("missing checkpoint digest")?,
                    generation: self
                        .checkpoint_generation
                        .context("missing checkpoint generation")?,
                })
            })
            .transpose()?;
        Ok(if let Some(socket) = self.live_control.take() {
            ExecutionMode::Live { socket, import }
        } else if let Some(import) = import {
            ExecutionMode::Restore {
                import,
                timeout: self.restore_timeout,
            }
        } else if let Some(path) = self.save_checkpoint.take() {
            ExecutionMode::Save {
                path,
                timeout: self.checkpoint_timeout.unwrap_or(Duration::from_secs(30)),
            }
        } else {
            ExecutionMode::Run
        })
    }
}

fn parse_memory_limit(value: &str) -> Result<MemoryLimit, String> {
    if value == "unlimited" {
        return Ok(MemoryLimit::Unlimited);
    }
    value
        .parse::<usize>()
        .map(MemoryLimit::Bytes)
        .map_err(|_| "expected a byte count or 'unlimited'".into())
}

fn parse_generation(value: &str) -> Result<RestoreGeneration, String> {
    let ordinal = value.parse::<u32>().map_err(|error| error.to_string())?;
    RestoreGeneration::new(ordinal).map_err(|error| error.to_string())
}

fn parse_digest(value: &str) -> Result<[u8; 32], String> {
    let invalid = || "expected 64 hexadecimal digits".to_owned();
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).map_err(|_| invalid())?;
    }
    Ok(digest)
}

fn preload(value: &str) -> Result<Preload, String> {
    match value {
        "on" => Ok(Preload::On),
        "strict" => Ok(Preload::Strict),
        _ => Err("preload must be on or strict".into()),
    }
}

fn environment(value: &str) -> Result<(String, String), String> {
    let (name, value) = value
        .split_once('=')
        .ok_or("environment must be NAME=value")?;
    if name.is_empty() {
        return Err("empty environment name".into());
    }
    Ok((name.into(), value.into()))
}

struct Stopped {
    path: Option<PathBuf>,
    outcome: ExecutionOutcome,
    usage: Arc<Usage>,
    metered: bool,
}

/// The termination record in `PROTOCOL.md`.
#[derive(serde::Serialize)]
struct Record<'a> {
    #[serde(flatten)]
    outcome: &'a ExecutionOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    fuel_consumed: Option<u64>,
    memory: usize,
    memory_growth_denied: bool,
}

impl Drop for Stopped {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let record = Record {
                outcome: &self.outcome,
                fuel_consumed: self.metered.then(|| self.usage.fuel()),
                memory: self.usage.memory(),
                memory_growth_denied: self.usage.memory_growth_denied(),
            };
            let result = (|| -> Result<()> {
                let temporary = path.with_extension("tmp");
                std::fs::write(&temporary, serde_json::to_vec(&record)?)?;
                std::fs::rename(temporary, path)?;
                Ok(())
            })();
            if let Err(error) = result {
                eprintln!("publish termination result: {error:#}");
            }
        }
    }
}

struct Watcher(Arc<AtomicBool>);
impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn watch_port(cancel: Cancellation) -> Watcher {
    let finished = Arc::new(AtomicBool::new(false));
    let done = finished.clone();
    std::thread::spawn(move || {
        while !done.load(Ordering::Acquire) {
            // macOS needs POLLHUP in events to watch closure with unread input.
            let mut fd = libc::pollfd {
                fd: 0,
                events: libc::POLLHUP,
                revents: 0,
            };
            let result = unsafe { libc::poll(&mut fd, 1, 100) };
            if result > 0 && fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                cancel.cancel();
                return;
            }
        }
    });
    Watcher(finished)
}

fn access(any: bool, rules: Vec<crate::NetworkRule>) -> NetworkAccess {
    match (any, NetworkRules::new(rules)) {
        (true, _) => NetworkAccess::Any,
        (false, None) => NetworkAccess::Denied,
        (false, Some(rules)) => NetworkAccess::Only(rules),
    }
}

async fn execute(args: Args, mode: ExecutionMode, usage: Arc<Usage>) -> Result<ExecutionOutcome> {
    let runtime = Runtime::load(&args.runtime)?;
    let mut options = GuestOptions::new(&args.root);
    options.usage = usage;
    options.framed = args.framed || mode.framed();
    options.mode = if options.framed {
        Mode::Boot
    } else {
        Mode::Cli {
            iex: args.iex,
            args: args.args,
        }
    };
    options.max_memory = match args.max_memory {
        Some(MemoryLimit::Bytes(bytes)) => Some(bytes),
        Some(MemoryLimit::Unlimited) => None,
        None => mode
            .checkpoints()
            .then_some(crate::engine::snapshot::MAX_IMAGE_BYTES),
    };
    options.max_fuel = args.fuel;
    options.max_lifetime = args
        .timeout
        .or_else(|| args.lifetime_ms.map(Duration::from_millis));
    options.network = access(args.network, args.network_allow);
    options.http = access(args.http, args.http_allow);
    options.filesystem = if args.read_only {
        Filesystem::ReadOnly {
            writable_dirs: crate::WritableDirs::new(args.writable_dirs)?,
        }
    } else {
        Filesystem::ReadWrite
    };
    options.schedulers = args.schedulers;
    options.env = args.env.into_iter().collect::<BTreeMap<_, _>>();
    options.apps = args.apps;
    options.preload = args.preload.unwrap_or_default();
    options.code_paths = args.code_paths;
    options.emulator_flags = args.emulator_flags;
    options.blocking_filesystem = options.max_lifetime.is_none();
    if args.no_cache {
        options.cache = CacheLocation::Disabled;
    } else if let Some(directory) = args.cache_dir {
        options.cache = CacheLocation::Directory(directory);
    }
    if !mode.restores() {
        runtime.validate(&options)?;
    }
    let terminal = if !options.framed {
        terminal::Terminal::new(&options.root)?
    } else {
        None
    };
    if let Some(terminal) = &terminal {
        options
            .env
            .insert("KETTLECORN_TTY_SIZE".into(), terminal.guest_path.clone());
    }
    let cancel = Cancellation::default();
    let _watcher = args.framed.then(|| watch_port(cancel.clone()));
    let signal_status = Arc::new(AtomicI32::new(0));
    let signal_value = signal_status.clone();
    let stopped = cancel.clone();
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut quit = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::quit())?;
    let mut resize = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let resizing = tokio::spawn(async move {
        while resize.recv().await.is_some() {
            if let Some(terminal) = &terminal {
                let _ = terminal.update();
            }
        }
    });
    let signals = tokio::spawn(async move {
        let status = tokio::select! {
            _ = interrupt.recv() => 130,
            _ = terminate.recv() => 143,
            _ = quit.recv() => 131,
        };
        signal_value.store(status, Ordering::Release);
        stopped.cancel();
    });
    let result = async {
        let live = match mode {
            ExecutionMode::Save { path, timeout } => {
                return checkpoint::save_local(runtime, options, path, timeout, cancel.clone())
                    .await;
            }
            ExecutionMode::Restore { import, timeout } => {
                return checkpoint::restore_local(
                    runtime,
                    options,
                    import,
                    timeout,
                    cancel.clone(),
                )
                .await;
            }
            ExecutionMode::Live { socket, import } => {
                Some((tokio::net::UnixListener::bind(socket)?, import))
            }
            ExecutionMode::Run => None,
        };
        execute_streams(runtime, options, args.output_socket, live, &cancel).await
    }
    .await;
    signals.abort();
    resizing.abort();
    result.map(|outcome| signal_outcome(&signal_status, outcome))
}

async fn execute_streams(
    runtime: Runtime,
    options: GuestOptions,
    output_socket: Option<PathBuf>,
    live: Option<(tokio::net::UnixListener, Option<CheckpointImport>)>,
    cancel: &Cancellation,
) -> Result<ExecutionOutcome> {
    let output = if let Some(path) = output_socket {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::UnixListener::bind(path)?;
        let (socket, _) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(ExecutionOutcome::Cancelled),
            result = async {
                fd::FdStream::new(1)?.write_all(&[0]).await?;
                listener.accept().await
            } => result?,
        };
        Some(socket.into_std()?)
    } else {
        None
    };
    let live = if let Some((listener, import)) = live {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(ExecutionOutcome::Cancelled),
            result = listener.accept() => Some((result?.0, import)),
        }
    } else {
        None
    };
    let (stdout, pump) = fd::output(
        output.as_ref().map_or(1, AsRawFd::as_raw_fd),
        output.is_some(),
    )?;
    let streams = Streams::new(fd::FdStream::new(0)?, stdout, fd::FdStream::new(2)?);
    let deadline = crate::engine::lifetime_deadline(options.max_lifetime)?.map(Into::into);
    let execution = async {
        if cancel.is_cancelled() {
            return Ok(ExecutionOutcome::Cancelled);
        }
        if let Some((control, import)) = live {
            live_checkpoint::run(runtime, options, import, streams, control, cancel.clone()).await
        } else {
            let prepared = tokio::task::spawn_blocking(move || runtime.prepare(options)).await??;
            Ok(prepared.run(streams, cancel.clone()).await)
        }
    };
    let deadline = crate::engine::expiration(deadline);
    tokio::pin!(pump, deadline);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(ExecutionOutcome::Cancelled),
        _ = &mut deadline => Ok(ExecutionOutcome::Timeout),
        result = execution => result,
        ended = &mut pump => { ended?; anyhow::bail!("stdout closed before guest exit"); }
    };
    match result {
        Ok(outcome @ ExecutionOutcome::Exited { .. }) => tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(ExecutionOutcome::Cancelled),
            _ = &mut deadline => Ok(ExecutionOutcome::Timeout),
            drained = &mut pump => drained.map(|()| outcome).map_err(Into::into),
        },
        other => other,
    }
}

fn signal_outcome(signal_status: &AtomicI32, outcome: ExecutionOutcome) -> ExecutionOutcome {
    match signal_status.load(Ordering::Acquire) {
        0 => outcome,
        code => ExecutionOutcome::Exited { code },
    }
}

fn exit_report(outcome: &ExecutionOutcome) -> (i32, Option<String>) {
    match outcome {
        ExecutionOutcome::Exited { code } => (*code, None),
        ExecutionOutcome::Cancelled => (0, None),
        ExecutionOutcome::Timeout => (1, Some("guest execution timed out".into())),
        ExecutionOutcome::OutOfFuel => (1, Some("guest exhausted its fuel".into())),
        ExecutionOutcome::Failed { error } => (1, Some(format!("{error:#}"))),
    }
}

/// Runs the `kettlecorn-launch` command line and exits the process.
pub fn main() {
    // Establish the error sink and marker before argument validation, so a
    // malformed host invocation still confirms termination to Kettlecorn.VM.
    let raw = std::env::args_os().collect::<Vec<_>>();
    if raw
        .get(1)
        .and_then(|a| a.to_str())
        .is_some_and(application::Command::has_subcommand)
    {
        std::process::exit(application::main(raw));
    }
    let end = raw.iter().position(|arg| arg == "--").unwrap_or(raw.len());
    let stderr = raw[..end].iter().enumerate().find_map(|(index, arg)| {
        if arg == "--stderr" {
            raw.get(index + 1).map(PathBuf::from)
        } else {
            arg.as_bytes()
                .strip_prefix(b"--stderr=")
                .map(|bytes| PathBuf::from(OsStr::from_bytes(bytes)))
        }
    });
    let mut marker = Stopped {
        path: stderr.as_ref().map(|path| {
            let mut marker = path.as_os_str().to_os_string();
            marker.push(".stopped");
            PathBuf::from(marker)
        }),
        outcome: ExecutionOutcome::Failed {
            error: anyhow::anyhow!("launcher did not complete"),
        },
        usage: Arc::default(),
        metered: false,
    };
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let result = (|| -> Result<ExecutionOutcome> {
        if let Some(path) = &stderr {
            let file = File::create(path).context("stderr file")?;
            if unsafe { libc::dup2(file.as_raw_fd(), 2) } < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        let mut args = match Args::try_parse_from(raw) {
            Ok(args) => args,
            Err(error) => {
                let status = error.exit_code();
                error.print()?;
                return Ok(ExecutionOutcome::Exited { code: status });
            }
        };
        if args.prepare_root {
            let root_options = RootOptions {
                app: args.app_dir,
                certificates: args.certificates,
                directories: args
                    .copy_dir
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| (pair[0].clone(), pair[1].clone()))
                    .collect(),
                files: args
                    .copy_file
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| (pair[0].clone(), pair[1].clone()))
                    .collect(),
                cache: args
                    .cache_dir
                    .map(CacheLocation::Directory)
                    .unwrap_or_default(),
            };
            Runtime::load(&args.runtime)?.populate_root(&args.root, &root_options)?;
            return Ok(ExecutionOutcome::Exited { code: 0 });
        }
        if let Some(path) = &args.stats {
            marker.usage = Arc::new(Usage::published(path)?);
        }
        marker.metered = args.fuel.is_some();
        let mode = args.execution_mode()?;
        let _stdio_flags = fd::StatusFlags::capture(&[0, 1, 2])?;
        let runtime = executor
            .as_ref()
            .map_err(|error| anyhow::anyhow!("create launcher executor: {error}"))?;
        runtime.block_on(execute(args, mode, marker.usage.clone()))
    })();
    marker.outcome = result.unwrap_or_else(|error| ExecutionOutcome::Failed { error });
    let (status, message) = exit_report(&marker.outcome);
    match executor {
        Ok(executor) => {
            if let Some(message) = message {
                let _flags = fd::StatusFlags::capture(&[2]).ok();
                executor.block_on(async {
                    use tokio::io::AsyncWriteExt;

                    if let Ok(mut stderr) = fd::FdStream::new(2) {
                        let line = format!("{message}\n");
                        let _ = tokio::time::timeout(
                            Duration::from_millis(100),
                            stderr.write_all(line.as_bytes()),
                        )
                        .await;
                    }
                });
            }
            // Cold compilation is blocking work; port closure must not wait for it.
            executor.shutdown_background();
        }
        Err(_) => {
            if let Some(message) = message {
                eprintln!("{message}");
            }
        }
    }
    drop(marker);
    std::process::exit(status);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn termination_records_carry_final_usage() {
        let record = |outcome, fuel_consumed, memory_growth_denied| {
            serde_json::to_string(&Record {
                outcome: &outcome,
                fuel_consumed,
                memory: 65_536,
                memory_growth_denied,
            })
            .unwrap()
        };
        assert_eq!(
            record(ExecutionOutcome::OutOfFuel, Some(1_000), false),
            r#"{"outcome":"out_of_fuel","fuel_consumed":1000,"memory":65536,"memory_growth_denied":false}"#
        );
        assert_eq!(
            record(ExecutionOutcome::Exited { code: 3 }, None, true),
            r#"{"outcome":"exited","code":3,"memory":65536,"memory_growth_denied":true}"#
        );
    }
}
