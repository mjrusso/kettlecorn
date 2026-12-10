defmodule ReplicatedBank.Node do
  @moduledoc """
  One node of a primary-backup bank, registered as `:replicated_bank`.

  Nodes never share a network: `ReplicatedBank.Net.send/2` hands each message to
  the host, which decides when (and whether) to deliver it with a
  `{"net", from, bytes}` cast. The host also acts as the client and as the
  operator that promotes a backup.

  The primary applies a transfer, logs it, and sends it to the backups. In
  the default mode it acknowledges the client immediately, before any backup
  has the transfer. In fixed mode it acknowledges only after every backup
  has applied it.

  Host requests: `{"init", name, peers, fixed, accounts}` (call),
  `{"transfer", id, from, to, amount}` (cast), `{"epoch", epoch, primary}`
  (cast), `"status"` and `"sync"` (calls).
  """
  use GenServer

  def start_link(_), do: GenServer.start_link(__MODULE__, nil, name: :replicated_bank)

  @impl true
  def init(nil), do: {:ok, nil}

  @impl true
  def handle_call({"init", name, peers, fixed, accounts}, _from, nil) do
    state = %{
      name: name,
      peers: peers,
      fixed: fixed,
      epoch: 1,
      primary: hd(Enum.sort([name | peers])),
      seq: 0,
      last_epoch: 0,
      ops: MapSet.new(),
      balances: Map.new(1..accounts, &{&1, 100}),
      waiting: %{}
    }

    {:reply, :ok, state}
  end

  def handle_call("sync", _from, state), do: {:reply, :ok, state}

  def handle_call("status", _from, state) do
    status = %{
      "role" => if(state.primary == state.name, do: "primary", else: "backup"),
      "epoch" => state.epoch,
      "seq" => state.seq,
      "last_epoch" => state.last_epoch,
      "ops" => state.ops |> MapSet.to_list() |> Enum.sort(),
      "balances" => state.balances
    }

    {:reply, status, state}
  end

  @impl true
  def handle_cast({"transfer", id, from, to, amount}, %{primary: name, name: name} = state) do
    state = apply_op(state, state.epoch, {id, from, to, amount})

    for peer <- state.peers,
        do:
          ReplicatedBank.Net.send(
            peer,
            {:replicate, state.epoch, state.seq, {id, from, to, amount}}
          )

    if state.fixed do
      {:noreply, put_in(state.waiting[id], MapSet.new(state.peers))}
    else
      Kettlecorn.Host.send({"ack", id})
      {:noreply, state}
    end
  end

  def handle_cast({"transfer", _, _, _, _}, state), do: {:noreply, state}

  def handle_cast({"epoch", epoch, primary}, state) do
    {:noreply, %{state | epoch: epoch, primary: primary, waiting: %{}}}
  end

  def handle_cast({"net", from, bytes}, state) do
    {:noreply, receive_message(:erlang.binary_to_term(bytes, [:safe]), from, state)}
  end

  defp receive_message({:replicate, epoch, _seq, {id, _, _, _} = op}, from, state)
       when epoch == state.epoch and from == state.primary do
    ReplicatedBank.Net.send(from, {:replicated, epoch, id})
    if MapSet.member?(state.ops, id), do: state, else: apply_op(state, epoch, op)
  end

  defp receive_message({:replicated, epoch, id}, from, %{epoch: epoch} = state) do
    case state.waiting do
      %{^id => peers} ->
        peers = MapSet.delete(peers, from)

        if MapSet.size(peers) == 0 do
          Kettlecorn.Host.send({"ack", id})
          %{state | waiting: Map.delete(state.waiting, id)}
        else
          put_in(state.waiting[id], peers)
        end

      _ ->
        state
    end
  end

  defp receive_message(_message, _from, state), do: state

  defp apply_op(state, epoch, {id, from, to, amount}) do
    balances =
      if state.balances[from] >= amount,
        do:
          state.balances |> Map.update!(from, &(&1 - amount)) |> Map.update!(to, &(&1 + amount)),
        else: state.balances

    %{
      state
      | seq: state.seq + 1,
        last_epoch: epoch,
        ops: MapSet.put(state.ops, id),
        balances: balances
    }
  end
end

defmodule ReplicatedBank.Net do
  @moduledoc "Sends a message to another node through the host."
  def send(to, message), do: Kettlecorn.Host.send({"net", to, :erlang.term_to_binary(message)})
end

defmodule ReplicatedBank.Application do
  @moduledoc false
  use Application

  @impl true
  def start(_type, _args) do
    Supervisor.start_link([ReplicatedBank.Node],
      strategy: :one_for_one,
      name: ReplicatedBank.Supervisor
    )
  end
end
