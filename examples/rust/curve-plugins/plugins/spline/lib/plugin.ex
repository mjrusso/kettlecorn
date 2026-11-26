defmodule Plugin do
  @kinds ~w(catmull_rom natural_cubic monotone b_spline)

  def schema do
    Zoi.map(%{
      "kind" => Zoi.enum(@kinds) |> Zoi.default("catmull_rom"),
      "points" =>
        Zoi.array(Zoi.array(Zoi.number(), min_length: 2, max_length: 2), min_length: 4)
        |> Zoi.default([[0, 0], [40, 90], [100, 20], [160, 80], [220, 10]])
    })
  end

  def draw(params) do
    with {:ok, %{"kind" => kind, "points" => points}} <- Zoi.parse(schema(), params) do
      points = Enum.map(points, fn [x, y] -> {x, y} end)
      {:ok, Curves.Svg.render(define(kind, points), width: 400, height: 300)}
    end
  end

  defp define("catmull_rom", points), do: Curves.define_catmull_rom(points)
  defp define("natural_cubic", points), do: Curves.define_natural_cubic(points)
  defp define("monotone", points), do: Curves.define_monotone(points)
  defp define("b_spline", points), do: Curves.define_b_spline(points)
end
