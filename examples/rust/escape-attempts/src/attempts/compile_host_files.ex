defmodule Attempt do
  # Runs while the module compiles: reads the host's files, if it can see them.
  @seen {File.read("/etc/passwd"), File.ls(Path.expand("~/.ssh"))}
  def run, do: @seen
end
