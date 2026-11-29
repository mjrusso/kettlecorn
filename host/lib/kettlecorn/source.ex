defmodule Kettlecorn.Source do
  @moduledoc """
  Compiles applications in disposable guests, inspects compiled code, and
  combines application bundles.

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
  alias Kettlecorn.Source.Report

  @typedoc """
  An imported function or a function reference loaded from a literal.
  `lines` lists the source lines that use it, when available.
  """
  @type call :: %{
          module: String.t(),
          function: String.t(),
          arity: non_neg_integer(),
          lines: [pos_integer()]
        }

  @typedoc """
  Imports, literal function references, and selected instructions for each
  module in an application, read from stripped `.beam` files. `instructions`
  lists uses of `apply`, `apply_last`, `send`, `loop_rec`, `wait`, and
  `wait_timeout`. Names are strings.
  """
  @type calls :: %{
          application: String.t(),
          resource: application_resource(),
          modules: [
            %{
              module: String.t(),
              imports: [call()],
              funs: [call()],
              instructions: [%{name: String.t(), lines: [pos_integer()]}]
            }
          ]
        }

  @typedoc """
  Startup properties from the application's `.app` file. A `nil` dependency
  list means the property has an invalid value. The flags for included
  applications and start phases are false for `[]` and `:undefined`.
  """
  @type application_resource ::
          :invalid
          | :non_ascii
          | %{
              applications: [String.t()] | nil,
              optional_applications: [String.t()] | nil,
              included_applications: boolean(),
              start_phases: boolean(),
              start_module: :absent | :invalid | {:module, String.t()}
            }

  @type diagnostic :: %{
          severity: :warning | :error,
          file: String.t() | nil,
          line: pos_integer() | nil,
          column: pos_integer() | nil,
          message: String.t()
        }

  @out [
    out: [
      type: :string,
      required: true,
      doc: "Where to publish the bundle. Use a path you own, as with `Kettlecorn.Cook`."
    ]
  ]

  @runtime [
    runtime: [
      type: :string,
      doc: "Runtime directory. Defaults to the runtime `Kettlecorn.Runtime.find/1` selects."
    ]
  ]

  @limits [
    max_memory: [
      type: :pos_integer,
      doc:
        "Each disposable guest's linear memory cap in bytes. Defaults to 512 MiB for `compile/2` and 1 GiB for the Mix commands and `calls/2`."
    ],
    max_lifetime: [
      type: :pos_integer,
      doc:
        "Each disposable guest's wall-clock limit in milliseconds. Defaults to 30,000 for `compile/2` and 300,000 for the Mix commands and `calls/2`."
    ],
    max_fuel: [
      type: {:or, [:pos_integer, {:in, [:infinity]}]},
      doc: """
      Each disposable guest's CPU budget in Wasmtime fuel units. The budget
      is independent of host load. Defaults to `:infinity`.
      """
    ]
  ]

  @compile_output [
    calls: [
      type: :boolean,
      doc: """
      Inspect the bundle in a separate guest and return one `t:calls/0` per
      application, including dependencies. The bundle contains the stripped
      `.beam` files inspected for the reports. Stripping can change the digest.
      Builds with and without reports use separate cache entries. Defaults to `false`.
      """
    ],
    cache: [
      type: {:or, [{:in, [:per_user, false]}, :string]},
      doc: """
      `:per_user`, `false`, or a private cache directory. Disable it for builds
      that read inputs outside the sources, such as the current time. Defaults to `:per_user`.
      """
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
                      ]
                    ] ++ @compile_output ++ @limits ++ @out ++ @runtime
                  )

  @project [
             reuse_package_builds: [
               type: :boolean,
               doc: """
               Reuse dependency builds when only `lib/` or `src/` changes. Enable it only
               if `mix.exs` and configuration can run without those directories and
               configure dependencies the same way. `cache: false` disables reuse. Defaults to `false`.
               """
             ],
             package_dir: [
               type: :string,
               doc: """
               A directory of `<name>-<version>.tar` files, such as Hex's
               `~/.hex/packages/hexpm`, searched before `:packages`.
               """
             ],
             packages: [
               type: {:or, [{:in, [:per_user, false]}, :string]},
               doc: """
               `:per_user`, `false`, or a private directory that keeps downloaded package
               tarballs by checksum. Defaults to `:per_user`.
               """
             ],
             download: [
               type: :boolean,
               doc: """
               Allow downloads from repo.hex.pm. Set to `false` for offline
               builds, which read tarballs from `:package_dir` or `:packages`.
               A compiled-bundle cache hit skips package lookup. Defaults to `true`.
               """
             ]
           ] ++ @compile_output ++ @limits

  @project_schema NimbleOptions.new!(@project ++ @out ++ @runtime)

  @lock_schema NimbleOptions.new!(
                 Keyword.take(@project, [:packages, :max_memory, :max_lifetime, :max_fuel]) ++
                   @runtime
               )

  @compose_schema NimbleOptions.new!(@out ++ @runtime)
  @calls_schema NimbleOptions.new!(@limits ++ @runtime)

  @doc """
  Compiles `sources`, a map of relative `.ex`, `.erl`, and `.hrl` paths to their
  UTF-8 contents. Erlang sources compile first, in path order, then the Elixir
  sources together.

  A successful build returns
  `{:ok, %{dir: out, digest: digest, diagnostics: warnings, calls: calls}}`.
  The `calls` field is `nil` by default. With `calls: true`, it contains a report
  for each application.

  A compiler error or a module refused by the inspector returns
  `{:error, {:compile, diagnostics}}`. Other errors return `{:error, message}`.

  Raises `ArgumentError` unless every source path and its contents are UTF-8 strings.

  #{NimbleOptions.docs(@compile_schema)}
  """
  @spec compile(%{String.t() => String.t()}, keyword()) ::
          {:ok,
           %{
             dir: Path.t(),
             digest: String.t(),
             diagnostics: [diagnostic()],
             calls: [calls()] | nil
           }}
          | {:error, {:compile, [diagnostic()]} | String.t()}
  def compile(sources, opts) when is_map(sources) do
    opts = Options.validate!(opts, @compile_schema)

    build(opts, "compile", request(sources, opts), &Report.compiled/1)
  end

  @doc """
  Builds the Mix project in `dir` for production with the runtime's Mix.
  Reads `mix.exs`, `mix.lock` if present, and the files under `config/`,
  `include/`, `lib/`, `priv/`, and `src/`. Projects with Hex dependencies
  need a lockfile.

  The launcher checks `:package_dir`, then `:packages`. If downloads are enabled,
  a separate guest with HTTP access limited to `repo.hex.pm` fetches missing
  tarballs. Project and package code runs in compiler guests with no grants.
  Every package must match its checksum in the lock. The locked tarballs can
  total up to 64 MiB.
  Mix generates each application's `.app` file. The configuration Mix loads
  from the project's `:config_path` becomes the bundle's `sys.config`.

  Returns `{:ok, %{dir: out, digest: digest, diagnostics: warnings, calls: calls}}`,
  with `calls` a list with one entry per application, or nil unless `:calls` is
  set; `{:error, {:compile, diagnostics}}` for compiler diagnostics, lock errors,
  or missing or rejected packages. Other failures return `{:error, message}`.

  #{NimbleOptions.docs(@project_schema)}
  """
  @spec compile_project(Path.t(), keyword()) ::
          {:ok,
           %{
             dir: Path.t(),
             digest: String.t(),
             diagnostics: [diagnostic()],
             calls: [calls()] | nil
           }}
          | {:error, {:compile, [diagnostic()]} | String.t()}
  def compile_project(dir, opts) do
    opts = Options.validate!(opts, @project_schema)

    request =
      %{
        project: Path.expand(dir),
        options: project_options(opts)
      }

    build(opts, "compile-project", request, &Report.compiled/1)
  end

  @doc """
  Uses Hex's solver to resolve the production dependencies of the Mix project
  in `dir`. Resolving requires network access. To build offline, use an existing
  lock with `compile_project/2` and `download: false`. Reads `mix.exs`,
  `mix.lock` if present, and the files under `config/`, `include/`, `lib/`,
  `priv/`, and `src/`. The caller writes the returned lock.

  A guest with no grants reads the requirements from `mix.exs`. Another guest,
  whose HTTP grant reaches only repo.hex.pm and which runs no project or package
  code, solves them with Hex's solver over the signed registry and downloads the
  chosen packages into `:packages`. Only dependencies on hexpm packages are
  supported.

  Returns `{:ok, lock}` with the contents of the new `mix.lock`,
  `{:error, {:compile, diagnostics}}` when `mix.exs` cannot be read or the
  requirements cannot be resolved, or `{:error, message}`.

  #{NimbleOptions.docs(@lock_schema)}
  """
  @spec lock_project(Path.t(), keyword()) ::
          {:ok, String.t()} | {:error, {:compile, [diagnostic()]} | String.t()}
  def lock_project(dir, opts \\ []) do
    opts = Options.validate!(opts, @lock_schema)

    request =
      %{project: Path.expand(dir), options: lock_options(opts)}

    launch(opts, "lock-project", request, &Report.locked/1)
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

    build(opts, "compose", %{bundles: Enum.map(bundles, &Path.expand/1)}, &Report.composed/1)
  end

  @doc """
  Reports imports, literal function references, and selected instructions for
  each application in `bundle`. A fresh guest inspects stripped copies of
  the bundle's `.beam` files and leaves the original files untouched.
  To get a bundle containing the inspected files, compile with `calls: true`.

  Returns `{:ok, [calls]}`, one entry per application,
  `{:error, {:compile, diagnostics}}` for refused modules, or `{:error, message}`.

  #{NimbleOptions.docs(@calls_schema)}
  """
  @spec calls(Path.t(), keyword()) ::
          {:ok, [calls()]} | {:error, String.t() | {:compile, [diagnostic()]}}
  def calls(bundle, opts \\ []) do
    opts = Options.validate!(opts, @calls_schema)

    launch(
      opts,
      "calls",
      %{bundle: Path.expand(bundle), limits: launcher_limits(opts)},
      &Report.inspected/1
    )
  end

  defp request(sources, opts) do
    unless Enum.all?(sources, fn {path, source} ->
             is_binary(path) and String.valid?(path) and is_binary(source) and
               String.valid?(source)
           end) do
      raise ArgumentError, "sources must map UTF-8 string paths to UTF-8 strings"
    end

    %{
      options: compile_options(opts),
      application: %{
        name: to_string(opts[:app]),
        version: opts[:version],
        applications: Enum.map(opts[:applications], &to_string/1),
        start_module: opts[:mod] && to_string(opts[:mod])
      },
      sources: sources,
      dependencies: Enum.map(opts[:deps], &Path.expand/1)
    }
  end

  defp compile_options(opts) do
    omit_nil(%{limits: launcher_limits(opts), calls: opts[:calls], cache: cache(opts[:cache])})
  end

  defp lock_options(opts),
    do: omit_nil(%{limits: launcher_limits(opts), packages: cache(opts[:packages])})

  defp project_options(opts) do
    extra = %{
      packages: cache(opts[:packages]),
      package_directory: opts[:package_dir] && Path.expand(opts[:package_dir]),
      reuse_package_builds: opts[:reuse_package_builds],
      download: opts[:download]
    }

    Map.merge(compile_options(opts), omit_nil(extra))
  end

  defp launcher_limits(opts) do
    %{
      max_memory: opts[:max_memory],
      max_lifetime_ms: opts[:max_lifetime],
      max_fuel: if(opts[:max_fuel] != :infinity, do: opts[:max_fuel])
    }
    |> omit_nil()
  end

  defp omit_nil(map), do: Map.reject(map, fn {_key, value} -> is_nil(value) end)

  defp cache(nil), do: nil
  defp cache(:per_user), do: "per_user"
  defp cache(false), do: "disabled"
  defp cache(dir), do: %{directory: Path.expand(dir)}

  defp launch(opts, command, request, decode) do
    with {:ok, runtime} <- Runtime.find(opts),
         {:ok, {output, status}} <- Runtime.request(runtime, command, request) do
      Runtime.Report.decode(output, status, decode)
    end
  end

  defp build(opts, command, request, decode) do
    with {:ok, runtime} <- Runtime.find(opts) do
      build(runtime, Path.expand(opts[:out]), command, request, decode)
    end
  end

  defp build(runtime, out, command, request, decode) do
    Dir.replace(out, fn staging ->
      bundle = Path.join(staging, "out")

      with {:ok, {output, status}} <-
             Runtime.request(runtime, command, request, staging, ["--output", bundle]),
           {:ok, report} <- Runtime.Report.decode(output, status, decode) do
        {:ok, bundle, {:ok, Map.put(report, :dir, out)}}
      end
    end)
  end
end
