defmodule Kettlecorn.Reloader do
  @moduledoc false

  use GenServer

  alias Kettlecorn.{Boot, Migration}

  @name :kettlecorn_reloader
  @reloads "/app/reloads"
  @state_key {__MODULE__, :loaded_code}

  def start_link(_), do: GenServer.start_link(__MODULE__, nil, name: @name)

  @impl true
  def init(nil) do
    remove_orphans()

    libraries = File.read!("/runtime-libraries") |> String.split()
    protected = MapSet.difference(MapSet.new(File.ls!("/lib")), MapSet.new(libraries))
    {:ok, protected}
  end

  @impl true
  def handle_call(
        {:reload,
         %{
           "kettlecorn" => json,
           "applications" => apps,
           "purge" => purge,
           "code_change" => names
         }},
        _from,
        protected
      )
      when is_binary(json) and is_map(apps) and purge in ["soft", "hard"] and is_list(names) do
    state = :persistent_term.get(@state_key, %{fingerprints: %{}, failed: %{}})

    result =
      with :ok <- compatible(json),
           {:ok, apps} <- parse(apps),
           :ok <- names(names),
           {:ok, plan} <- plan(snapshot(apps), protected, state.fingerprints),
           {:ok, staged} <- stage(apps) do
        guarded(fn -> commit(plan, staged, names, purge, state) end)
      end

    {:reply, reply(result), protected}
  end

  def handle_call(_request, _from, protected),
    do: {:reply, failure(:invalid_request, []), protected}

  # A late system reply can arrive after a migration times out.
  @impl true
  def handle_info(_message, protected), do: {:noreply, protected}

  defp reply({:error, {:not_written, message}}),
    do: {:error, %{"reason" => "not_written", "message" => message}}

  defp reply({:error, {reason, detail}}), do: failure(reason, detail)
  defp reply({:ok, _} = ok), do: ok

  defp failure(:protected_application, names), do: failure(:module_conflict, names)

  defp failure(reason, names),
    do: {:error, %{"reason" => Atom.to_string(reason), "names" => names}}

  defp compatible(json) do
    if Boot.compatible?(json), do: :ok, else: {:error, {:incompatible_bundle, []}}
  end

  defp parse(apps) when map_size(apps) == 0, do: {:error, {:invalid_request, []}}

  defp parse(apps) do
    parsed =
      for {app, files} <- apps do
        valid =
          is_binary(app) and Regex.match?(~r/\A[A-Za-z0-9_-]{1,128}\z/, app) and is_map(files) and
            is_binary(files["ebin/#{app}.app"]) and
            Enum.all?(files, fn {path, bytes} -> valid_path?(path) and is_binary(bytes) end)

        if valid, do: {app, files}, else: :error
      end

    if :error in parsed, do: {:error, {:invalid_request, []}}, else: {:ok, parsed}
  end

  defp names(names) do
    if Enum.all?(names, &valid_name?/1), do: :ok, else: {:error, {:invalid_request, []}}
  end

  defp valid_name?(name),
    do:
      is_binary(name) and String.valid?(name) and name != "" and
        not String.contains?(name, ["/", "\\", "\0"]) and
        name not in [".", ".."]

  defp valid_path?(path) do
    is_binary(path) and byte_size(path) <= 1024 and safe_components?(String.split(path, "/"))
  end

  defp safe_components?(parts),
    do: Enum.count_until(parts, 33) <= 32 and Enum.all?(parts, &valid_name?/1)

  defp snapshot(apps) do
    replacing = MapSet.new(apps, &elem(&1, 0))
    previous = Map.take(active_directories(), MapSet.to_list(replacing))
    entries = module_entries(apps)
    loaded = Map.new(:code.all_loaded())

    on_disk =
      for {app, dirs} <- previous, dir <- dirs, module <- modules_on_disk(dir), do: {module, app}

    %{
      replacing: replacing,
      previous: previous,
      entries: entries,
      loaded: loaded,
      on_disk: on_disk
    }
  end

  defp plan(code, protected, fingerprints) do
    with :ok <- replaceable(code.replacing, protected),
         :ok <- owned(code.entries, code.replacing, code.loaded) do
      changed = Enum.reject(code.entries, &unchanged?(&1, code.loaded, fingerprints))

      {:ok,
       %{
         changed: changed,
         unchanged: length(code.entries) - length(changed),
         removed: removed_modules(code),
         previous: code.previous |> Map.values() |> List.flatten()
       }}
    end
  end

  defp replaceable(replacing, protected) do
    case MapSet.intersection(replacing, protected) |> Enum.sort() do
      [] -> :ok
      apps -> {:error, {:protected_application, apps}}
    end
  end

  defp module_entries(apps) do
    for {app, files} <- apps,
        {path, bytes} <- files,
        module = module(path),
        module != nil do
      %{
        module: module,
        app: app,
        path: path,
        bytes: bytes,
        fingerprint: :crypto.hash(:sha256, bytes)
      }
    end
  end

  defp stage(apps) do
    root = Path.join(@reloads, Integer.to_string(System.unique_integer([:positive])))
    dirs = Map.new(apps, fn {app, _files} -> {app, Path.join(root, app)} end)
    with :ok <- write(apps, dirs, root), do: {:ok, %{root: root, dirs: dirs}}
  end

  defp commit(plan, staged, names, purge, state) do
    {migration, failed} = Migration.prepare(state.failed, names, plan.changed)

    {installation, failed} =
      with {:ok, processes} <- migration,
           {:ok, prepared} <- prepare(plan.changed, staged.dirs),
           :ok <- purge_old(Enum.map(plan.changed, & &1.module) ++ plan.removed, purge) do
        Migration.around(failed, processes, fn -> activate(prepared, staged.dirs, plan) end)
      else
        error -> {error, failed}
      end

    {result, fingerprints} =
      case installation do
        {:installed, migration} ->
          retire(plan.previous)
          {summary_reply(migration, plan), remember(plan, staged.dirs, state.fingerprints)}

        {:error, _} = error ->
          File.rm_rf(staged.root)
          {error, state.fingerprints}
      end

    :persistent_term.put(@state_key, %{fingerprints: fingerprints, failed: failed})
    result
  end

  defp guarded(reload) do
    reloader = self()

    # The reloader can die while processes are suspended. Its replacement
    # has no record of which processes to resume.
    guard =
      spawn(fn ->
        ref = Process.monitor(reloader)

        receive do
          {^reloader, :complete} -> :ok
          {:DOWN, ^ref, :process, ^reloader, _} -> :erlang.halt(1)
        end
      end)

    result = reload.()
    send(guard, {reloader, :complete})
    result
  end

  defp remember(plan, dirs, fingerprints) do
    Enum.reduce(plan.changed, Map.drop(fingerprints, plan.removed), fn entry, acc ->
      Map.put(acc, entry.module, {beam_origin(entry, dirs), entry.fingerprint})
    end)
  end

  defp removed_modules(code) do
    requested = MapSet.new(code.entries, & &1.module)

    on_disk =
      for {module, app} <- code.on_disk,
          loaded_owner(code.loaded, module) in [app, :none],
          do: module

    loaded =
      for {module, path} <- code.loaded,
          MapSet.member?(code.replacing, loaded_app(path)),
          do: module

    (on_disk ++ loaded)
    |> Enum.uniq()
    |> Enum.reject(&MapSet.member?(requested, &1))
  end

  defp summary_reply({:ok, names}, plan) do
    {:ok,
     %{
       "loaded" => Enum.map(plan.changed, &Atom.to_string(&1.module)),
       "removed" => Enum.map(plan.removed, &Atom.to_string/1),
       "unchanged" => plan.unchanged,
       "migrated" => names
     }}
  end

  defp summary_reply({:error, _} = error, _plan), do: error

  defp active_directories do
    Enum.reduce(Enum.reverse(:code.get_path()), %{}, fn path, dirs ->
      path = List.to_string(path)

      case app_of(path) do
        :other -> dirs
        app -> Map.update(dirs, app, [Path.dirname(path)], &[Path.dirname(path) | &1])
      end
    end)
  end

  defp remove_orphans do
    active =
      active_directories()
      |> Map.values()
      |> List.flatten()
      |> MapSet.new(&Path.dirname/1)

    case File.ls(@reloads) do
      {:ok, generations} ->
        for name <- generations,
            root = Path.join(@reloads, name),
            File.dir?(root),
            not MapSet.member?(active, root),
            do: File.rm_rf(root)

      {:error, _} ->
        :ok
    end
  end

  defp retire(dirs) do
    for dir <- dirs do
      File.rm_rf(dir)
      generation = Path.dirname(dir)
      if Path.dirname(generation) == @reloads, do: File.rmdir(generation)
    end
  end

  defp activate(prepared, staged, plan) do
    with :ok <- finish(prepared) do
      old_paths = Enum.map(plan.previous, &ebin/1)
      new_paths = Enum.map(Map.values(staged), &ebin/1) ++ (:code.get_path() -- old_paths)

      # The VM cannot recover the previous module group after finish_loading.
      if :code.set_path(new_paths) != true, do: :erlang.halt(1)

      delete(plan.removed)
    end
  end

  defp ebin(dir), do: String.to_charlist(Path.join(dir, "ebin"))

  defp owned(new, apps, loaded) do
    counts = Enum.frequencies_by(new, & &1.module)

    conflicts =
      for %{module: module} <- new,
          counts[module] > 1 or not allowed?(loaded_owner(loaded, module), apps),
          uniq: true,
          do: Atom.to_string(module)

    if conflicts == [], do: :ok, else: {:error, {:module_conflict, conflicts}}
  end

  defp allowed?(:none, _apps), do: true
  defp allowed?(app, apps), do: MapSet.member?(apps, app)

  defp loaded_owner(loaded, module) do
    case Map.fetch(loaded, module) do
      {:ok, path} -> loaded_app(path)
      :error -> owner(module)
    end
  end

  defp owner(module) do
    case :code.which(module) do
      :non_existing -> :none
      [_ | _] = path -> loaded_app(path)
      _ -> :other
    end
  end

  defp loaded_app(path) when is_list(path),
    do: path |> List.to_string() |> Path.dirname() |> app_of()

  defp loaded_app(_path), do: :other

  defp app_of(path) do
    case Path.split(path) do
      ["/", "app", "lib", app, "ebin"] -> app
      ["/", "app", "reloads", _id, app, "ebin"] -> app
      _ -> :other
    end
  end

  defp delete(modules) do
    for module <- modules do
      :code.delete(module)
      :code.soft_purge(module)
    end

    :ok
  end

  defp module(path) do
    with ["ebin", file] <- String.split(path, "/"),
         ".beam" <- Path.extname(file) do
      file |> Path.rootname() |> String.to_atom()
    else
      _ -> nil
    end
  end

  # :beam_lib.md5 omits attributes such as vsn. Hash the full BEAM instead.
  defp unchanged?(%{module: module, app: app, fingerprint: fingerprint}, loaded, fingerprints) do
    origin = loaded[module]
    fingerprints[module] == {origin, fingerprint} and loaded_app(origin) == app
  end

  defp modules_on_disk(dir) do
    case File.ls(Path.join(dir, "ebin")) do
      {:ok, files} ->
        for file <- files, module = module("ebin/" <> file), module != nil, do: module

      {:error, _} ->
        []
    end
  end

  # A module can have one current and one old version. Loading another version
  # needs the old one gone: soft purging leaves processes running it alone and
  # fails instead; hard purging kills them.
  defp purge_old(modules, "soft") do
    case Enum.reject(modules, &:code.soft_purge/1) do
      [] -> :ok
      busy -> {:error, {:old_code_in_use, Enum.map(busy, &Atom.to_string/1)}}
    end
  end

  defp purge_old(modules, "hard") do
    Enum.each(modules, &:code.purge/1)
  end

  defp prepare(changed, staged) do
    entries =
      for entry <- changed, do: {entry.module, beam_origin(entry, staged), entry.bytes}

    case :code.prepare_loading(entries) do
      {:ok, prepared} ->
        {:ok, prepared}

      {:error, errors} ->
        {:error, {:invalid_modules, for({m, _} <- errors, do: Atom.to_string(m))}}
    end
  end

  defp beam_origin(entry, dirs), do: String.to_charlist(Path.join(dirs[entry.app], entry.path))

  defp finish(prepared) do
    case :code.finish_loading(prepared) do
      :ok -> :ok
      {:error, errors} -> {:error, {:not_loaded, for({m, _} <- errors, do: Atom.to_string(m))}}
    end
  end

  defp write(apps, staged, root) do
    for {app, files} <- apps, {path, bytes} <- files do
      target = Path.join(staged[app], path)
      File.mkdir_p!(Path.dirname(target))
      File.write!(target, bytes)
    end

    :ok
  rescue
    error in File.Error ->
      File.rm_rf(root)
      {:error, {:not_written, Exception.message(error)}}
  end
end
