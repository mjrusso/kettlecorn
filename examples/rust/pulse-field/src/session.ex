defmodule PulseField.Session do
  use GenServer

  def start(board), do: GenServer.start(__MODULE__, board, name: __MODULE__)

  @impl true
  def init(board), do: {:ok, apply(Bot, :init, [board])}

  @impl true
  def handle_call({:frame, view}, _from, state) do
    {drawing, next} = apply(Bot, :frame, [view, state])
    {:links, links} = Process.info(self(), :links)
    {:reply, {drawing, Enum.count(links, &is_pid/1)}, next}
  end

  # Pulse Field names this process on every reload, so a bot can convert its
  # state in code_change/1.
  @impl true
  def code_change(_old_vsn, state, _extra) do
    if function_exported?(Bot, :code_change, 1),
      do: {:ok, apply(Bot, :code_change, [state])},
      else: {:ok, state}
  end
end
