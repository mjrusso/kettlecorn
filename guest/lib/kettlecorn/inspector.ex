defmodule Kettlecorn.Inspector do
  @moduledoc false
  # Inspect the stripped BEAMs without loading them. The launcher publishes
  # these same files with the report.

  @workspace "/inspect"
  @input @workspace <> "/input"
  @output @workspace <> "/output"
  @flagged [:apply, :apply_last, :send, :loop_rec, :wait, :wait_timeout]

  def run do
    {:ok, _apps} = Application.ensure_all_started(:elixir)

    results =
      for app <- @input |> File.ls!() |> Enum.sort() do
        File.mkdir_p!(Path.join(@output, app))
        files = @input |> Path.join(app) |> File.ls!() |> Enum.sort()
        {app, Enum.map(files, &inspect_file(app, &1))}
      end

    report = %{
      applications:
        for({app, results} <- results, do: %{application: app, modules: oks(results)}),
      errors: for({_app, results} <- results, {:error, error} <- results, do: error)
    }

    File.write!(Path.join(@workspace, "report.json"), JSON.encode!(report))
    :erlang.halt()
  end

  defp oks(results), do: for({:ok, module} <- results, do: module)

  defp inspect_file(app, file) do
    with {:ok, binary} <- File.read(Path.join([@input, app, file])),
         {:ok, module, stripped} <- strip(binary, file),
         {:ok, report} <- disassemble(stripped) do
      File.write!(Path.join([@output, app, file]), stripped)
      {:ok, Map.put(report, :module, Atom.to_string(module))}
    else
      {:error, message} -> {:error, %{application: app, file: file, message: message}}
    end
  catch
    kind, reason ->
      message = Exception.format_banner(kind, reason)
      {:error, %{application: app, file: file, message: message}}
  end

  # strip/1 keeps the chunks this OTP release's loader uses; Attr and CInf, which
  # module_info/1 would decode at runtime, are not among them.
  defp strip(binary, file) do
    with {:ok, {module, stripped}} <- :beam_lib.strip(binary),
         true <-
           file == Atom.to_string(module) <> ".beam" ||
             {:error, "BEAM filename does not match the module name"},
         {:ok, _module, chunks} <- :beam_lib.all_chunks(stripped),
         ids = for({id, _data} <- chunks, do: List.to_string(id)),
         true <- "Line" in ids || {:error, "missing BEAM line table"},
         true <- ids -- ["Attr", "CInf"] == ids || {:error, "attributes survive stripping"},
         true <- Enum.uniq(ids) == ids || {:error, "duplicate chunks"},
         {:ok, _prepared} <- prepare(module, stripped) do
      {:ok, module, stripped}
    else
      {:error, :beam_lib, reason} -> {:error, "not a BEAM file: #{inspect(reason)}"}
      {:error, message} when is_binary(message) -> {:error, message}
    end
  end

  # Runs the loader's checks without installing the module or calling on_load.
  defp prepare(module, binary) do
    case :erlang.prepare_loading(module, binary) do
      {:error, reason} ->
        {:error, "OTP rejected the BEAM during load validation: #{inspect(reason)}"}

      prepared ->
        {:ok, prepared}
    end
  end

  defp disassemble(binary) do
    {:ok, {_module, [imports: imports]}} = :beam_lib.chunks(binary, [:imports])
    {:beam_file, _module, _exports, _attributes, _info, functions} = :beam_disasm.file(binary)

    uses =
      for {:function, _name, _arity, _entry, instructions} <- functions,
          {key, line} <- uses(instructions, nil, []),
          reduce: %{} do
        acc -> Map.update(acc, key, lines(line), &(lines(line) ++ &1))
      end

    lines = fn key -> uses |> Map.get(key, []) |> Enum.uniq() |> Enum.sort() end

    {:ok,
     %{
       imports: for({m, f, a} <- imports, do: call(m, f, a, lines.({:import, {m, f, a}}))),
       funs: for({:fun, {m, f, a}} = key <- Map.keys(uses), do: call(m, f, a, lines.(key))),
       instructions: instructions(uses, lines)
     }}
  end

  defp instructions(uses, lines) do
    for {:instruction, name} = key <- Map.keys(uses),
        do: %{name: Atom.to_string(name), lines: lines.(key)}
  end

  defp lines(nil), do: []
  defp lines(line), do: [line]

  defp call(module, function, arity, lines),
    do: %{
      module: Atom.to_string(module),
      function: Atom.to_string(function),
      arity: arity,
      lines: lines
    }

  defp uses([], _line, acc), do: acc

  defp uses([{:line, [{:location, _file, line}]} | rest], _line, acc),
    do: uses(rest, line, acc)

  defp uses([{:line, _} | rest], _line, acc), do: uses(rest, nil, acc)

  defp uses([instruction | rest], line, acc) do
    found = instruction(instruction) ++ operands(instruction)
    uses(rest, line, Enum.map(found, &{&1, line}) ++ acc)
  end

  defp instruction(instruction) do
    name = if is_tuple(instruction), do: elem(instruction, 0), else: instruction
    bif = bif(instruction)

    if(name in @flagged, do: [{:instruction, name}], else: []) ++
      if(bif, do: [{:import, bif}], else: [])
  end

  defp bif({:bif, name, _fail, args, _dst}), do: {:erlang, name, length(args)}
  defp bif({:gc_bif, name, _fail, _live, args, _dst}), do: {:erlang, name, length(args)}
  defp bif(_instruction), do: nil

  defp operands({:extfunc, m, f, a}), do: [{:import, {m, f, a}}]
  defp operands({:literal, term}), do: funs(term)
  defp operands(term) when is_tuple(term), do: term |> Tuple.to_list() |> operands()
  defp operands(list) when is_list(list), do: Enum.flat_map(list, &operands/1)
  defp operands(_term), do: []

  # Every fun in a literal: an export fun such as &Code.eval_string/1, or a local
  # fun of another module, which a crafted file can encode as a literal.
  defp funs(term) when is_function(term) do
    info = Function.info(term)
    [{:fun, {info[:module], info[:name], info[:arity]}}]
  end

  defp funs(term) when is_tuple(term), do: term |> Tuple.to_list() |> funs()
  defp funs(term) when is_map(term), do: term |> :maps.to_list() |> funs()
  defp funs([head | tail]), do: funs(head) ++ funs(tail)
  defp funs(_term), do: []
end
