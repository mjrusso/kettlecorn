defmodule Kettlecorn.Reload do
  @moduledoc false

  def request(bundle, opts) do
    with {:ok, dir} <- Kettlecorn.Dir.resolve(bundle),
         {:ok, json} <- File.read(Path.join(dir, "kettlecorn.json")) do
      lib = Path.join(dir, "lib")

      applications =
        for app <- ls(lib), File.dir?(Path.join(lib, app)), into: %{} do
          {app, files(Path.join(lib, app))}
        end

      {:ok,
       {:reload,
        %{
          "kettlecorn" => json,
          "applications" => applications,
          "purge" => Atom.to_string(opts[:purge]),
          "code_change" => Enum.map(opts[:code_change], &Atom.to_string/1)
        }}}
    else
      _ -> {:error, "#{bundle} is not an application bundle"}
    end
  end

  defp ls(dir) do
    case File.ls(dir) do
      {:ok, names} -> Enum.sort(names)
      {:error, _} -> []
    end
  end

  defp files(dir) do
    for path <- Path.wildcard(Path.join(dir, "**"), match_dot: true),
        File.regular?(path),
        into: %{},
        do: {Path.relative_to(path, dir), File.read!(path)}
  end
end
