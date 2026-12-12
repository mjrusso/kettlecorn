# Examples

Install the CLI using the [CLI guide](../host/guides/running-applications.md#command-line),
then run these commands from the repository root with `kr` as shorthand:

```bash
alias kr=kettlecorn-run
```

Console transcripts show representative output. PIDs, random bytes, response
sizes, and installed version strings vary between runs.

## Scripts

### Hello world: [`01_hello.exs`](01_hello.exs)

```console
$ kr examples/01_hello.exs one two
Hello from Elixir 1.20.5 on OTP 29!
Running on: wasm32-unknown-wasi
Arguments: ["one", "two"]
```

### Processes and message passing: [`02_processes.exs`](02_processes.exs)

Spawns workers and collects their replies, passes a token around a ring of
1000 processes, and monitors a process that crashes:

```console
$ kr examples/02_processes.exs
#PID<0.127.0> squared 1 -> 1
#PID<0.128.0> squared 2 -> 4
#PID<0.129.0> squared 3 -> 9
#PID<0.130.0> squared 4 -> 16
#PID<0.131.0> squared 5 -> 25
Passed a token around a ring of 1000 processes
Monitored process exited with :boom
```

### A GenServer under supervision: [`03_genserver.exs`](03_genserver.exs)

A `DynamicSupervisor` manages bank account GenServers. A `Registry` locates
them for 100 concurrent `Task`s. The supervisor restarts an account after a
crash:

```console
$ kr examples/03_genserver.exs
alice deposits 100: {:ok, 100}
alice withdraws 30: {:ok, 70}
bob withdraws 10: {:error, :insufficient_funds}
bob after 100 concurrent deposits: 100
alice crashed and was restarted: #PID<0.131.0> -> #PID<0.234.0>
alice's balance after restart: 0
```

### Standard input: [`04_stdin.exs`](04_stdin.exs)

```console
$ printf 'the quick brown fox jumps over the lazy dog the end\nthe fox again and the dog\n' \
    | kr examples/04_stdin.exs
the        5
dog        2
fox        2
again      1
and        1
```

### Runaway programs: [`05_runaway.exs`](05_runaway.exs)

These runs stop at the CPU, time, and memory limits, respectively.
The fuel and timeout runs exit with status 1. Selected output is shown below:

```console
$ kr --fuel 5000000000 examples/05_runaway.exs
spinning forever...
guest exhausted its fuel

$ kr --timeout 2s examples/05_runaway.exs
spinning forever...
guest execution timed out

$ kr --max-memory 67108864 examples/05_runaway.exs memory
allocating forever...
BEAM fatal error: binary_alloc: Cannot allocate 1000000 bytes of memory (of type "binary").
```

### Crypto, HTTP and sockets: [`06_network.exs`](06_network.exs)

Crypto is always available. HTTP (`wasi:http`, through `Kettlecorn.HTTP`) and
sockets (`wasi:sockets`, through `:gen_tcp`) require separate grants.
`--http` and `--network` allow any reachable destination. Use
[allowlists](../host/guides/sandbox.md#network-allowlists) to restrict either
grant. This example runs against a local `python3 -m http.server 8767`:

```console
$ kr examples/06_network.exs http://127.0.0.1:8767/
sha256("hello") = 2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824
16 random bytes: vGOCibcDSkOpKkxd64XlkA==

HTTP via wasi:http (Kettlecorn.HTTP), available: false
  error: :unsupported

TCP via wasi:sockets (:gen_tcp)
  error: :eacces

$ kr --http --network examples/06_network.exs http://127.0.0.1:8767/
...
HTTP via wasi:http (Kettlecorn.HTTP), available: true
  200, 5029 bytes

TCP via wasi:sockets (:gen_tcp)
  HTTP/1.0 200 OK
```

To reach the same server and restrict both grants to its address and port:

```sh
kr --http-allow 127.0.0.1:8767 --network-allow 127.0.0.1:8767 \
  examples/06_network.exs http://127.0.0.1:8767/
```

Req is in the runtime too; see [HTTP and Req](../host/guides/running-applications.md#http-and-req)
for its transports and grant behavior.

## Interactive IEx

```console
$ nix run .#iex          # or: kr --iex, just iex
Interactive Elixir (1.20.5) - press Ctrl+C to exit (type h() ENTER for help)
iex(1)> Enum.ma<Tab>
map/2                map_every/3          map_intersperse/3
map_join/2           map_join/3           map_reduce/3
...
```

IEx supports line editing, history (↑/↓), tab completion, and colours.
Ctrl+C stops the VM. With piped input, it reads lines and exits at end of input:

```console
$ printf 'x = 6 * 7\nIO.puts("x=#{x}")\n' | kr --iex
...
iex(1)> 42
iex(2)> x=42
:ok
```

`--iex script.exs` loads the script before the first prompt.

## Cooked apps

From the repository root, enter `nix develop` and run `just example counter`,
`just example csv_stats -e 'CsvStats.report()'`, `just example lua`, or
`just example dune`. The `example` recipe cooks the app with Mix, then runs
it in IEx unless other launcher arguments are supplied. `just build-examples`
discovers and cooks every project under `examples/apps/` without starting VMs.

Cooked apps are written to `_kettlecorn/examples/<name>/`. Each example uses
its own `mix.lock` and the host library's `mix kettlecorn.cook` task.
Kettlecorn is a path dependency with `runtime: false`, so the host library is
excluded from the guest bundle.

Cooking compiles code on the host. Use trusted projects and dependencies,
or isolate the build separately. See [Running applications](../host/guides/running-applications.md#cooking-mix-applications)
for the build trust boundary, compiler requirements, and deployment.

With a cooked app, the launcher supports these modes:

| Command | Behavior |
|---|---|
| `kr --app DIR` | Start the application and keep the VM running |
| `kr --app DIR --iex` | Start the application, then enter IEx |
| `kr --app DIR -e CODE` | Start the application, evaluate code, then exit |
| `kr --app DIR script.exs` | Start the application, run the script, then exit |

### [`apps/counter`](apps/counter)

An OTP application with no Hex dependencies. Its supervised GenServer starts
with the value configured in `config/config.exs`.
`just example counter` starts IEx with the application running:

```console
$ just example counter
Interactive Elixir (1.20.5) - press Ctrl+C to exit (type h() ENTER for help)
iex(1)> Counter.value()
10
iex(2)> Counter.increment()
11
iex(3)> Counter.value()
11
```

From a host program, the app's GenServer is reachable with `Kettlecorn.call/4`:

```elixir
{:ok, vm} =
  Kettlecorn.start_link(
    app: "_kettlecorn/examples/counter",
    max_fuel: 50_000_000_000,
    max_lifetime: 30_000
  )
{:ok, 10} = Kettlecorn.call(vm, :counter, :value)
{:ok, 11} = Kettlecorn.call(vm, :counter, :increment)
Kettlecorn.stop(vm)
```

### [`apps/csv_stats`](apps/csv_stats)

`CsvStats` uses [NimbleCSV](https://hex.pm/packages/nimble_csv) to summarize
sales from a file in `priv/`. The configured currency is EUR:

```console
$ just example csv_stats -e 'CsvStats.report()'
Revenue by region (EUR):
  east   948.00
  north  828.80
  west   525.00
  south  516.80
```

### [`apps/lua`](apps/lua)

A supervised GenServer runs [Lua 1.0.2](https://lua.hexdocs.pm/Lua.html)
inside Kettlecorn. The Lua function in `priv/transform.lua` calculates an
order total in integer cents, chooses a route, and counts processed orders.
It returns only the ID, total, route, and count, omitting customer email.

```console
$ just example lua
iex(1)> event = %{"id" => "order-1", "email" => "ada@example.test", "items" => [%{"unit_price_cents" => 2500, "quantity" => 2}]}
iex(2)> LuaExample.transform(event)
{:ok, ["order-1", 5000, "standard", 1]}
iex(3)> LuaExample.transform(event)
{:ok, ["order-1", 5000, "standard", 2]}
```

From the host, start the cooked app and call its registered GenServer:

```elixir
event = %{
  "id" => "order-1",
  "email" => "ada@example.test",
  "items" => [%{"unit_price_cents" => 2500, "quantity" => 2}]
}

{:ok, vm} =
  Kettlecorn.start_link(
    app: "_kettlecorn/examples/lua",
    max_fuel: 100_000_000_000,
    max_lifetime: 30_000
  )

{:ok, {:ok, ["order-1", 5000, "standard", 1]}} =
  Kettlecorn.call(vm, :lua_example, {:transform, event})

Kettlecorn.stop(vm)
```

Lua errors return as `{:error, message}`; the Lua state is retained between
calls, including mutations made before an error. The example also sets Lua
limits on instructions, call depth, and string size.
The app bundles its own Lua dependency.

The app disables Lua's clock and random functions. The bundled receipt
function takes the issue time in Unix seconds and a receipt code from the
request. It returns the ID, issue time, expiry time (30 days later), and
receipt code. Run `just build-examples` if you have yet to cook the bundles.
This example sends the same requests to two fresh VMs and checks that
both runs return the same results. The order count depends on earlier
requests, so replay the list in order.

```elixir
order = %{
  "id" => "order-1",
  "items" => [%{"unit_price_cents" => 2500, "quantity" => 2}]
}

requests = [
  {:transform, order},
  {:receipt, %{"id" => "order-1"}, 1_767_225_600, 123_456},
  {:transform, order}
]

replay = fn ->
  {:ok, vm} =
    Kettlecorn.start_link(
      app: "_kettlecorn/examples/lua",
      max_fuel: 100_000_000_000,
      max_lifetime: 30_000
    )

  try do
    for request <- requests do
      {:ok, {:ok, result}} = Kettlecorn.call(vm, :lua_example, request)
      result
    end
  after
    Kettlecorn.stop(vm)
  end
end

results = [
  ["order-1", 5000, "standard", 1],
  ["order-1", 1_767_225_600, 1_769_817_600, 123_456],
  ["order-1", 5000, "standard", 2]
]

^results = replay.()
^results = replay.()
```

See [controlled inputs](../host/guides/sandbox.md#controlled-inputs) for
replaying programs that also make host calls.

### [`apps/dune`](apps/dune)

`DuneExample` evaluates Elixir code with [Dune 0.3.18](https://hexdocs.pm/dune/),
which checks the code's calls against an allowlist before running it. Dune's
default allowlist rejects `spawn`, `send`, `receive`, ETS, atom creation, and
system information. [`DuneExample.Allowlist`](apps/dune/lib/dune_example/allowlist.ex)
also rejects functions that read the clock, use `:rand`'s process state, or
return the caller's PID or a new reference. It allows `Kettlecorn.Host.call/3`,
`:rand.seed_s/2` and `:rand.uniform_s/2`, so code can draw random numbers
from a seed the host supplies (see
[controlled inputs](../host/guides/sandbox.md#controlled-inputs)). A session
keeps bindings and modules between evaluations:

```console
$ just example dune
iex(1)> DuneExample.eval("x = 1 + 2; x * 2")
{:ok, "6", ""}
iex(2)> DuneExample.eval("x + 1")
{:ok, "4", ""}
iex(3)> DuneExample.eval("DateTime.utc_now()")
{:error, :restricted,
 "** (DuneRestrictedError) function DateTime.utc_now/0 is restricted"}
```

From a host program, register a handler that supplies a seed. Use string
keys for host-call arguments because Dune can replace atoms created by
evaluated code. Each evaluation below starts the generator with the same
seed, so it produces the same pair of draws.

```elixir
{:ok, vm} =
  Kettlecorn.start_link(
    app: "_kettlecorn/examples/dune",
    preload: :strict,
    handlers: %{
      "seed" => fn
        %{"stream" => "dice"} -> {:ok, 42}
        _args -> {:error, "unknown stream"}
      end
    },
    max_fuel: 100_000_000_000,
    max_lifetime: 30_000
  )

code = ~S"""
{:ok, seed} = Kettlecorn.Host.call("seed", %{"stream" => "dice"})
state = :rand.seed_s(:exsss, seed)
{first, state} = :rand.uniform_s(6, state)
{second, _state} = :rand.uniform_s(6, state)
{first, second}
"""

{:ok, {:ok, rolls, ""}} = Kettlecorn.call(vm, :dune_example, {:eval, code}, 10_000)
{:ok, {:ok, ^rolls, ""}} = Kettlecorn.call(vm, :dune_example, {:eval, code}, 10_000)
Kettlecorn.stop(vm)
```

Dune polls the evaluation's reduction count from a separate guest process,
which consumes fuel even while the evaluation waits for a host call.
Dune's wall-clock timeout and the scheduler can affect where it stops.
The example sets `max_fuel` and `max_lifetime` to limit the whole VM.

## Rust projects

Run the recipes in this section from the repository root inside `nix develop`.
The recipes use the runtime built from the checkout. For discovery and
installation in your own Rust project, see the [Rust setup guide](../rust/README.md).

### Hello world

[Hello world](rust/hello-world/) starts an embedded VM, evaluates a greeting,
and shuts down.

```sh
just rust-hello-world
```

The executable takes a runtime directory. To use one you built or extracted:

```sh
cargo run --locked --manifest-path examples/rust/hello-world/Cargo.toml -- /path/to/runtime
```

### Device monitor

The [device monitor](rust/device-monitor/) is a Rust app that runs Elixir monitoring
plugins. Rust reads newline-delimited JSON sensor events and starts a long-lived
BEAM VM for each plugin. Rust evaluates each plugin once at startup, then
uses `Vm::call` to dispatch events to a registered guest process. The plugins
own their device state and alert rules.
The monitor writes one JSON alert per line to stdout and forwards plugin
stdout to stderr.

Run the bundled demo:

```sh
just device-monitor
```

To run with your own telemetry or plugins, build the bundle and pass the file
paths to the executable:

```sh
nix build --accept-flake-config .#rust-device-monitor -o result-rust-device-monitor
bundle=./result-rust-device-monitor
"$bundle/bin/device-monitor" "$bundle/telemetry.jsonl" \
  "$bundle/plugins/sustained_heat.exs" "$bundle/plugins/rapid_rise.exs"
```

[Sustained heat](rust/device-monitor/plugins/sustained_heat.exs) supervises a
`GenServer` per device. It alerts after three consecutive readings of 80 or
higher and reports recovery when the temperature drops below 80.
[Rapid rise](rust/device-monitor/plugins/rapid_rise.exs) tracks each device's last
reading and alerts on a jump of 15 or more.

In the [fixture](rust/device-monitor/telemetry.jsonl), rapid rise alerts on the
north device at 70. A simulated crash then restarts north's sustained-heat
worker. South still alerts on its third high reading, and rapid rise still
remembers north's last reading. North's restarted worker requires three new
high readings. See the [expected JSON output](rust/device-monitor/expected.jsonl).

Pass one or more plugin files to load your own policies. Each `.exs` file
defines `MonitorPlugin.start/0` and `MonitorPlugin.handle_event/1`, both
returning `:ok`. The monitor sends each event to every plugin. Events use
string keys. A `"sample"` event has `"type" => "sample"`, a `"device"`, and an
integer `"temperature"`. The bundled telemetry also includes a `"crash"`
event with a `"device"`. Plugins that use the bundled telemetry must handle
this event. A plugin that ignores crashes can return `:ok` immediately.
A plugin emits an alert with `Kettlecorn.Host.call("emit_alert", fields)`,
where `fields` uses the string keys `"device"`, `"kind"`, and optionally
`"temperature"`. An async Rust callback adds the plugin's filename stem
and writes the alert.

The executable loads the runtime relative to itself. Copy the bundle to run
it on another machine on the same platform:

```sh
cp -RL result-rust-device-monitor device-monitor-bundle
```

The bundle includes the matching platform runtime. The destination machine
can run it without Nix, Cargo, or a host BEAM installation.

### Curve plugins

[Curve plugins](rust/curve-plugins/) compiles, checks, and runs Mix projects
that draw SVG curves. The plugins use [Curves](https://hex.pm/packages/curves)
for rendering and [Zoi](https://hex.pm/packages/zoi) for parameter validation.
You can run the example without installing Elixir on the host.

```sh
just curve-plugins describe examples/rust/curve-plugins/plugins/spline
just curve-plugins draw examples/rust/curve-plugins/plugins/spline kind=monotone > spline.svg
```

Run `just curve-plugins lock PATH` to resolve a project's Hex dependencies in
the sandbox and print the lockfile to stdout. Plugins use the trusted
project's lock. To refresh it, follow
the [fixture lockfile instructions](../host/guides/development.md#updating-the-curve-plugin-fixtures).

For each plugin, the program:

1. compiles [a trusted project](rust/curve-plugins/trusted/mix.exs) that
   depends on curves and Zoi, then the plugin, with `Runtime::compile_project`.
   The launcher fetches missing tarballs from `repo.hex.pm` in a guest
   with access only to that host. A separate guest builds the projects with
   no grants. When only `lib/` changes, the compiler can reuse package builds.
2. checks the plugin's call report against an allowlist, compares dependency
   files byte for byte with the trusted build, and rejects bundles with application configuration.
   It checks the startup properties from the plugin's `.app` file. The plugin
   must define its own start module if it declares one, and may list only
   dependencies from the trusted project's `.app` file. The check also rejects
   nonempty `included_applications` and defined `start_phases`.
3. starts a VM with no grants. `describe` prints the parameters from the
   plugin's schema, which `Zoi.to_json_schema/1` converts to JSON Schema.
   `draw` passes `NAME=JSON` arguments as the parameters, and the plugin
   validates them with Zoi and returns the SVG.

The allowlist permits `Curves.Svg.render`, but not `Curves.Svg.save!`, which
writes a file. It refuses `Zoi.refine`, `Zoi.transform`, and `Zoi.lazy`: they
accept a module, function, and arguments to call later, and the call report
shows only the call to Zoi. The [hidden_call plugin](rust/curve-plugins/plugins/hidden_call/lib/plugin.ex)
passes `{Code, :eval_string, []}` to `Zoi.refine/2`, and the program refuses it
before starting a VM, naming the call and its line:

```text
$ just curve-plugins draw examples/rust/curve-plugins/plugins/hidden_call
compiling the trusted dependencies
compiling examples/rust/curve-plugins/plugins/hidden_call
  curves        51 module(s)  matches the trusted build
  decimal        7 module(s)  matches the trusted build
  hidden_call    1 module(s)  checked against the allowlist
  zoi          341 module(s)  matches the trusted build
refused hidden_call:
  Plugin calls Zoi.refine/2 [5]
```

The [tampered plugin](rust/curve-plugins/plugins/tampered/mix.exs) adds a
module to curves from its `mix.exs`, which Mix evaluates after unpacking the
packages. Its curves build then differs from the trusted one, and the program
refuses it with `curves does not match the trusted build`. The
[started plugin](rust/curve-plugins/plugins/started/mix.exs) declares a start
module from a dependency. The program refuses it with
`the plugin's start module is not one of its modules`.

For `describe` and `draw`, pass `--packages DIR` to read tarballs from a
directory of `<name>-<version>.tar` files, such as Hex's
`~/.hex/packages/hexpm`. Pass `--offline` to build without downloading. For
the `rust-curve-plugins` flake check, Nix fetches the locked tarballs by
checksum. The check builds the plugins offline and compares their SVGs with
[the expected output](rust/curve-plugins/expected/).

A plugin defines `Plugin.schema/0`, which returns a Zoi map schema with string
keys, and `Plugin.draw/1`, which returns `{:ok, svg}` or Zoi's
`{:error, errors}`.

### Escape attempts

[Escape attempts](rust/escape-attempts/) reports how the sandbox handles
Mix projects that try to read host files, use the network, or exceed resource
limits. The `rust-escape-attempts` flake check runs the example and fails if
any result differs from the expected one.

```sh
just escape-attempts
```

```text
compile_host_files   compile  returned: {{:error, :enoent}, {:error, :enoent}}
compile_network      compile  returned: {:error, :nxdomain}
compile_forever      compile  stopped: project compiler VM ran out of fuel
compile_memory       compile  stopped: project compiler VM exited with status 1. Linear memory growth was denied.
replace_enum         compile  failed: module Elixir.Enum is already defined by runtime application elixir
runtime_application  compile  failed: bundle replaces runtime application stdlib
mix_exs_command      compile  failed: Erlang error: :enoent
eval_string          check    refused: Code.eval_string/1 [2]
dynamic_call         check    refused: elixir_erl_pass.parens_map_field/2 [3], apply_last [3]
literal_fun          check    refused: Code.eval_string/1 [3]
message_code_server  check    refused: erlang.self/0 [3], erlang.send/2 [3]
run_network          run      returned: {:error, :nxdomain}
run_host_files       run      returned: {{:error, :enoent}, {:ok, [...]}}
run_forever          run      raised: timeout: evaluation timed out
```

During compilation, the guest can read only its own filesystem. DNS
fails without a network grant, and `mix.exs` cannot start a host process
because the guest has no ports. `compile_forever` exhausts its fuel.
`compile_memory` exits after the runtime denies a request to grow linear
memory. The launcher rejects bundles that redefine `Enum` or replace
`stdlib`.

The check-phase projects compile. The allowlist permits only the generated
`module_info` helpers. The check reports other imports, literal function
references, and selected instructions with their source lines. The output shows
a call to `Code.eval_string/1`, a dynamic call
(`module.start()` compiles to `apply_last`), a reference to
`&Code.eval_string/1` kept to call later, and a message to `:code_server`.

The run phase starts VMs with no grants and skips the allowlist. The
guest cannot use the network or read host files, and a long evaluation
times out. The omitted list in `run_host_files` contains the entries in the
guest's root directory.

### Pulse Field

[Pulse Field](rust/pulse-field/) visualizes BEAM workers moving around a grid
and sending messages. Numbered rings and trails show each worker's movement.
Lines between workers show messages. Rust moves the gold pulses.

```sh
just pulse-field cover
just pulse-field relay
just pulse-field mirrors
just pulse-field prism
just pulse-field sierpinski
```

`just pulse-field` opens Cover by default. The executable embeds the preset
scripts. Pass an `.exs` path to load a script from disk: each time you save it,
Pulse Field loads the new version into the running VM (see
[Hot reloading](#hot-reloading)). Run `just -- pulse-field --help` to list the
presets.

Choose **Fixed lanes**, **Sweep**, or **Orbit** and one to four automatic
emitters. Fixed emitters stay in place, sweeping emitters slide along their
edges, and orbiting emitters travel around the perimeter. They share one firing
clock and take turns. Choose **Manual only** to turn off automatic fire.

Click a grid cell to select it and queue a burst from that cell. **Fire burst**
queues another burst from the selected cell. Both use the direction and pulse
count set under **Manual burst**. The first pulse appears on the next tick.

**Space** pauses or resumes playback. **Right Arrow** pauses playback and
advances one frame if the VM is ready. **R** loads the script's changes into
the running VM. **Shift+R** restarts the script in a fresh VM, clears the
canvas, and resumes playback. The selected pattern, emitter count, and manual
burst settings carry over a restart. The automatic sequence starts at tick one.

Press **H** to hide or show the controls, or click **Hide controls** in the
toolbar. Playback and reload shortcuts still work with the controls hidden.

The status bar counts OTP processes directly linked to the Elixir session at
the end of each frame. Workers started with `GenServer.start_link/2` or
`spawn_link/1` from `Bot.init/1` or `Bot.frame/2` count even if they draw only
marks, like the Sierpiński row workers.

#### Preset settings

Each preset starts with the settings below. Change them under **Automatic fire**
and press **Shift+R** to replay from the first frame with your changes.

| Script | Pattern | Emitters | What to watch |
| --- | --- | ---: | --- |
| [`cover.exs`](rust/pulse-field/cover.exs) | Fixed lanes | 1 | Two workers take turns shielding the same lane. Look for `cover_me` and `in_position` as they swap. |
| [`relay.exs`](rust/pulse-field/relay.exs) | Orbit | 4 | Four workers leave trails on square tracks. The first mirror handoff happens at frame 16. Watch for pulses reflecting off the raised mirror. |
| [`mirrors.exs`](rust/pulse-field/mirrors.exs) | Orbit | 4 | Pulses bounce between cells. Violet marks show fixed mirrors reflecting a pulse, and pink marks show reflections from cells flipped by a neighbor. |
| [`prism.exs`](rust/pulse-field/prism.exs) | Sweep | 4 | Pulses trace the outer square. To see the inner bands, fire a southbound burst from `(20, 8)` or `(20, 14)`. |
| [`sierpinski.exs`](rust/pulse-field/sierpinski.exs) | Sweep | 4 | Sixteen row workers draw a Sierpiński triangle from the top down. Filled cells flash green when a pulse passes through. |

The default [cover script](rust/pulse-field/cover.exs) starts two BEAM workers.
Each worker has three shield charges and two health. A raised shield spends a
charge to absorb a pulse. A pulse that reaches a worker with its shield down
or depleted costs one health. Lowered shields recharge and workers exit at
zero health. Arcs around the worker show charge and dots inside show health.

At one charge, the worker covering a stream can send `:cover_me` to a ready
teammate. The teammate moves into the stream, raises its shield, and replies
`:in_position`. Labels on the message lines show both steps. The first worker
then withdraws to recharge. Edit `@workers` to change the size of the team.

**Try an earlier handoff.** Copy `cover.exs` and run `just pulse-field PATH`
with the copy. Select **Fixed lanes** and one emitter, then watch the first
handoff. Change `@help_at_charge` from `1` to `2` and save. The running workers
use the new threshold from their next message. Press **Shift+R** to replay the
sequence from the start. At `1`, the second absorbed pulse triggers the
request. At `2`, the first absorbed pulse triggers it.

#### Live-edit the Sierpiński triangle

Copy the script and launch it by path so saving reloads it. Select **Sweep**
and **4** emitters to match the preset.

```sh
cp examples/rust/pulse-field/sierpinski.exs /tmp/live-triangle.exs
just pulse-field /tmp/live-triangle.exs
```

The `for` loop in `Bot.init/1` spawns one worker per row. Each worker uses
`Bitwise.band(x, y) == x` to decide which cells to draw. Replace `init/1` with
this version to draw four smaller triangles. Each triangle uses eight row
workers, with successive triangles starting eight frames apart.

```elixir
def init(_board) do
  for {cx, top, delay} <- [{10, 4, 0}, {30, 4, 8}, {10, 22, 16}, {30, 22, 24}],
      y <- 0..7 do
    board_y = top + y

    cells =
      for x <- 0..y, Bitwise.band(x, y) == x do
        {cx + 2 * x - y, board_y}
      end

    {:ok, pid} = GenServer.start_link(Bot.Row, {cells, delay + 2 * y})
    {board_y, pid}
  end
end
```

Save and press **Shift+R**. `init/1` runs only when the script starts, so a
reload alone keeps the sixteen workers that are already running. All 32 workers
start when the script restarts. The delay controls when each worker starts
painting its row.

#### Hot reloading

On save, Pulse Field builds a new bundle and calls `Vm::reload` to load
changed modules. If the script doesn't compile, the old version keeps
running and the toolbar shows the diagnostics. Pulse Field uses
`Runtime::compile` to bundle the script with `PulseField.Session`.
Later starts can reuse the cached bundle.

The session calls `Bot.frame/2` through the `Bot` module, so the next frame
uses the new code. Preset workers that use GenServer likewise run the new
callbacks for their next message and keep their state, including position and
timing. A worker that recurses through a local call can switch to the current
version by calling its loop through the module, as in `__MODULE__.loop(state)`.

The VM can keep two versions of a module. If a process is still running the
old version, it can block a later reload of that module. Restart with
**Shift+R** when that happens or when the new code needs fresh state.

#### Script interface

Each script defines:

- `Bot.init(board)` receives a map with string keys `"size"` and `"center"`.
  The size is the board's side length in cells. The center is an `{x, y}`
  tuple. The function returns state that stays in Elixir and can contain PIDs.
- `Bot.frame(view, state)` receives a map with string keys `"tick"`,
  `"pulses"`, and `"emitters"`. Each pulse is `{id, {x, y}, {dx, dy}}`.
  Its position is the cell it just entered. Each automatic emitter is
  `{{x, y}, {dx, dy}}`. Coordinates start at zero in the upper left.
  The function returns `{drawing, next_state}`.
- `Bot.code_change(state)` is optional. A reload calls it with the session's
  state after loading a new version, and the session keeps the returned state.

The drawing is a map with string keys `"turns"`, `"marks"`, `"actors"`,
`"messages"`, and `"hits"`. Each value is a list, and omitted fields are empty.

- A turn is `{pulse_id, {dx, dy}}` and changes the pulse's movement on the
  next tick. Directions are one-cell cardinal or diagonal steps. A mark is
  `{{x, y}, ink}`. Ink indices `0` through `3` are cyan, violet, pink, and green.
- An actor is `{actor_id, {x, y}, ink, state}`. Use `nil` for a plain actor,
  `:slash` or `:backslash` for a mirror, or `{:shield, raised?, charge, health}`
  for a shield. Keep the actor's integer ID stable across frames so Rust can
  draw a trail from its movement.
- A message is `{sender_id, receiver_id, kind}`. Use `nil` for an unlabeled
  line or `:cover_me` or `:in_position` to label it. The script sends the BEAM
  message and the drawing records it. Rust draws the line when both the
  sender and receiver are listed in that frame's `"actors"`.
- A hit is `{pulse_id, ink, :shield | :damage}`. Rust removes that pulse and
  draws a flash. If the frame includes both a turn and a hit for the same
  pulse, the hit takes precedence.

Each frame has a 500 ms guest call timeout. Marks fade over 72 ticks, and
pulses expire after 240 ticks or when they leave the board.

## From a host program: [`host_demo.exs`](host_demo.exs)

Inside `nix develop`, run:

```sh
just demo
```

The demo evaluates guest code, handles errors and timeouts, calls a guest
GenServer, exchanges messages, answers requests from the guest, and stops
a runaway VM at its CPU budget. The driver runs on the host; source passed
to `Kettlecorn.eval/3` runs in the guest.

The [Working with guest VMs notebook](../host/notebooks/working-with-guests.livemd)
walks through GenServers, messaging, and host calls.

## Fork search: [`fork_search`](fork_search)

Fork search restores VM checkpoints, tries different commands in each copy,
and saves failures for replay. Run from the repository root inside
`nix develop`:

```sh
just fork-search bank      # 1,000 account processes: find a lost credit
just fork-search cluster   # 3 VMs: find an acknowledged transfer lost in failover
```

A search that finds a violation saves the starting checkpoint and replay
commands, then prints the `just fork-search repro DIR` command. The
[fork-search README](fork_search/README.md) explains the bank and cluster
searches and shows how they shorten a reproduction.
