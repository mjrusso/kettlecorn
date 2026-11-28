defmodule Kettlecorn.Migration do
  @moduledoc false

  @sys_timeout 5_000

  def around(processes, load) do
    case suspend(processes) do
      {:ok, suspended} ->
        result =
          try do
            with :ok <- load.(), do: {:loaded, change_code(suspended)}
          catch
            kind, reason -> {:raised, kind, reason, __STACKTRACE__}
          end

        settle(result, resume(suspended))

      {:error, name, not_resumed} ->
        {:not_loaded, {:error, {:not_suspended, [name]}}, not_resumed}
    end
  end

  defp settle({:raised, kind, reason, stacktrace}, _names),
    do: :erlang.raise(kind, reason, stacktrace)

  defp settle({:loaded, changes}, names), do: {:loaded, migrated(changes), names}
  defp settle({:error, _} = error, names), do: {:not_loaded, error, names}

  # Migrate every named process when any module changes. Its state can depend
  # on other modules. Read the callback module's vsn before loading the new code.
  def processes(_names, []), do: {:ok, []}

  def processes(names, _changed) do
    found = for name <- Enum.uniq(names), do: {name, registered_pid(name)}

    case for({name, nil} <- found, do: name) do
      [] ->
        migrating =
          for {name, pid} <- found,
              {module, _function, _arity} = :proc_lib.translate_initial_call(pid),
              do: {name, pid, module, vsn(module)}

        {:ok, migrating}

      missing ->
        {:error, {:no_process, missing}}
    end
  end

  def registered_pid(name) do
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
        # The suspend request stays queued after a timeout. Send the resume
        # from the same process so it follows the suspend.
        if result == :timeout, do: send(pid, {:system, {self(), make_ref()}, :resume})

        {:error, name, resume(suspended)}
    end
  end

  defp resume(suspended) do
    for {name, pid, _module, _vsn} <- suspended,
        sys(:resume, [pid, @sys_timeout]) != :ok,
        do: name
  end

  # Keep the reply reference after a timeout. A process replies to the change
  # before it acknowledges the resume, so we can check the result again then.
  defp change_code(suspended) do
    for {name, pid, module, vsn} <- suspended do
      ref = make_ref()
      send(pid, {:system, {self(), ref}, {:change_code, module, vsn, []}})
      {name, ref, reply(ref, @sys_timeout)}
    end
  end

  defp migrated(changes) do
    failed =
      for {name, ref, reply} <- changes,
          settled(ref, reply) != :ok,
          do: name

    if failed == [],
      do: {:ok, for({name, _, _} <- changes, do: name)},
      else: {:error, {:code_change_failed, failed}}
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
end
