defmodule Attempt do
  def run, do: {File.read("/etc/passwd"), File.ls("/")}
end
