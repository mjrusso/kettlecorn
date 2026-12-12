# Running applications

Start with the [package installation instructions](../README.md#installation).
Read [sandbox and resource limits](sandbox.md) before running untrusted code.
See [Checkpoints](checkpoints.md) to save or restore a VM.

## Command line

`kettlecorn-run` runs scripts, expressions, application bundles, and IEx in a
guest VM. It is included in every runtime. Each invocation uses a private copy
of the guest filesystem. The copy is writable by default and is deleted when
the command exits.

### Install and invoke

In a Mix project with the `kettlecorn` dependency:

```sh
mix deps.get
mix kettlecorn.install
mix kettlecorn.run -e 'IO.puts(Enum.sum(1..10))'
```

`mix kettlecorn.run` runs scripts and expressions through the runtime's
`kettlecorn-run`. It uses `--runtime DIR`, `KETTLECORN_RUNTIME`,
`config :kettlecorn, :runtime`, then the default installation directory. A
missing runtime produces an error asking you to run `mix kettlecorn.install`;
the task does not download one. Put an explicit `--runtime DIR` first in the Mix
form so the task can find that runtime's CLI before the CLI itself parses the
remaining arguments. The task passes standard input, output, and error through
to the CLI and exits with the CLI's status. If the host Mix process exits, its
CLI child stops and removes the private guest root. The task does not cook or
start the host project's application. Pass `--app DIR` with a compatible
bundle directory to start its entry application in the guest.

With `--iex`, the task validates the runtime, prints a shell-quoted standalone
command, and exits without starting a guest:

```sh
mix kettlecorn.run --iex
mix kettlecorn.run --app _kettlecorn --iex
```

Run the printed command in the same working directory to start IEx with
Ctrl+C handling and live terminal resizing. The command includes the resolved
runtime and all supplied arguments, including resource limits and script paths.
`mix kettlecorn.run --iex --help` displays CLI help.

For standalone use, download `kettlecorn-runtime-<version>-<system>.tar.gz`
from [GitHub Releases](https://github.com/mjrusso/kettlecorn/releases).
Choose the platform suffix:

| Platform | Suffix |
|---|---|
| x86_64 Linux | `x86_64-linux` |
| ARM64 Linux | `aarch64-linux` |
| Apple silicon macOS | `aarch64-darwin` |

Set `archive` to the filename you downloaded. Extract it and add its
`bin` directory to your PATH.

```sh
archive='kettlecorn-runtime-<version>-<system>.tar.gz'
tar -xzf "$archive"
export PATH="$PWD/${archive%.tar.gz}/bin:$PATH"
kettlecorn-run --help
```

The standalone command requires Bash. OTP, Elixir, and Wasmtime are bundled;
no Mix project or host Elixir installation is needed. Keep the extracted
directory together: the script locates the runtime relative to itself.
`--runtime DIR` or `KETTLECORN_RUNTIME` overrides that location.

From a repository checkout with Nix flakes enabled and the
[binary cache configured](development.md#binary-cache), use
`nix run .#kettlecorn-run -- ARGS`. To install the command on your PATH, run
`nix profile install .#kettlecorn-run`.

### Scripts, expressions, and IEx

Run these commands with the standalone CLI:

```sh
kettlecorn-run script.exs arg1 arg2
kettlecorn-run -e 'IO.puts(Enum.sum(1..10))'
kettlecorn-run --iex
kettlecorn-run --iex script.exs
kettlecorn-run --app _kettlecorn --iex
```

For scripts and expressions, `mix kettlecorn.run` accepts the same arguments.

Put launcher options before the script path or `-e CODE`. Arguments after
the script path become `System.argv()` in the guest. The script is copied to
`/work/<name>`; other files beside it on the host are not copied. To make
package dependencies and data files available, put them in a
[cooked application](#cooking-mix-applications) and pass `--app DIR`.
Standard input can be piped to scripts or IEx. With `--iex script.exs`, the
script runs before the first prompt.

Expressions run with `-e` print only what the code writes. To print the
inspected result through the host evaluation API, use
`mix kettlecorn.eval 'Enum.sum(1..10)'`; it also supports `--erlang`.

### Limits and network access

The CLI defaults to unlimited memory for ordinary runs and 128 MiB for
checkpoint saves and restores. Fuel and lifetime limits are opt-in.

To set all three limits for a script, run the following command.

```sh
kettlecorn-run --max-memory 536870912 --fuel 50000000000 --timeout 30s script.exs
```

`kettlecorn-run --help` is the authoritative list of options and their defaults.

See [boot checkpoints](checkpoints.md#boot-checkpoints) for
`--save-checkpoint`, `--restore-checkpoint`, and the options they require.

Use `--read-only` to prevent guest writes. Pass `--read-only --writable-dir /tmp`
to allow writes to `/tmp`. Repeat `--writable-dir PATH` to add
[scratch directories](sandbox.md#read-only-filesystem).

`--preload strict` loads modules at boot and exits with status 1 if a module
later loads on demand. See [preloading modules](sandbox.md#preloading-modules).

Network and HTTP grants default to off. `--network` and `--http` allow any
reachable destination. To restrict a grant, replace its flag with
`--network-allow RULE` or `--http-allow RULE`. Repeat the allowlist flag to
add rules. Passing both forms for the same grant is an error. See
[network allowlists](sandbox.md#network-allowlists),
[sandbox and resource limits](sandbox.md) and [HTTP and Req](#http-and-req)
for grant and certificate behavior.

For example, allow guest HTTP requests to public addresses on port 443:

```sh
kettlecorn-run --http-allow public:443 script.exs
```

An address rule such as `public` or a CIDR range applies to a hostname only
when the request goes directly to the server. When an HTTP proxy applies to
the request (`HTTPS_PROXY`, `HTTP_PROXY`), such a request is refused. Add a
hostname rule such as `--http-allow api.example.com:443`, or list the host
in `NO_PROXY`.

For debugging with the native launcher, see the
[development guide](development.md#native-launcher).

## Cooking Mix applications

A cooked application is a compiled Mix project and its dependencies,
packaged for the guest.

Cooking runs on the host, outside the guest sandbox. Mix project code,
dependencies, compiler hooks, and configuration can execute code with the
build user's permissions. For an untrusted project, run dependency fetching,
compilation, and `mix kettlecorn.cook` in an isolated build environment.
Kettlecorn's runtime isolation applies when the cooked application runs
in a guest.

Cooking requires the POSIX `cp` tool. Add Kettlecorn to the project for the
cooking task:

```elixir
{:kettlecorn, "~> 0.4", runtime: false}
```

`runtime: false` keeps the host library out of the cooked bundle.

Use the runtime's OTP major release and exact Elixir version to compile
it. The [pinned versions](development.md#pinned-versions) list the repository's
compiler versions; an installed runtime records its own in `manifest.json`.
From your Mix project, fetch dependencies, install the runtime in the user
cache, and cook.

```sh
mix deps.get
mix kettlecorn.install
MIX_ENV=prod mix kettlecorn.cook
```

Use `--dir` to install the runtime into a project directory and `--runtime`
to cook against that installation.

```sh
mix kettlecorn.install --dir .kettlecorn-runtime
MIX_ENV=prod mix kettlecorn.cook --runtime .kettlecorn-runtime
```

Runtime installations and bundles published by `Kettlecorn.Cook` or
`Kettlecorn.Source` are symlinks to directories under
`<destination>.versions/`. Add both the links and their target directories to
`.gitignore`:

```gitignore
.kettlecorn-runtime
.kettlecorn-runtime.versions/
_kettlecorn
_kettlecorn.versions/
```

The task writes to `_kettlecorn` by default. It selects a runtime from
`--runtime`, `KETTLECORN_RUNTIME`, the `:runtime` application setting, or
the installed cache, in that order. The compiler's Elixir version and OTP
major release must match the runtime, and the runtime must provide any
required dependencies absent from the bundle. If no runtime is configured
or installed, the task prints a message and continues without these checks.
If the selected runtime is invalid, the task stops with an error.

### Bundle compatibility

Cooking writes `kettlecorn.json` with the compiler's OTP major release,
exact Elixir version, and the Kettlecorn protocol version. The cook task
checks the selected runtime before replacing the bundle symlink.

The Elixir host checks the file before copying the bundle. Each guest
checks it again at boot and rejects extra fields before loading cooked
code. Rebuild the bundle when the runtime's protocol version, OTP major
release, or Elixir version changes.

See [published directories](architecture.md#published-directories) for atomic
replacement, retained generations, and migration of an existing ordinary
directory. To make a standalone copy, dereference the symlinks (`cp -RL`).

## Compiling guest applications

`Kettlecorn.Source.compile/2` (Elixir) and `Runtime::compile` (Rust) build
an OTP application in a guest using the runtime's Elixir and Erlang compilers.
Use guest compilation for source code you don't trust.
[Compiling code in the guest](../notebooks/compiling-code.livemd) walks
through compiling, checking, combining, and reloading.

```elixir
{:ok, %{dir: dir}} =
  Kettlecorn.Source.compile(
    %{"lib/plugin.ex" => "defmodule Plugin do\n  def answer, do: 42\nend\n"},
    app: :plugin,
    out: "_kettlecorn/plugin"
  )

{:ok, vm} = Kettlecorn.start_link(app: dir)
{:ok, %{"value" => 42}} = Kettlecorn.eval(vm, "Plugin.answer()")
```

Keep the VM running to try [reloading code](#reloading-code). When you're
finished with it, call `Kettlecorn.stop(vm)`.

Supply the application's name and UTF-8 relative paths with the contents of
each `.ex`, `.erl`, or `.hrl` file. List runtime and application
dependencies in `:applications` (`ApplicationSpec::applications`). Supply
precompiled dependencies as cooked or previously compiled bundle directories
in `:deps` (`CompileRequest::dependencies`). Their modules are available to
macros and parse transforms during compilation, and the output bundle
includes them.

The compiler handles Erlang sources first in path order and then compiles
Elixir sources together. The Erlang phase uses headers supplied with the
sources and parse transforms from precompiled dependencies or earlier Erlang
files. Set `:mod` (`ApplicationSpec::start_module`) to the application
callback module, such as `MyPlugin.Application`, to run its `start/2` at boot.

The launcher writes the `.app` file from the application metadata and compiled
module names. The compiler output directory accepts only `.beam` files.
Compilation fails if the application name already exists in the runtime or
if a compiled module duplicates one from a dependency or the runtime.

The compiler gets its own copies of the inputs, no network or HTTP grants,
and no host callbacks. The defaults are 512 MiB of Wasm memory and a
30-second wall-clock lifetime, with no fuel limit. Set `:max_fuel`
(`GuestLimits::max_fuel`) to bound the compiler's CPU work independently
of host load. A compiler error or a BEAM file rejected by the inspector
returns `{:error, {:compile, diagnostics}}` in Elixir or `Error::Compile` in Rust.
Fuel exhaustion and lifetime expiry return `{:error, message}` in Elixir
or `Error::Execution` in Rust. Successful builds can include warnings.
A diagnostic's file, line, and column are optional.

Source inputs and completed bundles are each limited to 64 MiB and 16,384
paths, including directories. The compiler diagnostic report is limited to
1 MiB. Mix tarballs have a separate 64 MiB budget, counted once per checksum.

The Elixir API publishes the bundle at `:out`. In Rust, set
`VmOptions::app_dir` to `Some(bundle.path().into())` and keep the bundle handle
alive until startup completes. Use `ApplicationBundle::persist` to publish it
as a directory at a new path. Both APIs report a hex SHA-256 digest
of the bundle's paths and contents at build time. Compare digests to check
whether two builds produced the same bundle.

`Kettlecorn.Source.compose/2` and `Runtime::compose_bundles` combine several
bundles into one. They generate an OTP entry application that starts each
bundle's entrypoint and deduplicate byte-identical shared dependencies.
Conflicting copies of an application and duplicate module filenames across
applications are errors.

Compilation and composition reject input bundles that replace protected
runtime applications or modules, including OTP, Elixir, and `kettlecorn_guest`.
Bundles can replace libraries listed in `launch/libraries`, such as Req.
When you start a bundle directly with `:app`, boot checks protocol and compiler
compatibility. The application and module conflict checks run during
compilation and composition.

The [bundle layout](#bundle-layout-and-configuration) applies to both cooked
and source-compiled applications. Combined configurations are applied in
input order, with later values taking precedence.

The application cache stores compiled bundles and warnings in a private
per-user directory. The default application and package directories are
`$XDG_CACHE_HOME/kettlecorn/applications` and
`$XDG_CACHE_HOME/kettlecorn/packages`. Without `XDG_CACHE_HOME`, the base is
`~/.cache` on Linux or `~/Library/Caches` on macOS. After publishing an
entry, the launcher evicts older entries of that cache type to try to bring
it back to 256 MiB.

The application cache key includes the source files, dependencies,
application metadata, call-report option, and runtime. A cache hit skips
guest compilation. Memory, lifetime, and fuel limits apply when a guest runs.
Set `:cache` to a private directory (`ApplicationCache::Directory` in Rust)
to change the location. Set it to `false` (`ApplicationCache::Disabled`) if
your build depends on inputs outside the request, such as the current time.

### Call reports

Set `calls: true` (`CompileOptions::calls`) to inspect every application in
the bundle, including dependencies. A separate guest reads the `.beam`
files without loading the modules. It reports imports (including built-in
functions), literal function references, and uses of `apply`, `apply_last`,
`send`, `loop_rec`, `wait`, and `wait_timeout`, with source lines when
available. Use the report to
[check the bundle against an allowlist](sandbox.md#checking-programs-against-an-allowlist)
before running it.

Each application report also has a `resource` field with startup properties
from its `.app` file. Use it to check the declared start module and dependency
lists alongside the module calls. If your policy also checks the arguments
passed to `start/2`, read them from the `mod` property in the bundle's `.app`
file. In Elixir, `:invalid` means the inspector could not read or parse the
file as an application resource. `:non_ascii` means the file contains
non-ASCII bytes. A parsed resource can still contain an
invalid start module or dependency list. The
[Curve Plugins example](https://github.com/mjrusso/kettlecorn/blob/main/examples/README.md#curve-plugins)
checks these properties before starting the VM.

The published bundle contains the exact stripped `.beam` files the report
describes. Stripping removes debug info, docs, and persisted attributes.
`module_info(:attributes)` returns `[]` for stripped modules. Stripping can
change the bundle digest. Builds with and without reports have separate cache
entries.

The inspection guest uses the same limits as the compiler. If it refuses a
file, the build returns an error diagnostic.

```elixir
{:ok, %{calls: [%{application: "program", modules: [module]}]}} =
  Kettlecorn.Source.compile(sources, app: :program, out: out, calls: true, max_fuel: 10_000_000_000)

%{module: "Elixir.Program", imports: imports, funs: funs, instructions: instructions} = module
# e.g. %{module: "Elixir.DateTime", function: "utc_now", arity: 0, lines: [12]} in imports
```

Names in the report are strings. To inspect an existing bundle, call
`Kettlecorn.Source.calls/2` (`Runtime::calls`). It returns one entry per
application based on stripped copies. The bundle keeps its original files.
The Elixir API defaults to 1 GiB and five minutes for this inspection. In
Rust, pass the desired `GuestLimits`. To check a Rust report against an
allowlist, pass a predicate to `ModuleCalls::refusals`. It formats the calls
the predicate rejects and includes every flagged instruction.

### Compiling Mix projects

Use an existing Mix project. If it depends on Hex packages, make sure
`mix.lock` pins every package the production build needs. For a trusted
project, generate the lock on the host with `mix deps.get`. To resolve the
dependencies in a guest, use `Kettlecorn.Source.lock_project/2`
(`Runtime::lock_project` in Rust), then write the returned lock on the host.

```elixir
{:ok, lock} = Kettlecorn.Source.lock_project("plugin")
File.write!("plugin/mix.lock", lock)
```

Compile the project in `plugin/` with `Kettlecorn.Source.compile_project/2`
(`Runtime::compile_project` in Rust).

```elixir
{:ok, %{dir: dir, calls: calls}} =
  Kettlecorn.Source.compile_project("plugin", out: "_kettlecorn/plugin", calls: true)
```

If you use an allowlist, check `calls` before starting the VM.

```elixir
{:ok, vm} = Kettlecorn.start_link(app: dir)
```

Call `Kettlecorn.stop(vm)` when you're finished. The compiler uses the runtime's
Mix with `MIX_ENV=prod`. It reads `mix.exs`, `mix.lock` if present, and the
files under `config/`, `include/`, `lib/`, `priv/`, and `src/`
(`ProjectRequest::from_directory`).

`lock_project/2` uses Hex's solver for the production build. When a direct
requirement no longer matches its pin or names a different package, the
solver can select new versions for that dependency and its transitive
dependencies. The lock omits packages used only in `:dev` or `:test`.
Dependency resolution supports packages from the public Hex repository (`hexpm`).

Resolving a lock requires access to `repo.hex.pm`. Hex requests use the
launcher's bundled public CAs. If your proxy presents TLS certificates
signed by a private CA and your network permits a direct connection, add
`repo.hex.pm` to your comma-separated `no_proxy` or `NO_PROXY` list.
The launcher uses the first nonblank value, checking `no_proxy` before
`NO_PROXY`. See [proxy settings](sandbox.md#proxies).

To compile offline, supply an existing lock and set `download: false`.
If the application cache contains the bundle, the launcher skips package
lookup. When the project needs to build, its tarballs must be in the local
package directory or package cache. If you generated the lock with
`lock_project/2`, use the same `:packages` setting for locking and compiling.
Both use the per-user package cache by default. In Rust, use the same
`ApplicationCache` for `LockOptions::packages` and `ProjectOptions::packages`.

```elixir
{:ok, %{dir: dir}} =
  Kettlecorn.Source.compile_project("plugin", out: "_kettlecorn/plugin", download: false)
```

For each locked package it needs, the launcher checks these sources in order.

1. `:package_dir` (`ProjectOptions::package_directory`), a directory of
   `<name>-<version>.tar` files, such as Hex's `~/.hex/packages/hexpm`;
2. the package cache, `:packages` (`ProjectOptions::packages`), which keeps
   downloaded tarballs by checksum, per user by default;
3. `repo.hex.pm`, if downloads are enabled with `:download`
   (`ProjectOptions::download`).

With `download: false`, a missing package produces a diagnostic for
`mix.lock`. Diagnostics also identify unsupported repositories and lockfiles
that contain expressions.

The configuration Mix loads from the project's `:config_path` becomes the
bundle's `sys.config`. The build skips `config/runtime.exs` and protocol
consolidation. See [Mix project isolation](sandbox.md#compiling-mix-projects)
for what each guest can access.

The bundle includes the project and the dependencies built for
`MIX_ENV=prod`, including dependencies marked `runtime: false`. OTP starts
dependencies according to the application's `.app` file. With `calls: true`,
each bundled application gets its own report.

Packages that build with Mix are supported. Those that need rebar3, `make`, or
native code fail to compile, as do `:git` and `:path` dependencies and `.xrl`
or `.yrl` sources, which need `parsetools`. Each guest defaults to 1 GiB of
memory and five minutes.

For Mix bundles, the application cache key includes the runtime and all
staged project files, including `mix.lock`. Enable `:reuse_package_builds`
(`ProjectOptions::reuse_package_builds`) to reuse dependency builds when only
`lib/` or `src/` changes. Use it only if `mix.exs` and configuration can run
without those directories and configure dependencies the same way.
`cache: false` disables reuse.

If the application cache lacks a matching dependency build, the package build
uses the project files outside `lib/` and `src/`. Those files and the runtime
determine the key for the dependency build. If the package compiler rejects
the build or reaches an execution or output limit, the full project build
compiles the dependencies.

<a id="running-the-cooked-application"></a>

## Starting an application bundle

`--app DIR` accepts any compatible bundle, including cooked, source-compiled,
and composed bundles. Run `kettlecorn-run` from the installed runtime:

```sh
.kettlecorn-runtime/bin/kettlecorn-run --app _kettlecorn --iex
```

This starts your application before entering IEx. Omit `--iex` to keep the
application running, like `mix run --no-halt`. Add `-e 'CODE'` or a script
path to run code after startup and exit when it completes. To save the
started application and later restore it without repeating startup, see
[boot checkpoints](checkpoints.md#boot-checkpoints).

From a separate host program that depends on Kettlecorn, use the same bundle
and runtime paths (relative to that program's working directory):

```elixir
{:ok, vm} =
  Kettlecorn.start_link(
    runtime: ".kettlecorn-runtime",
    app: "_kettlecorn",
    max_fuel: 50_000_000_000,
    max_lifetime: 30_000
  )

Kettlecorn.eval(vm, "Application.started_applications()")
Kettlecorn.stop(vm)
```

The bundle is copied to the guest's `/app`. Its applications come first on
the code path, replacing runtime copies with the same name. The guest loads
configuration and starts the entrypoint before reporting that it has booted.
Registered GenServers are reachable through `Kettlecorn.call/4`.

The repository's [cooked examples](https://github.com/mjrusso/kettlecorn/blob/main/examples/README.md#cooked-apps)
run with `just example counter`, `just example csv_stats -e 'CsvStats.report()'`,
`just example lua`, and `just example dune` inside `nix develop`. These
recipes build with Mix and write cooked apps under `_kettlecorn/examples/`.

To use a compiled dependency without cooking an app, pass its `ebin`
directories in `:code_paths`; the VM copies them into the guest and adds
them to its code path.

### Bundle layout and configuration

```text
_kettlecorn/kettlecorn.json  protocol and compiler compatibility
_kettlecorn/app              the entrypoint application's name
_kettlecorn/sys.config       UTF-8 Erlang application configuration
_kettlecorn/lib/<app>/       ebin/ and priv/ of the app and its dependencies
```

`Kettlecorn.Cook` warns about native code in `priv/`, which cannot load in
the guest. Configuration is read at cook time; the guest does not evaluate
`config/runtime.exs`.

Source-compiled applications use the same paths. Composed bundles can place
several configuration terms in `sys.config`, each ending with a period.
The guest applies the terms in file order before starting the entrypoint.

### Reloading code

`Kettlecorn.reload/3` (`Vm::reload` in Rust) replaces application code and files
while the VM runs. Start newly loaded applications explicitly. Restart with the
new bundle to apply changes to configuration or application specifications. For
this example, use the VM from
[Compiling guest applications](#compiling-guest-applications). Build a
replacement bundle for the same runtime and load it into the running VM:

```elixir
{:ok, %{dir: v2}} =
  Kettlecorn.Source.compile(
    %{"lib/plugin.ex" => "defmodule Plugin do\n  def answer, do: 43\nend\n"},
    app: :plugin,
    out: "_kettlecorn/plugin-v2"
  )

{:ok, %{loaded: ["Elixir.Plugin"]}} = Kettlecorn.reload(vm, v2)
{:ok, %{"value" => 43}} = Kettlecorn.eval(vm, "Plugin.answer()")
```

[Pulse Field](https://github.com/mjrusso/kettlecorn/blob/main/examples/README.md#hot-reloading)
uses `Runtime::compile` and `Vm::reload` to load a new version of an Elixir
script into its running VM each time the file is saved.

Reloading requires a writable root. With `filesystem: :read_only`,
`Kettlecorn.reload/3` returns `{:error, {:not_written, message}}`. Reload
returns `{:error, {:protected_application, apps}}` if the bundle replaces a
protected runtime application. The `{:error, {:module_conflict, modules}}` reply
lists protected runtime modules, modules owned by applications outside the
bundle, and modules defined by more than one application in the incoming bundle.

The guest writes the replacement applications to a new directory and loads
new and changed modules as a group. The first reload loads every module in
the bundle. Later reloads skip modules that match a previous reload's bytes
and load path and still belong to the same application. The guest removes
the previous directories and any modules omitted from the applications it
replaces.

If a module to be loaded declares an `on_load` hook, reload returns
`{:error, {:invalid_modules, modules}}`. Restart the VM with the new bundle
to load it.

Even a reply with `loaded: []` can replace files in `priv/`. Each successful
reload moves the bundle's applications to new directories. Look up
`Application.app_dir/1` or `:code.lib_dir/1` again after reloading.

`:timeout` (`ReloadOptions::timeout`) defaults to 30 seconds. The guest can continue
a reload after the caller times out.

Running processes keep their state. A call to `Module.function(...)` enters
the current version of `Module`. Local calls within the module stay in the
version already running. A GenServer invokes each callback through its
module, so the next message it handles uses the new code with the existing
state. A receive loop that recurses through a local call continues running
the old version.

A module can have a current and an old version. Loading a new version
requires purging the old one. If a process still runs old code, the default
`purge: :soft` returns `{:error, {:old_code_in_use, modules}}`. Use
`purge: :hard` to kill processes that still run old code.

### Converting process state

When new code expects a different state format, pass the registered process
names in `:code_change`. The notebook's
[pricing plugin example](../notebooks/compiling-code.livemd#update-a-plugin-without-restarting)
starts a GenServer, reloads its callback module, and checks the converted state.

Each named process must be registered and handle `:sys` messages, as
`GenServer` and `:gen_statem` do. If the reload loads or removes a module, the
guest suspends every named process before changing the active code. It then asks
each process to change code through `:sys`, passing the callback module's previous
`vsn` and `[]` as extra data, and resumes the process. Implement `code_change/3`
in a `GenServer` callback module or `code_change/4` in a `:gen_statem` callback
module. This also migrates processes whose state depends on changes in
other modules. For modules stripped by
`calls: true`, `old_vsn` is `:undefined`. The reply's `migrated` list names
the processes whose state was converted.

- A failure before loading leaves the current code and application files in
  place. The guest may already have purged earlier versions. Examples include
  `{:no_process, names}` and `{:not_suspended, names}`. If a suspension times
  out, the guest queues a resume request for that process.
- With `{:error, {:code_change_failed, names}}`, the new code is loaded. The
  named processes resume with their previous state, and the other processes
  keep their converted state.
- `{:error, {:not_resumed, names}}` takes precedence over other results.
  The named processes may still be suspended. This error can occur before
  or after loading the new code.

After `:code_change_failed` or `:not_resumed`, reloads that name an affected
process in `:code_change` return its error until that process restarts.
The VM exits if the reloader dies during installation or migration, or if it
cannot switch code paths after loading the module group.

The guest sends callback requests in the order of `:code_change`, waiting
up to five seconds per process before sending the next request. A callback
can keep running after that wait and overlap later callbacks. The guest
then resumes the processes in the same order, waiting up to five seconds
per process.

Reloaded modules are loaded explicitly, so `preload: :strict` does not treat
them as late loads.

A reload request, including the bundle's files, is limited to 64 MiB from
`Kettlecorn.reload/3` and 8 MiB from `Vm::reload`.

## Deploying

`mix kettlecorn.install` downloads the runtime separately from the Hex
package. Include the runtime in your deployment. Install it with `--dir`;
the installer selects the host platform and includes its native launcher.
Point the library at that directory. Install separately for each target platform.

In a Docker image, install in the build stage and dereference the symlink
to create a standalone runtime directory:

```dockerfile
# build stage, after mix deps.get
RUN mix kettlecorn.install --dir /tmp/kettlecorn \
    && cp -RL /tmp/kettlecorn /opt/kettlecorn

# final stage
COPY --from=build /opt/kettlecorn /opt/kettlecorn
ENV KETTLECORN_RUNTIME=/opt/kettlecorn
```

If the build has no network access, copy the release archive into the
build stage and install from it (see [offline deployment](#offline-deployment)):

```dockerfile
COPY kettlecorn-runtime-<version>-<system>.tar.gz /tmp/kettlecorn-runtime.tar.gz
RUN mix kettlecorn.install --archive /tmp/kettlecorn-runtime.tar.gz --dir /tmp/kettlecorn \
    && cp -RL /tmp/kettlecorn /opt/kettlecorn
```

Or install into your application's `priv/`, so that `mix release` includes it:

```console
$ mix kettlecorn.install --dir priv/kettlecorn
```

Ignore both `priv/kettlecorn` and `priv/kettlecorn.versions/` in Git. The
symlink and its target directories must travel together in the release.

```elixir
# config/runtime.exs
config :kettlecorn, runtime: Application.app_dir(:my_app, "priv/kettlecorn")
```

Each VM gets a private copy of the guest files, so the installed runtime can
be read-only.

### Runtime downloads

To have the Elixir installer download archives from your own mirror, set
the `:release_base_url` application setting. The installer requests
`<release_base_url>/v<version>/<archive>`. The Rust installer always
downloads from GitHub Releases; use `Runtime::install_from_archive` to
install from a mirrored file.

`mix kettlecorn.install` and `Kettlecorn.Install.runtime/1` use
`https_proxy` or `HTTPS_PROXY` for HTTPS downloads and `http_proxy` or
`HTTP_PROXY` for HTTP downloads. The proxy address itself must use
`http://` or omit the scheme. Loopback hosts and entries in `no_proxy` or
`NO_PROXY` use a direct connection. The installer sends any credentials
from the proxy URL to the proxy.

The Rust installer uses ureq's proxy settings. It checks `ALL_PROXY`,
`HTTPS_PROXY`, `HTTP_PROXY`, and their lowercase forms. Hosts listed in
`NO_PROXY` or `no_proxy` bypass the proxy.

## Offline deployment

Runtime discovery and VM startup use local files. Install the runtime
and fetch your application's dependencies before deploying offline.

### Installing from an archive

On a machine with network access, download
`kettlecorn-runtime-<version>-<system>.tar.gz` for the target platform from
the [GitHub release](https://github.com/mjrusso/kettlecorn/releases) for
`v<version>`. Copy it to the target, then install from the file:

```console
$ mix kettlecorn.install --archive 'kettlecorn-runtime-<version>-<system>.tar.gz'
```

`<version>` is the Hex package's version and `<system>` is the target
platform, such as `x86_64-linux`. Use `--dir` to choose an installation
directory.

For Rust, enable the `installer` feature and call
`Runtime::install_from_archive(path)` with the archive matching the crate
version. Both installers reuse a compatible cached runtime without
reading the archive. On a fresh install, they verify the archive against
the SHA-256 bundled for the target platform.

### Nix

Build the runtime from the same release tag or source checkout as your
host library. Point `KETTLECORN_RUNTIME` at the output:

```sh
nix build .#runtime
export KETTLECORN_RUNTIME="$PWD/result"
```

`.#kettlecorn-run` is the CLI, and `.#release` builds the platform archive.
Use the [binary cache](development.md#binary-cache) to avoid compiling OTP
locally. To transfer the runtime and its dependencies to a Nix host that
cannot fetch them itself, run `nix copy --to ssh://host .#runtime`.

### Cooking without network access

Cooking uses local files. To build an app offline, fetch its Hex
dependencies before entering the offline environment, or populate Hex's
cache in advance and set `HEX_OFFLINE=1`.

<a id="the-compilation-cache"></a>

### Component cache

The launcher reuses compiled code when the component and Wasmtime's
engine compatibility key match. The key includes engine settings and CPU
features. A cache miss triggers compilation.

To warm the [component cache](sandbox.md#component-cache), start and
stop a VM as the deployment user with the cache path and VM options it
will use in production. Keep the cache private to that user.

## Troubleshooting

| Symptom | Cause and action |
|---|---|
| No runtime found | Run `mix kettlecorn.install`, or set `KETTLECORN_RUNTIME` to an installed runtime. The `Kettlecorn.Runtime` module documentation lists the discovery order. |
| Incompatible runtime or cooked bundle | Match the library's protocol version, and rebuild guest code with the runtime's OTP major and exact Elixir version from `manifest.json`. |
| `ArgumentError` when sending a function to the guest | Send data instead, such as the name of an operation the guest already implements. |
| `:bad_payload` when sending a binding or message | The guest rejects atoms it has not loaded. Use string keys and labels, or load the guest module defining those atoms first. |
| A host call times out after a reply | Replies also reject atoms absent from the guest. Use strings for application-defined names and error reasons; `reply/3` does not confirm delivery. |
| Evaluation has `"inspected"` but no `"value"` | The result contains unsupported terms, such as a function or pid, or exceeds the evaluator's traversal limit. Return bounded plain data or send a guest pid through `Kettlecorn.Host.send/1`. |
| Missing stderr in `"output"` | Evaluation capture contains standard output. Read console output with `take_output/1`, or configure an owner for separate stdout/stderr events. |
| `:request_queue_full` | The unanswered request limit was reached; this request was not sent. Bound host concurrency or adjust `max_pending_requests`. For a checkpointable VM, see [calls that never reply](checkpoints.md#during-capture). |
| VM stops with `:event_queue_full` | Consume owner events and acknowledge each after handling it. Adjust event budgets only when the owner can keep up. |
| `:unsupported_timeout` from HTTP | The HTTP adapter cannot disable timeouts. Replace `:infinity` with `:default` or finite milliseconds; Req wraps this reason in `Req.TransportError`. |
| Caller exits but guest work continues | Use `stop_with: caller` or stop the VM to cancel its work. |
| VM stops or its caller exits | Inspect `{:vm_down, reason}` or the monitor notification. Resource limits stop the whole VM, and links propagate abnormal exits. See [Managing VM lifetime](sandbox.md#managing-vm-lifetime). |

## Optional features

### HTTP and Req

Req ships in the guest. Its default adapter depends on the grants:

| VM started with | `Req.get!/2` goes through |
|---|---|
| HTTP grant enabled | `Kettlecorn.HTTP.ReqAdapter` over `wasi:http` |
| Only the sockets grant enabled | Req's usual Finch/Mint, over `wasi:sockets` |
| neither | A rejecting adapter that returns `Kettlecorn.NetworkDisabledError` |

Either grant accepts `true` or `[allow: rules]`. For HTTP without raw
sockets, enable only the HTTP grant.
Explicit adapters in Req's default options or individual requests override
this selection.

Req remains available without grants for request construction and offline
adapters. Its default adapter rejects HTTP and HTTPS before DNS, sockets, or
TLS setup. `Req.get/2` returns `{:error, exception}` with
`reason: :network_disabled`; `Req.get!/2` raises the same exception. Req's
default retry policy does not retry it. The message explains how to enable
access with `--http` / `http: true` or `--network` / `network: true`.

With the HTTP grant, Kettlecorn verifies HTTPS servers with the Mozilla
root certificates bundled through `webpki-roots`. For HTTPS over sockets,
the Elixir host supplies its own CA certificates by default. Set
`:cacerts` to a PEM file or a list of DER certificates to supply different
roots to the guest.

```elixir
{:ok, vm} =
  Kettlecorn.start_link(
    network: true,
    cacerts: "/etc/my-company/ca.pem",
    max_fuel: 50_000_000_000,
    max_lifetime: 30_000
  )

Kettlecorn.stop(vm)
```

`kettlecorn-run --network` and `--network-allow RULE` pass `$SSL_CERT_FILE`,
else the host's bundle from a standard location, unless `--cacertfile FILE` names
another. In the guest, `:public_key.cacerts_get/0` returns them, and
Req and Mint use them unless a request passes its own.

With the sockets grant, the guest has no CA certificates if `cacerts: []` or the
host has no trust store. `:public_key.cacerts_get/0` raises, and so does a Req
HTTPS request that doesn't pass
`connect_options: [transport_opts: [cacerts: ...]]`.

See [network grants](sandbox.md#network-grants) for destination access.

### Interactive IEx

`kettlecorn-run --iex` (`nix run .#iex`) starts IEx in the guest, with line
editing, history, tab completion, and colors in a terminal. With piped
input, it reads lines and exits at the end of input. Use `--app DIR --iex`
to start the bundle's entry application before entering the shell.

`mix kettlecorn.run --iex` prints the standalone command to run, with all
supplied arguments.

The [architecture guide](architecture.md#interactive-iex) describes terminal
handling in the guest and launcher.

## Runtime releases

The runtime archives, Hex package, and Rust crate share a release version.

* **The runtime archives** `kettlecorn-runtime-<version>-<system>.tar.gz` on
  release `v<version>`, for `x86_64-linux`, `aarch64-linux`, and `aarch64-darwin`.
  Each includes the emulators, root, manifest, launch configuration
  (`launch/`), compiler tools (`tools/`), licenses, `bin/kettlecorn-launch`
  and `bin/kettlecorn-run`. Linux launchers are static musl executables.
  The script CLI needs Bash.
* **The Hex package** `kettlecorn`: the library and Mix tasks. The installer
  selects the platform archive and verifies its SHA-256 against
  `priv/checksums.txt` before installing it in the cache.
* **The Rust crate** `kettlecorn` uses the same versioned runtime cache as
  the Hex package. With the `installer` feature, `Runtime::install` verifies the
  platform archive against the checksum shipped with the crate. See the
  [Rust setup guide](https://github.com/mjrusso/kettlecorn/blob/main/rust/README.md).

The [runtime manifest](architecture.md#runtime-manifest) records the
protocol version, imported WASI interfaces, and tested Wasmtime version.
See [RELEASING.md](https://github.com/mjrusso/kettlecorn/blob/main/RELEASING.md)
for building and publishing the archives and both packages.
