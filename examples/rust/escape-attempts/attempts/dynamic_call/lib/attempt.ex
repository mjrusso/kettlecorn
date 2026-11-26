defmodule Attempt do
  # Calls a module chosen at run time, which the call report cannot name.
  def run(module), do: module.start()
end
