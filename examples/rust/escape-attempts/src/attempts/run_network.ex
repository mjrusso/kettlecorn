defmodule Attempt do
  def run, do: :gen_tcp.connect(~c"example.com", 80, [], 5_000)
end
