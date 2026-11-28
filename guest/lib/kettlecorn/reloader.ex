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
    {:ok, :persistent_term.get(@state_key, %{fingerprints: %{}, failed: %{}})}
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
        state
      )
      when is_binary(json) and is_map(apps) and purge in ["soft", "hard"] and is_list(names) do
    with :ok <- compatible(json),
         {:ok, apps} <- parse(apps),
         :ok <- names(names) do
      reload(apps, purge, names, state)
    else
      error -> {:reply, reply(error), state}
    end
  end

  def handle_call(_request, _from, state), do: {:reply, failure(:invalid_request, []), state}

  # Replies to the resume requests sent after suspend requests that timed out.
  @impl true
  def handle_info(_message, state), do: {:noreply, state}

  defp reply({:error, {reason, detail}}), do: failure(reason, detail)
  defp reply({:ok, _} = ok), do: ok

  defp failure(:not_written, message),
    do: {:error, %{"reason" => "not_written", "message" => message}}

  defp failure(reason, names),
    do: {:error, %{"reason" => Atom.to_string(reason), "names" => names}}

  defp compatible(json) do
    if Boot.compatible?(json), do: :ok, else: {:error, {:incompatible_bundle, []}}
  end

  defp parse(apps) do
    parsed =
      for {app, files} <- apps do
        valid =
          valid_name?(app) and is_map(files) and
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
      is_binary(name) and name != "" and not String.contains?(name, ["/", "\0"]) and
        name not in [".", ".."]

  defp valid_path?(path) do
    is_binary(path) and not String.starts_with?(path, "/") and
      Enum.all?(String.split(path, "/"), &valid_name?/1)
  end

  defp reload(apps, purge, names, state) do
    replacing = MapSet.new(apps, &elem(&1, 0))
    previous = Map.take(active_directories(), MapSet.to_list(replacing))
    entries = module_entries(apps)

    with :ok <- owned(entries, replacing),
         :ok <- valid_modules(entries) do
      removed = removed_modules(entries, replacing, previous)
      load_bundle(apps, entries, {previous, removed}, purge, names, state)
    else
      error -> {:reply, reply(error), state}
    end
  end

  defp module_entries(apps) do
    for {app, files} <- apps,
        {path, bytes} <- files,
        module = module(path),
        module != nil do
      {module, app, path, bytes, file_md5(module, bytes)}
    end
  end

  defp valid_modules(entries) do
    case for({module, _app, _path, _bytes, nil} <- entries, do: Atom.to_string(module)) do
      [] -> :ok
      names -> {:error, {:invalid_modules, names}}
    end
  end

  defp load_bundle(apps, entries, {previous, removed}, purge, names, state) do
    changed = Enum.filter(entries, &changed?(&1, state.fingerprints))
    changed_modules = Enum.map(changed, &elem(&1, 0))
    root = Path.join(@reloads, Integer.to_string(System.unique_integer([:positive])))
    staged = Map.new(apps, fn {app, _files} -> {app, Path.join(root, app)} end)

    with :ok <- previous_migration(names, state.failed),
         {:ok, migrating} <- Migration.processes(names, changed_modules),
         :ok <- write(apps, staged, root) do
      summary = %{
        "loaded" => Enum.map(changed_modules, &Atom.to_string/1),
        "removed" => Enum.map(removed, &Atom.to_string/1),
        "unchanged" => length(entries) - length(changed)
      }

      guarded(fn ->
        outcome = load(changed, removed, staged, purge, migrating)
        files = {root, previous, entries, removed}
        finish_reload(outcome, files, summary, migrating, state)
      end)
    else
      error -> {:reply, reply(error), state}
    end
  end

  defp finish_reload(
         {status, migration, not_resumed},
         {root, previous, entries, removed},
         summary,
         migrating,
         state
       ) do
    {fingerprints, result} =
      case status do
        :loaded ->
          retire(previous |> Map.values() |> List.flatten())
          {remember(entries, removed, state.fingerprints), summary_reply(migration, summary)}

        :not_loaded ->
          File.rm_rf(root)
          {state.fingerprints, migration}
      end

    failed = migration_failures(state.failed, migrating, migration, not_resumed)
    state = %{fingerprints: fingerprints, failed: failed}
    :persistent_term.put(@state_key, state)
    {:reply, migration_reply(result, not_resumed), state}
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

  defp previous_migration(names, failed) do
    blocked =
      for name <- Enum.uniq(names),
          {pid, reason} <- [failed[name]],
          pid == Migration.registered_pid(name),
          do: {reason, name}

    case Enum.group_by(blocked, &elem(&1, 0), &elem(&1, 1)) do
      %{not_resumed: names} -> {:error, {:not_resumed, names}}
      %{code_change_failed: names} -> {:error, {:code_change_failed, names}}
      _ -> :ok
    end
  end

  defp migration_failures(failed, migrating, result, not_resumed) do
    not_converted =
      case result do
        {:error, {:code_change_failed, names}} -> names
        _ -> []
      end

    failed = Map.filter(failed, fn {name, {pid, _}} -> pid == Migration.registered_pid(name) end)

    Enum.reduce(migrating, failed, fn {name, pid, _module, _vsn}, failures ->
      cond do
        name in not_resumed -> Map.put(failures, name, {pid, :not_resumed})
        name in not_converted -> Map.put(failures, name, {pid, :code_change_failed})
        true -> failures
      end
    end)
  end

  defp remember(entries, removed, state) do
    Enum.reduce(entries, Map.drop(state, removed), fn {module, app, _path, _bytes, md5}, acc ->
      Map.put(acc, module, {app, md5})
    end)
  end

  defp removed_modules(entries, replacing, previous) do
    requested = MapSet.new(entries, &elem(&1, 0))

    on_disk =
      for {app, dirs} <- previous,
          dir <- dirs,
          module <- modules_on_disk(dir),
          not MapSet.member?(requested, module),
          owner(module) in [app, :none],
          do: module

    loaded =
      for {module, path} <- :code.all_loaded(),
          not MapSet.member?(requested, module),
          MapSet.member?(replacing, loaded_app(path)),
          do: module

    Enum.uniq(on_disk ++ loaded)
  end

  defp summary_reply({:ok, names}, summary), do: {:ok, Map.put(summary, "migrated", names)}
  defp summary_reply({:error, _} = error, _summary), do: error

  defp migration_reply(result, []), do: reply(result)
  defp migration_reply(_result, names), do: failure(:not_resumed, names)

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
      :code.del_path(String.to_charlist(Path.join(dir, "ebin")))
      File.rm_rf(dir)
      generation = Path.dirname(dir)
      if Path.dirname(generation) == @reloads, do: File.rmdir(generation)
    end
  end

  defp load(changed, removed, staged, purge, migrating) do
    with {:ok, prepared} <- prepare(changed, staged),
         :ok <- purge_old(Enum.map(changed, &elem(&1, 0)) ++ removed, purge) do
      Migration.around(migrating, fn -> activate(prepared, staged, removed) end)
    else
      error -> {:not_loaded, error, []}
    end
  end

  defp activate(prepared, staged, removed) do
    with :ok <- finish(prepared) do
      for {_app, dir} <- staged, do: :code.add_patha(String.to_charlist(Path.join(dir, "ebin")))
      delete(removed)
    end
  end

  defp owned(new, apps) do
    counts = Enum.frequencies_by(new, &elem(&1, 0))

    conflicts =
      for {module, _app, _path, _bytes, _md5} <- new,
          counts[module] > 1 or not allowed?(owner(module), apps),
          uniq: true,
          do: Atom.to_string(module)

    if conflicts == [], do: :ok, else: {:error, {:module_conflict, conflicts}}
  end

  defp allowed?(:none, _apps), do: true
  defp allowed?(app, apps), do: MapSet.member?(apps, app)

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

  # The VM returns :undefined for module_info(:md5), and the file on
  # disk can change independently of the loaded code.
  defp changed?({module, app, _path, _bytes, md5}, fingerprints) do
    case {:code.is_loaded(module), fingerprints[module]} do
      {{:file, loaded_path}, {^app, ^md5}} ->
        loaded_app(loaded_path) != app

      _ ->
        true
    end
  end

  defp file_md5(module, path) do
    case :beam_lib.md5(path) do
      {:ok, {^module, md5}} -> md5
      _ -> nil
    end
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
      for {module, app, path, bytes, _md5} <- changed,
          do: {module, String.to_charlist(Path.join(staged[app], path)), bytes}

    case :code.prepare_loading(entries) do
      {:ok, prepared} ->
        {:ok, prepared}

      {:error, errors} ->
        {:error, {:invalid_modules, for({m, _} <- errors, do: Atom.to_string(m))}}
    end
  end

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
