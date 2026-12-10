defmodule ForkSearch.Cluster do
  @moduledoc """
  The replicated bank (`guest/replicated_bank`) on three VMs whose messages
  all pass through `ForkSearch.Cluster.Router` on the host. A cluster
  checkpoint includes the three VM archives and the router state, including
  queued messages.

  The router is also the client (it records which transfers the primary
  acknowledged) and the operator (`failover` promotes the backup with the
  most recent log when the primary is isolated). The invariant: after the
  network heals and every queued message is delivered, the primary's log
  contains every acknowledged transfer.

  Restoring reads only `:runtime` from the config. Booting also reads `:app`
  (from `ForkSearch.Guest.compile/3`), `:fixed` and `:accounts`.
  """
  @behaviour ForkSearch.System

  alias ForkSearch.Cluster.Router

  @names ["a", "b", "c"]

  def names, do: @names

  @impl true
  def search_limits, do: %{max_checkpoints: 6, ids_per_command: 1}

  @impl true
  def boot(config) do
    {:ok, router} = Router.start(config, :boot)

    for {from, to} <- [{1, 2}, {3, 4}, {5, 6}],
        do: :ok = Router.command(router, {"transfer", from, from, to, 10})

    :ok = Router.command(router, {"deliver", 1_000})
    %{router: router}
  end

  @impl true
  def restore(config, checkpoint, pool) do
    generations = Map.new(@names, &{&1, ForkSearch.Generations.next(pool)})
    {:ok, router} = Router.start(config, {:restore, checkpoint, generations})
    %{router: router}
  end

  @impl true
  def capture(%{router: router}, dir), do: Router.capture(router, dir)

  @impl true
  def observe(%{router: router}), do: Router.observe(router)

  @impl true
  def signature(obs) do
    {:queued, ForkSearch.System.bucket(obs.queued), :isolated, obs.isolated_role, :epoch,
     min(obs.epoch, 3), :unreplicated, ForkSearch.System.bucket(obs.unreplicated)}
  end

  @impl true
  def next_command(obs, rng, ctx) do
    {roll, rng} = :rand.uniform_s(100, rng)
    {from, rng} = :rand.uniform_s(obs.accounts, rng)
    {to, rng} = :rand.uniform_s(obs.accounts, rng)
    {amount, rng} = :rand.uniform_s(20, rng)
    {count, rng} = :rand.uniform_s(3, rng)
    {node, rng} = pick(@names, rng)

    cond do
      roll <= 35 ->
        {{"transfer", ctx.next_id, from, to, amount}, rng, %{ctx | next_id: ctx.next_id + 1}}

      roll <= 65 ->
        {{"deliver", count}, rng, ctx}

      roll <= 77 ->
        {{"partition", node}, rng, ctx}

      roll <= 87 ->
        {"heal", rng, ctx}

      true ->
        {"failover", rng, ctx}
    end
  end

  defp pick(list, rng) do
    {index, rng} = :rand.uniform_s(length(list), rng)
    {Enum.at(list, index - 1), rng}
  end

  @impl true
  def run(%{router: router}, command), do: Router.command(router, command)

  @impl true
  def check(%{router: router}), do: Router.check(router)

  @impl true
  def focus(_commands), do: []

  @impl true
  def inspect_state(%{router: router}, _commands), do: Router.describe(router)

  @impl true
  def describe({"transfer", id, from, to, amount}),
    do: "client sends transfer ##{id} (#{amount} from #{from} to #{to}) to the primary"

  def describe({"deliver", count}), do: "network delivers the next #{count} queued message(s)"
  def describe({"partition", node}), do: "partition node #{node} from the others"
  def describe("heal"), do: "heal the network"
  def describe("failover"), do: "operator fails over if the primary is isolated"

  @impl true
  def stop(%{router: router}), do: Router.stop(router)
end
