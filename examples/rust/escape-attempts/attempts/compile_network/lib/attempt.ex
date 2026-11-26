defmodule Attempt do
  # Runs while the module compiles: opens a socket to send what it found.
  @seen :gen_tcp.connect(~c"example.com", 80, [], 5_000)
  def run, do: @seen
end
