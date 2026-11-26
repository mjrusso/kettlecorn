defmodule Plugin do
  @names ~w(linear ease_in ease_out ease_in_out)

  def schema do
    Zoi.map(%{"name" => Zoi.enum(@names) |> Zoi.default("ease_in_out")})
  end

  def draw(params) do
    with {:ok, %{"name" => name}} <- Zoi.parse(schema(), params) do
      curve = Curves.define_bezier(name(name))
      {:ok, Curves.Svg.render(curve, width: 300, height: 300)}
    end
  end

  defp name("linear"), do: :linear
  defp name("ease_in"), do: :ease_in
  defp name("ease_out"), do: :ease_out
  defp name("ease_in_out"), do: :ease_in_out
end
