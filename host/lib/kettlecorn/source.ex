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
          modules: [
            %{
              module: String.t(),
              imports: [call()],
              funs: [call()],
              instructions: [%{name: String.t(), lines: [pos_integer()]}]
            }
          ]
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
      default: 512 * 1024 * 1024,
      doc: "Each disposable guest's linear memory cap in bytes."
    ],
    max_lifetime: [
      type: :pos_integer,
      default: 30_000,
      doc: "Each disposable guest's wall-clock limit in milliseconds."
    ],
    max_fuel: [
      type: {:or, [:pos_integer, {:in, [:infinity]}]},
      default: :infinity,
      doc: """
      Each disposable guest's CPU budget in Wasmtime fuel units, which, unlike
      `:max_lifetime`, does not depend on host load.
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
                      ],
                      calls: [
                        type: :boolean,
                        default: false,
                        doc: """
                        Inspect the bundle's modules in a second guest and return one
                        `t:calls/0` per application, including dependencies. The bundle contains
                        the exact stripped `.beam` files the reports describe. Stripping can
                        change the digest. The cache keeps both modes separate.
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
                    ] ++ @limits ++ @out ++ @runtime
                  )

  @project [
    calls: [
      type: :boolean,
      default: false,
      doc: """
      Also read the compiled modules in a second guest and return one
      `t:calls/0` per application, as `compile/2` does.
      """
    ],
    cache: [
      type: {:or, [{:in, [:per_user, false]}, :string]},
      default: :per_user,
      doc: "`:per_user`, `false`, or a private cache directory for compiled projects."
    ],
    reuse_package_builds: [
      type: :boolean,
      default: false,
      doc: """
      Reuse dependency builds when only `lib/` or `src/` changes. Enable it only
      if `mix.exs` and configuration can run without those directories and
      configure dependencies the same way. `cache: false` disables reuse.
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
      default: :per_user,
      doc: """
      `:per_user`, `false`, or a private directory that keeps downloaded package
      tarballs by checksum.
      """
    ],
    download: [
      type: :boolean,
      default: true,
      doc: """
      Download locked packages missing from `:package_dir` and `:packages` from
      repo.hex.pm. With `false`, every package must be in one of them, so the build
      runs offline.
      """
    ],
    max_memory: [
      type: :pos_integer,
      default: 1024 * 1024 * 1024,
      doc: "Each disposable guest's linear memory cap in bytes."
    ],
    max_lifetime: [
      type: :pos_integer,
      default: 300_000,
      doc: "Each disposable guest's wall-clock limit in milliseconds."
    ],
    max_fuel: Keyword.fetch!(@limits, :max_fuel)
  ]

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
  Builds the Mix project in `dir` for production with the runtime's Mix.
  Reads `mix.exs`, `mix.lock` if present, and the files under `config/`,
  `include/`, `lib/`, `priv/`, and `src/`. Projects with Hex dependencies
  need a lockfile.

  The project's and the packages' code runs only in the compiler guest, which has
  no grants. The compiler checks `:package_dir`, then `:packages`. If downloads are
  enabled, a separate guest fetches missing packages from repo.hex.pm. That guest
  has HTTP access only to repo.hex.pm and runs no package code. Every package must
  match its checksum in the lock. Mix generates each application's `.app` file. The
  project's `config/config.exs` becomes the bundle's `sys.config`.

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

    request = %{
      project: Path.expand(dir),
      max_memory: opts[:max_memory],
      max_lifetime_ms: opts[:max_lifetime],
      max_fuel: if(opts[:max_fuel] != :infinity, do: opts[:max_fuel]),
      calls: opts[:calls],
      cache: cache(opts[:cache]),
      reuse_package_builds: opts[:reuse_package_builds],
      package_directory: opts[:package_dir] && Path.expand(opts[:package_dir]),
      packages: cache(opts[:packages]),
      download: opts[:download]
    }

    with {:ok, runtime} <- Runtime.find(opts) do
      build(opts[:out], fn work, bundle ->
        path = Path.join(work, "request.json")
        File.write!(path, JSON.encode!(request))
        Runtime.tool(runtime, "compile-project", ["--request", path, "--output", bundle])
      end)
    end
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

    request = %{
      project: Path.expand(dir),
      max_memory: opts[:max_memory],
      max_lifetime_ms: opts[:max_lifetime],
      max_fuel: if(opts[:max_fuel] != :infinity, do: opts[:max_fuel]),
      packages: cache(opts[:packages])
    }

    with {:ok, runtime} <- Runtime.find(opts) do
      work =
        Path.join(
          System.tmp_dir!(),
          "kettlecorn-lock-" <> Base.url_encode64(:crypto.strong_rand_bytes(9), padding: false)
        )

      File.mkdir!(work)
      File.chmod!(work, 0o700)

      try do
        path = Path.join(work, "request.json")
        File.write!(path, JSON.encode!(request))

        with {:ok, output} <- Runtime.tool(runtime, "lock-project", ["--request", path]) do
          Report.decode(output)
        end
      after
        File.rm_rf(work)
      end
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

  @doc """
  Reports imports, literal function references, and selected instructions for
  each application in `bundle`. A fresh guest inspects stripped copies of
  the bundle's `.beam` files and leaves the original files untouched.
  To get a bundle containing the inspected files, compile with `calls: true`.

  Returns `{:ok, [calls]}`, one entry per application, or `{:error, message}`,
  including when the reader refuses a module.

  #{NimbleOptions.docs(@calls_schema)}
  """
  @spec calls(Path.t(), keyword()) :: {:ok, [calls()]} | {:error, String.t()}
  def calls(bundle, opts \\ []) do
    opts = Options.validate!(opts, @calls_schema)

    fuel =
      if opts[:max_fuel] == :infinity, do: [], else: ["--fuel", to_string(opts[:max_fuel])]

    args = [
      "--max-memory",
      to_string(opts[:max_memory]),
      "--lifetime-ms",
      to_string(opts[:max_lifetime]),
      Path.expand(bundle) | fuel
    ]

    with {:ok, runtime} <- Runtime.find(opts),
         {:ok, output} <- Runtime.tool(runtime, "calls", args) do
      Report.decode(output)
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
         calls: opts[:calls],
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
             {:ok, report} <- Report.decode(output),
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
      :ok -> {:ok, destination, :ok}
      {:error, reason} -> {:error, "cannot move #{bundle}: #{:file.format_error(reason)}"}
    end
  end
end
