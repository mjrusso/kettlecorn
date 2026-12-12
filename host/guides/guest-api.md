# Guest API

These modules run **inside the guest VM**. They ship in the runtime's
`kettlecorn_guest` application; adding the host Hex package to a project
does not make them available on the host.

The **host** is your Elixir or Rust application. The **guest** is the OTP system
in Wasmtime. The **runtime** contains the native launcher, WebAssembly emulators,
and the guest's OTP, Elixir, and library files. A **cooked application** is a
compiled Mix application and its dependencies, packaged for that guest.

For Elixir examples, see [Working with guest VMs](../notebooks/working-with-guests.livemd)
and [Use cases](../notebooks/use-cases.livemd). For Rust, see
[Hello World](https://github.com/mjrusso/kettlecorn/tree/main/examples/rust/hello-world)
for basic embedding,
[Device Monitor](https://github.com/mjrusso/kettlecorn/tree/main/examples/rust/device-monitor)
for stateful plugins and host callbacks, and
[Pulse Field](https://github.com/mjrusso/kettlecorn/tree/main/examples/rust/pulse-field)
for a graphical application driven by Elixir scripts.

The host functions are documented in `Kettlecorn` for Elixir and the
[Rust API reference](https://docs.rs/kettlecorn) for Rust.

## Messages to the host

`Kettlecorn.Host.send(term)` sends a guest term and returns `:ok`, or
`{:error, :frame_too_large}` if it fails the [frame size check](#frame-size-checks).

### Elixir host

With `owner: pid` set when starting the VM, the owner receives:

```elixir
{:kettlecorn, vm, {:message, term}}
```

The host decodes `term` as untrusted data through `Kettlecorn.ETF`.
`Kettlecorn.ETF.to_json/1` accepts decoded values such as `term` or the
`"value"` from an evaluation. It returns `{:ok, data}` with string keys,
lists for tuples, and names for atoms. Unsupported values such as guest PIDs
and collisions between converted keys return `{:error, reason}`. See the
[JSON conversion example](../notebooks/guest-data.livemd#convert-guest-values-for-json).

The owner acknowledges delivered events to release capacity. See
[output and messages](sandbox.md#output-and-messages).

In the other direction, `Kettlecorn.send/4` delivers `{:wasm, payload}` to a
guest process, addressed by its registered name or a `Kettlecorn.Pid`
received from that VM.

### Rust host

`Vm::subscribe` receives future guest messages as `Value` instances. To receive
messages sent during boot, set `VmOptions::events` to a broadcast sender and
subscribe before starting the VM. A slow receiver gets a lag count when
messages have been overwritten; Rust delivery has no owner acknowledgments.

Use `Vm::call` or `Vm::cast` to send requests to registered guest processes.
These invoke the guest process through `Kettlecorn.Proxy`; they do not send
the `{:wasm, payload}` messages used by the Elixir host's `Kettlecorn.send/4`.

## Host calls

`Kettlecorn.Host.call(name, args, opts)` asks the host to perform
an operation. `name` is a string, `args` defaults to `%{}`, and `opts` defaults
to `[]`. `args` must be a map. The `:timeout` option is in milliseconds and
defaults to 5000. If the deadline expires, the call returns
`{:error, :timeout}`. Pass `:infinity` to wait without a deadline. A request
that fails the [frame size check](#frame-size-checks) returns
`{:error, :frame_too_large}` before sending. After the guest receives a
checkpoint request, new host calls return `{:error, :checkpoint_preparing}`
until the attempt finishes. The guest waits up to five seconds for pending
calls and refuses the checkpoint if any are still pending. If a call times out,
is interrupted, raises, or loses its caller, the host may still be handling
it. The next checkpoint attempt that finishes waiting for pending calls then
fails with `:interrupted_host_call`, and the attempt after it can succeed.

Under `kettlecorn-run`, the CLI discards messages from
`Kettlecorn.Host.send/1`. In checkpoint runs, a message over the frame size
limit returns `{:error, :frame_too_large}` instead. Host calls wait
until their timeout expires, except with `--save-checkpoint` or
`--restore-checkpoint`, where they return `{:error, "no host handler"}`
immediately.

### Elixir host

Reply with `{:ok, value}` or `{:error, binary_reason}` in any of the three
handler modes.

* `handlers: %{"name" => fun}` runs each call in its own process with the
  argument map. The function returns the answer:

  ```elixir
  double = fn
    %{"n" => n} when is_number(n) -> {:ok, 2 * n}
    _args -> {:error, "expected a number"}
  end

  {:ok, vm} = Kettlecorn.start_link(handlers: %{"double" => double})
  ```

  Unregistered names get `{:error, "no host handler"}`.
* `handler: {module, arg}` starts a `Kettlecorn.HostHandler` process that
  runs callbacks serially and keeps state between them. A callback can defer
  its reply, letting later callbacks run before it answers with
  `Kettlecorn.HostHandler.reply/2`. See the counter example in
  `Kettlecorn.HostHandler`.
* Without either, the owner receives
  `{:kettlecorn, vm, {:host_call, reply_to, name, args}}` and answers with
  `Kettlecorn.reply(vm, reply_to, result)`. With no owner, the host replies
  `{:error, "no host handler"}`.

Guest code can call the host during boot, including from a preload
`@on_load` callback. If you handle calls manually, have the owner receive
and answer them while another process waits for `Kettlecorn.start_link/1`.
Call `Kettlecorn.acknowledge/1` after handling each owner event for a call
or cancellation.

With `:handlers` or `:handler`, `:max_host_calls` (default 4) counts running
and queued calls, calls awaiting a deferred reply, and calls still being
cancelled. Further calls get `{:error, "host call capacity exhausted"}`.
A handler that raises or exits returns `{:error, "host function failed"}`,
invalid results return `{:error, "invalid host function result"}`, and
oversized replies return `{:error, "host reply too large"}`.
`Kettlecorn.reply/3` queues a reply without confirming delivery.
If a handler returns a function anywhere in its result, the guest receives
the invalid result error. Passing a function to `Kettlecorn.reply/3` raises
`ArgumentError` on the host.

### Cancellation and late replies

With the guest's reply router running, a timeout or caller exit sends a
cancellation notice. The guest discards late replies. If the router
itself stops while the caller waits, the caller sends a cancellation
notice and returns `{:error, :interrupted}`. Any effects the handler has
already committed still apply.

Before the router starts, such as during a preload `@on_load` callback,
or while it restarts, replies go directly to the caller. A timeout still
sends a cancellation notice. The caller can receive a late reply as
`{:wasm, {token, result}}`, and its exit sends no cancellation notice.

The Elixir VM stops a function handler's task or drops a queued call.
If a stateful handler deferred its reply, the VM calls
`c:Kettlecorn.HostHandler.handle_cancel/2` and holds the capacity slot until
that callback returns. With manual delivery, the owner receives
`{:kettlecorn, vm, {:host_call_cancel, reply_to}}`.
The VM's lifetime includes time spent waiting for host calls.

### Rust host

Register async functions with `VmOptions::register` before starting the VM.
The function receives the argument map as a `Value` and returns
`Result<Value, String>`. The guest receives `Ok(value)` as `{:ok, value}`
or `Err(reason)` as `{:error, reason}`, with the reason encoded as a binary.
An unregistered name returns `{:error, "no host handler"}`.

`VmOptions::host_call_timeout` sets the timeout for waiting on an async
callback, independently of the guest's `:timeout`. It cannot interrupt
blocking work. The first poll runs inline with VM transport; blocking there
stalls transport and can return a successful result after the timeout.
Use Tokio's blocking executor for blocking work. A callback timeout returns
a binary error reason.
Excess calls can time out if the client's rejection queue is full. See
[guest callbacks](architecture.md#guest-callbacks) for capacity limits.
When the guest cancels a call, the VM drops its future.

### Reply decoding

The guest decodes host payloads without creating atoms. A reply containing
an atom absent from the guest is rejected and can cause the call to time
out. Prefer strings for application-defined names and error reasons.

## Frame size checks

When a host advertises a frame limit, `send/1` and `call/3` estimate the
encoded frame size before sending. The estimate is conservative and can
reject a term whose actual encoding would fit. The check also rejects
closures and native records because it cannot traverse their contents.
Rejected requests return `{:error, :frame_too_large}`.

Embedded Rust VMs, checkpointable launcher boots, and checkpoint restores
use an 8 MiB limit for messages, host calls, and proxy replies. Console
output follows the receiving transport's limits. See the
[protocol specification](https://github.com/mjrusso/kettlecorn/blob/main/PROTOCOL.md)
for frame limits and oversized-reply behavior.

## Reduction budgets

Use `Kettlecorn.Budget` inside a guest application to limit a worker's
reductions. Create the budget in the process supervising the work with
`Budget.new(limit)`. The limit is a positive integer up to `2^63 - 1`.
Pass `:infinity` to count without a limit.

Call `Budget.attach(budget)` inside a fresh worker. Processes it spawns after
attaching inherit the budget. A process that existed before attachment, such
as a GenServer the worker calls, stays outside the budget unless it attaches
explicitly.

A process can carry one budget. Host evaluations through `Kettlecorn.eval/3`
or `Vm::eval` attach their own budget. In the evaluation and in descendants
that inherit it, `Budget.attach/1` returns `{:error, :attached}`.

The scheduler charges reductions in slices, so the count can go over the
limit. On exhaustion it kills the first process that attached and the
process that exceeded the limit. Other charged processes are killed when
they next account for reductions.

After the worker exits, call `Budget.close(budget)` to stop counting and get
`{reductions_used, exceeded?}`. Closing a budget within its limit lets its
processes continue without further charges. Their existing attachments prevent
reattachment, and children they spawn after closing start without that budget.
Use [whole-VM limits](sandbox.md) to bound all guest work.

For example, a guest application can monitor a worker that runs a loop:

```elixir
alias Kettlecorn.Budget

budget = Budget.new(100_000)

{worker, monitor} =
  spawn_monitor(fn ->
    :ok = Budget.attach(budget)
    Stream.repeatedly(fn -> :ok end) |> Stream.run()
  end)

receive do
  {:DOWN, ^monitor, :process, ^worker, :killed} -> :ok
end

{used, true} = Budget.close(budget)
```

## HTTP access

Start a VM with `http: true` in Elixir, set `VmOptions::http` to
`NetworkAccess::Any` in Rust, or use `kettlecorn-run --http`, to enable
`Kettlecorn.HTTP` for any reachable destination. Use
[network allowlists](sandbox.md#network-allowlists) to restrict destinations.

Requests go through `wasi:http`. Kettlecorn's HTTP sender verifies TLS
with the bundled Mozilla root certificates and uses the
[proxy settings](sandbox.md#proxies) in the host process's environment.
The `:cacerts` option applies to the sockets grant.

`Kettlecorn.HTTP.available?()` returns whether HTTP is enabled.

### Buffered requests

`Kettlecorn.HTTP.request(method, url, opts)` reads the whole response.
`opts` defaults to `[]`:

```elixir
{:ok, %{status: 200, headers: headers, body: body}} =
  Kettlecorn.HTTP.request(:get, "https://example.com/")
```

`method` is an atom or string; `url` is a string or `URI`. The result is
`{:ok, %{status: integer, headers: [{name, value}], body: binary}}` or
`{:error, reason}`. Errors include `:unsupported` without the HTTP grant,
`:invalid_url`, and transport failures such as `:connection_refused`.
The response body is held in guest memory.

| Option | Value | Default |
|---|---|---|
| `:headers` | List of `{name, value}` string pairs | `[]` |
| `:body` | Request body as iodata | No body |
| `:connect_timeout` | Connection timeout in milliseconds | `30000` |
| `:receive_timeout` | Maximum wait for the response head and for each body read, in milliseconds | `15000` |

Both timeout options accept `:default` or integer milliseconds from `0` through
`18_446_744_073_709`. `:default` selects the defaults above; zero requests an
immediate timeout. `:infinity` returns `{:error, :unsupported_timeout}` before
sending a request because wasi:http cannot disable timeouts. Other values raise
`ArgumentError`.

The receive timeout is per read. Use a VM lifetime limit to bound the whole
request. The direct HTTP API returns headers and body bytes; Req provides
redirect handling and decompression.

### Streaming responses

`Kettlecorn.HTTP.stream(method, url, acc, fun, opts)` uses the same
request options, with `opts` defaulting to `[]`. It calls `fun.(event, acc)`
with these events in order:

1. `{:status, status}`
2. `{:headers, headers}`
3. `{:data, chunk}` for each body chunk

The callback returns `{:cont, acc}` to continue or `{:halt, acc}` to stop.
The function returns `{:ok, acc}` on completion or an early halt, and
`{:error, reason, acc}` on a transport failure, with the accumulator from
before that failure. The body handle is closed on completion, early halt,
or a callback exception; callback exceptions propagate.

This guest example counts response bytes without retaining the body:

```elixir
Kettlecorn.HTTP.stream(:get, "https://example.com/", 0, fn
  {:data, chunk}, bytes -> {:cont, bytes + byte_size(chunk)}
  _event, bytes -> {:cont, bytes}
end)
```

## Req adapter

Req ships in the runtime. Whenever the VM has the HTTP grant, the guest
installs `Kettlecorn.HTTP.ReqAdapter` as Req's default adapter.

```elixir
Req.get!("https://example.com/").body
```

See [HTTP and Req](running-applications.md#http-and-req) for grant selection,
permission errors, certificates, and adapter overrides.

Req's `:receive_timeout` and `connect_options: [timeout: value]` follow the
timeout rules above. With `:infinity`, `Req.get/2` returns
`{:error, %Req.TransportError{reason: :unsupported_timeout}}`; `Req.get!/2`
raises that exception.

The HTTP adapter supports `:into` with a callback function or a collectable.
It does not support `into: :self`. Request bodies supplied as enumerables are
collected before sending. Transport errors become `Req.TransportError`
exceptions. Collectables receive `:done` on success and `:halt` on transport
errors or exceptions; exceptions propagate after cleanup.

The implementation and source docstrings are in
[`guest/lib/kettlecorn/host.ex`](https://github.com/mjrusso/kettlecorn/blob/main/guest/lib/kettlecorn/host.ex)
and [`guest/lib/kettlecorn/http.ex`](https://github.com/mjrusso/kettlecorn/blob/main/guest/lib/kettlecorn/http.ex).
