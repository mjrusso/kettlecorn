defmodule Kettlecorn.Migration do
  @moduledoc false

  @sys_timeout 5_000

  @failed_key {__MODULE__, :failed}

  def run(names, affected, prepare, activate) do
    failed =
      @failed_key
      |> :persistent_term.get(%{})
      |> Map.filter(fn {name, {pid, _}} -> pid == registered_pid(name) end)

    {result, failed} =
      with :ok <- check_previous(names, failed),
           {:ok, migrating} <- processes(names, affected),
           {:ok, prepared} <- prepare.() do
        around(failed, migrating, fn -> activate.(prepared) end)
      else
        error -> {error, failed}
      end

    :persistent_term.put(@failed_key, failed)
    result
  end

  defp around(failed, processes, load) do
    case migrate(processes, load) do
      {{:installed, result}, not_resumed} ->
        {result, failed} = finish(result, not_resumed, failed, processes)
        {{:installed, result}, failed}

      {{:error, _} = error, not_resumed} ->
        finish(error, not_resumed, failed, processes)
    end
  end

  defp finish(result, not_resumed, failed, processes) do
    {resume_result(result, not_resumed), record_failures(failed, processes, result, not_resumed)}
  end

  defp migrate(processes, load) do
    case suspend(processes) do
      {:ok, suspended} ->
        result = with :ok <- load.(), do: {:installed, change_code(suspended)}
        settle(result, resume(suspended))

      {:error, name, not_resumed} ->
        {{:error, {:not_suspended, [name]}}, not_resumed}
    end
  end

  defp settle({:installed, changes}, names), do: {{:installed, migrated(changes)}, names}
  defp settle({:error, _} = error, names), do: {error, names}

  # A process can keep state for a module other than its callback module.
  # Read the callback module's vsn before loading the new code.
  defp processes(_names, []), do: {:ok, []}

  defp processes(names, _affected) do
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

  defp check_previous(names, failed) do
    blocked =
      for name <- Enum.uniq(names),
          {pid, reason} <- [failed[name]],
          is_pid(pid),
          do: {reason, name}

    case Enum.group_by(blocked, &elem(&1, 0), &elem(&1, 1)) do
      %{not_resumed: names} -> {:error, {:not_resumed, names}}
      %{code_change_failed: names} -> {:error, {:code_change_failed, names}}
      _ -> :ok
    end
  end

  defp record_failures(failed, migrating, result, not_resumed) do
    not_converted =
      case result do
        {:error, {:code_change_failed, names}} -> names
        _ -> []
      end

    Enum.reduce(migrating, failed, fn {name, pid, _module, _vsn}, failures ->
      cond do
        name in not_resumed -> Map.put(failures, name, {pid, :not_resumed})
        name in not_converted -> Map.put(failures, name, {pid, :code_change_failed})
        true -> failures
      end
    end)
  end

  defp resume_result(result, []), do: result
  defp resume_result(_result, names), do: {:error, {:not_resumed, names}}

  defp registered_pid(name) do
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
        pending = if result == :timeout, do: [entry | suspended], else: suspended
        {:error, name, resume(pending)}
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
