defmodule Bench.Programs do
  @programs [
    {"sort 100k random integers", :sort,
     quote do
       :rand.seed(:exsss, {1, 2, 3})
       for(_ <- 1..100_000, do: :rand.uniform(1_000_000)) |> Enum.sort() |> length()
     end},
    {"build and sum a 100k-entry map", :map,
     quote do
       Map.new(1..100_000, &{&1, &1 * 2}) |> Map.values() |> Enum.sum()
     end},
    {"1000 processes, message each and collect", :processes,
     quote do
       me = self()
       for i <- 1..1000, do: spawn(fn -> send(me, i) end)
       for(_ <- 1..1000, do: receive(do: (i -> i))) |> Enum.sum()
     end},
    {"compile a module", :compile,
     quote do
       name = Module.concat(Bench, "M#{System.unique_integer([:positive])}")
       Module.create(name, quote(do: def(f(x), do: x * 2)), Macro.Env.location(__ENV__))
       # Purge each module so a run does not accumulate loaded code.
       :code.delete(name) and :code.purge(name)
       :ok
     end},
    {"JSON encode + decode", :json,
     quote do
       data = for i <- 1..2000, do: %{"id" => i, "name" => "item #{i}", "tags" => ["a", "b"]}
       data |> JSON.encode!() |> JSON.decode!() |> length()
     end}
  ]

  @workloads [
    {"fib(24), naive recursion", :fib} | for({label, task, _} <- @programs, do: {label, task})
  ]

  def workloads, do: @workloads

  def run(:fib), do: fib(24)

  for {_, task, body} <- @programs do
    def run(unquote(task)), do: unquote(body)
  end

  def source(:fib) do
    ~S"f = fn _f, n when n < 2 -> n; f, n -> f.(f, n - 1) + f.(f, n - 2) end; f.(f, 24)"
  end

  for {_, task, body} <- @programs do
    def source(unquote(task)), do: unquote(Macro.to_string(body))
  end

  defp fib(n) when n < 2, do: n
  defp fib(n), do: fib(n - 1) + fib(n - 2)
end
