defmodule ForkSearch.Cluster.Router do
  @moduledoc """
  Owns a cluster's three VMs and carries every message between them.

  Messages wait in a FIFO queue until a `deliver` command. After each
  command the router waits for the affected nodes to finish (a `"sync"`
  call queued behind its casts) and collects the events they emitted, so
  commands take effect one at a time and the queue is complete whenever
  the router is idle. Payloads stay opaque bytes: the router reads only the
  sender and recipient, and the receiving guest decodes the payload.
  """
  use GenServer

  alias ForkSearch.{Checkpoint, Cluster}

  def start(config, how), do: GenServer.start(__MODULE__, {config, how, self()})
  def command(router, command), do: GenServer.call(router, {:command, command}, 60_000)
  def observe(router), do: GenServer.call(router, :observe, 60_000)
  def check(router), do: GenServer.call(router, :check, 120_000)
  def capture(router, dir), do: GenServer.call(router, {:capture, dir}, 300_000)
  def describe(router), do: GenServer.call(router, :describe, 60_000)
  def stop(router), do: GenServer.stop(router)

  @impl true
  def init({config, how, caller}) do
    Process.monitor(caller)

    options = [
      runtime: config.runtime,
      owner: self(),
      stop_with: self(),
      boot_timeout: 300_000
    ]

    {per_node, network} =
      case how do
        :boot ->
          {fn _ -> [app: config.app, checkpointable: true] end,
           %{
             queue: [],
             isolated: MapSet.new(),
             acked: MapSet.new(),
             primary: "a",
             epoch: 1,
             accounts: config.accounts
           }}

        {:restore, checkpoint, generations} ->
          by_name = Map.new(checkpoint.archives, &{&1.name, &1})

          {fn name ->
             archive = Map.fetch!(by_name, name)

             [
               checkpoint:
                 {Checkpoint.path(checkpoint, archive), archive.digest, generations[name]}
             ]
           end, checkpoint.host}
      end

    vms =
      Cluster.names()
      |> Task.async_stream(
        fn name -> {name, start_vm(options ++ cache(name) ++ per_node.(name))} end,
        timeout: 360_000
      )
      |> Map.new(fn {:ok, pair} -> pair end)

    state = %{
      vms: vms,
      names: Map.new(vms, fn {name, vm} -> {vm, name} end),
      queue: :queue.from_list(network.queue),
      isolated: network.isolated,
      acked: network.acked,
      primary: network.primary,
      epoch: network.epoch,
      accounts: network.accounts
    }

    if how == :boot do
      for name <- Cluster.names() do
        :ok =
          call(
            state,
            name,
            {"init", name, Cluster.names() -- [name], config.fixed, config.accounts}
          )
      end
    end

    {:ok, state}
  end

  # Keep the three node images from evicting one another in a shared cache.
  defp cache(name),
    do: [cache_dir: Path.join([System.user_home!(), ".cache", "kettlecorn-fork-search", name])]

  defp start_vm(options) do
    {:ok, vm} = Kettlecorn.start(options)
    vm
  end

  @impl true
  def handle_call({:command, command}, _from, state), do: {:reply, :ok, run(command, state)}

  def handle_call(:observe, _from, state) do
    statuses = statuses(state)

    replicated_everywhere =
      statuses
      |> Map.values()
      |> Enum.map(&MapSet.new(&1["ops"]))
      |> Enum.reduce(&MapSet.intersection/2)

    isolated_role =
      cond do
        MapSet.size(state.isolated) == 0 -> :none
        MapSet.member?(state.isolated, state.primary) -> :primary
        true -> :backup
      end

    obs = %{
      queued: :queue.len(state.queue),
      isolated_role: isolated_role,
      epoch: state.epoch,
      unreplicated: MapSet.size(MapSet.difference(state.acked, replicated_everywhere)),
      accounts: state.accounts
    }

    {:reply, obs, state}
  end

  def handle_call(:check, _from, state) do
    state = settle(%{state | isolated: MapSet.new()}, 50)
    primary = statuses(state)[state.primary]
    lost = state.acked |> MapSet.difference(MapSet.new(primary["ops"])) |> Enum.sort()

    violations =
      [
        lost != [] &&
          "acknowledged transfers lost: #{inspect(lost)} (primary #{state.primary}, epoch #{state.epoch})",
        not :queue.is_empty(state.queue) && "messages still queued after 50 delivery rounds"
      ]
      |> Enum.filter(& &1)

    {:reply, violations, state}
  end

  def handle_call({:capture, dir}, _from, state) do
    Checkpoint.capture(dir, fn checkpoint ->
      {checkpoint, state} = capture_nodes(state, checkpoint)
      {:reply, checkpoint, state}
    end)
  end

  def handle_call(:describe, _from, state) do
    statuses = statuses(state)

    nodes =
      for {name, status} <- Enum.sort(statuses), into: %{} do
        missing = state.acked |> MapSet.difference(MapSet.new(status["ops"])) |> Enum.sort()
        isolated = if MapSet.member?(state.isolated, name), do: ", isolated", else: ""

        {"node #{name}",
         "#{status["role"]} at epoch #{status["epoch"]}#{isolated}, #{length(status["ops"])} transfers in its log, " <>
           "missing acknowledged #{inspect(missing)}"}
      end

    {:reply,
     Map.put(
       nodes,
       "network",
       "#{:queue.len(state.queue)} message(s) queued; acknowledged #{inspect(Enum.sort(state.acked))}"
     ), state}
  end

  @impl true
  def handle_info({:kettlecorn, vm, event}, state), do: {:noreply, event(state, vm, event)}
  def handle_info({:DOWN, _, :process, _, _}, state), do: {:stop, :normal, state}

  defp run({"transfer", id, from, to, amount}, state) do
    Kettlecorn.cast(
      state.vms[state.primary],
      :replicated_bank,
      {"transfer", id, from, to, amount}
    )

    sync(state, [state.primary])
  end

  defp run({"deliver", count}, state), do: deliver(state, count)
  defp run({"partition", name}, state), do: %{state | isolated: MapSet.new([name])}
  defp run("heal", state), do: %{state | isolated: MapSet.new()}

  defp run("failover", state) do
    if MapSet.member?(state.isolated, state.primary) do
      statuses = statuses(state)

      {primary, _} =
        statuses
        |> Enum.reject(fn {name, _} -> MapSet.member?(state.isolated, name) end)
        |> Enum.max_by(fn {_, status} -> {status["last_epoch"], status["seq"]} end)

      epoch = state.epoch + 1

      for {_, vm} <- state.vms,
          do: Kettlecorn.cast(vm, :replicated_bank, {"epoch", epoch, primary})

      sync(%{state | primary: primary, epoch: epoch}, Cluster.names())
    else
      state
    end
  end

  defp capture_nodes(state, checkpoint) do
    owner = self()

    saves =
      for {name, vm} <- state.vms do
        {pid, ref} = spawn_monitor(fn -> save_node(owner, checkpoint.dir, name, vm) end)
        {pid, ref, name}
      end

    captures = Enum.map(saves, &await_save/1)

    case for {:error, name, reason} <- captures, do: {name, reason} do
      [] -> :ok
      failed -> exit({:capture_failed, failed})
    end

    # At the command boundary, nodes can only exchange messages via the router.
    state = drain(state)
    archives = for {:ok, archive} <- captures, do: archive

    checkpoint = %{
      checkpoint
      | archives: archives,
        host: %{
          queue: :queue.to_list(state.queue),
          isolated: state.isolated,
          acked: state.acked,
          primary: state.primary,
          epoch: state.epoch,
          accounts: state.accounts
        }
    }

    {checkpoint, state}
  end

  defp save_node(owner, dir, name, vm) do
    file = "#{name}.kc"
    path = Path.join(dir, file)

    result =
      case Kettlecorn.save_checkpoint(vm, path, 120_000) do
        {:ok, digest} -> {:ok, %{name: name, file: file, digest: digest}}
        {:error, reason} -> {:error, name, reason}
      end

    send(owner, {:saved, self(), result})
  end

  defp await_save({pid, ref, name}) do
    receive do
      {:saved, ^pid, result} ->
        Process.demonitor(ref, [:flush])
        result

      {:DOWN, ^ref, :process, ^pid, reason} ->
        {:error, name, reason}
    end
  end

  defp deliver(state, 0), do: state

  defp deliver(state, count) do
    case :queue.out(state.queue) do
      {:empty, _} ->
        state

      {{:value, {from, to, bytes}}, queue} ->
        state = %{state | queue: queue}

        state =
          if MapSet.member?(state.isolated, from) or MapSet.member?(state.isolated, to) do
            state
          else
            Kettlecorn.cast(state.vms[to], :replicated_bank, {"net", from, bytes})
            sync(state, [to])
          end

        deliver(state, count - 1)
    end
  end

  defp settle(state, 0), do: state

  defp settle(state, rounds) do
    if :queue.is_empty(state.queue),
      do: state,
      else: state |> deliver(:queue.len(state.queue)) |> settle(rounds - 1)
  end

  defp sync(state, names) do
    for name <- names, do: :ok = call(state, name, "sync")
    drain(state)
  end

  defp statuses(state),
    do: Map.new(state.vms, fn {name, _} -> {name, call(state, name, "status")} end)

  defp call(state, name, request) do
    {:ok, reply} = Kettlecorn.call(state.vms[name], :replicated_bank, request, 30_000)
    reply
  end

  defp drain(state) do
    receive do
      {:kettlecorn, vm, event} -> state |> event(vm, event) |> drain()
    after
      0 -> state
    end
  end

  defp event(_state, vm, {:stopped, stats}), do: exit({:node_stopped, vm, stats})

  defp event(state, vm, event) do
    Kettlecorn.acknowledge(vm, 1)

    case event do
      {:message, {"net", to, bytes}} when is_binary(bytes) and is_map_key(state.vms, to) ->
        %{state | queue: :queue.in({state.names[vm], to, bytes}, state.queue)}

      {:message, {"ack", id}} ->
        %{state | acked: MapSet.put(state.acked, id)}

      _ ->
        state
    end
  end
end
