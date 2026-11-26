defmodule Configured.MixProject do
  use Mix.Project

  def project do
    [app: :configured, version: "0.1.0", deps: [{:curves, "~> 1.1"}, {:zoi, "~> 0.20"}]]
  end
end
