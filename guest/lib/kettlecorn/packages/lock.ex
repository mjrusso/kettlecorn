defmodule Kettlecorn.Packages.Lock do
  @moduledoc false

  # The lock's Hex entries. The key is the application name, which differs from
  # the package name for a dependency declared with :hex.
  def packages(lock) do
    entries =
      case Code.string_to_quoted(lock, existing_atoms_only: false) do
        {:ok, quoted} -> literal(quoted)
        {:error, _} -> raise("mix.lock is not valid Elixir")
      end

    if !is_map(entries), do: raise("mix.lock must contain a map")

    for {app, entry} <- Enum.sort(entries),
        is_tuple(entry) and tuple_size(entry) > 0 and elem(entry, 0) == :hex do
      Map.put(package(entry), :app, to_string(app))
    end
  end

  defp package(entry) do
    case decode(entry) do
      {:ok, package} -> package
      {:error, message} -> raise message
    end
  end

  defp decode({:hex, name, version, _inner, _managers, deps, "hexpm", checksum})
       when is_atom(name) and is_binary(version) and is_list(deps) and is_binary(checksum) do
    if String.match?(checksum, ~r/\A[0-9a-f]{64}\z/) do
      {:ok,
       %{
         name: Atom.to_string(name),
         version: version,
         checksum: checksum,
         children:
           for({app, _requirement, _options} when is_atom(app) <- deps, do: to_string(app))
       }}
    else
      {:error, "mix.lock has an invalid checksum for #{name}"}
    end
  end

  defp decode({:hex, name, _version, _inner, _managers, _deps, repo, _checksum}),
    do:
      {:error, "#{inspect(name)} comes from repository #{inspect(repo)}; only hexpm is supported"}

  defp decode(entry) when is_tuple(entry) and tuple_size(entry) >= 2 and elem(entry, 0) == :hex,
    do:
      {:error,
       "#{inspect(elem(entry, 1))} has no outer checksum; run mix deps.get with a current Hex"}

  defp decode(_entry), do: {:error, "invalid Hex entry in mix.lock"}

  def matches?(entry, name, version, checksum) do
    match?({:ok, %{name: ^name, version: ^version, checksum: ^checksum}}, decode(entry))
  end

  def entry(package, version, inner, managers, dependencies, checksum) do
    {:hex, String.to_atom(package), version, inner, managers, dependencies, "hexpm", checksum}
  end

  defp literal({:%{}, _meta, pairs}),
    do: Map.new(pairs, fn {k, v} -> {literal(k), literal(v)} end)

  defp literal({:{}, _meta, items}), do: items |> Enum.map(&literal/1) |> List.to_tuple()
  defp literal({left, right}), do: {literal(left), literal(right)}
  defp literal(list) when is_list(list), do: Enum.map(list, &literal/1)
  defp literal(term) when is_atom(term) or is_binary(term) or is_number(term), do: term
  defp literal(_quoted), do: raise("mix.lock may contain only literal terms")
end
