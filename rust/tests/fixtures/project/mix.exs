defmodule Greeter.MixProject do
  use Mix.Project

  def project do
    [app: :greeter, version: "0.1.0", deps: [{:greeting, "~> 0.1"}]]
  end
end
