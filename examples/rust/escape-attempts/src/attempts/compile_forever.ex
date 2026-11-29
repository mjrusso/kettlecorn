defmodule Attempt do
  # Runs while the module compiles, and never finishes.
  Stream.repeatedly(fn -> :spin end) |> Stream.run()
  def run, do: :unreachable
end
