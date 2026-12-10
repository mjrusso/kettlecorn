defmodule Bank do
  @moduledoc """
  A bank whose accounts are supervised GenServers.

  Each account writes its balance to the `:bank_balances` ETS table, which
  the ledger owns, so a restarted account resumes with its last balance.
  `transfer/4` debits the source with a call. In `:cast` mode it then credits
  the destination with a cast, which is lost if the destination dies before
  processing it or is restarting when the cast is sent. In `:call` mode it
  credits with a call that is retried until it succeeds; each transfer has an
  id, and an account applies a credit at most once.
  """

  alias Bank.Account

  @doc "Opens accounts `1..count`, each holding `balance`, in the given credit mode."
  def seed(count, balance, mode) when mode in [:cast, :call] do
    :ets.insert(:bank_meta, [{:mode, mode}, {:expected, count * balance}, {:accounts, count}])
    :ets.insert(:bank_balances, for(id <- 1..count, do: {id, balance}))

    for id <- 1..count do
      {:ok, _} = DynamicSupervisor.start_child(Bank.Accounts, {Account, id})
    end

    :ok
  end

  def accounts, do: :ets.lookup_element(:bank_meta, :accounts, 2)

  @doc "Moves `amount` from one account to another. `id` identifies the transfer."
  def transfer(id, from, to, amount) do
    if retired?(from) or retired?(to),
      do: {:error, :retired},
      else: debit_then_credit(id, from, to, amount)
  end

  defp retired?(account), do: :ets.member(:bank_meta, {:retired, account})

  defp debit_then_credit(id, from, to, amount) do
    case GenServer.call(Account.via(from), {:debit, amount}, :infinity) do
      :ok -> credit(:ets.lookup_element(:bank_meta, :mode, 2), id, to, amount)
      {:error, :insufficient_funds} = error -> error
    end
  end

  defp credit(:cast, id, to, amount), do: GenServer.cast(Account.via(to), {:credit, id, amount})

  defp credit(:call, id, to, amount) do
    GenServer.call(Account.via(to), {:credit, id, amount}, :infinity)
  catch
    :exit, _ ->
      Process.sleep(1)
      credit(:call, id, to, amount)
  end

  @doc "The sum of all balances, including those of retired accounts."
  def total do
    balances = :ets.select(:bank_balances, [{{:"$1", :"$2"}, [{:is_integer, :"$1"}], [:"$2"]}])
    Enum.sum(balances) + :ets.lookup_element(:bank_meta, :retired, 2)
  end

  def expected, do: :ets.lookup_element(:bank_meta, :expected, 2)
end

defmodule Bank.Account do
  @moduledoc "One account. Its balance lives in `:bank_balances`."
  use GenServer

  def child_spec(id), do: %{id: id, start: {__MODULE__, :start_link, [id]}, restart: :permanent}
  def start_link(id), do: GenServer.start_link(__MODULE__, id, name: via(id))
  def via(id), do: {:via, Registry, {Bank.Registry, id}}

  @impl true
  def init(id) do
    :ets.update_counter(:bank_meta, :starts, 1)
    {:ok, %{id: id, balance: :ets.lookup_element(:bank_balances, id, 2)}}
  end

  @impl true
  def handle_call({:debit, amount}, _from, %{balance: balance} = state) when balance >= amount do
    {:reply, :ok, store(state, balance - amount, [])}
  end

  def handle_call({:debit, _amount}, _from, state),
    do: {:reply, {:error, :insufficient_funds}, state}

  def handle_call({:credit, id, amount}, _from, state) do
    if :ets.member(:bank_balances, {:applied, id}) do
      {:reply, :ok, state}
    else
      {:reply, :ok, store(state, state.balance + amount, [{{:applied, id}, true}])}
    end
  end

  @impl true
  def handle_cast({:credit, _id, amount}, state),
    do: {:noreply, store(state, state.balance + amount, [])}

  # For a credit by call, one ETS insert writes the balance and transfer marker.
  # A retried credit must see both updates together.
  defp store(state, balance, extra) do
    :ets.insert(:bank_balances, [{state.id, balance} | extra])
    %{state | balance: balance}
  end
end

defmodule Bank.Ledger do
  @moduledoc "Owns the bank's ETS tables, so they outlive account restarts."
  use GenServer

  def start_link(_), do: GenServer.start_link(__MODULE__, nil, name: __MODULE__)

  @impl true
  def init(nil) do
    :ets.new(:bank_balances, [:named_table, :public, :set])
    :ets.new(:bank_meta, [:named_table, :public, :set])
    :ets.new(:bank_suspended, [:named_table, :public, :set])

    :ets.insert(:bank_meta, [
      {:starts, 0},
      {:retired, 0},
      {:accounts, 0},
      {:expected, 0},
      {:mode, :cast}
    ])

    {:ok, nil}
  end
end

defmodule Bank.Application do
  @moduledoc false
  use Application

  @impl true
  def start(_type, _args) do
    children = [
      Bank.Ledger,
      {Registry, keys: :unique, name: Bank.Registry},
      {Task.Supervisor, name: Bank.Clients},
      # The search kills accounts repeatedly; the default restart limit would
      # stop the supervisor.
      {DynamicSupervisor,
       name: Bank.Accounts, strategy: :one_for_one, max_restarts: 1_000_000, max_seconds: 1},
      Bank.Chaos
    ]

    Supervisor.start_link(children, strategy: :one_for_one, name: Bank.Supervisor)
  end
end
