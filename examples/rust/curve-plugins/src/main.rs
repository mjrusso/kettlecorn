use anyhow::{Context, Result, bail};
use kettlecorn::{
    ApplicationBundle, CallReport, Compilation, CompileDiagnostic, Error, EvalOptions, LockOptions,
    ModuleCalls, ProjectOptions, ProjectRequest, Runtime, Value, VmOptions,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage: curve-plugins RUNTIME (lock | describe | draw) PLUGIN \
                     [NAME=JSON ...] [--packages DIR] [--offline]";

/// The project that defines the dependencies a plugin may use. A plugin's build
/// runs its own code, which can change any file in its bundle, so a dependency is
/// accepted only if its files match this project's build. Its code is not checked.
const TRUSTED: [(&str, &[u8]); 2] = [
    ("mix.exs", include_bytes!("../trusted/mix.exs")),
    ("mix.lock", include_bytes!("../trusted/mix.lock")),
];

/// Each application's files in a bundle, by application and relative path.
type Applications = BTreeMap<String, BTreeMap<String, Vec<u8>>>;

/// Functions a plugin may call. A dependency's own calls are not checked: the plugin
/// can reach them only through these.
fn allowed(module: &str, function: &str, arity: u32) -> bool {
    match module {
        "Elixir.Curves"
        | "Elixir.Curves.Transform"
        | "Elixir.Enum"
        | "Elixir.List"
        | "Elixir.Map" => true,
        "Elixir.Curves.Svg" => function == "render",
        // These take a module and function to call later, which the report cannot see.
        "Elixir.Zoi" => !matches!(function, "lazy" | "refine" | "transform"),
        "erlang" => matches!(
            (function, arity),
            ("get_module_info", 1 | 2)
                | (
                    "+" | "-" | "*" | "/" | "div" | "rem" | "==" | "<" | ">" | "=<" | ">=",
                    2
                )
                | (
                    "abs" | "float" | "round" | "trunc" | "length" | "hd" | "tl",
                    1
                )
        ),
        _ => false,
    }
}

/// Instructions that call a function chosen at runtime or exchange messages.
const REFUSED: [&str; 6] = [
    "apply",
    "apply_last",
    "send",
    "loop_rec",
    "wait",
    "wait_timeout",
];

const SCHEMA: &str = "Plugin.schema() |> Zoi.to_json_schema() |> JSON.encode!()";
const DRAW: &str = r##"
case Plugin.draw(JSON.decode!(params)) do
  {:ok, svg} -> {:ok, svg}
  {:error, errors} -> {:error, Enum.map(errors, &"#{Enum.join(&1.path, ".")}: #{&1.message}")}
end
"##;

/// Parses each application resource file, as an ASCII binary, with the scanner and
/// parser OTP uses to load one. A file that is not exactly one term becomes nil.
const RESOURCES: &str = r#"
for file <- files do
  with {:ok, tokens, _end} <- :erl_scan.string(String.to_charlist(file)),
       {:ok, term} <- :erl_parse.parse_term(tokens),
       do: term,
       else: (_ -> nil)
end
"#;

struct Args {
    runtime: PathBuf,
    command: String,
    plugin: PathBuf,
    params: serde_json::Map<String, serde_json::Value>,
    options: ProjectOptions,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Args> {
    let mut positional = Vec::new();
    let mut params = serde_json::Map::new();
    // The plugins' mix.exs files read no files, and their dependencies are checked
    // against the trusted build, which a stale package build cannot pass.
    let mut options = ProjectOptions {
        calls: true,
        reuse_package_builds: true,
        ..ProjectOptions::default()
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--packages" => {
                options.package_directory = Some(args.next().context(USAGE)?.into());
            }
            "--offline" => options.download = false,
            _ if positional.len() == 3 => {
                let (name, value) = arg.split_once('=').context(USAGE)?;
                let value = serde_json::from_str(value)
                    .unwrap_or_else(|_| serde_json::Value::String(value.into()));
                params.insert(name.into(), value);
            }
            _ => positional.push(arg),
        }
    }
    let [runtime, command, plugin] = <[String; 3]>::try_from(positional).ok().context(USAGE)?;
    Ok(Args {
        runtime: runtime.into(),
        command,
        plugin: plugin.into(),
        params,
        options,
    })
}

/// The calls in `module` that the allowlist refuses, with their lines.
fn refusals(module: &ModuleCalls) -> Vec<String> {
    let calls = module.imports.iter().chain(&module.funs);
    let calls = calls
        .filter(|call| !allowed(&call.module, &call.function, call.arity))
        .map(|call| {
            let name = call.module.strip_prefix("Elixir.").unwrap_or(&call.module);
            format!("{name}.{}/{} {:?}", call.function, call.arity, call.lines)
        });
    let instructions = module
        .instructions
        .iter()
        .filter(|instruction| REFUSED.contains(&instruction.name.as_str()))
        .map(|instruction| format!("{} {:?}", instruction.name, instruction.lines));
    calls.chain(instructions).collect()
}

/// Prints each application's module count, checks the plugin's own modules, and
/// refuses a bundle with no report for the plugin or with a dependency whose files
/// differ from the trusted build's.
fn check(
    plugin: &str,
    calls: &[CallReport],
    applications: &Applications,
    trusted: &Applications,
) -> Vec<String> {
    let mut refused = Vec::new();
    if !calls.iter().any(|report| report.application == plugin) {
        refused.push(format!("no call report for {plugin}"));
    }
    for report in calls {
        let role = if report.application == plugin {
            for module in &report.modules {
                let name = module
                    .module
                    .strip_prefix("Elixir.")
                    .unwrap_or(&module.module);
                refused.extend(
                    refusals(module)
                        .into_iter()
                        .map(|call| format!("{name} calls {call}")),
                );
            }
            "checked against the allowlist"
        } else if trusted
            .get(&report.application)
            .is_some_and(|files| applications.get(&report.application) == Some(files))
        {
            "matches the trusted build"
        } else {
            refused.push(format!(
                "{} does not match the trusted build",
                report.application
            ));
            "refused"
        };
        eprintln!(
            "  {:<11} {:>4} module(s)  {role}",
            report.application,
            report.modules.len()
        );
    }
    refused
}

/// The plugin's application resource may start only the plugin's own modules and
/// the `allowed` applications, which the trusted project starts. The VM starts the
/// entry application with its `mod` callback and its `applications`, which no call
/// report covers.
fn startup(plugin: &str, modules: &[&str], resource: &Value, allowed: &[&str]) -> Vec<String> {
    let Some(resource) = properties(resource, plugin) else {
        return vec![format!("expected a valid .app file for {plugin}")];
    };
    let mut refused = Vec::new();
    for key in ["applications", "optional_applications"] {
        match resource.get(key).map(|apps| atoms(apps)) {
            None => {}
            Some(Some(apps)) => refused.extend(
                apps.into_iter()
                    .filter(|app| !allowed.contains(app))
                    .map(|app| format!("the plugin starts {app}")),
            ),
            Some(None) => refused.push(format!("the plugin's {key} is not a list of names")),
        }
    }
    for key in ["included_applications", "start_phases"] {
        let unset = |value: &Value| match value {
            Value::List(items) => items.is_empty(),
            Value::Atom(atom) => atom == "undefined",
            _ => false,
        };
        if resource.get(key).is_some_and(|value| !unset(value)) {
            refused.push(format!("the plugin sets {key}"));
        }
    }
    match resource.get("mod") {
        None => {}
        Some(Value::List(items)) if items.is_empty() => {}
        Some(Value::Tuple(items)) if matches!(items.as_slice(), [Value::Atom(module), _] if modules.contains(&module.as_str())) =>
            {}
        Some(_) => refused.push("the plugin's start module is not one of its modules".into()),
    }
    refused
}

/// The properties of an `{application, name, properties}` resource, or None if it
/// has another shape, another name, or a property twice.
fn properties<'a>(resource: &'a Value, name: &str) -> Option<BTreeMap<&'a str, &'a Value>> {
    let Value::Tuple(items) = resource else {
        return None;
    };
    let [Value::Atom(kind), Value::Atom(app), Value::List(entries)] = items.as_slice() else {
        return None;
    };
    if kind != "application" || app != name {
        return None;
    }
    let mut properties = BTreeMap::new();
    for entry in entries {
        let Value::Tuple(pair) = entry else {
            return None;
        };
        let [Value::Atom(key), value] = pair.as_slice() else {
            return None;
        };
        if properties.insert(key.as_str(), value).is_some() {
            return None;
        }
    }
    Some(properties)
}

/// The names in a list of atoms.
fn atoms(value: &Value) -> Option<Vec<&str>> {
    let Value::List(items) = value else {
        return None;
    };
    items
        .iter()
        .map(|item| match item {
            Value::Atom(atom) => Some(atom.as_str()),
            _ => None,
        })
        .collect()
}

/// Reads the entry application's resource from `bundle`.
fn resource(bundle: &ApplicationBundle) -> Result<Vec<u8>> {
    let app = bundle.application();
    let path = bundle.path().join(format!("lib/{app}/ebin/{app}.app"));
    std::fs::read(&path).with_context(|| format!("read {}", path.display()))
}

/// Parses application resource files with [`RESOURCES`] in a VM with no grants and
/// no application.
async fn parse_resources(runtime: &Runtime, files: Vec<Vec<u8>>) -> Result<Vec<Value>> {
    let vm = runtime.start(VmOptions::default()).await?;
    let mut options = EvalOptions::default();
    let files = files.into_iter().map(Value::binary).collect();
    options.binding.insert("files".into(), Value::List(files));
    let result = eval(&vm, RESOURCES, options).await;
    vm.shutdown().await.result?;
    match result? {
        Value::List(terms) => Ok(terms),
        _ => bail!("expected a list of parsed application resources"),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<ExitCode> {
    let args = parse(std::env::args().skip(1))?;
    let runtime = Runtime::load(&args.runtime)?;
    let project = ProjectRequest::from_directory(&args.plugin)?;
    let name = args.plugin.display().to_string();

    if args.command == "lock" {
        eprintln!("resolving {name}");
        anyhow::ensure!(
            args.options.download,
            "the lock command requires network access"
        );
        let options = LockOptions {
            limits: args.options.limits,
            packages: args.options.packages,
        };
        return match runtime.lock_project(project, options).await {
            Ok(lock) => {
                let path = args.plugin.join("mix.lock");
                std::fs::write(&path, lock)?;
                eprintln!("wrote {}", path.display());
                Ok(ExitCode::SUCCESS)
            }
            Err(Error::Compile { diagnostics }) => Ok(report(diagnostics)),
            Err(error) => Err(error.into()),
        };
    }

    eprintln!("compiling the trusted dependencies");
    let files = TRUSTED.map(|(path, bytes)| (path.to_owned(), bytes.to_vec()));
    let trusted = ProjectRequest {
        files: files.into(),
    };
    let (trusted, _) = match compile(&runtime, trusted, &args.options).await? {
        Ok(compiled) => compiled,
        Err(diagnostics) => return Ok(report(diagnostics)),
    };
    let mut trusted_applications = applications(trusted.path())?;
    trusted_applications.remove(trusted.application());

    eprintln!("compiling {name}");
    let (bundle, calls) = match compile(&runtime, project, &args.options).await? {
        Ok(compiled) => compiled,
        Err(diagnostics) => return Ok(report(diagnostics)),
    };
    let plugin = bundle.application();
    let mut refused = check(
        plugin,
        &calls,
        &applications(bundle.path())?,
        &trusted_applications,
    );
    // The VM applies sys.config before starting the applications, so configuration
    // could change how a trusted dependency behaves. Plugins have none.
    let config = |bundle: &ApplicationBundle| std::fs::read(bundle.path().join("sys.config"));
    if config(&bundle)? != config(&trusted)? {
        refused.push("the plugin has configuration".into());
    }
    let plugin_resource = resource(&bundle)?;
    if plugin_resource.is_ascii() {
        let terms = parse_resources(&runtime, vec![resource(&trusted)?, plugin_resource]).await?;
        let [trusted_resource, plugin_resource] = terms.as_slice() else {
            bail!(
                "expected two parsed application resources, got {}",
                terms.len()
            );
        };
        let allowed = properties(trusted_resource, trusted.application())
            .and_then(|properties| atoms(properties.get("applications")?))
            .context("the trusted project's application resource")?;
        let modules: Vec<&str> = calls
            .iter()
            .filter(|report| report.application == plugin)
            .flat_map(|report| report.modules.iter().map(|module| module.module.as_str()))
            .collect();
        refused.extend(startup(plugin, &modules, plugin_resource, &allowed));
    } else {
        refused.push("the plugin's application resource is not ASCII".into());
    }
    if !refused.is_empty() {
        eprintln!("refused {plugin}:");
        for call in refused {
            eprintln!("  {call}");
        }
        return Ok(ExitCode::from(2));
    }

    let mut vm_options = VmOptions::default();
    vm_options.app_dir = Some(bundle.path().into());
    let vm = runtime.start(vm_options).await?;
    let result = match args.command.as_str() {
        "describe" => describe(&vm).await,
        "draw" => draw(&vm, args.params).await,
        _ => Err(anyhow::anyhow!(USAGE)),
    };
    vm.shutdown().await.result?;
    result
}

/// The project's bundle and call reports, or its diagnostics.
async fn compile(
    runtime: &Runtime,
    project: ProjectRequest,
    options: &ProjectOptions,
) -> Result<Result<(ApplicationBundle, Vec<CallReport>), Vec<CompileDiagnostic>>> {
    match runtime.compile_project(project, options.clone()).await {
        Ok(Compilation { bundle, calls, .. }) => {
            Ok(Ok((bundle, calls.context("no call reports")?)))
        }
        Err(Error::Compile { diagnostics }) => Ok(Err(diagnostics)),
        Err(error) => Err(error.into()),
    }
}

fn applications(bundle: &Path) -> Result<Applications> {
    fn read(directory: &Path, prefix: &str, files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type()?.is_dir() {
                read(&entry.path(), &format!("{name}/"), files)?;
            } else {
                files.insert(name, std::fs::read(entry.path())?);
            }
        }
        Ok(())
    }
    let mut applications = Applications::new();
    for entry in std::fs::read_dir(bundle.join("lib"))? {
        let entry = entry?;
        let files = applications
            .entry(entry.file_name().to_string_lossy().into_owned())
            .or_default();
        read(&entry.path(), "", files)?;
    }
    Ok(applications)
}

/// Prints diagnostics with their file and line.
fn report(diagnostics: Vec<CompileDiagnostic>) -> ExitCode {
    for diagnostic in diagnostics {
        let file = diagnostic.file.unwrap_or_default();
        let line = diagnostic
            .line
            .map(|line| format!(":{line}"))
            .unwrap_or_default();
        eprintln!("{file}{line}: {}", diagnostic.message);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn report(application: &str) -> CallReport {
        CallReport {
            application: application.into(),
            modules: Vec::new(),
            resource: kettlecorn::ApplicationResource::Invalid,
        }
    }

    fn bundle(applications: &[(&str, &[u8])]) -> Applications {
        applications
            .iter()
            .map(|(app, bytes)| {
                let files = [("ebin/module.beam".to_owned(), bytes.to_vec())];
                ((*app).to_owned(), files.into())
            })
            .collect()
    }

    #[test]
    fn refuses_a_bundle_without_the_plugins_report() {
        let trusted = bundle(&[("curves", b"curves")]);
        let refused = check("plugin", &[report("curves")], &trusted, &trusted);
        assert_eq!(refused, ["no call report for plugin"]);
    }

    #[test]
    fn refuses_a_dependency_that_differs_from_the_trusted_build() {
        let trusted = bundle(&[("curves", b"curves")]);
        let applications = bundle(&[("plugin", b""), ("curves", b"changed"), ("other", b"")]);
        let reports = [report("plugin"), report("curves"), report("other")];
        let refused = check("plugin", &reports, &applications, &trusted);
        assert_eq!(
            refused,
            [
                "curves does not match the trusted build",
                "other does not match the trusted build"
            ]
        );
        let applications = bundle(&[("plugin", b""), ("curves", b"curves")]);
        let refused = check("plugin", &reports[..2], &applications, &trusted);
        assert!(refused.is_empty(), "{refused:?}");
    }

    fn atom(name: &str) -> Value {
        Value::Atom(name.into())
    }

    fn resource(name: &str, properties: Vec<(&str, Value)>) -> Value {
        let properties = properties
            .into_iter()
            .map(|(key, value)| Value::Tuple(vec![atom(key), value]))
            .collect();
        Value::Tuple(vec![
            atom("application"),
            atom(name),
            Value::List(properties),
        ])
    }

    fn names(names: &[&str]) -> Value {
        Value::List(names.iter().map(|name| atom(name)).collect())
    }

    #[test]
    fn refuses_a_resource_that_starts_more_than_the_plugin_and_trusted_applications() {
        let trusted = ["kernel", "stdlib", "curves"];
        let modules = ["Elixir.Plugin"];
        let plugin = resource(
            "plugin",
            vec![
                ("applications", names(&["kernel", "curves"])),
                ("optional_applications", names(&[])),
                ("included_applications", names(&[])),
                ("mod", Value::Tuple(vec![atom("Elixir.Plugin"), names(&[])])),
            ],
        );
        assert!(startup("plugin", &modules, &plugin, &trusted).is_empty());

        let plugin = resource(
            "plugin",
            vec![
                ("applications", names(&["kernel", "ssl"])),
                ("included_applications", names(&["curves"])),
                ("start_phases", Value::List(vec![atom("go")])),
                ("mod", Value::Tuple(vec![atom("Elixir.Zoi"), names(&[])])),
            ],
        );
        assert_eq!(
            startup("plugin", &modules, &plugin, &trusted),
            [
                "the plugin starts ssl",
                "the plugin sets included_applications",
                "the plugin sets start_phases",
                "the plugin's start module is not one of its modules",
            ]
        );
    }

    #[test]
    fn refuses_a_resource_for_another_application_or_with_a_repeated_property() {
        let trusted = [];
        let refusal = ["expected a valid .app file for plugin"];
        let other = resource("other", vec![]);
        assert_eq!(startup("plugin", &[], &other, &trusted), refusal);
        let repeated = resource(
            "plugin",
            vec![
                ("applications", names(&[])),
                ("applications", names(&["ssl"])),
            ],
        );
        assert_eq!(startup("plugin", &[], &repeated, &trusted), refusal);
        assert_eq!(startup("plugin", &[], &atom("nil"), &trusted), refusal);
    }
}
