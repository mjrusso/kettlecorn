defmodule CurvePluginsTrusted.MixProject do
  use Mix.Project

  # The dependencies curve plugins may use, at the versions mix.lock pins. The
  # program builds this project itself and accepts a plugin's dependency only if
  # its files match this build's.
  def project do
    [
      app: :curve_plugins_trusted,
      version: "0.1.0",
      deps: [{:curves, "~> 1.1"}, {:zoi, "~> 0.20"}]
    ]
  end
end
