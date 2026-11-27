defmodule Greeter do
  require Greeting

  def hello(name) do
    Greeting.shout(Greeting.hello(%Greeting{name: name})) <>
      Application.fetch_env!(:greeter, :punctuation)
  end
end
