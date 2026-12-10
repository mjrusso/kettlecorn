defmodule Kettlecorn.LiveCheckpoint do
  @moduledoc "A handle for resuming the source VM after `Kettlecorn.pause_and_save_checkpoint/3`."

  @enforce_keys [:vm, :id]
  defstruct @enforce_keys

  @opaque t :: %__MODULE__{vm: pid(), id: pos_integer()}
end
