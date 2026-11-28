defmodule Kettlecorn.Reloader do
  @moduledoc false

  use GenServer

  alias Kettlecorn.Boot

  @name :kettlecorn_reloader
  @lib "/app/lib"
  @reloads "/app/reloads"
  @sys_timeout 5_000

  def start_link(_), do: GenServer.start_link(__MODULE__, nil, name: @name)

  # Each reload writes its applications to a new directory, /app/reloads/<id>/<app>,
  # loads their code from there, and deletes their previous directories. The id
  # is unique in the VM, so a restarted reloader never writes to a directory in
  # use. `dirs` maps each reloaded application to its directory; the others are
  # in /app/lib. `modules` maps each module of the reloaded applications to its
  # application and MD5. An unchanged module stays loaded from a deleted directory.
  @impl true
  def init(nil), do: {:ok, %{dirs: %{}, modules: %{}}}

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
      error -> {:reply, error, state}
    end
  end

  def handle_call(_request, _from, state), do: {:reply, failure("invalid_request"), state}

  # Replies to the resume requests sent after suspend requests that timed out.
  @impl true
  def handle_info(_message, state), do: {:noreply, state}

  # Replies carry only strings: the host knows no atoms of this guest's choosing.
  defp failure(reason, names \\ [])

  defp failure("not_written", message),
    do: {:error, %{"reason" => "not_written", "message" => message}}

  defp failure(reason, names),
    do: {:error, %{"reason" => reason, "names" => names}}

  defp compatible(json) do
    if Boot.compatible?(json), do: :ok, else: failure("incompatible_bundle")
  end

  defp parse(apps) do
    parsed =
      for {app, files} <- apps do
        valid =
          valid_name?(app) and is_map(files) and
            Enum.all?(files, fn {path, bytes} -> valid_path?(path) and is_binary(bytes) end)

        if valid, do: {app, files}, else: :error
      end

    if :error in parsed, do: failure("invalid_request"), else: {:ok, parsed}
  end

  defp names(names) do
    if Enum.all?(names, &valid_name?/1), do: :ok, else: failure("invalid_request")
  end

  defp valid_name?(name),
    do:
      is_binary(name) and name != "" and not String.contains?(name, ["/", "\0"]) and
        name not in [".", ".."]

  defp valid_path?(path) do
    is_binary(path) and not String.starts_with?(path, "/") and
      Enum.all?(String.split(path, "/"), &valid_name?/1)
  end

  # Checks the request and writes the new directories before it purges, suspends,
  # or loads anything, and deletes them if no code loads.
  defp reload(apps, purge, names, state) do
    dirs =
      Map.new(apps, fn {app, _files} -> {app, Map.get(state.dirs, app, Path.join(@lib, app))} end)

    new =
      for {app, files} <- apps,
          {path, bytes} <- files,
          module = module(path),
          module != nil,
          do: {module, app, path, bytes}

    new_modules = MapSet.new(new, &elem(&1, 0))

    modules =
      for {module, app, _path, bytes} <- new,
          {:ok, {^module, md5}} <- [:beam_lib.md5(bytes)],
          into: %{},
          do: {module, {app, md5}}

    changed =
      for {module, _app, _path, _bytes} = entry <- new,
          changed?(module, modules[module], state.modules),
          do: entry

    changed_modules = Enum.map(changed, &elem(&1, 0))

    removed =
      for {app, _files} <- apps,
          module <- modules_on_disk(dirs[app]),
          not MapSet.member?(new_modules, module),
          owner(module, dirs, state.modules) in [app, :none],
          do: module

    root = Path.join(@reloads, Integer.to_string(System.unique_integer([:positive])))
    staged = Map.new(apps, fn {app, _files} -> {app, Path.join(root, app)} end)

    with :ok <- owned(new, dirs, state.modules),
         {:ok, migrating} <- migrating(names, changed_modules),
         :ok <- write(apps, staged, root) do
      summary = %{
        "loaded" => Enum.map(changed_modules, &Atom.to_string/1),
        "removed" => Enum.map(removed, &Atom.to_string/1),
        "unchanged" => length(new) - length(changed)
      }

      case load(changed, removed, staged, purge, migrating, summary) do
        {:loaded, reply} ->
          state = %{
            dirs: Map.merge(state.dirs, staged),
            modules: state.modules |> Map.drop(removed) |> Map.merge(modules)
          }

          retire(Map.values(dirs))
          {:reply, reply, state}

        {:not_loaded, error} ->
          File.rm_rf(root)
          {:reply, error, state}
      end
    else
      error -> {:reply, error, state}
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

  defp load(changed, removed, staged, purge, migrating, summary) do
    with {:ok, prepared} <- prepare(changed, staged),
         :ok <- purge_old(Enum.map(changed, &elem(&1, 0)) ++ removed, purge),
         {:ok, suspended} <- suspend(migrating) do
      loaded =
        try do
          activate(prepared, staged, removed, suspended)
        catch
          kind, reason ->
            resume(suspended)
            :erlang.raise(kind, reason, __STACKTRACE__)
        end

      # A process left suspended is reported before any other failure.
      case {loaded, resume(suspended)} do
        {{:loaded, changes}, []} ->
          {:loaded, migrated(changes, summary)}

        {loaded, []} ->
          loaded

        {{status, _reply}, not_resumed} ->
          {status, failure("not_resumed", not_resumed)}
      end
    else
      error -> {:not_loaded, error}
    end
  end

  defp activate(prepared, staged, removed, suspended) do
    case finish(prepared) do
      :ok ->
        for {_app, dir} <- staged, do: :code.add_patha(String.to_charlist(Path.join(dir, "ebin")))
        delete(removed)
        {:loaded, change_code(suspended)}

      error ->
        {:not_loaded, error}
    end
  end

  # A module in the bundle must be new to the VM or belong to one of the bundle's
  # applications.
  defp owned(new, dirs, modules) do
    counts = Enum.frequencies_by(new, &elem(&1, 0))

    conflicts =
      for {module, _app, _path, _bytes} <- new,
          counts[module] > 1 or owner(module, dirs, modules) == :other,
          uniq: true,
          do: Atom.to_string(module)

    if conflicts == [], do: :ok, else: failure("module_conflict", conflicts)
  end

  # The bundle's application that `module` belongs to: by an earlier reload, or by
  # being loaded from, or found in, its directory. :none if the VM has no such
  # module, and :other if it belongs to an application the bundle omits, to the
  # runtime, or to no application.
  defp owner(module, dirs, modules) do
    case {modules[module], :code.which(module)} do
      {{app, _md5}, _path} ->
        if Map.has_key?(dirs, app), do: app, else: :other

      {nil, :non_existing} ->
        :none

      {nil, [_ | _] = path} ->
        loaded_from(path |> List.to_string() |> Path.dirname(), dirs)

      {nil, _other} ->
        :other
    end
  end

  defp loaded_from(ebin, dirs) do
    Enum.find_value(dirs, :other, fn {app, dir} -> if Path.join(dir, "ebin") == ebin, do: app end)
  end

  defp delete(modules) do
    for module <- modules do
      :code.delete(module)
      :code.soft_purge(module)
    end

    :ok
  end

  # Every named process is migrated when any module changes: a process can keep
  # its state for a module other than its callback module, as OTP's release
  # handler allows. The version passed to code_change/3 is the callback module's
  # vsn attribute, read before the new code loads.
  defp migrating(_names, []), do: {:ok, []}

  defp migrating(names, _changed) do
    found = for name <- Enum.uniq(names), do: {name, whereis(name)}

    case for({name, nil} <- found, do: name) do
      [] ->
        migrating =
          for {name, pid} <- found,
              {module, _function, _arity} = :proc_lib.translate_initial_call(pid),
              do: {name, pid, module, vsn(module)}

        {:ok, migrating}

      missing ->
        failure("no_process", missing)
    end
  end

  defp whereis(name) do
    Process.whereis(String.to_existing_atom(name))
  rescue
    ArgumentError -> nil
  end

  defp vsn(module) do
    case Keyword.get(module.module_info(:attributes), :vsn) do
      [vsn] -> vsn
      _ -> :undefined
    end
  end

  defp suspend(migrating, suspended \\ [])
  defp suspend([], suspended), do: {:ok, Enum.reverse(suspended)}

  defp suspend([{name, pid, _module, _vsn} = entry | rest], suspended) do
    case sys(:suspend, [pid, @sys_timeout]) do
      :ok ->
        suspend(rest, [entry | suspended])

      result ->
        # A suspend request that timed out can still suspend the process later.
        # A resume request sent after it, from this process, is handled after it.
        if result == :timeout, do: send(pid, {:system, {self(), make_ref()}, :resume})

        case resume(suspended) do
          [] -> failure("not_suspended", [name])
          not_resumed -> failure("not_resumed", not_resumed)
        end
    end
  end

  defp resume(suspended) do
    for {name, pid, _module, _vsn} <- suspended,
        sys(:resume, [pid, @sys_timeout]) != :ok,
        do: name
  end

  # Sends each process its code change as :sys.change_code/5 does, and waits for
  # the reply. A process replies to a change whose wait timed out before it
  # replies to the resume sent after it, so once it resumes the outcome is known.
  defp change_code(suspended) do
    for {name, pid, module, vsn} <- suspended do
      ref = make_ref()
      send(pid, {:system, {self(), ref}, {:change_code, module, vsn, []}})
      {name, ref, reply(ref, @sys_timeout)}
    end
  end

  defp migrated(changes, summary) do
    failed =
      for {name, ref, reply} <- changes,
          settled(ref, reply) != :ok,
          do: name

    if failed == [],
      do: {:ok, Map.put(summary, "migrated", for({name, _, _} <- changes, do: name))},
      else: failure("code_change_failed", failed)
  end

  defp settled(ref, :pending), do: reply(ref, 0)
  defp settled(_ref, reply), do: reply

  defp reply(ref, timeout) do
    receive do
      {^ref, reply} -> reply
    after
      timeout -> :pending
    end
  end

  defp sys(function, args) do
    if apply(:sys, function, args) == :ok, do: :ok, else: :error
  catch
    :exit, {:timeout, _} -> :timeout
    :exit, _ -> :error
  end

  defp module(path) do
    with ["ebin", file] <- String.split(path, "/"),
         ".beam" <- Path.extname(file) do
      file |> Path.rootname() |> String.to_atom()
    else
      _ -> nil
    end
  end

  # module_info(:md5) is undefined in this guest. A module loaded at boot is
  # compared with the file it was loaded from, which stays until a reload of its
  # application records the MD5s of that application's modules.
  defp changed?(_module, nil, _modules), do: true

  defp changed?(module, {_app, md5}, modules) do
    case {:code.is_loaded(module), modules[module]} do
      {{:file, _path}, {_app, loaded}} -> md5 != loaded
      {{:file, path}, nil} when is_list(path) -> md5 != file_md5(module, path)
      _ -> true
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
      busy -> failure("old_code_in_use", Enum.map(busy, &Atom.to_string/1))
    end
  end

  defp purge_old(modules, "hard") do
    Enum.each(modules, &:code.purge/1)
  end

  defp prepare(changed, staged) do
    entries =
      for {module, app, path, bytes} <- changed,
          do: {module, String.to_charlist(Path.join(staged[app], path)), bytes}

    case :code.prepare_loading(entries) do
      {:ok, prepared} -> {:ok, prepared}
      {:error, errors} -> failure("invalid_modules", for({m, _} <- errors, do: Atom.to_string(m)))
    end
  end

  defp finish(prepared) do
    case :code.finish_loading(prepared) do
      :ok -> :ok
      {:error, errors} -> failure("not_loaded", for({m, _} <- errors, do: Atom.to_string(m)))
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
      failure("not_written", Exception.message(error))
  end
end
