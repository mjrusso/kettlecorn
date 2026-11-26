defmodule Easing.MixProject do
  use Mix.Project

  def project do
    [app: :easing, version: "0.1.0", deps: [{:curves, "~> 1.1"}, {:zoi, "~> 0.20"}]]
  end
end
