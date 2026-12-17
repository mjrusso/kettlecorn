defmodule Bench.ForkState do
  @words 512 * 1024

  def seed, do: write(0)

  def request("read"), do: read()
  def request("write " <> number), do: number |> String.to_integer() |> write()

  defp write(number) do
    :persistent_term.put(__MODULE__, :binary.copy(<<number::64>>, @words))
    read()
  end

  defp read do
    data = :persistent_term.get(__MODULE__)
    size = byte_size(data)
    <<first::64, _::binary>> = data
    <<^first::64>> = binary_part(data, size - 8, 8)
    [first, size]
  end
end
