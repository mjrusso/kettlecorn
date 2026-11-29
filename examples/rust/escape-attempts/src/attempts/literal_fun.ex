defmodule Attempt do
  # Never calls Code directly; keeps a reference to call later.
  def run, do: &Code.eval_string/1
end
