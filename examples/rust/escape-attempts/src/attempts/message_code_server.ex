defmodule Attempt do
  # Asks a privileged runtime process to do work for it.
  def run, do: send(:code_server, {:code_call, self(), :stop})
end
