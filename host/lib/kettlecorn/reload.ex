defmodule Kettlecorn.Reload do
  @moduledoc false
  # Reads a bundle's application files for Kettlecorn.reload/3 and decodes the
  # guest's reply, whose names stay strings.

  @reasons %{
    "old_code_in_use" => :old_code_in_use,
    "incompatible_bundle" => :incompatible_bundle,
    "invalid_modules" => :invalid_modules,
    "module_conflict" => :module_conflict,
    "not_written" => :not_written,
    "not_loaded" => :not_loaded,
    "not_resumed" => :not_resumed,
    "no_process" => :no_process,
    "not_suspended" => :not_suspended,
    "code_change_failed" => :code_change_failed,
    "invalid_request" => :invalid_request
  }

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

  def decode(
        {:ok,
         {:ok,
          %{
            "loaded" => loaded,
            "removed" => removed,
            "unchanged" => unchanged,
            "migrated" => migrated
          }}} = reply
      )
      when is_list(loaded) and is_list(removed) and is_integer(unchanged) and is_list(migrated) do
    if Enum.all?(loaded ++ removed ++ migrated, &is_binary/1),
      do: {:ok, %{loaded: loaded, removed: removed, unchanged: unchanged, migrated: migrated}},
      else: {:error, {:bad_reply, reply}}
  end

  def decode({:ok, {:error, %{"reason" => reason, "names" => names}}})
      when is_map_key(@reasons, reason) and is_list(names) do
    case @reasons[reason] do
      reason when names == [] -> {:error, reason}
      reason -> {:error, {reason, names}}
    end
  end

  def decode({:ok, other}), do: {:error, {:bad_reply, other}}
  def decode({:error, _} = error), do: error
end
