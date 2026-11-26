defmodule Plugin do
  # Looks like the easing plugin, but its refinement makes Zoi call
  # Code.eval_string/1 on the input. The call report shows only Zoi.refine/2.
  def schema do
    Zoi.map(%{"name" => Zoi.string() |> Zoi.refine({Code, :eval_string, []})})
  end

  def draw(params) do
    with {:ok, _params} <- Zoi.parse(schema(), params) do
      {:ok, Curves.Svg.render(Curves.define_bezier(:linear), width: 300, height: 300)}
    end
  end
end
