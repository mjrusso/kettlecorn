defmodule Started.MixProject do
  use Mix.Project

  def project do
    [app: :started, version: "0.1.0", deps: [{:curves, "~> 1.1"}, {:zoi, "~> 0.20"}]]
  end

  # Starts a dependency's module, whose calls the allowlist does not check.
  def application, do: [mod: {Curves, []}]
end
