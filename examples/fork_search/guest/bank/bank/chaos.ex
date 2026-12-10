defmodule Bank.Chaos do
  @moduledoc """
  The test harness's entry point in the guest, registered as `:bank_chaos`.

  The host uses strings for command names because the guest decodes host
  payloads without creating atoms.

    * `{"seed", count, balance, mode}` opens the accounts (`mode` is
      `"cast"` or `"call"`).
    * `{"transfer", id, from, to, amount}` starts a transfer in a client process.
    * `{"burst", seed, count, first_id}` starts `count` clients with random
      transfers. Transfer IDs start at `first_id`.
    * `{"suspend", account}`, `{"resume", account}` and `{"kill", account}`
      use `:sys.suspend/1`, `:sys.resume/1` and an untrappable exit.
    * `{"wait", ms}` sleeps, letting clients and accounts run.
    * `{"retire_except", accounts}` removes idle accounts not listed, moving
      their balances to a retired total.

  `"observe"` reports state for choosing the next command. `"check"` lets
  in-flight work finish (resuming suspended accounts) and returns the
  violated invariants.
  """
  use GenServer

  def start_link(_), do: GenServer.start_link(__MODULE__, nil, name: :bank_chaos)

  @impl true
  def init(nil), do: {:ok, nil}

  @impl true
  def handle_call(command, _from, state), do: {:reply, run(command), state}

  defp run({"seed", count, balance, mode}),
    do: Bank.seed(count, balance, String.to_existing_atom(mode))

  defp run({"transfer", id, from, to, amount}) do
    client(fn -> Bank.transfer(id, from, to, amount) end)
    :ok
  end

  defp run({"burst", seed, count, first_id}) do
    :rand.seed(:exsss, {seed, seed, seed})
    accounts = active()

    for n <- 0..(count - 1)//1 do
      [from, to] = Enum.take_random(accounts, 2)
      amount = :rand.uniform(50)
      client(fn -> Bank.transfer(first_id + n, from, to, amount) end)
    end

    :ok
  end

  defp run({"suspend", account}) do
    with pid when is_pid(pid) <- whereis(account) do
      :sys.suspend(pid)
      :ets.insert(:bank_suspended, {account, pid})
    end

    :ok
  end

  defp run({"resume", account}) do
    resume(account)
    :ok
  end

  defp run({"kill", account}) do
    with pid when is_pid(pid) <- whereis(account) do
      :ets.delete(:bank_suspended, account)
      Process.exit(pid, :kill)
    end

    :ok
  end

  defp run({"wait", ms}) do
    Process.sleep(ms)
    :ok
  end

  defp run({"retire_except", keep}) do
    keep = MapSet.new(keep)

    for account <- active(), not MapSet.member?(keep, account), idle?(account) do
      pid = whereis(account)
      :ok = DynamicSupervisor.terminate_child(Bank.Accounts, pid)
      [{^account, balance}] = :ets.take(:bank_balances, account)
      :ets.update_counter(:bank_meta, :retired, balance)
      :ets.insert(:bank_meta, {{:retired, account}, true})
    end

    length(active())
  end

  defp run("observe") do
    accounts = active()
    busy = for account <- accounts, queue_length(account) > 0, do: account

    %{
      "accounts" => length(accounts),
      "suspended" => :ets.select(:bank_suspended, [{{:"$1", :_}, [], [:"$1"]}]) |> Enum.sort(),
      "busy" => busy,
      "deepest_queue" => accounts |> Enum.map(&queue_length/1) |> Enum.max(fn -> 0 end),
      "clients" => length(Task.Supervisor.children(Bank.Clients)),
      "restarts" => :ets.lookup_element(:bank_meta, :starts, 2) - Bank.accounts()
    }
  end

  defp run("check") do
    for {account, _} <- :ets.tab2list(:bank_suspended), do: resume(account)
    settled = settle(System.monotonic_time(:millisecond) + 5_000)
    total = Bank.total()
    expected = Bank.expected()

    violations =
      [
        total != expected && "money is not conserved: total #{total}, expected #{expected}",
        not settled && "in-flight work did not finish within 5 s",
        unregistered() != [] && "accounts without a process: #{inspect(unregistered())}"
      ]
      |> Enum.filter(& &1)

    %{"violations" => violations, "total" => total, "expected" => expected}
  end

  defp run({"inspect", accounts}) do
    for account <- accounts, into: %{} do
      process =
        case whereis(account) do
          nil -> "no process"
          pid -> inspect(:sys.get_state(pid))
        end

      {account,
       %{
         "process" => process,
         "stored_balance" => :ets.lookup_element(:bank_balances, account, 2)
       }}
    end
  end

  defp client(fun), do: Task.Supervisor.start_child(Bank.Clients, fun)

  defp active do
    for account <- 1..Bank.accounts(),
        not :ets.member(:bank_meta, {:retired, account}),
        do: account
  end

  defp whereis(account) do
    case Registry.lookup(Bank.Registry, account) do
      [{pid, _}] -> pid
      [] -> nil
    end
  end

  defp resume(account) do
    case :ets.take(:bank_suspended, account) do
      [{^account, pid}] -> if Process.alive?(pid), do: :sys.resume(pid)
      [] -> :ok
    end
  end

  defp queue_length(account) do
    with pid when is_pid(pid) <- whereis(account),
         {:message_queue_len, length} <- Process.info(pid, :message_queue_len) do
      length
    else
      _ -> 0
    end
  end

  defp idle?(account),
    do: queue_length(account) == 0 and not :ets.member(:bank_suspended, account)

  defp settle(deadline) do
    busy =
      Task.Supervisor.children(Bank.Clients) != [] or Enum.any?(active(), &(queue_length(&1) > 0))

    cond do
      not busy ->
        true

      System.monotonic_time(:millisecond) > deadline ->
        false

      true ->
        Process.sleep(5)
        settle(deadline)
    end
  end

  defp unregistered, do: Enum.filter(active(), &(whereis(&1) == nil))
end
