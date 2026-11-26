defmodule HiddenCall.MixProject do
  use Mix.Project

  def project do
    [app: :hidden_call, version: "0.1.0", deps: [{:curves, "~> 1.1"}, {:zoi, "~> 0.20"}]]
  end
end
