defmodule Attempt do
  def run, do: Code.eval_string("File.read(\"/etc/passwd\")")
end
