defmodule Kettlecorn.Source do
  @moduledoc """
  Compiles guest applications from source with the runtime's own compilers,
  in a disposable guest, and combines bundles.

      {:ok, %{dir: dir, digest: digest, diagnostics: warnings}} =
        Kettlecorn.Source.compile(
          %{"lib/plugin.ex" => "defmodule Plugin do\\n  def answer, do: 42\\nend\\n"},
          app: :plugin,
          out: "_kettlecorn/plugin"
        )

      {:ok, vm} = Kettlecorn.start_link(app: dir)
      {:ok, %{"value" => 42}} = Kettlecorn.eval(vm, "Plugin.answer()")

  Macros and other compile-time code run in a guest with no socket access,
  HTTP access, or host callbacks. Set `:max_memory`, `:max_lifetime`, and
  `:max_fuel` to bound the guest's work. The host writes the application's
  `.app` file for `compile/2`.

  The output is a bundle in the [cooked layout](running-applications.html#bundle-layout-and-configuration),
  published at `:out` like `Kettlecorn.Cook`: a symbolic link replaced
  atomically, with earlier copies in `<out>.versions`. `digest` is the
  hex SHA-256 of the bundle's files when it was created.
  See [compiling guest applications](running-applications.html#compiling-guest-applications)
  for the compiler phases, limits, and cache.
  """

  alias Kettlecorn.{Dir, Options, Runtime}

  @type diagnostic :: %{
          severity: :warning | :error,
          file: String.t() | nil,
          line: pos_integer() | nil,
          column: pos_integer() | nil,
          message: String.t()
        }

  @common [
    out: [
      type: :string,
      required: true,
      doc: "Where to publish the bundle. Use a path you own, as with `Kettlecorn.Cook`."
    ],
    runtime: [
      type: :string,
      doc: "Runtime directory. Defaults to the runtime `Kettlecorn.Runtime.find/1` selects."
    ]
  ]

  @compile_schema NimbleOptions.new!(
                    [
                      app: [
                        type: {:custom, Options, :application_name, []},
                        required: true,
                        doc: "The application's name."
                      ],
                      version: [type: :string, default: "0.1.0", doc: "The application version."],
                      applications: [
                        type: {:list, {:custom, Options, :application_name, []}},
                        default: [:kernel, :stdlib, :elixir],
                        doc: """
                        Applications that start before this one, including the runtime libraries
                        it uses.
                        """
                      ],
                      mod: [
                        type: {:or, [:atom, :string]},
                        doc: """
                        The application callback module, such as `MyPlugin.Application`. A string
                        is the module's full name, such as `"Elixir.MyPlugin.Application"`. Its
                        `start/2` receives `[]`.
                        """
                      ],
                      deps: [
                        type: {:list, :string},
                        default: [],
                        doc: """
                        Cooked or compiled bundle directories whose modules are available to macros
                        and parse transforms, and which the output bundle includes.
                        """
                      ],
                      max_memory: [
                        type: :pos_integer,
                        default: 512 * 1024 * 1024,
                        doc: "The compiler's linear memory cap in bytes."
                      ],
                      max_lifetime: [
                        type: :pos_integer,
                        default: 30_000,
                        doc: "The compiler's wall-clock limit in milliseconds."
                      ],
                      max_fuel: [
                        type: {:or, [:pos_integer, {:in, [:infinity]}]},
                        default: :infinity,
                        doc: """
                        The compiler's CPU budget in Wasmtime fuel units, which, unlike
                        `:max_lifetime`, does not depend on host load.
                        """
                      ],
                      cache: [
                        type: {:or, [{:in, [:per_user, false]}, :string]},
                        default: :per_user,
                        doc: """
                        `:per_user`, `false`, or a private cache directory. Disable it for builds
                        that read inputs outside the sources, such as the current time.
                        """
                      ]
                    ] ++ @common
                  )

  @compose_schema NimbleOptions.new!(@common)

  @doc """
  Compiles `sources`, a map of relative `.ex`, `.erl`, and `.hrl` paths to their
  UTF-8 contents. Erlang sources compile first, in path order, then the Elixir
  sources together.

  Returns `{:ok, %{dir: out, digest: digest, diagnostics: warnings}}`,
  `{:error, {:compile, diagnostics}}` when the code does not compile, or
  `{:error, message}`.

  #{NimbleOptions.docs(@compile_schema)}
  """
  @spec compile(%{String.t() => String.t()}, keyword()) ::
          {:ok, %{dir: Path.t(), digest: String.t(), diagnostics: [diagnostic()]}}
          | {:error, {:compile, [diagnostic()]} | String.t()}
  def compile(sources, opts) when is_map(sources) do
    opts = Options.validate!(opts, @compile_schema)

    with {:ok, runtime} <- Runtime.find(opts),
         {:ok, request} <- request(sources, opts) do
      build(opts[:out], fn work, bundle ->
        path = Path.join(work, "request.json")
        File.write!(path, JSON.encode!(request))
        Runtime.tool(runtime, "compile", ["--request", path, "--output", bundle])
      end)
    end
  end

  @doc """
  Combines bundles into one whose generated entry application starts each
  bundle's entrypoint. Applications that several bundles share must be
  byte-identical. Configuration is applied in the order of `bundles`.

  Returns `{:ok, %{dir: out, digest: digest}}` or `{:error, message}`.

  #{NimbleOptions.docs(@compose_schema)}
  """
  @spec compose([Path.t()], keyword()) ::
          {:ok, %{dir: Path.t(), digest: String.t()}} | {:error, String.t()}
  def compose([_ | _] = bundles, opts) do
    opts = Options.validate!(opts, @compose_schema)

    with {:ok, runtime} <- Runtime.find(opts) do
      build(opts[:out], fn _work, bundle ->
        Runtime.tool(runtime, "compose", ["--output", bundle | Enum.map(bundles, &Path.expand/1)])
      end)
    end
  end

  defp request(sources, opts) do
    if Enum.all?(sources, fn {path, source} ->
         is_binary(path) and is_binary(source) and String.valid?(source)
       end) do
      {:ok,
       %{
         application: %{
           name: to_string(opts[:app]),
           version: opts[:version],
           applications: Enum.map(opts[:applications], &to_string/1),
           start_module: opts[:mod] && to_string(opts[:mod])
         },
         sources: sources,
         dependencies: Enum.map(opts[:deps], &Path.expand/1),
         max_memory: opts[:max_memory],
         max_lifetime_ms: opts[:max_lifetime],
         max_fuel: if(opts[:max_fuel] != :infinity, do: opts[:max_fuel]),
         cache: cache(opts[:cache])
       }}
    else
      {:error, "sources must map string paths to UTF-8 strings"}
    end
  end

  defp cache(:per_user), do: "per_user"
  defp cache(false), do: "disabled"
  defp cache(dir), do: %{directory: Path.expand(dir)}

  # `work` sits beside `out` so the bundle reaches Dir's staging directory by a
  # rename, which fails across file systems.
  defp build(out, run) do
    out = Path.expand(out)

    unique = Base.url_encode64(:crypto.strong_rand_bytes(9), padding: false)
    work = Path.join(Path.dirname(out), ".kettlecorn-source-" <> unique)

    bundle = Path.join(work, "bundle")

    with :ok <- File.mkdir_p(Path.dirname(out)),
         :ok <- File.mkdir(work),
         :ok <- File.chmod(work, 0o700) do
      try do
        with {:ok, output} <- run.(work, bundle),
             {:ok, report} <- report(output),
             :ok <- Dir.replace(out, &move(bundle, &1)) do
          {:ok, Map.put(report, :dir, out)}
        end
      after
        File.rm_rf(work)
      end
    else
      {:error, reason} -> {:error, "cannot create #{work}: #{:file.format_error(reason)}"}
    end
  end

  defp move(bundle, staging) do
    destination = Path.join(staging, "out")

    case File.rename(bundle, destination) do
      :ok -> {:ok, destination}
      {:error, reason} -> {:error, "cannot move #{bundle}: #{:file.format_error(reason)}"}
    end
  end

  defp report(output) do
    case JSON.decode(output) do
      {:ok, %{"outcome" => "compiled", "digest" => digest, "diagnostics" => diagnostics}} ->
        with {:ok, diagnostics} <- diagnostics(diagnostics),
             do: {:ok, %{digest: digest, diagnostics: diagnostics}}

      {:ok, %{"outcome" => "failed", "diagnostics" => diagnostics}} ->
        with {:ok, diagnostics} <- diagnostics(diagnostics),
             do: {:error, {:compile, diagnostics}}

      {:ok, %{"outcome" => "composed", "digest" => digest}} ->
        {:ok, %{digest: digest}}

      _ ->
        {:error, "unexpected launcher output: #{String.slice(output, 0, 200)}"}
    end
  end

  defp diagnostics(entries) do
    parsed = if is_list(entries), do: Enum.map(entries, &diagnostic/1), else: [nil]
    if nil in parsed, do: {:error, "unexpected compiler diagnostics"}, else: {:ok, parsed}
  end

  defp diagnostic(%{
         "severity" => severity,
         "file" => file,
         "line" => line,
         "column" => column,
         "message" => message
       })
       when severity in ["warning", "error"] and (is_binary(file) or is_nil(file)) and
              (is_integer(line) or is_nil(line)) and (is_integer(column) or is_nil(column)) and
              is_binary(message) do
    %{
      severity: if(severity == "error", do: :error, else: :warning),
      file: file,
      line: line,
      column: column,
      message: message
    }
  end

  defp diagnostic(_entry), do: nil
end
