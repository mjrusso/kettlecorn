# Kettlecorn

Kettlecorn lets Rust applications run untrusted Elixir and Erlang in a
WebAssembly sandbox. Evaluate code, call guest GenServers, and expose async
Rust functions to the guest.

The crate embeds Wasmtime in your application process. Each VM has a private
filesystem, and network access is off by default.

It uses the same guest runtime as [Kettlecorn's Elixir package](https://hex.pm/packages/kettlecorn).
Running guest code requires no host Elixir installation.

## Quickstart

Runtime releases support x86_64 and ARM64 Linux, and Apple silicon macOS.
In a Cargo binary project, add these dependencies:

```sh
cargo add kettlecorn --features installer
cargo add tokio --features rt,net,time
cargo add anyhow
```

Put this in `src/main.rs`:

```rust
use kettlecorn::{EvalOptions, Runtime, VmOptions};
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    let runtime = Runtime::install()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut options = VmOptions::default();
            options.max_fuel = Some(50_000_000_000);
            options.max_lifetime = Some(Duration::from_secs(30));
            let vm = runtime.start(options).await?;
            let evaluation = vm
                .eval(
                    r#"IO.puts("Hello from Elixir"); Enum.sum(1..10)"#,
                    EvalOptions::default(),
                )
                .await;
            vm.shutdown().await.result?;

            let evaluation = evaluation?;
            print!("{}", evaluation.output);
            println!("{}", evaluation.result?.inspected);
            Ok(())
        })
}
```

Run `cargo run`. It downloads and verifies the matching runtime if none is
installed, or reuses the cached installation. The program prints:

```text
Hello from Elixir
55
```

`Runtime::install` blocks, so this example calls it before entering Tokio.
`Runtime::start`, `Vm::eval`, and `Vm::shutdown` are async.

Evaluation returns captured stdout and either a script error or an `EvalValue`.
The value includes its inspected text and an optional structured `Value`.
The structured value is omitted for unsupported types or results that exceed
the evaluation limits. Script errors appear in `Evaluation::result`; failures
to deliver a request or communicate with the VM return an outer `Error`.
The example waits for shutdown before propagating an evaluation error.

## Working with a VM

A VM keeps its modules, processes, and files across evaluations. Load code
once, start supervised processes, and reuse the VM for later requests.
Use separate VMs for mutually untrusted tenants.

* `Vm::eval` evaluates Elixir or Erlang with optional bindings. Set
  `EvalOptions::language` to `Language::Erlang` for Erlang code.
* `Vm::call` and `Vm::cast` send requests to registered guest processes.
  Calls return a reply; casts wait for delivery to the guest proxy.
* `Vm::subscribe` receives messages sent by `Kettlecorn.Host.send/1`.

Register async Rust functions with `VmOptions::register` before starting
the VM. Guest code calls them through `Kettlecorn.Host.call/3`. The
[Device Monitor example](https://github.com/mjrusso/kettlecorn/tree/main/examples/rust/device-monitor)
shows both guest GenServer calls and Rust callbacks.

To run a packaged Mix application, set `VmOptions::app_dir` to its cooked
bundle directory. Cooking requires a host Elixir installation matching the
runtime's Elixir version and OTP major release. See
[cooking Mix applications](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/running-applications.md#cooking-mix-applications)
for the build step.

`Vm::shutdown` cancels execution and waits for private-root cleanup to
finish. It returns the VM's final `stats` and a `result` that can report a
guest exit or a cleanup failure. Dropping the VM requests cancellation.

```rust
let shutdown = vm.shutdown().await;
println!("Final linear memory: {} bytes", shutdown.stats.memory);
shutdown.result?;
```

Call `vm.stats()` to read counters while the VM is running.

## Compile guest applications from source

`Runtime::compile` uses the runtime's Elixir and Erlang compilers in a
disposable VM. Supply source files and any precompiled dependency bundles.
A compiler error or a BEAM file rejected by the inspector returns `Error::Compile`.
Fuel exhaustion and lifetime expiry return `Error::Execution`.

The compilation examples use the runtime from the [quickstart](#quickstart).

```rust
use kettlecorn::{
    ApplicationSpec, Compilation, CompileOptions, CompileRequest, Error, EvalOptions, VmOptions,
};

let request = CompileRequest {
    application: ApplicationSpec {
        name: "workspace_script".into(),
        version: "1.0.0".into(),
        applications: vec!["kernel".into(), "stdlib".into(), "elixir".into()],
        start_module: None,
    },
    sources: [(
        "lib/workspace_script.ex".into(),
        b"defmodule WorkspaceScript do\n  def answer, do: 42\nend\n".to_vec(),
    )].into(),
    dependencies: vec![],
};

match runtime.compile(request, CompileOptions::default()).await {
    Ok(Compilation { bundle, .. }) => {
        let mut options = VmOptions::default();
        options.app_dir = Some(bundle.path().into());
        let vm = runtime.start(options).await?;
        let answer = vm.eval("WorkspaceScript.answer()", EvalOptions::default()).await;
        vm.shutdown().await.result?;
        println!("{}", answer?.result?.inspected);
    }
    Err(Error::Compile { diagnostics }) => {
        for diagnostic in diagnostics {
            eprintln!("{diagnostic}");
        }
    }
    Err(error) => return Err(error.into()),
}
```

This prints `42` on success.

Use `Runtime::compose_bundles` to boot several cooked or source-compiled
applications together. See
[compiling guest applications](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/running-applications.md#compiling-guest-applications)
for dependency startup, cache policy, and the bundle layout.

### Mix projects with Hex packages

`Runtime::compile_project` compiles a Mix project and the Hex packages its
`mix.lock` pins. The runtime supplies Elixir and Mix. Set
`ProjectOptions::package_directory` to read tarballs from a local directory.
By default, a guest downloads missing packages from `repo.hex.pm`. Each
package must match its checksum in the lock. Set `download: false` to build
offline using the local directory and the package cache.

`Runtime::lock_project` takes a `ProjectRequest` and `LockOptions`, resolves
dependencies against
`repo.hex.pm`, and returns the contents of `mix.lock`.

This example compiles the Mix project in `plugin/`, prints how many modules
appear in each application's call report, and discards the temporary bundle.
Bind `bundle` in the `Compilation` match to start a VM with it or save it with
`ApplicationBundle::persist`.

```rust
use kettlecorn::{Compilation, Error, ProjectOptions, ProjectRequest};

let project = ProjectRequest::from_directory("plugin")?;
let options = ProjectOptions { calls: true, ..ProjectOptions::default() };
match runtime.compile_project(project, options).await {
    Ok(Compilation { calls, .. }) => {
        for report in calls.unwrap_or_default() {
            println!("{}: {} modules", report.application, report.modules.len());
        }
    }
    Err(Error::Compile { diagnostics }) => {
        for diagnostic in diagnostics {
            eprintln!("{diagnostic}");
        }
    }
    Err(error) => return Err(error.into()),
}
```

See [compiling Mix projects](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/running-applications.md#compiling-mix-projects)
for supported dependencies and offline builds.

## Reload application code

Start a VM with the original bundle and keep it running with a writable
root. Compile the replacement with the same runtime. Here, `vm` is the running
VM and `new_bundle` is the replacement `ApplicationBundle`.

```rust
use kettlecorn::ReloadOptions;

let reloaded = vm.reload(new_bundle.path(), ReloadOptions::default()).await?;
println!("Loaded modules: {:?}", reloaded.loaded);
```

Set `ReloadOptions::code_change` to run state migration callbacks for named
processes. See [converting process state](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/running-applications.md#converting-process-state).

## Runtime setup and deployment

The runtime is separate from the crate and contains OTP, Elixir, and the
guest filesystem. Include it in your deployment or install it before
starting VMs.

| Method | Use |
|---|---|
| `Runtime::install()` | Download a matching release or reuse the cached installation; requires the `installer` feature |
| `Runtime::install_from_archive(path)` | Install a release archive already on disk into the cache, for hosts without network access; requires the `installer` feature |
| `Runtime::find()` | Load a runtime from the environment or user cache without downloading |
| `Runtime::load(path)` | Load a runtime bundled with your application or built locally |

`Runtime::find` checks `KETTLECORN_RUNTIME` first, then the versioned cache
shared with `mix kettlecorn.install`. An invalid environment override returns
an error without falling back to the cache. If the cache entry is absent,
it returns `Error::RuntimeNotFound`.

On Linux, the cache is under `$XDG_CACHE_HOME` or `~/.cache`. On macOS, it is
under `~/Library/Caches`. Both use `kettlecorn/runtime-<version>` within that
directory. Cached releases must match the crate version and host platform.

The download and archive installers both reuse a compatible cached runtime.
On a fresh install, they verify the archive against the SHA-256 bundled
with the crate before publishing it to the cache. Move an invalid cache
entry aside before retrying. See
[offline deployment](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/running-applications.md#offline-deployment).
`Runtime::install_with_progress` reports cumulative downloaded bytes and an
optional total byte count. The installers block. Call them on a
background thread from an async application or GUI.

Loading a runtime requires matching protocol and Wasmtime versions.
A Wasmtime mismatch returns
`Error::IncompatibleEngine`. See [runtime releases](https://github.com/mjrusso/kettlecorn/releases)
for downloadable archives.

## Execution and limits

Rust VMs run as Tokio tasks in your application process. They have no
dedicated OS thread. Each guest executes on one OS thread at a time;
separate VMs can execute in parallel on a multithreaded Tokio runtime.
The quickstart uses a single-threaded runtime. See [the architecture guide](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/architecture.md#threads)
for scheduling details.

`VmOptions::default()` sets a 512 MiB WebAssembly memory limit, and
`VmOptions::checkpointable()` sets 128 MiB for checkpoints. Both disable
socket and HTTP access. Fuel and lifetime limits are opt-in; the quickstart
sets both. Set `network` for sockets and DNS, or `http` for guest HTTP
requests through WASI: `NetworkAccess::Any` for any destination, or
`NetworkAccess::Only(rules)` for an [allowlist](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/sandbox.md#network-allowlists). The `http` Cargo feature supplies HTTP support
and is enabled by default; granting access to an individual VM is separate.

```rust
use kettlecorn::{NetworkAccess, NetworkRules, VmOptions};

let mut options = VmOptions::default();
let rules = NetworkRules::new(["public:443".parse().expect("valid rule")]).expect("one rule");
options.http = NetworkAccess::Only(rules);
```

This grant allows HTTP requests on port 443 to addresses that match the
`public` rule. An address rule applies to a hostname only when the request
goes directly to the server; when an HTTP proxy applies to the request, it
is refused. Add a hostname rule or list the host in `NO_PROXY`.

Kettlecorn uses experimental Wasmtime component-model threading. Review
[sandbox limits and network grants](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/sandbox.md)
before running untrusted workloads. The memory limit covers WebAssembly
linear memory; host memory and disk use need separate controls.

Each VM gets a writable private root by default. Set `VmOptions::filesystem`
to `Filesystem::ReadOnly { writable_dirs }` to restrict writes to the scratch
directories you list.

```rust
use kettlecorn::{Filesystem, VmOptions, WritableDirs};

let mut options = VmOptions::default();
options.filesystem = Filesystem::ReadOnly {
    writable_dirs: WritableDirs::new(["/scratch".into()])?,
};
```

Use `WritableDirs::default()` for a fully read-only filesystem. See
[read-only filesystems](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/sandbox.md#read-only-filesystem)
for path requirements.

Reuse a loaded `Runtime` across VMs to share prepared components. Call
`Runtime::warm_up(&options)` to prepare a component before starting the first
VM. Preparation is reused when the HTTP setting and the presence of a fuel
limit match.

`VmOptions::cache` selects where compiled components and checkpoint images
are stored: `CacheLocation::PerUser` (the default), `Directory(path)` for a
private host directory outside guest roots, or `Disabled`. Ordinary VMs
compile in memory if an explicit directory is unusable. The first preparation
of each HTTP and fuel variant uses the selected cache. Later starts on the same
`Runtime` reuse the prepared variant.

### Preload and evaluation budgets

Set `VmOptions::preload` to `Preload::Strict` to stop the VM on an on-demand
load after preloading, including while applications start. Set
`VmOptions::late_loads` to receive module names. When it
is unset, diagnostics go to a configured `VmOptions::stderr` channel. Full
channels drop reports.

```rust
use kettlecorn::EvalOptions;
use std::num::NonZeroU64;

let evaluation = vm.eval("Enum.sum(1..10)", EvalOptions {
    max_reductions: NonZeroU64::new(20_000),
    ..Default::default()
}).await?;
```

`max_reductions` limits one evaluation and its descendants. Read the
charged count from `evaluation.reductions`. If a scheduler charge exceeds
the limit, `evaluation.result` holds an error with kind `reductions`.

## Live checkpoints

Start the VM with `Runtime::start_checkpointable`. Restored VMs can also
take checkpoints; other VMs return `Error::Checkpoint` from checkpoint
operations. The VM that is captured is the source. `Vm::checkpoint`
captures the source's memory and private root, resumes the source, and
prepares the checkpoint for local restores. Start each restored VM with an
[unused restore generation](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/checkpoints.md#restore-generations),
including restored VMs started from checkpoints of other restored VMs.

A capture fails if linear memory exceeds 128 MiB. The examples start from
`VmOptions::checkpointable()`, which sets `max_memory` to 128 MiB so the VM
cannot grow past the size a capture accepts. Elixir and the CLI use the same
default for checkpoints. `first_generation`, `second_generation`, and `generation` stand for
unused `u32` values from 0 through 4,194,303 that your application reserves.

```rust
use kettlecorn::VmOptions;

let source = runtime
    .start_checkpointable(VmOptions::checkpointable())
    .await?;
let checkpoint = source.checkpoint(std::time::Duration::from_secs(20)).await?;
let (first, second) = tokio::try_join!(
    checkpoint.start(first_generation),
    checkpoint.start(second_generation),
)?;
```

The capture timeout covers waiting for other checkpoints, waiting for
requests to the guest and callbacks to the host to finish, copying memory
and the private root, and waiting for the guest's checkpoint reply. A
timeout while waiting to capture can return `Error::RequestsUnsettled` or
`Error::Deadline`. `RequestsUnsettled` usually means earlier requests did
not drain. Concurrent checkpoints can also affect which error is returned.

From the time the checkpoint call starts waiting to capture, the VM rejects
new requests with `Error::CheckpointInProgress`, including while earlier
requests drain. Once the host starts sending the checkpoint request to the
guest, the VM keeps rejecting requests until the guest replies or the VM
stops, even if the caller stops waiting.
Capture fails if the VM exceeds the
[capture limits](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/checkpoints.md#capture-limits).

`Vm::checkpoint` prepares the image for restores as soon as capture
finishes; preparation is not limited by the capture timeout.
`Vm::capture_checkpoint` returns a `CapturedCheckpoint` without preparing
it; call `prepare` or `export` on it. Neither counts against the capture
timeout.

Compiled checkpoint images are stored in the cache that `VmOptions::cache`
selects. If an explicit cache directory is unusable, `start_checkpointable`
and `import_checkpoint` return `Error::Checkpoint`. The images contain the
captured guest memory, and the cache can retain them after the VM stops or
the archive is deleted. Use `CacheLocation::Disabled` to keep them out of the
persistent cache. See the
[component cache](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/sandbox.md#component-cache).

The prepared handle can outlive the source. Each restored VM gets its own
root and the fuel and lifetime remaining at capture. It uses the source's
`VmOptions`, including host functions and the `events`, `stdout`, `stderr`,
and `late_loads` channels, so output from all restored VMs arrives on the
same channels. To use different options, export the checkpoint and import
it with `Runtime::import_checkpoint`. Both the
source and VMs restored through the Rust API can take further checkpoints.

### Pausing the source

`Vm::pause_checkpoint` returns the captured checkpoint and a `PausedVm`
handle. While paused, the source rejects new requests with
`Error::CheckpointInProgress`. Guest timers and monotonic time pause, but
the host lifetime limit continues. After resume, Erlang system time catches
up when ERTS next checks its time offset.

```rust
let (captured, paused) = source.pause_checkpoint(std::time::Duration::from_secs(20)).await?;
let restored = captured.prepare().await?.start(generation).await?;
paused.resume().await?;
```

`resume` waits up to five seconds for the source to accept requests again.
If that wait expires, `resume` returns `Error::Deadline` and the source keeps rejecting requests until the guest
replies or the VM stops. Dropping the handle also releases the source.
To stop it at the capture point, hold the handle while awaiting
`source.shutdown()`.

### Portable checkpoints

`Vm::capture_checkpoint` captures the source and resumes it.
`CapturedCheckpoint::export` writes the archive to a path that must not
exist and returns its SHA-256 digest. Keep the archive private and provide
the expected digest through trusted host configuration at each destination.

```rust
let captured = source.capture_checkpoint(std::time::Duration::from_secs(20)).await?;
let digest = captured.export("service.kc").await?;
```

On the destination, load the same runtime build and follow the
[restore requirements](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/checkpoints.md#restore-requirements).
Embedded Rust can import archives whose launch settings `VmOptions` can
reproduce. `VmOptions` has no equivalent of Elixir's `:schedulers`, `:apps`,
`:code_paths`, `:env`, or `:emulator_flags`, so Rust cannot import an archive
captured with any of them changed from their defaults; restore it with the Elixir
API using the same options.

Start from `VmOptions::checkpointable()` and match the source's preload mode, grants,
filesystem access, and guest memory, fuel, and lifetime limits. Leave
`app_dir` unset because the archive supplies the application. The destination
can choose its boot timeout, pending-request limit, cache path, output
routing, and host callbacks.

```rust
let prepared = runtime
    .import_checkpoint(VmOptions::checkpointable(), "service.kc", digest)
    .await?;
let vm = prepared.start(generation).await?;
```

On a cache miss, concurrent restores using the same cache can share one
image build. On Linux, restored VMs using the same cached image share
unchanged pages through copy-on-write mappings.

## Examples and API reference

| Example | Demonstrates |
|---|---|
| [Hello World](https://github.com/mjrusso/kettlecorn/tree/main/examples/rust/hello-world) | Basic VM startup, evaluation, and shutdown |
| [Device Monitor](https://github.com/mjrusso/kettlecorn/tree/main/examples/rust/device-monitor) | Stateful Elixir plugins, guest GenServer calls, and async Rust callbacks |
| [Curve Plugins](https://github.com/mjrusso/kettlecorn/tree/main/examples/rust/curve-plugins) | Mix projects with Hex packages compiled with `Runtime::compile_project` and checked against an allowlist |
| [Escape Attempts](https://github.com/mjrusso/kettlecorn/tree/main/examples/rust/escape-attempts) | Filesystem, network, and execution limits during compilation and at runtime |
| [Pulse Field](https://github.com/mjrusso/kettlecorn/tree/main/examples/rust/pulse-field) | A native graphical application driven by Elixir scripts |

See [example instructions](https://github.com/mjrusso/kettlecorn/blob/main/examples/README.md#rust-projects)
for running these projects, and [docs.rs](https://docs.rs/kettlecorn) for the API reference.
