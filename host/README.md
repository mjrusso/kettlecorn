# Kettlecorn

Kettlecorn runs untrusted Elixir and Erlang in a WebAssembly sandbox.
Use it from your Elixir application to evaluate code, call guest GenServers,
or run whole Mix applications.

Kettlecorn also provides a [Rust crate](https://github.com/mjrusso/kettlecorn/blob/main/rust/README.md)
for in-process embedding. Both APIs use the same runtime archives and
versioned installation cache.

With the Elixir API, each VM runs OTP 29 and Elixir 1.20 in a separate
[Wasmtime](https://wasmtime.dev) process with a private filesystem.
Guests cannot start OS processes or load native code. Network access is off
by default, and WebAssembly linear memory is capped at 512 MiB (128 MiB for
checkpointable and restored VMs). Execution and lifetime limits are opt-in.

> #### Experimental software {: .warning}
>
> Kettlecorn is experimental. It enables Wasmtime's
> [component-model threading](https://docs.wasmtime.dev/stability-wasm-proposals.html#component-model-proposals),
> an unfinished feature that Wasmtime leaves off by default.
>
> Bugs in Kettlecorn or its dependencies may compromise isolation. Set
> finite `max_fuel` and `max_lifetime` limits for untrusted workloads.
> These constrain guest execution; host memory and disk use need separate
> controls. Review [the sandbox's limits and network grants](guides/sandbox.md).

## Installation

Requires Elixir 1.20 or later on x86_64 or ARM64 Linux or Apple silicon macOS.

```elixir
def deps do
  [{:kettlecorn, "~> 0.4"}]
end
```

Fetch the dependency and install the platform runtime:

```console
$ mix deps.get
$ mix kettlecorn.install
```

The runtime bundles its native launcher and Wasmtime engine; no separate
Wasmtime installation is needed. The installer verifies the archive's SHA-256.
See `mix help kettlecorn.install` for installation options.

## Usage

```elixir
{:ok, vm} = Kettlecorn.start_link(max_fuel: 50_000_000_000, max_lifetime: 30_000)

Kettlecorn.eval(vm, ~S"""
IO.puts("This is your BEAM on WASI.")

transactions = [{101, 1_500}, {102, 2_000}, {101, -500}]

Enum.reduce(transactions, %{}, fn {account_id, cents}, totals ->
  Map.update(totals, account_id, cents, &(&1 + cents))
end)
""")
#=> {:ok, %{
#     "value" => %{101 => 1000, 102 => 2000},
#     "inspected" => "%{101 => 1000, 102 => 2000}",
#     "output" => "This is your BEAM on WASI.\n",
#     "reductions" => ...
#   }}

Kettlecorn.stop(vm)
```

### Evaluation results

| Field | Contains |
|---|---|
| `"value"` | The result as plain data, within the evaluator's traversal limit. Omitted for other results. |
| `"inspected"` | The result's text representation. |
| `"output"` | Captured standard output. |
| `"reductions"` | Work charged to the evaluation, its descendants, and its output callbacks. |

Writes to stderr go to the VM's console output, available through owner events
and `Kettlecorn.take_output/1`.

### VM limits and lifetime

The example sets two limits for the whole VM:

| Option | Limits |
|---|---|
| `max_fuel` | Total execution budget, measured roughly in WebAssembly instructions. |
| `max_lifetime: 30_000` | Lifetime of 30 seconds. |

Both include startup and apply across all evaluations in that VM. Use
`Kettlecorn.stats(vm)` to read fuel and memory while it runs. To cap a single
evaluation, pass `max_reductions: n` to `Kettlecorn.eval/3`. See
[measuring resource use](guides/sandbox.md#measuring-resource-use) and
[evaluation reduction limits](guides/sandbox.md#evaluation-reduction-limits).

`start_link/1` links the VM to its caller: a resource limit or guest crash can
terminate that caller. `Kettlecorn.run/2` starts a fresh VM, evaluates code
once, and stops it afterward. See
[Managing VM lifetime](guides/sandbox.md#managing-vm-lifetime) for unlinked VMs
and caller cleanup.

Reuse a VM for repeated evaluations from the same tenant. Give mutually
untrusted tenants separate VMs: modules, processes, and files persist
between evaluations. See [VM reuse](guides/sandbox.md#reusing-vms).

### Erlang use

Pass `language: :erlang` to `Kettlecorn.eval/3` for expressions or module source.

### Guest events

With `owner: pid`, consume guest events and call `Kettlecorn.acknowledge(vm)`
after each one. The final `{:stopped, stats}` event needs no acknowledgement.
Exceeding the unacknowledged event count or byte budget stops
the VM. See [sandbox and resource limits](guides/sandbox.md) for delivery
budgets and host memory and disk controls.

Guests can also call host functions. Pass `:handlers` for named functions or
`:handler` for a stateful `Kettlecorn.HostHandler`. An owner can reply
manually with `Kettlecorn.reply/3`. See
[host calls](guides/guest-api.md#host-calls).

## Command line

In a Mix project with the `kettlecorn` dependency and an installed runtime:

```sh
mix kettlecorn.run script.exs arg1 arg2
```

See the [CLI guide](guides/running-applications.md#command-line) for installation,
expressions, IEx, and runtime selection. `kettlecorn-run` and
`mix kettlecorn.run` can also
[save and restore headless boot checkpoints](guides/checkpoints.md#boot-checkpoints).

`mix kettlecorn.eval 'Enum.sum(1..10)'` uses the host evaluation API and
prints the inspected result. Pass `--erlang` to evaluate Erlang.

## Mix applications

`mix kettlecorn.cook` packages a trusted Mix application and its
dependencies for the guest. Cooking compiles code and evaluates project
configuration on the host. Use `Kettlecorn.Source.compile_project/2` to
[compile a Mix project in a guest](guides/running-applications.md#compiling-mix-projects),
or `Kettlecorn.Source.compile/2` to
[compile individual source files in a guest](guides/running-applications.md#compiling-guest-applications).

Start the result with `Kettlecorn.start_link(app: dir)`, where `dir` is the
bundle directory.

When building on the host, compile the guest's `.beam` files with the OTP
major release and **exact Elixir version** in the runtime's `manifest.json`.
This also applies to dependencies loaded through `code_paths`. Set
`preload: :strict` to load modules during boot and stop the VM if it later
loads a module on demand. See [preloading modules](guides/sandbox.md#preloading-modules).

## Configuration and deployment

The runtime is separate from the Hex package; include it in your deployment.
The installer defaults to your user cache directory. `Kettlecorn.Runtime`
documents discovery and configuration, including `KETTLECORN_RUNTIME`.

[Offline deployment](guides/running-applications.md#offline-deployment)
shows how to install from a local release archive.

[Running applications](guides/running-applications.md) covers deployment in
images and Mix releases. Its
[troubleshooting section](guides/running-applications.md#troubleshooting)
covers runtime discovery, rejected payloads, and VM failures.
[Guest API](guides/guest-api.md) documents the modules available inside the VM.

## Learn the API

API reference:

* `Kettlecorn` - evaluate code, call and cast to guest GenServers, exchange
  messages, and answer host calls.
* `Kettlecorn.start_link/1` - start a VM and configure boot and event delivery.
* `Kettlecorn.Source` - compile, compose, and inspect application bundles.
* `Kettlecorn.save_checkpoint/3` and `Kettlecorn.save_boot_checkpoint/2` -
  capture a running VM or request capture after startup reports ready.
  Start restored VMs with the `:checkpoint` option. See [Checkpoints](guides/checkpoints.md).
* `Kettlecorn.reload/3` - replace application code and migrate process state.
* `Kettlecorn.Sandbox` - resource limits, filesystem access, network grants,
  guest code, and caching.

[![Run in Livebook](https://livebook.dev/badge/v1/blue.svg)](https://livebook.dev/run?url=https%3A%2F%2Fgithub.com%2Fmjrusso%2Fkettlecorn%2Fblob%2Fmain%2Fhost%2Fnotebooks%2Fgetting-started.livemd)

Start with [Getting started](notebooks/getting-started.livemd), then
[Working with guest VMs](notebooks/working-with-guests.livemd). Both
install the published package and runtime. The remaining notebooks are
independent:

* [Use cases](notebooks/use-cases.livemd): user code, plugins, and submission tests.
* [Compiling code in the guest](notebooks/compiling-code.livemd): source and Mix compilation, bundle composition, call reports, and reloads.
* [Network access](notebooks/network.livemd): sockets, HTTP, and denied operations.
* [Validating guest data](notebooks/guest-data.livemd): constructors and nested results.

[Internals](notebooks/internals.livemd) examines the implementation. The
[cooked Lua and Dune examples](https://github.com/mjrusso/kettlecorn/blob/main/examples/README.md#cooked-apps)
show how to supply inputs from the host.
See [Architecture](guides/architecture.md), [Development](guides/development.md),
and [Performance](guides/performance.md) for implementation details and benchmarks.

Kettlecorn builds on [Popcorn](https://github.com/software-mansion/popcorn),
which runs Elixir and Erlang in the browser. See the
[architecture guide](guides/architecture.md#popcorn) for the relationship.

## License

Apache-2.0. The runtime contains third-party components under their own
licenses; it ships them in `licenses/`.
