defmodule ForkSearch.Bank do
  @moduledoc """
  The single-VM bank (`guest/bank`) as a system under test.

  Restoring reads only `:runtime` from the config. Booting also reads `:app`
  (from `ForkSearch.Guest.compile/3`), `:mode` (`"cast"` has the lost-credit
  bug, `"call"` fixes it), `:accounts` and `:balance`.
  """
  @behaviour ForkSearch.System

  alias ForkSearch.Checkpoint

  @max_burst 20

  @impl true
  def search_limits, do: %{max_checkpoints: 12, ids_per_command: @max_burst}

  @impl true
  def boot(config) do
    {:ok, vm} = Kettlecorn.start(options(config) ++ [app: config.app, checkpointable: true])
    :ok = call(vm, {"seed", config.accounts, config.balance, config.mode})
    :ok = call(vm, {"burst", 1, 200, 1})
    :ok = call(vm, {"wait", 50})
    %{vm: vm}
  end

  @impl true
  def restore(config, %Checkpoint{archives: [archive]} = checkpoint, pool) do
    generation = ForkSearch.Generations.next(pool)
    restore = {Checkpoint.path(checkpoint, archive), archive.digest, generation}
    {:ok, vm} = Kettlecorn.start(options(config) ++ [checkpoint: restore])
    %{vm: vm}
  end

  @impl true
  def capture(instance, dir) do
    Checkpoint.capture(dir, fn checkpoint ->
      file = "bank.kc"
      path = Path.join(checkpoint.dir, file)
      {:ok, digest} = Kettlecorn.save_checkpoint(instance.vm, path, 120_000)
      %{checkpoint | archives: [%{file: file, digest: digest}]}
    end)
  end

  @impl true
  def observe(%{vm: vm}), do: call(vm, "observe")

  @impl true
  def signature(obs) do
    suspended = MapSet.new(obs["suspended"])
    pending_on_suspended = Enum.count(obs["busy"], &MapSet.member?(suspended, &1))

    {:suspended, min(MapSet.size(suspended), 3), :pending_on_suspended,
     ForkSearch.System.bucket(pending_on_suspended), :deepest_queue,
     ForkSearch.System.bucket(obs["deepest_queue"]), :restarts,
     ForkSearch.System.bucket(obs["restarts"]), :clients, obs["clients"] > 0}
  end

  @impl true
  def next_command(obs, rng, ctx) do
    {roll, rng} = :rand.uniform_s(100, rng)
    interesting = Enum.uniq(obs["suspended"] ++ obs["busy"])
    {account, rng} = pick(interesting, obs["accounts"], rng)
    {other, rng} = :rand.uniform_s(obs["accounts"], rng)
    {amount, rng} = :rand.uniform_s(50, rng)

    cond do
      roll <= 20 ->
        {count, rng} = :rand.uniform_s(@max_burst, rng)
        {{"burst", ctx.next_id, count, ctx.next_id}, rng, %{ctx | next_id: ctx.next_id + count}}

      roll <= 45 ->
        {{"transfer", ctx.next_id, other, account, amount}, rng,
         %{ctx | next_id: ctx.next_id + 1}}

      roll <= 60 ->
        {{"suspend", other}, rng, ctx}

      roll <= 70 and obs["suspended"] != [] ->
        {{"resume", hd(obs["suspended"])}, rng, ctx}

      roll <= 85 ->
        {{"kill", account}, rng, ctx}

      true ->
        {ms, rng} = :rand.uniform_s(20, rng)
        {{"wait", ms}, rng, ctx}
    end
  end

  defp pick([], accounts, rng), do: :rand.uniform_s(accounts, rng)

  defp pick(interesting, accounts, rng) do
    case :rand.uniform_s(10, rng) do
      {roll, rng} when roll <= 3 ->
        {index, rng} = :rand.uniform_s(length(interesting), rng)
        {Enum.at(interesting, index - 1), rng}

      {_, rng} ->
        :rand.uniform_s(accounts, rng)
    end
  end

  @impl true
  def run(%{vm: vm}, command) do
    _ = call(vm, command)
    :ok
  end

  @impl true
  def check(%{vm: vm}), do: call(vm, "check", 30_000)["violations"]

  @impl true
  def focus(commands), do: [{"retire_except", involved(commands)}]

  @impl true
  def inspect_state(%{vm: vm}, commands), do: call(vm, {"inspect", involved(commands)})

  defp involved(commands) do
    commands
    |> Enum.flat_map(fn
      {"transfer", _, from, to, _} -> [from, to]
      {action, account} when action in ["suspend", "resume", "kill"] -> [account]
      _ -> []
    end)
    |> Enum.uniq()
    |> Enum.sort()
  end

  @impl true
  def describe({"transfer", id, from, to, amount}),
    do: "transfer ##{id}: #{amount} from account #{from} to account #{to}"

  def describe({"burst", _, count, _}), do: "burst: #{count} random concurrent transfers"
  def describe({"suspend", account}), do: "suspend account #{account} (:sys.suspend)"
  def describe({"resume", account}), do: "resume account #{account}"
  def describe({"kill", account}), do: "kill account #{account}'s process"
  def describe({"wait", ms}), do: "wait #{ms} ms"
  def describe({"retire_except", keep}), do: "retire every idle account except #{inspect(keep)}"

  @impl true
  def stop(%{vm: vm}), do: Kettlecorn.stop(vm)

  defp options(config),
    do: [
      runtime: config.runtime,
      stop_with: self(),
      boot_timeout: 300_000
    ]

  defp call(vm, request, timeout \\ 10_000) do
    {:ok, reply} = Kettlecorn.call(vm, :bank_chaos, request, timeout)
    reply
  end
end
