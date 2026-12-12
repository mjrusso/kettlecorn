defmodule Kettlecorn do
  @moduledoc """
  Run untrusted Elixir and Erlang code on the server inside a WebAssembly sandbox.

  Each VM runs OTP/BEAM with Popcorn's patches as a `wasm32-wasip3`
  component in its own native launcher process with embedded Wasmtime. By default
  the guest has no network, no OS processes, no native code loading and no access to the
  host file system beyond a private copy of the runtime. Memory is capped
  by default; CPU and wall-clock limits are opt-in. See `Kettlecorn.Sandbox`
  for the limits and the opt-in network grants.

      {:ok, vm} = Kettlecorn.start_link(max_fuel: 50_000_000_000, max_lifetime: 30_000)
      {:ok,
       %{
         "value" => [{1, 1}, {2, 4}, {3, 9}],
         "inspected" => "[{1, 1}, {2, 4}, {3, 9}]"
       }} = Kettlecorn.eval(vm, "Enum.map(1..3, fn n -> {n, n * n} end)")

      {:ok, %{"output" => "hi\\n", "value" => :ok}} = Kettlecorn.eval(vm, ~S|IO.puts("hi")|)

      {:error, %{"kind" => "timeout"}} =
        Kettlecorn.eval(vm, "Stream.repeatedly(fn -> 1 end) |> Stream.run()", timeout: 1_000)

      {:ok, %{"value" => 21}} = Kettlecorn.eval(vm, "X = 20. X + 1.", language: :erlang)
      Kettlecorn.stop(vm)

  `max_fuel` bounds total execution in Wasmtime fuel units (roughly WebAssembly
  instructions), and `max_lifetime: 30_000` caps elapsed time at 30 seconds.
  Both limits include startup and apply across all evaluations in the VM.

  `call/4` and `cast/3` reach GenServers in the guest (through the guest's
  `Kettlecorn.Proxy`), and `send/4` delivers `{:wasm, payload}` to a
  guest process. Messages the guest sends with
  `Kettlecorn.Host.send/1` (see the [Guest API guide](guest-api.html))
  arrive in the `:owner` process as
  `{:kettlecorn, vm, {:message, term}}`, decoded by `Kettlecorn.ETF`. A
  `Kettlecorn.Host.call/3` in the guest goes to the VM's `:handlers` or
  `:handler` (see `Kettlecorn.HostHandler`), or, without them, arrives as
  `{:kettlecorn, vm, {:host_call, reply_to, name, args}}`; answer it with
  `reply/3`. Owners call `acknowledge/2` after handling events to release their
  delivery budget; exceeding that budget stops the VM.

  Payloads sent to the guest must contain only atoms already loaded there;
  its safe decoder rejects unknown atoms. Use strings for application data
  whose labels are not part of the guest code. Payloads, including eval
  bindings and host-call replies, cannot contain functions: sending one raises
  `ArgumentError`, and a handler that returns one replies with an error.

  Start a VM with `checkpointable: true` to save it with `save_checkpoint/3`
  or `pause_and_save_checkpoint/3`, and start restored VMs with the
  `:checkpoint` option. See the [Checkpoints guide](checkpoints.html).

  Options are keyword lists with unique keys. Unknown keys and invalid
  option values raise `ArgumentError`.
  """

  alias Kettlecorn.LiveCheckpoint
  alias Kettlecorn.Options
  alias Kettlecorn.Protocol
  alias Kettlecorn.Reload
  alias Kettlecorn.Timeout
  alias Kettlecorn.VM
  alias Kettlecorn.VM.Checkpoint
  alias Kettlecorn.VM.HostCalls

  require Options

  @type vm :: GenServer.server()

  @typedoc """
  A VM's resource use. `fuel_consumed` counts fuel since the VM started, including
  boot, and is nil when `:max_fuel` is `:infinity`. `memory` is the guest's linear
  memory in bytes; it never shrinks. `rss` is the launcher process's resident set
  size in bytes, on Linux only; it is nil on other systems.
  """
  @type stats :: %{
          fuel_consumed: non_neg_integer() | nil,
          memory: non_neg_integer(),
          rss: non_neg_integer() | nil
        }

  @doc """
  Starts a VM linked to the caller and waits until it has booted.

  Resource limits and guest crashes can terminate the linked caller. Use `start/1`
  with monitoring when the caller must survive VM failures; `:stop_with` ties an
  unlinked VM to a worker's lifetime. See
  [Managing VM lifetime](sandbox.html#managing-vm-lifetime).

  Guest application failures return `{:error, :boot_failed}`. A VM that
  exits during boot or exceeds `:boot_timeout` returns
  `{:error, {:vm_down, reason}}`.

  Accepts the options in `Kettlecorn.Sandbox`, plus:

  #{VM.options_doc()}

  Raises `ArgumentError` for an unknown or invalid option, or a missing or
  incompatible runtime (see `Kettlecorn.Sandbox.new/1`).
  """
  @spec start_link(keyword()) :: {:ok, pid()} | {:error, term()}
  def start_link(opts \\ []), do: start_vm(&GenServer.start_link/3, opts)

  @doc "Like `start_link/1` but not linked to the caller."
  @spec start(keyword()) :: {:ok, pid()} | {:error, term()}
  def start(opts \\ []), do: start_vm(&GenServer.start/3, opts)

  @doc """
  Requests capture after startup reports ready, saves the checkpoint to a new
  file, stops the VM, and returns the archive's SHA-256 digest. Startup uses
  `:boot_timeout`. Saving the checkpoint then has a 30-second deadline.

  Pass boot options with `:owner`, `:name` and `:checkpoint` omitted; passing
  any of them raises `ArgumentError`. Set `:handlers` or `:handler` for
  boot-time host calls. Restore with `:checkpoint`, using the same runtime,
  guest arguments and environment (`:schedulers`, `:apps`, `:code_paths`,
  `:env`, `:emulator_flags`), filesystem and network grants, preload mode,
  and guest memory, fuel, and lifetime limits. The archive supplies the
  application. See [restore requirements](checkpoints.html#restore-requirements).
  """
  @spec save_boot_checkpoint(Path.t(), keyword()) :: {:ok, <<_::256>>} | {:error, term()}
  def save_boot_checkpoint(path, opts \\ []) do
    {vm_opts, _sandbox_opts} = VM.split_options!(opts)

    if Enum.any?([:checkpoint, :owner, :name], &vm_opts[&1]),
      do:
        raise(ArgumentError, "omit :owner, :name, and :checkpoint when saving a boot checkpoint")

    with {:ok, path} <- Checkpoint.path(path),
         {:ok, vm} <-
           opts
           |> Keyword.put(:checkpointable, true)
           |> Keyword.put_new(:stop_with, self())
           |> start() do
      try do
        save_checkpoint(vm, path)
      after
        stop(vm)
      end
    end
  end

  @doc """
  Saves a running VM to a new archive and returns its 32-byte SHA-256 digest.
  The VM must have been started with `checkpointable: true` or restored with
  `:checkpoint`; other VMs return `{:error, :checkpointing_disabled}`.
  The source resumes after capture. Restore using the digest from trusted
  host configuration.

  Other errors:

    * `:checkpoint_in_progress` - another save, a pause, or a resume is in
      progress, or an earlier save timed out before the guest replied.
    * `:timeout` - the deadline expired. A write in progress can still
      publish the archive; retry with a new path. If the guest had not yet
      replied to the checkpoint request, the VM keeps rejecting requests and
      saves with `:checkpoint_in_progress` until it replies.
    * `:requests_unsettled` - the deadline expired while waiting for the guest
      to reply to pending calls.
    * `:checkpoint_unavailable` - before or during the save, the host could
      not decode a guest message: it was malformed, unrecognized, or exceeded
      the `:max_message_size` decoding budget. Saves fail for the rest of the
      VM's life.
    * `:request_ids_exhausted` - the VM has used every request ID.
    * `:checkpoint_control_too_large` - the path is too long for the launcher's
      control message.
    * `{:checkpoint_failed, reason}` - the launcher reported a failure and
      the source keeps running. `reason` is one of:
      * `:arm_rejected` - an earlier save's archive write is still running.
      * `:host_calls_pending` - a guest call to the host was still pending
        after five seconds. Retry after it finishes.
      * `:interrupted_host_call` - a guest call to the host timed out,
        raised, or lost its caller, and no earlier save reported it. The host
        may still have acted on it: check its outcome, then retry.
      * `:open_resources` - the guest held open files, sockets, or HTTP
        requests. Close them, then retry.
      * `:capture_refused` - the guest exceeded another
        [capture limit](checkpoints.html#capture-limits).
      * `:destination_exists` - a file already exists at `path`.
      * `:write_failed` - the launcher could not write the archive.
    * `{:vm_down, reason}` - the VM stopped.

  An empty path returns `{:error, message}`. The timeout in milliseconds
  covers draining requests, capture and writing.

  From the start of the save until it finishes, requests return
  `{:error, :checkpoint_in_progress}` and casts are discarded. The VM queues
  `write_stdin/2` and `close_stdin/1` for delivery afterwards. Exceeding the
  input queue's limits stops the VM with `:input_queue_full`.
  """
  @spec save_checkpoint(vm(), Path.t(), pos_integer()) :: {:ok, <<_::256>>} | {:error, term()}
  def save_checkpoint(vm, path, timeout \\ 30_000) when timeout in 1..0xFFFF_FFFF,
    do: save_checkpoint(vm, path, timeout, false)

  @doc """
  Saves a checkpoint and leaves the source paused. Returns the SHA-256
  digest and a pause handle. The source resumes when the caller calls
  `resume_checkpoint/1` or exits, or when the save fails. While paused,
  requests return `{:error, :checkpoint_in_progress}`, casts are discarded,
  and standard input is held until the VM resumes, subject to the same input
  queue limits as `save_checkpoint/3`. Returns the same errors as
  `save_checkpoint/3`.
  """
  @spec pause_and_save_checkpoint(vm(), Path.t(), pos_integer()) ::
          {:ok, <<_::256>>, LiveCheckpoint.t()} | {:error, term()}
  def pause_and_save_checkpoint(vm, path, timeout \\ 30_000) when timeout in 1..0xFFFF_FFFF,
    do: save_checkpoint(vm, path, timeout, true)

  defp save_checkpoint(vm, path, timeout, hold) do
    with {:ok, path} <- Checkpoint.path(path) do
      VM.checkpoint(vm, {:capture, path, hold}, timeout)
    end
  end

  @doc """
  Resumes the paused source VM and waits for it to accept requests again.
  The wait lasts up to five seconds. After `{:error, :timeout}`, the VM
  can still reject requests until the guest replies, and the handle is no
  longer valid. After `{:error, {:checkpoint_failed, :not_paused}}`, which
  means the launcher no longer holds the pause, the VM stays paused and the
  handle remains valid.

  While another resume, a save, or the release of a timed-out operation is
  in progress, returns `{:error, :checkpoint_in_progress}`. A handle that
  does not match the paused VM, for example after it resumed, returns
  `{:error, :unknown_checkpoint}`. A VM that has stopped returns
  `{:error, {:vm_down, reason}}`.
  """
  @spec resume_checkpoint(LiveCheckpoint.t()) :: :ok | {:error, term()}
  def resume_checkpoint(%LiveCheckpoint{vm: vm, id: id}),
    do: VM.checkpoint(vm, {:resume, id}, 5_000)

  # The largest image a capture accepts: MAX_IMAGE_BYTES in rust/src/engine/snapshot.rs.
  @checkpoint_memory 128 * 1024 * 1024

  defp start_vm(start, opts) do
    {vm_opts, sandbox_opts} = VM.split_options!(opts)

    sandbox_opts =
      if vm_opts[:checkpoint], do: Keyword.put(sandbox_opts, :cacerts, []), else: sandbox_opts

    sandbox_opts =
      if vm_opts[:checkpoint] || vm_opts[:checkpointable],
        do: Keyword.put_new(sandbox_opts, :max_memory, @checkpoint_memory),
        else: sandbox_opts

    vm_opts = [{:sandbox, Kettlecorn.Sandbox.new(sandbox_opts)} | vm_opts]

    start.(VM, vm_opts, Keyword.put(Keyword.take(opts, [:name]), :timeout, :infinity))
  end

  # The guest's budgets count in a signed 64-bit integer.
  @max_reductions 0x7FFF_FFFF_FFFF_FFFF

  @eval_schema NimbleOptions.new!(
                 timeout: [
                   type: :timeout,
                   default: 5_000,
                   doc: "Evaluation deadline in milliseconds, or `:infinity`."
                 ],
                 binding: [
                   type_doc: "map or list of variable/value pairs",
                   type:
                     {:or,
                      [
                        {:map, :any, :any},
                        {:list, {:tuple, [:any, :any]}}
                      ]},
                   default: %{},
                   doc: """
                   Variable names mapped to plain values. Names are converted to strings.
                   """
                 ],
                 language: [
                   type: {:in, [:elixir, :erlang]},
                   default: :elixir,
                   doc: "Language of the source code."
                 ],
                 max_reductions: [
                   type: {:or, [{:in, 1..@max_reductions}, {:in, [:infinity]}]},
                   default: :infinity,
                   doc: """
                   Reductions the evaluation and the processes it spawns may use
                   before the guest stops them. Accepts 1 through 2^63 - 1, or
                   `:infinity`. The scheduler charges work in slices, so the
                   reported count can exceed the limit.
                   """
                 ]
               )

  @doc """
  Evaluates Elixir or Erlang `code` in the guest.

  Returns `{:ok, map}` with `"inspected"` (the formatted result), `"output"`
  (captured standard output), `"reductions"` (see below) and, for plain data
  of at most 1,000,000 terms, `"value"`. On failure, returns `{:error, map}`
  with `"kind"` (`"error"`, `"exit"`, `"throw"`, `"timeout"` or
  `"reductions"`), `"message"`, `"output"` and `"reductions"`.

  Writes to stderr bypass evaluation capture and go to the VM's console output.
  They are available through `take_output/1` and, when an `:owner` is configured,
  `{:kettlecorn, vm, {:stderr, data}}` events.

  The evaluator is a GenServer in the guest that `eval/3` reaches with
  `call/4`, so it can also return `call/4`'s errors:

    * `{:error, {:vm_down, reason}}` - the whole VM died.
    * `{:error, :request_queue_full}` - the unanswered request limit was reached;
      the evaluation request was not sent.
    * `{:error, :checkpoint_in_progress}` - a checkpoint of this VM is being
      saved or resumed, a timed-out checkpoint operation is being released,
      or the VM is paused after a save; the request was not sent.
    * `{:error, :request_ids_exhausted}` - a checkpointable or restored VM
      has used every request ID; the request was not sent.
    * `{:error, :timeout}` - the proxy received no evaluator reply by
      `:timeout` + #{Timeout.evaluation(0).proxy} milliseconds, or the host received no
      guest reply by `:timeout` + #{Timeout.evaluation(0).host} milliseconds. An evaluator
      that stops the code at `:timeout` and replies returns `"kind" => "timeout"`.
    * `{:error, :noproc}` - the evaluator isn't running (guest code can stop
      it or unregister its name).
    * `{:error, {:exit, inspected_reason}}` - the evaluator exited during
      the call.
    * `{:error, :bad_payload}` or `{:error, :bad_request}` - the guest
      rejected the request, for example because a binding contains an
      atom not loaded in the guest.
    * `{:error, {:bad_reply, term}}` - an answer of another shape (guest code
      can send one in the evaluator's place).

  ## Options

  #{NimbleOptions.docs(@eval_schema)}

  Erlang `code` is either expressions, evaluated one after another like in
  the Erlang shell (`"X = 20. X + 1."`; the last dot is optional), or a
  module, starting with `-module(name).`, which is compiled and loaded and
  returns `{:module, name}`. Bindings use Erlang variable names
  (`binding: %{"N" => 21}`). Results and error messages use Erlang syntax.

  The guest keeps up to 1,000,000 bytes of output, ending at a UTF-8 boundary;
  `"output_truncated"` is `true` when there was more. Processes started by
  the code keep running after success. On timeout, the evaluator
  attempts to kill them through tracing, which guest code can disable. Use
  VM limits to bound untrusted code.

  ## Reductions

  `"reductions"` counts work charged to the evaluation, its descendants,
  and its output callbacks. An evaluation that exceeds the budget fails
  with `"kind" => "reductions"`. The scheduler charges work in time slices,
  so the count can exceed the limit. See
  [Evaluation reduction limits](sandbox.html#evaluation-reduction-limits).
  """
  @spec eval(vm(), String.t(), keyword()) :: {:ok, map()} | {:error, term()}
  def eval(vm, code, opts \\ []) when is_binary(code) do
    opts = Options.validate!(opts, @eval_schema)
    timeouts = Timeout.evaluation(opts[:timeout])
    binding = Map.new(opts[:binding], fn {k, v} -> {to_string(k), v} end)
    language = Atom.to_string(opts[:language])

    request =
      {:eval, code,
       %{
         "timeout_ms" => timeouts.evaluation,
         "finish_timeout_ms" => timeouts.finish,
         "binding" => binding,
         "language" => language,
         "max_reductions" => opts[:max_reductions]
       }}

    frame = Protocol.call_frame!("kettlecorn_evaluator", request, timeouts.proxy)

    case VM.call_guest(vm, frame, timeouts.host) do
      {:ok, {:ok, result}} -> {:ok, result}
      {:ok, {:error, error}} -> {:error, error}
      {:ok, other} -> {:error, {:bad_reply, other}}
      {:error, _} = error -> error
    end
  end

  @doc """
  Calls a GenServer registered as `target` in the guest, like `GenServer.call/3`.

  Returns `{:ok, reply}` or `{:error, reason}`. Common reasons are `:noproc`,
  `:timeout`, `:request_queue_full`, `:checkpoint_in_progress`,
  `{:exit, inspected_reason}` and `{:vm_down, reason}`.
  `:request_queue_full` means the VM's unanswered request limit was reached;
  `:checkpoint_in_progress` means a checkpoint of this VM is being saved or
  resumed, a timed-out checkpoint operation is being released, or the VM is
  paused after a save. In both cases the request was not sent.
  A checkpointable or restored VM that has used every request ID returns
  `:request_ids_exhausted`.
  The guest can reject delivery with `:bad_payload` or `:bad_request`;
  a malformed proxy reply returns `{:bad_reply, term}`.
  After `timeout`, the host allows another #{Timeout.request(0).host} milliseconds
  for the guest's timeout reply.
  """
  @spec call(vm(), atom() | String.t(), term(), timeout()) :: {:ok, term()} | {:error, term()}
  def call(vm, target, request, timeout \\ 5_000) do
    timeouts = Timeout.request(timeout!(timeout))
    frame = Protocol.call_frame!(name!(target), request, timeouts.proxy)
    VM.call_guest(vm, frame, timeouts.host)
  end

  @doc """
  Casts `request` to a GenServer registered as `target` in the guest.
  Returns `:ok` without confirming delivery. Casts sent while a checkpoint
  of this VM is being saved, or while the VM is paused after one, are
  discarded.
  """
  @spec cast(vm(), atom() | String.t(), term()) :: :ok
  def cast(vm, target, request) do
    prepared = Protocol.cast_frame!(name!(target), request)
    GenServer.cast(vm, {:send, prepared})
  end

  @doc """
  Sends `{:wasm, payload}` to a guest process: a registered name or a
  `Kettlecorn.Pid` received from the guest.

  Unlike `Kernel.send/2`, reports whether the target existed: `:ok`, or
  `{:error, reason}` with `:noproc`, `:bad_payload`, `:bad_request`,
  `:request_queue_full`, `:checkpoint_in_progress` or `:request_ids_exhausted`
  (rejected before transmission),
  `:timeout` (no answer within `timeout` plus #{Timeout.request(0).host} milliseconds)
  or `{:vm_down, reason}`. A handle from another VM returns `{:error, :wrong_vm}`.
  """
  @spec send(vm(), atom() | String.t() | Kettlecorn.Pid.t(), term(), timeout()) ::
          :ok | {:error, :noproc | :bad_payload | :bad_request | :timeout | term()}
  def send(vm, target, payload, timeout \\ 5_000) do
    {origin, target} = target!(target)
    deadline = Timeout.request(timeout!(timeout)).host
    prepared = Protocol.message_frame!(target, payload)
    VM.request(vm, :send, origin, prepared, deadline)
  end

  defp timeout!(:infinity), do: :infinity
  defp timeout!(timeout) when is_integer(timeout) and timeout >= 0, do: timeout
  defp timeout!(timeout), do: raise(ArgumentError, "invalid timeout: #{inspect(timeout)}")

  defp target!(%Kettlecorn.Pid{vm: vm, etf: etf} = pid) when is_pid(vm) and is_binary(etf),
    do: {vm, pid}

  defp target!(%Kettlecorn.Pid{}), do: raise(ArgumentError, "guest PID has no originating VM")
  defp target!(target), do: {nil, name!(target)}

  defp name!(name) when Options.is_name(name), do: to_string(name)

  defp name!(%Kettlecorn.Pid{} = pid) do
    raise ArgumentError,
          "a guest target is a registered name (an atom or a non-empty string); " <>
            "only send/4 takes a Kettlecorn.Pid, got: #{inspect(pid)}"
  end

  defp name!(name) do
    raise ArgumentError,
          "a guest target is a registered name (an atom or a non-empty string), got: #{inspect(name)}"
  end

  @doc """
  Replies to a guest's `Kettlecorn.Host.call/3` using the `reply_to` from its
  `{:host_call, reply_to, name, args}` event. `result` is `{:ok, value}` or
  `{:error, binary_reason}`; the guest's call returns it.

  Error reasons are binaries, so the guest can distinguish host errors from
  its own `{:error, :timeout}`.

  Returns `:ok` without confirming delivery. Replies containing atoms not
  loaded in the guest are rejected, so the call can time out. A VM started
  with `:handlers` or `:handler` drops these replies; a
  `Kettlecorn.HostHandler` answers with `Kettlecorn.HostHandler.reply/2`.
  """
  @spec reply(vm(), binary(), {:ok, term()} | {:error, String.t()}) :: :ok
  def reply(vm, reply_to, {:ok, _value} = result), do: HostCalls.send_reply(vm, reply_to, result)

  def reply(vm, reply_to, {:error, reason} = result) when is_binary(reason),
    do: HostCalls.send_reply(vm, reply_to, result)

  @doc "Writes `data` to the guest's standard input."
  @spec write_stdin(vm(), iodata()) :: :ok
  def write_stdin(vm, data),
    do: GenServer.cast(vm, {:stdin, data |> Protocol.stdin_frame() |> Protocol.frame()})

  @doc """
  Signals the end of the guest's standard input.
  Readers get `:eof` after consuming all queued bytes.
  """
  @spec close_stdin(vm()) :: :ok
  def close_stdin(vm),
    do: GenServer.cast(vm, {:stdin, Protocol.frame(Protocol.stdin_eof_frame())})

  @doc """
  Acknowledges `count` owner events after handling them, releasing their delivery
  budget. Only the VM's owner can acknowledge events. A count larger than the
  number outstanding acknowledges all current events; the excess is ignored.
  Event delivery preserves order.
  """
  @spec acknowledge(vm(), pos_integer()) :: :ok
  def acknowledge(vm, count \\ 1)

  def acknowledge(vm, count) when is_integer(count) and count > 0,
    do: GenServer.cast(vm, {:acknowledge, self(), count})

  def acknowledge(_vm, _count), do: raise(ArgumentError, "event count must be a positive integer")

  @doc """
  Returns and clears the guest console output buffered since the last call.

  The buffer combines console stdout and stderr without stream labels. Standard
  output captured in an `eval/3` result is excluded. Configure an `:owner` to
  receive separate `:stdout` and `:stderr` events.
  """
  @spec take_output(vm()) :: binary()
  def take_output(vm), do: GenServer.call(vm, :take_output)

  @doc """
  Returns the VM's resource use. See `t:stats/0`.

  The launcher samples fuel when the guest calls the host and at epoch
  checks, which run at 10 ms intervals. After `eval/3` or `call/4` returns,
  the sample includes work up to the reply. On shutdown the owner receives
  `{:kettlecorn, vm, {:stopped, stats}}`. The stats are `nil` if the launcher
  exits without reporting them. See
  [Measuring resource use](sandbox.html#measuring-resource-use).
  """
  @spec stats(vm()) :: {:ok, stats()} | {:error, term()}
  def stats(vm) do
    {instance, os_pid} = GenServer.call(vm, :stats_source)
    VM.Stats.read(instance, os_pid)
  end

  @reload_schema NimbleOptions.new!(
                   purge: [
                     type: {:in, [:soft, :hard]},
                     default: :soft,
                     doc: """
                     What to do with processes still running a version of a changed module older
                     than the current one. `:soft` leaves them running and refuses the reload with
                     `{:old_code_in_use, modules}`; `:hard` kills them.
                     """
                   ],
                   code_change: [
                     type: {:list, :atom},
                     default: [],
                     doc: """
                     Registered names of `gen_server`, `gen_statem`, or other `:sys`-compliant
                     processes whose state to convert. When the reload loads or removes a module, each
                     process is suspended before the code changes. The guest requests state
                     migration through `:sys` with the callback module's previous `vsn` and
                     `[]` as extra data, then resumes the process.
                     """
                   ],
                   timeout: [
                     type: :timeout,
                     default: 30_000,
                     doc: """
                     Milliseconds to wait for the reply. The guest can continue a reload after
                     the caller times out.
                     """
                   ]
                 )

  @doc """
  Replaces the code of the applications in `bundle`, a cooked or compiled bundle
  for this runtime, while the VM runs. Reloading requires a writable root.

  The first reload loads all modules from the bundle. Later reloads skip modules
  that match the code installed by an earlier reload. The guest loads the modules
  as a group and removes modules the bundle omits from the applications it
  replaces. A successful reload also replaces files such as those in `priv/`.
  Look up `Application.app_dir/1` again after reloading.

  Running processes keep their state. A call to `Module.function(...)` enters
  the current version of `Module`. Local calls within the module stay in the
  version already running. To migrate state, name the process in `:code_change`
  to run its state migration callback.

  Start newly loaded applications explicitly. Restart with the new bundle to
  apply configuration and application specification changes. Reload also works
  with `preload: :strict`.

  Returns `{:ok, %{loaded: modules, removed: modules, unchanged: count,
  migrated: names}}` with module and process names as strings.

  The launcher rejects incompatible bundles with `{:error, :incompatible_bundle}`.
  Other preparation failures, such as an unreadable bundle or a request that
  exceeds 64 MiB, return `{:error, message}` with a string message. The launcher
  or guest can also return `{:error, reason}` with `:invalid_request`,
  `{:protected_application, apps}`, `{:module_conflict, modules}`,
  `{:no_process, names}`, `{:not_written, message}`, `{:invalid_modules, modules}`,
  `{:old_code_in_use, modules}`, `{:not_suspended, names}`, `{:not_loaded, modules}`,
  `{:code_change_failed, names}`, or `{:not_resumed, names}`. Errors from
  `call/4` can also be returned.

  If a module to be loaded declares an `on_load` hook, the guest returns
  `{:invalid_modules, modules}`. Restart the VM with the new bundle to load it.
  `:module_conflict` lists protected runtime modules, modules owned by
  applications outside the bundle, and modules defined by multiple applications
  in the bundle. The guest validates and stages files before purging old code
  or suspending processes.

  After `{:code_change_failed, names}` the new code is loaded, those
  processes were resumed with the state they had, and the other processes in
  `:code_change` were converted. `{:not_resumed, names}` takes precedence when
  processes may still be suspended, whether or not the new code loaded.
  Further reloads that name an affected process in `:code_change` return its
  error until the process restarts. The VM exits if the reloader dies during
  installation or migration. On `{:old_code_in_use, modules}`,
  `{:not_suspended, names}`, or `{:not_loaded, modules}`, the current code and
  files stay in place. The guest may already have purged older code. With
  `purge: :hard`, purging kills processes still running that code.
  The reload request, including the bundle files, is limited to 64 MiB.

  #{NimbleOptions.docs(@reload_schema)}
  """
  @spec reload(vm(), Path.t(), keyword()) ::
          {:ok,
           %{
             loaded: [String.t()],
             removed: [String.t()],
             unchanged: non_neg_integer(),
             migrated: [String.t()]
           }}
          | {:error, term()}
  def reload(vm, bundle, opts \\ []) do
    Reload.run(vm, bundle, Options.validate!(opts, @reload_schema))
  end

  @doc "Stops the VM and its launcher process."
  @spec stop(vm()) :: :ok
  def stop(vm) do
    GenServer.stop(vm, :normal)
  catch
    :exit, _ -> :ok
  end

  @doc """
  Evaluates `code` in a fresh VM and stops it afterward.

  Accepts the options of both `start_link/1` and `eval/3`. Use this when
  each piece of code must not see state left behind by others.
  """
  @spec run(String.t(), keyword()) :: {:ok, map()} | {:error, term()}
  def run(code, opts \\ []) do
    {eval_opts, vm_opts} = Keyword.split(opts, Keyword.keys(@eval_schema.schema))

    case start(Keyword.put(vm_opts, :stop_with, self())) do
      {:ok, vm} ->
        try do
          eval(vm, code, eval_opts)
        after
          stop(vm)
        end

      error ->
        error
    end
  end
end
