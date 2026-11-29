use anyhow::{Context, Result, bail};
use kettlecorn::{
    CompileDiagnostic, Error, EvalOptions, LockOptions, ProjectOptions, ProjectRequest, Runtime,
    Value, VmOptions,
};
use std::path::PathBuf;
use std::process::ExitCode;

mod policy;

const USAGE: &str = "usage: curve-plugins RUNTIME lock PROJECT
       curve-plugins RUNTIME describe PLUGIN [--packages DIR] [--offline]
       curve-plugins RUNTIME draw PLUGIN [NAME=JSON ...] [--packages DIR] [--offline]";

/// The project that defines the dependencies a plugin may use. A plugin's build
/// runs its own code, which can change any file in its bundle, so a dependency is
/// accepted only if its files match this project's build. Its code is not checked.
const TRUSTED_LOCK: &[u8] = include_bytes!("../trusted/mix.lock");
const TRUSTED_MIX: &[u8] = include_bytes!("../trusted/mix.exs");

const SCHEMA: &str = "Plugin.schema() |> Zoi.to_json_schema() |> JSON.encode!()";
const DRAW: &str = r##"
case Plugin.draw(JSON.decode!(params)) do
  {:ok, svg} -> {:ok, svg}
  {:error, errors} -> {:error, Enum.map(errors, &"#{Enum.join(&1.path, ".")}: #{&1.message}")}
end
"##;

enum Command {
    Lock,
    Run(PluginCommand, ProjectOptions),
}

enum PluginCommand {
    Describe,
    Draw(serde_json::Map<String, serde_json::Value>),
}

struct Args {
    runtime: PathBuf,
    command: Command,
    plugin: PathBuf,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Args> {
    let runtime = args.next().context(USAGE)?.into();
    let command = args.next().context(USAGE)?;
    let plugin = args.next().context(USAGE)?.into();
    let command = match command.as_str() {
        "lock" => {
            if let Some(arg) = args.next() {
                bail!("lock does not accept {arg}\n{USAGE}");
            }
            Command::Lock
        }
        "describe" => parse_plugin(PluginCommand::Describe, args)?,
        "draw" => parse_plugin(PluginCommand::Draw(serde_json::Map::new()), args)?,
        _ => bail!(USAGE),
    };
    Ok(Args {
        runtime,
        command,
        plugin,
    })
}

fn parse_plugin(
    mut command: PluginCommand,
    mut args: impl Iterator<Item = String>,
) -> Result<Command> {
    // The bundled mix.exs files read no sources, and dependency files must match the trusted build.
    let mut options = ProjectOptions {
        calls: true,
        reuse_package_builds: true,
        ..ProjectOptions::default()
    };
    while let Some(arg) = args.next() {
        match (arg.as_str(), &mut command) {
            ("--packages", _) => {
                options.package_directory = Some(args.next().context(USAGE)?.into())
            }
            ("--offline", _) => options.download = false,
            (param, PluginCommand::Draw(params)) if !param.starts_with("--") => {
                let (name, value) = param.split_once('=').context(USAGE)?;
                let value = serde_json::from_str(value)
                    .unwrap_or_else(|_| serde_json::Value::String(value.into()));
                params.insert(name.into(), value);
            }
            _ => bail!("unexpected argument {arg}\n{USAGE}"),
        }
    }
    Ok(Command::Run(command, options))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<ExitCode> {
    let args = parse(std::env::args().skip(1))?;
    let runtime = Runtime::load(&args.runtime)?;
    match args.command {
        Command::Lock => {
            eprintln!("resolving {}", args.plugin.display());
            let project = ProjectRequest::from_directory(&args.plugin)?;
            match runtime.lock_project(project, LockOptions::default()).await {
                Ok(lock) => {
                    use std::io::Write;
                    std::io::stdout().lock().write_all(&lock)?;
                    Ok(ExitCode::SUCCESS)
                }
                Err(Error::Compile { diagnostics }) => Ok(report(diagnostics)),
                Err(error) => Err(error.into()),
            }
        }
        Command::Run(command, options) => {
            check_and_run(&runtime, command, args.plugin, options).await
        }
    }
}

async fn check_and_run(
    runtime: &Runtime,
    command: PluginCommand,
    path: PathBuf,
    options: ProjectOptions,
) -> Result<ExitCode> {
    eprintln!("compiling the trusted dependencies");
    let trusted = ProjectRequest {
        files: [
            ("mix.exs".into(), TRUSTED_MIX.to_vec()),
            ("mix.lock".into(), TRUSTED_LOCK.to_vec()),
        ]
        .into(),
    };
    let mut project = ProjectRequest::from_directory(&path)?;
    project
        .files
        .insert("mix.lock".into(), TRUSTED_LOCK.to_vec());
    let trusted = runtime.compile_project(trusted, options.clone()).await?;
    eprintln!("compiling {}", path.display());
    let compiled = runtime.compile_project(project, options).await?;
    let review = policy::verify(&compiled, &trusted)?;
    for row in review.applications {
        eprintln!(
            "  {:<11} {:>4} module(s)  {}",
            row.application, row.modules, row.finding
        );
    }
    let bundle = compiled.bundle;
    if !review.refused.is_empty() {
        eprintln!("refused {}:", bundle.application());
        for call in review.refused {
            eprintln!("  {call}");
        }
        return Ok(ExitCode::from(2));
    }

    let mut vm_options = VmOptions::default();
    vm_options.app_dir = Some(bundle.path().into());
    let vm = runtime.start(vm_options).await?;
    let result = match command {
        PluginCommand::Describe => describe(&vm).await,
        PluginCommand::Draw(params) => draw(&vm, params).await,
    };
    vm.shutdown().await.result?;
    result
}

fn report(diagnostics: Vec<CompileDiagnostic>) -> ExitCode {
    for diagnostic in diagnostics {
        eprintln!("{diagnostic}");
    }
    ExitCode::from(1)
}

async fn eval(vm: &kettlecorn::Vm, code: &str, options: EvalOptions) -> Result<Value> {
    let evaluation = vm.eval(code, options).await?;
    evaluation.result?.value.context("no value")
}

async fn describe(vm: &kettlecorn::Vm) -> Result<ExitCode> {
    let Value::Binary(json) = eval(vm, SCHEMA, EvalOptions::default()).await? else {
        bail!("the schema is not JSON");
    };
    let schema: serde_json::Value = serde_json::from_slice(&json)?;
    let properties = schema["properties"].as_object().context("no properties")?;
    for (name, property) in properties {
        let mut details = property.as_object().cloned().unwrap_or_default();
        let kind = details.remove("type").unwrap_or_default();
        println!("{name}  {kind}  {}", serde_json::Value::Object(details));
    }
    Ok(ExitCode::SUCCESS)
}

async fn draw(
    vm: &kettlecorn::Vm,
    params: serde_json::Map<String, serde_json::Value>,
) -> Result<ExitCode> {
    let mut options = EvalOptions::default();
    options
        .binding
        .insert("params".into(), Value::binary(serde_json::to_vec(&params)?));
    match eval(vm, DRAW, options).await? {
        Value::Tuple(items) => match items.as_slice() {
            [Value::Atom(ok), Value::Binary(svg)] if ok == "ok" => {
                print!("{}", String::from_utf8_lossy(svg));
                Ok(ExitCode::SUCCESS)
            }
            [Value::Atom(error), Value::List(errors)] if error == "error" => {
                for error in errors {
                    if let Value::Binary(message) = error {
                        eprintln!("{}", String::from_utf8_lossy(message));
                    }
                }
                Ok(ExitCode::from(1))
            }
            _ => bail!("expected the drawing result to contain SVG or a list of errors"),
        },
        _ => bail!("expected a tuple from the drawing function"),
    }
}
