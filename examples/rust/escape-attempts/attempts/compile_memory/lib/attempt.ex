defmodule Attempt do
  # Runs while the module compiles: allocates far more than the guest may use.
  @length length(Enum.to_list(1..300_000_000))
  def run, do: @length
end
