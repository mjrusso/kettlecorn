defmodule Kettlecorn.Packages do
  @moduledoc false
  # Lists the Hex packages a Mix lock pins, or downloads them. The lock is
  # untrusted: it is parsed as literal data and never evaluated, and this guest
  # runs no package code.

  @workspace "/packages"
  @output @workspace <> "/output"
  @repository "https://repo.hex.pm/tarballs/"

  def run do
    {:ok, _apps} = Application.ensure_all_started(:elixir)
    request = @workspace |> Path.join("request.json") |> File.read!() |> JSON.decode!()

    report =
      try do
        case request do
          %{"action" => "plan"} -> plan(File.read!(Path.join(@workspace, "mix.lock")))
          %{"action" => "download", "packages" => packages} -> download(packages)
        end
      catch
        :throw, {:invalid, message} -> %{ok: false, error: message}
      end

    File.write!(Path.join(@workspace, "report.json"), JSON.encode!(report))
    :erlang.halt()
  end

  defp plan(lock) do
    entries =
      case Code.string_to_quoted(lock, existing_atoms_only: false) do
        {:ok, quoted} -> literal(quoted)
        {:error, _} -> throw({:invalid, "mix.lock is not valid Elixir"})
      end

    if !is_map(entries), do: throw({:invalid, "mix.lock must contain a map"})

    # The key is the application name, which differs from the package name for
    # a dependency declared with :hex.
    packages =
      for {app, entry} <- Enum.sort(entries),
          is_tuple(entry) and tuple_size(entry) > 0 and elem(entry, 0) == :hex do
        Map.put(package(entry), :app, to_string(app))
      end

    %{ok: true, packages: packages}
  end

  defp package({:hex, name, version, _inner, _managers, _deps, "hexpm", checksum})
       when is_atom(name) and is_binary(version) and is_binary(checksum) do
    if !String.match?(checksum, ~r/\A[0-9a-f]{64}\z/),
      do: throw({:invalid, "mix.lock has an invalid checksum for #{name}"})

    %{name: Atom.to_string(name), version: version, checksum: checksum}
  end

  defp package({:hex, name, _version, _inner, _managers, _deps, repo, _checksum}),
    do:
      throw(
        {:invalid,
         "#{inspect(name)} comes from repository #{inspect(repo)}; only hexpm is supported"}
      )

  defp package(entry) when is_tuple(entry) and elem(entry, 0) == :hex,
    do:
      throw(
        {:invalid,
         "#{inspect(elem(entry, 1))} has no outer checksum; run mix deps.get with a current Hex"}
      )

  defp download(packages) do
    File.mkdir_p!(@output)

    for %{"name" => name, "version" => version, "checksum" => checksum} <- packages do
      tarball = fetch(name, version)

      if Base.encode16(:crypto.hash(:sha256, tarball), case: :lower) != checksum,
        do: throw({:invalid, "#{name} #{version} does not match its checksum in mix.lock"})

      File.write!(Path.join(@output, checksum <> ".tar"), tarball)
    end

    %{ok: true}
  end

  defp fetch(name, version) do
    url = @repository <> URI.encode("#{name}-#{version}.tar")

    case Kettlecorn.HTTP.request(:get, url, receive_timeout: 60_000) do
      {:ok, %{status: 200, body: body}} -> body
      {:ok, %{status: status}} -> throw({:invalid, "#{url} returned HTTP #{status}"})
      {:error, reason} -> throw({:invalid, "cannot download #{url}: #{inspect(reason)}"})
    end
  end

  defp literal({:%{}, _meta, pairs}),
    do: Map.new(pairs, fn {k, v} -> {literal(k), literal(v)} end)

  defp literal({:{}, _meta, items}), do: items |> Enum.map(&literal/1) |> List.to_tuple()
  defp literal({left, right}), do: {literal(left), literal(right)}
  defp literal(list) when is_list(list), do: Enum.map(list, &literal/1)
  defp literal(term) when is_atom(term) or is_binary(term) or is_number(term), do: term
  defp literal(_quoted), do: throw({:invalid, "mix.lock may contain only literal terms"})
end
