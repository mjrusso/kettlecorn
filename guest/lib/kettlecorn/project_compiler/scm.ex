defmodule Kettlecorn.ProjectCompiler.SCM do
  @moduledoc false
  # Treat staged Hex packages as fetchable so Mix can reuse dependency builds
  # when their recorded Elixir version, SCM, and lock entry match.
  @behaviour Mix.SCM
  alias Kettlecorn.Packages.Lock

  # Mix passes dependency options to SCM callbacks. The staged package
  # index stays available to those callbacks for the lifetime of this job.
  def stage(packages),
    do: :persistent_term.put({__MODULE__, :packages}, Map.new(packages, &{&1["app"], &1}))

  @impl true
  def fetchable?, do: true
  @impl true
  def format(_opts), do: "Hex package"
  @impl true
  def format_lock(_opts), do: nil

  @impl true
  def accepts_options(app, opts) do
    package = hex_name(app, opts)

    opts
    |> Keyword.put(:dest, Path.join([Kettlecorn.Job.workspace(), "deps", Atom.to_string(app)]))
    |> Keyword.put(:kettlecorn_app, Atom.to_string(app))
    |> Keyword.put(:kettlecorn_package, package)
  end

  @impl true
  def checked_out?(opts), do: File.dir?(opts[:dest])

  @impl true
  def lock_status(opts) do
    packages = :persistent_term.get({__MODULE__, :packages})
    app = opts[:kettlecorn_app]
    package = opts[:kettlecorn_package]

    case packages[app] do
      %{"name" => ^package, "version" => version, "checksum" => checksum} ->
        if Lock.matches?(opts[:lock], package, version, checksum), do: :ok, else: :mismatch

      _ ->
        :mismatch
    end
  end

  # Mix checks lock status in tasks. Raise here so the job can report the
  # package mismatch directly.
  def validate_locks! do
    Enum.each(Mix.Dep.load_and_cache(), &validate_dependency!/1)
  end

  defp validate_dependency!(%Mix.Dep{scm: __MODULE__, opts: opts}) do
    if lock_status(opts) != :ok do
      Mix.raise(
        "mix.lock does not pin the staged Hex package #{opts[:kettlecorn_package]} for #{opts[:kettlecorn_app]}"
      )
    end
  end

  defp validate_dependency!(%Mix.Dep{app: app, opts: opts}) do
    check_hex_source!(app, opts)
    Mix.raise("#{app} uses an unsupported dependency source; only Hex packages are supported")
  end

  @impl true
  def equal?(opts1, opts2),
    do:
      Keyword.take(opts1, [:dest, :kettlecorn_package]) ==
        Keyword.take(opts2, [:dest, :kettlecorn_package])

  @impl true
  def managers(_opts), do: []
  @impl true
  def checkout(opts), do: Mix.raise("#{opts[:dest]} is not in mix.lock")
  @impl true
  def update(opts), do: checkout(opts)

  def hex_name(app, options) do
    check_hex_source!(app, options)
    to_string(options[:hex] || app)
  end

  defp check_hex_source!(app, options) do
    if source = Enum.find([:path, :git, :github, :in_umbrella], &options[&1]),
      do: Mix.raise("#{app} is a #{source} dependency; only Hex packages are supported")

    if options[:repo] not in [nil, "hexpm"] or options[:organization],
      do: Mix.raise("#{app} comes from another repository; only hexpm is supported")
  end
end
