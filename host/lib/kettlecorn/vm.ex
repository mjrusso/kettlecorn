defmodule Kettlecorn.VM do
  @moduledoc """
  One sandboxed BEAM instance running in Wasmtime.

  The bundled native launcher embeds Wasmtime and owns the guest.
  This GenServer owns the launcher through an Erlang port for input and process
  lifecycle. Guest output arrives over a private local socket in records capped
  at 64 KiB. Delivery is re-armed after each record is processed, bounding raw
  bytes awaiting processing independently of owner event budgets.

  The guest protocol uses length-prefixed frames (`PROTOCOL.md` in the repository):

    * guest console output (`IO.puts/1` etc.) arrives as `:stdout`/`:stderr` frames,
    * `:wasm.send/1` in the guest arrives as a `:message` frame (ETF),
    * the host delivers messages to guest processes with `:send` frames.

  If the port dies (the guest crashed, ran out of memory, hit the wall-clock
  limit, or was killed) every pending request fails with
  `{:error, {:vm_down, reason}}` and this process stops. A guest frame longer
  than `:max_message_size` (default 64 MiB) also stops the VM, with reason
  `{:vm_down, {:frame_too_large, length}}`.

  Use the public API in `Kettlecorn`.
  """
  use GenServer
  require Logger

  alias Kettlecorn.Events
  alias Kettlecorn.Options
  alias Kettlecorn.Protocol
  alias Kettlecorn.Sandbox.Instance
  alias Kettlecorn.VM.Checkpoint
  alias Kettlecorn.VM.HostCalls
  alias Kettlecorn.VM.Output
  alias Kettlecorn.VM.Requests
  alias Kettlecorn.VM.Termination

  require Checkpoint

  @options_schema NimbleOptions.new!(
                    checkpointable: [
                      type: :boolean,
                      default: false,
                      doc: """
                      Allow this VM to capture [live checkpoints](checkpoints.html#live-checkpoints).
                      `:max_memory` then defaults to 128 MiB.
                      The guest checks messages, host calls, and proxy replies against an 8 MiB
                      frame limit. Console output follows the receiving transport's limits.
                      Saves and pauses hold standard input; see
                      [input limits](sandbox.html#input-and-pending-requests).
                      Checkpointable and restored VMs never reuse request IDs. Requests, casts,
                      and saves each use one, and a restored VM continues from its source's last
                      ID. After ID 4,294,967,295 is used, requests and saves return `{:error, :request_ids_exhausted}` and
                      casts are dropped; start a new VM to continue.
                      """
                    ],
                    checkpoint: [
                      type: {:custom, Checkpoint, :validate, []},
                      type_doc: "`{path, sha256_digest, generation}`",
                      doc: """
                      Restore a checkpoint with a trusted digest and a generation from 0 through
                      4,194,303 that no other restore in the archive's lineage uses; see
                      [restore generations](checkpoints.html#restore-generations). Restored VMs can
                      take further checkpoints without `:checkpointable`. `:max_memory` defaults
                      to 128 MiB, as it does for `:checkpointable`. A restored VM gets the
                      `:max_fuel` and `:max_lifetime` that remained at capture. The archive
                      supplies the application and guest CA certificates: passing `:app` fails
                      the start with `{:prepare_failed, _}`, and `:cacerts` is ignored. If the digest does not match, the archive is
                      invalid, or a [restore requirement](checkpoints.html#restore-requirements)
                      differs, the start returns `{:error, {:vm_down, reason}}` with `reason` of
                      the form `{:exit_status, status, diagnostic}`.
                      """
                    ],
                    owner: [
                      type: {:or, [:pid, nil]},
                      default: nil,
                      doc: """
                      PID that receives `{:kettlecorn, vm_pid, event}` for console output (`{:stdout,
                      data}`, `{:stderr, data}`), messages (`{:message, term}`), and, with
                      preloading enabled, modules loaded on demand (`{:late_load, "Elixir.Mod"}`).
                      Without `:handlers` or `:handler`, it also receives host calls
                      (`{:host_call, reply_to, name, args}`), and `{:host_call_cancel, reply_to}`
                      when the guest stops waiting for one. Acknowledge events with
                      `Kettlecorn.acknowledge/2` after handling them. When a started VM stops,
                      the owner receives `{:stopped, stats}` once, with the final
                      `Kettlecorn.stats/1` values and `rss: nil`, or `stats: nil` if the
                      launcher exited without reporting them. It needs no acknowledgement.
                      Standard output captured by `Kettlecorn.eval/3` appears in its
                      result; writes to stderr arrive as console events.
                      """
                    ],
                    boot_timeout: [
                      type: :pos_integer,
                      default: 30_000,
                      doc: "Milliseconds to wait for the VM to boot."
                    ],
                    output_limit: [
                      type: :non_neg_integer,
                      default: 1_048_576,
                      doc: """
                      Bytes of guest console output buffered for `take_output/1`. Output beyond the cap is
                      not buffered; owner delivery is subject to the pending event budgets.
                      """
                    ],
                    max_message_size: [
                      type: :pos_integer,
                      default: 64 * 1024 * 1024,
                      doc: """
                      Longest guest frame in bytes. A longer frame kills the VM with `{:vm_down,
                      {:frame_too_large, length}}`. Also sets the decoder's memory budget (retained
                      binaries plus estimated heap space); messages exceeding that budget are
                      dropped. See `Kettlecorn.ETF`.
                      """
                    ],
                    max_pending_requests: [
                      type: :pos_integer,
                      default: 1_024,
                      doc: """
                      Maximum unanswered requests. Excess requests return `{:error, :request_queue_full}`
                      before transmission. Caller exit releases a request without cancelling guest work.
                      In checkpointable and restored VMs, delivered calls keep their slots
                      until the guest replies, even after a timeout or caller exit.
                      """
                    ],
                    max_pending_events: [
                      type: :pos_integer,
                      default: 1_024,
                      doc:
                        "Maximum unacknowledged owner events. Overflow stops the VM with `:event_queue_full`."
                    ],
                    max_pending_event_bytes: [
                      type: :pos_integer,
                      default: 64 * 1024 * 1024,
                      doc:
                        "Estimated retained-byte budget for unacknowledged owner events. Use `Kettlecorn.acknowledge/2` after handling them."
                    ],
                    handlers: [
                      type: {:map, :string, {:fun, 1}},
                      doc: """
                      Functions that answer `Kettlecorn.Host.call/3`, by name. Each call runs in
                      its own process, which the VM kills if the guest cancels the call. A
                      function returns `{:ok, value}` or `{:error, binary_reason}`; one that
                      raises or returns anything else answers `{:error, "host function failed"}`
                      or `{:error, "invalid host function result"}`. Other names get
                      `{:error, "no host handler"}`. Can't be combined with `:handler`.
                      """
                    ],
                    handler: [
                      type: {:tuple, [:atom, :any]},
                      doc: """
                      `{module, arg}`: a `Kettlecorn.HostHandler` that answers every
                      `Kettlecorn.Host.call/3` in one process, one callback at a time; the VM
                      queues the other calls. Can't be combined with `:handlers`.
                      """
                    ],
                    max_host_calls: [
                      type: :pos_integer,
                      default: 4,
                      doc: """
                      With `:handlers` or `:handler`, limits calls running, queued, awaiting a
                      reply or awaiting completion of cancellation. Further calls get
                      `{:error, "host call capacity exhausted"}`.
                      """
                    ],
                    stop_with: [
                      type: :pid,
                      doc: """
                      The VM stops when this process exits. `run/2` uses it to keep its VM from outliving
                      the caller.
                      """
                    ],
                    name: [type: :any, doc: "GenServer name."]
                  )

  @doc false
  def options_doc, do: NimbleOptions.docs(@options_schema)

  @doc false
  def split_options!(opts) do
    {vm_opts, sandbox_opts} = Keyword.split(opts, Keyword.keys(@options_schema.schema))
    vm_opts = Options.validate!(vm_opts, @options_schema)

    if vm_opts[:handlers] && vm_opts[:handler],
      do: raise(ArgumentError, ":handlers and :handler can't be combined")

    {vm_opts, sandbox_opts}
  end

  defstruct [
    :port,
    :owner,
    :output_limit,
    :max_message_size,
    :instance,
    :stop_with,
    :events,
    :output_transport,
    :live,
    host_calls: %HostCalls{},
    exit_status: nil,
    termination: nil,
    failure: nil,
    input: :queue.new(),
    input_bytes: 0,
    boot: :booting,
    frame_decoder: {:header, ""},
    requests: %Requests{},
    output: [],
    output_size: 0,
    fatal: nil
  ]

  def call_guest(vm, frame, timeout), do: request(vm, :call, nil, frame, timeout)

  def request(vm, kind, origin, frame, timeout) do
    GenServer.call(vm, {:request, kind, origin, frame, timeout}, :infinity)
  catch
    :exit, reason -> {:error, {:vm_down, reason}}
  end

  def checkpoint(vm, action, timeout) do
    GenServer.call(vm, {:checkpoint, action, timeout}, :infinity)
  catch
    :exit, reason -> {:error, {:vm_down, reason}}
  end

  @impl true
  def init(opts) do
    Process.flag(:trap_exit, true)

    try do
      prepare_instance(opts)
    rescue
      e -> {:error, {:prepare_failed, Exception.message(e)}}
    else
      instance ->
        with {:ok, host_calls} <- start_host_calls(instance, opts),
             {:ok, state} <- start_port(instance, opts, host_calls),
             {:ok, state} <- boot(state, Keyword.fetch!(opts, :boot_timeout)) do
          {:ok, state}
        else
          {:error, reason, resource} ->
            # GenServer does not call terminate/2 when init/1 fails.
            cleanup(resource)
            {:error, reason}
        end
    end
  end

  defp prepare_instance(opts) do
    sandbox = Keyword.fetch!(opts, :sandbox)

    cond do
      opts[:checkpoint] && sandbox.app ->
        raise ArgumentError, "the checkpoint supplies the application"

      opts[:checkpoint] ->
        Instance.prepare(sandbox, :checkpoint)

      true ->
        Instance.prepare(sandbox)
    end
  end

  defp start_host_calls(instance, opts) do
    case HostCalls.start_handler(HostCalls.new(opts), opts[:handler]) do
      {:ok, host_calls} -> {:ok, host_calls}
      {:error, reason} -> {:error, {:host_handler, reason}, instance}
    end
  end

  defp start_port(instance, opts, host_calls) do
    launch_port(instance, opts, host_calls, Output.prepare!())
  rescue
    e -> {:error, {:start_failed, Exception.message(e)}, instance}
  end

  defp launch_port(instance, opts, host_calls, output) do
    [executable | args] = Instance.command(instance)
    {live, control} = Checkpoint.new(Output.control_path(output), opts)

    args = ["--output-socket", Output.path(output) | args] ++ control

    stop_with = opts[:stop_with]
    if stop_with, do: Process.monitor(stop_with)
    max_lifetime = instance.sandbox.max_lifetime

    # Wasmtime enforces this limit; the host timer is a backstop.
    if max_lifetime != :infinity,
      do: Process.send_after(self(), :max_lifetime, max_lifetime + 2_000)

    port =
      Port.open(
        {:spawn_executable, executable},
        [
          :binary,
          :exit_status,
          :use_stdio,
          args: args
        ]
      )

    limit = Keyword.fetch!(opts, :max_pending_requests)
    requests = if live, do: Requests.checkpointable(limit), else: Requests.new(limit)

    state = %__MODULE__{
      port: port,
      output_transport: output,
      live: live,
      owner: Keyword.get(opts, :owner),
      host_calls: host_calls,
      instance: instance,
      stop_with: stop_with,
      events: Events.new(opts[:max_pending_events], opts[:max_pending_event_bytes]),
      requests: requests,
      output_limit: Keyword.fetch!(opts, :output_limit),
      max_message_size: Keyword.fetch!(opts, :max_message_size)
    }

    {:ok, state}
  rescue
    e ->
      Output.cleanup(output)
      {:error, {:start_failed, Exception.message(e)}, instance}
  end

  defp boot(state, timeout) do
    deadline = System.monotonic_time(:millisecond) + timeout

    case await_boot(state, deadline) do
      {:ok, state} ->
        {:ok, state}

      {:stop, reason, state} ->
        {:error, startup_reason(reason), state}
    end
  end

  defp await_boot(%{boot: :ready, live: live} = state, _deadline)
       when Checkpoint.ready(live),
       do: {:ok, state}

  defp await_boot(%{boot: :failed} = state, _deadline), do: {:stop, :boot_failed, state}

  defp await_boot(state, deadline) do
    remaining = deadline - System.monotonic_time(:millisecond)

    if remaining <= 0 do
      {:stop, {:vm_down, :boot_timeout}, state}
    else
      # Wait in init/1 so start_link/1 returns boot failures as startup errors.
      # Leave queued calls in the mailbox until initialization completes.
      receive do
        {port, _event} = message when port == state.port ->
          boot_message(message, state, deadline)

        {event, socket, _data} = message
        when event in [:tcp, :tcp_error] and socket == state.output_transport.socket ->
          boot_message(message, state, deadline)

        {:tcp_closed, socket} = message when socket == state.output_transport.socket ->
          boot_message(message, state, deadline)

        {event, socket, _data} = message
        when event in [:tcp, :tcp_error] and Checkpoint.control_socket(state.live, socket) ->
          boot_message(message, state, deadline)

        {:tcp_closed, socket} = message when Checkpoint.control_socket(state.live, socket) ->
          boot_message(message, state, deadline)

        # stop_with, or a host function's task.
        {:DOWN, _ref, :process, _pid, _reason} = message ->
          boot_message(message, state, deadline)

        message when message in [:max_lifetime, :flush_input] ->
          boot_message(message, state, deadline)

        # Applications can make host calls while they start.
        {:"$gen_cast", {:host_calls, _message} = request} ->
          boot_result(handle_cast(request, state), deadline)

        {:"$gen_cast", {:host_reply, _reply_to, _prepared} = request} ->
          boot_result(handle_cast(request, state), deadline)

        {:EXIT, pid, reason} = message ->
          if Process.info(self(), :parent) == {:parent, pid},
            do: {:stop, reason, state},
            else: boot_message(message, state, deadline)
      after
        remaining -> {:stop, {:vm_down, :boot_timeout}, state}
      end
    end
  end

  defp boot_message(message, state, deadline),
    do: boot_result(handle_info(message, state), deadline)

  defp boot_result({:noreply, state}, deadline), do: await_boot(state, deadline)
  defp boot_result({:stop, _reason, _state} = stopped, _deadline), do: stopped

  defp startup_reason({:shutdown, reason}), do: reason
  defp startup_reason(reason), do: reason

  @impl true
  def handle_call({:request, _kind, origin, _prepared, _timeout}, _from, state)
      when origin != nil and origin != self(),
      do: {:reply, {:error, :wrong_vm}, state}

  def handle_call({:request, _kind, _origin, _prepared, _timeout}, _from, %{live: live} = state)
      when Checkpoint.busy(live),
      do: {:reply, {:error, :checkpoint_in_progress}, state}

  def handle_call({:checkpoint, action, timeout}, from, state) do
    case Checkpoint.begin(state.live, action, from, timeout) do
      {:ok, step} -> continue(checkpoint_step(state, step))
      {:error, reason} -> {:reply, {:error, reason}, state}
    end
  end

  def handle_call({:request, kind, _origin, prepared, timeout}, from, state) do
    case Requests.admit(state.requests, kind, from, timeout) do
      {:ok, id, requests} ->
        continue(command(%{state | requests: requests}, Protocol.send_frame(id, prepared)))

      :full ->
        {:reply, {:error, :request_queue_full}, state}

      :exhausted ->
        {:reply, {:error, :request_ids_exhausted}, state}
    end
  end

  def handle_call(:runtime, _from, state), do: {:reply, state.instance.sandbox.runtime, state}

  def handle_call(:stats_source, _from, state) do
    os_pid =
      case state.port && Port.info(state.port, :os_pid) do
        {:os_pid, os_pid} -> os_pid
        _ -> nil
      end

    {:reply, {state.instance, os_pid}, state}
  end

  def handle_call(:take_output, _from, state) do
    output = state.output |> Enum.reverse() |> IO.iodata_to_binary()
    {:reply, output, %{state | output: [], output_size: 0}}
  end

  @impl true
  def handle_cast({:send, _prepared}, %{live: live} = state) when Checkpoint.busy(live),
    do: {:noreply, state}

  def handle_cast({:send, prepared}, state) do
    case next_id(state) do
      {id, state} -> continue(command(state, Protocol.send_frame(id, prepared)))
      :exhausted -> {:noreply, state}
    end
  end

  # From Kettlecorn.reply/3. With handlers, calls are answered by id.
  def handle_cast({:host_reply, _reply_to, prepared}, state) do
    if HostCalls.owner?(state.host_calls),
      do: continue(send_replies(state, [prepared])),
      else: {:noreply, state}
  end

  def handle_cast({:host_calls, message}, state) do
    {replies, host_calls} = HostCalls.handle(state.host_calls, self(), message)
    continue(send_replies(%{state | host_calls: host_calls}, replies))
  end

  def handle_cast({:acknowledge, owner, count}, %{owner: owner} = state) do
    {:noreply, %{state | events: Events.acknowledge(state.events, count)}}
  end

  def handle_cast({:acknowledge, _owner, _count}, state), do: {:noreply, state}

  # Keep later stdin frames behind held frames until they reach the port queue.
  def handle_cast({:stdin, frame}, %{live: live} = state)
      when Checkpoint.holding_stdin(live) do
    size = :erlang.iolist_size(frame)

    if input_full?(state, size, Checkpoint.held_stdin_usage(live)) do
      down(state, :input_queue_full)
    else
      held = Checkpoint.hold_stdin(live, frame, size)
      {:noreply, %{state | live: held}}
    end
  end

  def handle_cast({:stdin, frame}, state), do: continue(write_frame(state, frame))

  @impl true
  def handle_info(
        {port, {:data, <<0>>}},
        %{port: port, output_transport: %{socket: nil}} = state
      ) do
    case Output.connect(state.output_transport) do
      {:ok, output} -> connect_checkpoint(%{state | output_transport: output})
      {:error, reason} -> down(state, {:output_connect, reason})
    end
  end

  def handle_info({port, {:data, _data}}, %{port: port} = state),
    do: down(state, :unexpected_launcher_output)

  def handle_info({:tcp, socket, data}, %{live: live} = state)
      when Checkpoint.control_socket(live, socket),
      do: continue(checkpoint_step(state, Checkpoint.control_reply(live, data)))

  def handle_info({:tcp_closed, socket}, %{live: live} = state)
      when Checkpoint.control_socket(live, socket),
      do: {:noreply, %{state | live: Checkpoint.disconnect(live)}}

  def handle_info({:tcp_error, socket, reason}, %{live: live} = state)
      when Checkpoint.control_socket(live, socket),
      do: down(state, {:checkpoint_transport, reason})

  def handle_info({:checkpoint_host_calls, ref}, state) do
    case Checkpoint.host_call_deadline(state.live, ref, HostCalls.idle?(state.host_calls)) do
      :unhandled -> {:noreply, state}
      step -> continue(checkpoint_step(state, step))
    end
  end

  def handle_info({:checkpoint_deadline, ref}, state) do
    case Checkpoint.deadline(state.live, ref, Requests.calls_pending?(state.requests)) do
      :unhandled -> {:noreply, state}
      step -> continue(checkpoint_step(state, step))
    end
  end

  def handle_info({:tcp, socket, data}, %{output_transport: %{socket: socket}} = state) do
    case Protocol.split(data, state.max_message_size, state.frame_decoder) do
      {:ok, frames, decoder} ->
        max = state.max_message_size

        state = Enum.reduce_while(frames, state, &consume_frame(&1, &2, max))

        %{state | frame_decoder: decoder}
        |> advance_checkpoint(0, byte_size(data))
        |> demand_output()

      {:error, reason} ->
        down(state, reason)
    end
  end

  def handle_info({port, {:exit_status, status}}, %{port: port} = state),
    do: finish_output(%{state | port: nil, exit_status: status})

  def handle_info({:tcp_closed, socket}, %{output_transport: %{socket: socket}} = state),
    do: finish_output(%{state | output_transport: %{state.output_transport | socket: nil}})

  def handle_info({:tcp_error, socket, reason}, %{output_transport: %{socket: socket}} = state),
    do: down(state, {:output_read, reason})

  def handle_info(:flush_input, state),
    do: continue(flush_input(state))

  def handle_info(:max_lifetime, state), do: down(state, :timeout)

  def handle_info({:deadline, id, monitor}, state),
    do: continue(%{state | requests: Requests.expire(state.requests, id, monitor)})

  def handle_info({:DOWN, _ref, :process, pid, _reason}, %{stop_with: pid} = state),
    do: {:stop, :normal, state}

  def handle_info({:DOWN, ref, :process, _pid, reason}, state) do
    case Checkpoint.caller_down(state.live, ref) do
      :unhandled -> caller_down(state, ref, reason)
      step -> continue(checkpoint_step(state, step))
    end
  end

  def handle_info({:EXIT, pid, reason}, %{host_calls: %{handler: pid}} = state),
    do: down(state, {:host_handler, reason})

  # The port, and host function tasks, which are also monitored.
  def handle_info({:EXIT, _pid, _reason}, state), do: {:noreply, state}

  defp demand_output(%{failure: nil} = state) do
    case Output.next(state.output_transport) do
      :ok -> continue(state)
      {:error, reason} -> down(state, {:output_read, reason})
    end
  end

  defp demand_output(state), do: continue(state)

  defp consume_frame(frame, state, max) do
    {event, size} = Protocol.decode(frame, max, self())
    state = handle_frame(event, state, size)

    state =
      if event == :unknown || match?({:error, _}, event),
        do: checkpoint_step(state, Checkpoint.invalidate(state.live)),
        else: state

    if state.failure, do: {:halt, state}, else: {:cont, state}
  end

  defp down(state, reason),
    do: {:stop, {:shutdown, {:vm_down, reason}}, fail_all(state, {:vm_down, reason})}

  defp finish_output(%{exit_status: status, output_transport: %{socket: nil}} = state)
       when status != nil do
    state = %{state | termination: Termination.read(state.instance)}

    down(state, down_reason(status, state))
  end

  defp finish_output(state), do: {:noreply, state}

  @impl true
  def terminate(_reason, state), do: cleanup(state, true)

  defp cleanup(%Instance{} = instance), do: Instance.cleanup(instance)
  defp cleanup(%__MODULE__{} = state), do: cleanup(state, false)

  defp cleanup(state, report_stopped?) do
    HostCalls.stop(state.host_calls)
    Checkpoint.close(state.live)
    Output.cleanup(state.output_transport)

    {confirmed, termination} = stop_launcher(state)
    if report_stopped?, do: report_stopped(state, termination)

    if confirmed do
      cleanup(state.instance)
    else
      Logger.error("kettlecorn: launcher did not confirm shutdown; kept #{state.instance.dir}")
    end
  end

  # The launcher has exited: the record, if any, is final.
  defp stop_launcher(%__MODULE__{port: nil, termination: nil} = state),
    do: {true, Termination.read(state.instance)}

  defp stop_launcher(%__MODULE__{port: nil} = state), do: {true, state.termination}

  defp stop_launcher(state) do
    # Normal port closure flushes queued input, which a stalled launcher may never read.
    :erlang.exit(state.port, :kill)

    case Termination.await(state.instance, System.monotonic_time(:millisecond) + 5_000) do
      {:ok, termination} -> {true, termination}
      :timeout -> {false, %{outcome: nil, stats: nil}}
    end
  end

  defp report_stopped(%{owner: nil}, _termination), do: :ok

  defp report_stopped(state, %{stats: stats}),
    do: send(state.owner, {:kettlecorn, self(), {:stopped, stats}})

  defp handle_frame({:stdout, data}, state, size), do: buffer_output(:stdout, data, state, size)
  defp handle_frame({:stderr, data}, state, size), do: buffer_output(:stderr, data, state, size)
  defp handle_frame({:fatal, text}, state, _size), do: %{state | fatal: text}

  defp handle_frame({:send_result, id, :ok}, state, _size) do
    if Requests.kind(state.requests, id) == :send, do: reply(state, id, :ok), else: state
  end

  defp handle_frame({:send_result, id, result}, state, _size) do
    case Checkpoint.guest_reply(state.live, id, result) do
      :unhandled ->
        # A `:send_result` for a call means delivery to the proxy failed.
        if Requests.kind(state.requests, id) in [:send, :call],
          do: reply(state, id, result),
          else: state

      step ->
        checkpoint_step(state, step)
    end
  end

  defp handle_frame({:message, data}, state, size), do: notify(state, {:message, data}, size)

  defp handle_frame({:host_call, reply_to, name, args}, state, size) do
    cond do
      not HostCalls.owner?(state.host_calls) ->
        {replies, host_calls} = HostCalls.call(state.host_calls, self(), reply_to, name, args)
        send_replies(%{state | host_calls: host_calls}, replies)

      state.owner ->
        notify(state, {:host_call, reply_to, name, args}, size)

      true ->
        send_replies(state, [HostCalls.prepare(reply_to, {:error, "no host handler"}, nil)])
    end
  end

  defp handle_frame({:rejected_host_call, reply_to}, state, _size),
    do: send_replies(state, HostCalls.reject(state.host_calls, reply_to))

  defp handle_frame({:host_call_cancel, reply_to}, state, size) do
    if HostCalls.owner?(state.host_calls),
      do: notify(state, {:host_call_cancel, reply_to}, size),
      else: %{state | host_calls: HostCalls.cancel(state.host_calls, self(), reply_to)}
  end

  defp handle_frame({:late_load, module}, state, size) do
    if state.owner do
      notify(state, {:late_load, module}, size)
    else
      Logger.warning("kettlecorn: #{inspect(module)} was loaded after preload")
      state
    end
  end

  defp handle_frame(:boot_ready, %{boot: :booting} = state, _size),
    do: %{state | boot: :ready}

  defp handle_frame(:boot_failed, %{boot: :booting} = state, _size),
    do: %{state | boot: :failed}

  defp handle_frame({:proxy_reply, id, result}, state, _size) do
    case Checkpoint.guest_reply(state.live, id, result) do
      :unhandled ->
        if Requests.kind(state.requests, id) == :call, do: reply(state, id, result), else: state

      step ->
        checkpoint_step(state, step)
    end
  end

  defp handle_frame({:proxy_timeout, id}, state, _size) do
    if Requests.kind(state.requests, id) == :call,
      do: %{state | requests: Requests.timeout(state.requests, id)},
      else: state
  end

  defp handle_frame({:error, reason}, state, _size) do
    Logger.warning(
      "kettlecorn: dropping a guest message: #{inspect(reason, limit: 20, printable_limit: 200)}"
    )

    state
  end

  defp handle_frame(event, state, _size) when event in [:boot_ready, :boot_failed, :unknown],
    do: state

  defp send_replies(state, replies) do
    Enum.reduce(replies, state, fn prepared, state ->
      command(state, Protocol.send_frame(Requests.host_reply_id(), prepared))
    end)
  end

  defp command(state, body), do: write_frame(state, Protocol.frame(body))

  defp write_frame(%{port: nil} = state, _frame), do: state

  defp write_frame(state, frame) do
    size = :erlang.iolist_size(frame)

    if input_full?(state, size),
      do: %{state | failure: :input_queue_full},
      else: enqueue(state, frame, size)
  end

  defp enqueue(state, frame, size) do
    queued = %{
      state
      | input: :queue.in(frame, state.input),
        input_bytes: state.input_bytes + size
    }

    queued = advance_checkpoint(queued, size, 0)
    if :queue.is_empty(state.input), do: flush_input(queued), else: queued
  end

  # New stdin during a checkpoint also counts the stdin already held. Other
  # frames don't, so host replies and the checkpoint call can still be sent
  # and the checkpoint can finish.
  defp input_full?(state, size, {frames, bytes} \\ {0, 0}) do
    state.input_bytes + bytes + size > Protocol.max_input_size() + 4 or
      :queue.len(state.input) + frames >= 1_024
  end

  defp flush_input(%{port: nil} = state), do: state

  defp flush_input(state) do
    case :queue.out(state.input) do
      {:empty, _input} ->
        state

      {{:value, frame}, input} ->
        # Suspending on a busy port would prevent the VM from handling shutdown.
        case :erlang.send(state.port, {self(), {:command, frame}}, [:nosuspend]) do
          :ok ->
            flush_input(%{
              state
              | input: input,
                input_bytes: state.input_bytes - :erlang.iolist_size(frame)
            })

          :nosuspend ->
            Process.send_after(self(), :flush_input, 1)
            state
        end
    end
  end

  defp advance_checkpoint(state, add_in, add_out),
    do: %{state | live: Checkpoint.advance(state.live, add_in, add_out)}

  defp checkpoint_step(state, {live, :none}), do: %{state | live: live}

  defp checkpoint_step(state, {live, {:failure, reason}}),
    do: %{state | live: live, failure: reason}

  defp checkpoint_step(state, {live, {:frame, body}}), do: command(%{state | live: live}, body)

  defp checkpoint_step(state, {live, {:request_floor, id}}),
    do: %{state | live: live, requests: Requests.after_checkpoint(state.requests, id)}

  defp checkpoint_step(state, {live, :arm}) do
    case next_id(state) do
      {id, state} -> checkpoint_step(state, Checkpoint.arm(live, id))
      :exhausted -> checkpoint_step(state, Checkpoint.arm(live, :exhausted))
    end
  end

  defp checkpoint_idle?(state) do
    state.input_bytes == 0 and state.frame_decoder == {:header, ""} and
      Requests.idle?(state.requests) and HostCalls.idle?(state.host_calls)
  end

  defp continue(%{failure: nil, fatal: nil, live: live} = state) when live != nil do
    state = release_stdin(state)
    state = checkpoint_step(state, Checkpoint.progress(state.live, checkpoint_idle?(state)))

    if state.failure, do: down(state, state.failure), else: {:noreply, state}
  end

  defp continue(%{failure: nil} = state), do: {:noreply, state}
  defp continue(state), do: down(state, state.failure)

  defp release_stdin(%{live: live} = state) when Checkpoint.releasable_stdin(live) do
    {frame, size, released} = Checkpoint.pop_stdin(live)

    if input_full?(state, size) do
      state
    else
      state = %{state | live: released}
      state |> enqueue(frame, size) |> release_stdin()
    end
  end

  defp release_stdin(state), do: state

  defp connect_checkpoint(%{live: nil} = state), do: continue(state)

  defp connect_checkpoint(state) do
    case Checkpoint.connect(state.live, Output.control_path(state.output_transport)) do
      {:ok, live} -> continue(%{state | live: live})
      {:error, reason} -> down(state, {:checkpoint_connect, reason})
    end
  end

  defp reply(state, id, result),
    do: %{state | requests: Requests.reply(state.requests, id, result)}

  defp buffer_output(stream, data, state, cost) do
    state = notify(state, {stream, data}, cost)
    size = min(byte_size(data), state.output_limit - state.output_size)

    if size == 0 do
      state
    else
      # A slice would retain the entire input binary, even past the output cap.
      kept = :binary.copy(binary_part(data, 0, size))
      %{state | output: [kept | state.output], output_size: state.output_size + size}
    end
  end

  defp notify(%{owner: nil} = state, _event, _size), do: state

  defp notify(state, event, size) do
    case Events.push(state.events, size) do
      {:ok, events} ->
        send(state.owner, {:kettlecorn, self(), event})
        %{state | events: events}

      :full ->
        %{state | failure: :event_queue_full}
    end
  end

  defp next_id(state) do
    case Requests.next_id(state.requests) do
      {id, requests} -> {id, %{state | requests: requests}}
      :exhausted -> :exhausted
    end
  end

  defp down_reason(_status, %{fatal: fatal}) when fatal != nil, do: {:fatal, fatal}

  defp down_reason(status, state) do
    case state.termination.outcome do
      :timeout -> :timeout
      :out_of_fuel -> :out_of_fuel
      :cancelled -> :normal
      {:exited, code} -> exit_reason(code, state)
      _failed_or_missing -> exit_reason(status, state)
    end
  end

  defp exit_reason(0, _state), do: :normal

  defp exit_reason(status, state) do
    stderr =
      case File.open(
             Instance.stderr_file(state.instance),
             [:read, :binary],
             &IO.binread(&1, 4096)
           ) do
        {:ok, text} when is_binary(text) -> text
        _ -> ""
      end

    {:exit_status, status, stderr}
  end

  defp caller_down(state, ref, reason) do
    case HostCalls.down(state.host_calls, ref, reason) do
      {replies, host_calls} ->
        continue(send_replies(%{state | host_calls: host_calls}, replies))

      :error ->
        continue(%{state | requests: Requests.caller_down(state.requests, ref)})
    end
  end

  defp fail_all(state, reason) do
    %{
      state
      | live: Checkpoint.finish(state.live, {:error, reason}),
        requests: Requests.fail_all(state.requests, reason)
    }
  end
end
