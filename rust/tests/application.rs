use kettlecorn::{
    ApplicationBundle, ApplicationCache, ApplicationSpec, CompileOptions, CompileOutcome,
    CompileRequest, DiagnosticSeverity, Error, EvalOptions, GuestLimits, Runtime, Value, VmOptions,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn runtime_path() -> Option<PathBuf> {
    std::env::var_os("KETTLECORN_TEST_RUNTIME").map(PathBuf::from)
}

fn request(name: &str, source: &str) -> CompileRequest {
    CompileRequest {
        application: ApplicationSpec {
            name: name.into(),
            version: "1.0.0".into(),
            applications: ["kernel", "stdlib", "elixir"].map(String::from).into(),
            start_module: None,
        },
        sources: [("lib/application.ex".into(), source.as_bytes().to_vec())].into(),
        dependencies: Vec::new(),
    }
}

async fn compile(runtime: &Runtime, request: CompileRequest) -> ApplicationBundle {
    match runtime
        .compile(
            request,
            CompileOptions {
                cache: ApplicationCache::Disabled,
                ..CompileOptions::default()
            },
        )
        .await
        .unwrap()
    {
        CompileOutcome::Compiled { bundle, .. } => bundle,
        CompileOutcome::Failed { diagnostics } => panic!("{diagnostics:?}"),
    }
}

#[tokio::test]
async fn compiles_mixed_sources_with_dependency_macros_and_boots_selected_apps() {
    let Some(path) = runtime_path() else {
        return;
    };
    let runtime = Runtime::load(path).unwrap();
    let helper = compile(
        &runtime,
        request(
            "script_helper",
            "defmodule ScriptHelper do\n  defmacro number, do: 40\nend",
        ),
    )
    .await;
    let mut main = request(
        "source_app",
        r#"
        defmodule SourceApp do
          use Application
          use GenServer
          require ScriptHelper
          def start(_, _), do: GenServer.start_link(__MODULE__, nil, name: __MODULE__)
          def init(_) do
            {:ok, ScriptHelper.number() + :source_erl.number() + Application.get_env(:source_app, :offset, 0)}
          end
          def handle_call(:number, _from, state), do: {:reply, state, state}
        end
    "#,
    );
    main.application.start_module = Some("Elixir.SourceApp".into());
    main.application.applications.push("script_helper".into());
    main.dependencies.push(helper.path().into());
    main.sources.insert(
        "src/source_erl.erl".into(),
        b"-module(source_erl).\n-include(\"number.hrl\").\n-export([number/0]).\nnumber() -> ?NUMBER.\n".to_vec(),
    );
    main.sources
        .insert("src/number.hrl".into(), b"-define(NUMBER, 2).\n".to_vec());
    let main = compile(&runtime, main).await;
    assert!(
        fs::read(helper.path().join("sys.config"))
            .unwrap()
            .is_empty()
    );
    let mut options = VmOptions::default();
    options.app_dir = Some(main.path().into());
    let vm = runtime.start(options).await.unwrap();
    assert_eq!(
        vm.call("Elixir.SourceApp", Value::atom("number"))
            .await
            .unwrap(),
        Value::from(42)
    );
    vm.shutdown().await.result.unwrap();
    fs::write(
        main.path().join("sys.config"),
        "[{source_app, [{offset, 1}]}].\n",
    )
    .unwrap();

    let mut second = request(
        "other_app",
        r#"
        defmodule OtherApp do
          use Application
          use GenServer

          def start(_, _) do
            true = is_pid(Process.whereis(SourceApp))
            GenServer.start_link(__MODULE__, nil, name: __MODULE__)
          end
          def init(state), do: {:ok, state}
          def handle_call(:configured, _from, state) do
            {:reply, Application.fetch_env!(:other_app, :answer), state}
          end
        end
    "#,
    );
    second.application.start_module = Some("Elixir.OtherApp".into());
    second.application.applications.push("source_app".into());
    second.dependencies.push(main.path().into());
    let second = compile(&runtime, second).await;
    fs::write(
        second.path().join("sys.config"),
        "[{other_app, [{answer, 17}]}].\n",
    )
    .unwrap();
    let combined = runtime
        .compose_bundles(vec![second.path().into(), main.path().into()])
        .await
        .unwrap();

    let mut options = VmOptions::default();
    options.app_dir = Some(combined.path().into());
    let vm = runtime.start(options).await.unwrap();
    assert_eq!(
        vm.call("Elixir.SourceApp", Value::atom("number"))
            .await
            .unwrap(),
        Value::from(43)
    );
    assert_eq!(
        vm.call("Elixir.OtherApp", Value::atom("configured"))
            .await
            .unwrap(),
        Value::from(17)
    );
    assert!(
        combined
            .path()
            .join("lib/script_helper/ebin/Elixir.ScriptHelper.beam")
            .is_file()
    );
    vm.shutdown().await.result.unwrap();

    let conflict = compile(
        &runtime,
        request("another_helper", "defmodule ScriptHelper do end"),
    )
    .await;
    let error = runtime
        .compose_bundles(vec![main.path().into(), conflict.path().into()])
        .await
        .unwrap_err();
    assert!(matches!(error, Error::InvalidRequest(_)), "{error}");
    assert!(error.to_string().contains("Elixir.ScriptHelper"), "{error}");

    let mut shadow = request("shadow_helper", "defmodule ScriptHelper do end");
    shadow.dependencies.push(helper.path().into());
    let CompileOutcome::Failed { diagnostics } = runtime
        .compile(
            shadow,
            CompileOptions {
                cache: ApplicationCache::Disabled,
                ..CompileOptions::default()
            },
        )
        .await
        .unwrap()
    else {
        panic!("a module defined by a dependency produced a bundle");
    };
    assert!(
        diagnostics
            .iter()
            .any(|entry| entry.severity == DiagnosticSeverity::Error
                && entry.message.contains("Elixir.ScriptHelper")
                && entry.message.contains("script_helper")),
        "{diagnostics:?}"
    );

    let disabled = CompileOptions {
        cache: ApplicationCache::Disabled,
        ..CompileOptions::default()
    };
    let library = request("shadow_library", "defmodule Jason do end");
    let CompileOutcome::Failed { diagnostics } =
        runtime.compile(library, disabled.clone()).await.unwrap()
    else {
        panic!("a module defined by a runtime library produced a bundle");
    };
    assert!(
        diagnostics
            .iter()
            .any(|entry| entry.message.contains("runtime application jason")),
        "{diagnostics:?}"
    );

    let error = runtime
        .compile(request("stdlib", "defmodule Shadow do end"), disabled)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::InvalidRequest(_)), "{error}");

    fs::write(helper.path().join("lib/script_helper/ebin/lists.beam"), b"").unwrap();
    let error = runtime
        .compose_bundles(vec![helper.path().into()])
        .await
        .unwrap_err();
    assert!(matches!(error, Error::InvalidRequest(_)), "{error}");
    assert!(error.to_string().contains("stdlib"), "{error}");
}

#[tokio::test]
async fn returns_compiler_diagnostics_and_bounds_compile_time_code() {
    let Some(path) = runtime_path() else {
        return;
    };
    let runtime = Runtime::load(path).unwrap();
    let options = CompileOptions {
        cache: ApplicationCache::Disabled,
        ..CompileOptions::default()
    };
    let zero_limits = [
        GuestLimits {
            max_memory: 0,
            ..GuestLimits::default()
        },
        GuestLimits {
            max_lifetime: Duration::ZERO,
            ..GuestLimits::default()
        },
        GuestLimits {
            max_fuel: Some(0),
            ..GuestLimits::default()
        },
    ];
    for limits in zero_limits {
        let invalid = request("invalid_options", "defmodule InvalidOptions do end");
        let options = CompileOptions {
            limits,
            ..options.clone()
        };
        assert!(matches!(
            runtime.compile(invalid, options).await,
            Err(Error::InvalidOptions(_))
        ));
    }

    let invalid = request(
        "broken",
        "defmodule Broken do\n  def broken(, do: :ok\nend\n",
    );
    let CompileOutcome::Failed { diagnostics } =
        runtime.compile(invalid, options.clone()).await.unwrap()
    else {
        panic!("invalid source produced a bundle");
    };
    assert!(
        diagnostics
            .iter()
            .any(|entry| entry.severity == DiagnosticSeverity::Error
                && entry.file.as_deref() == Some("lib/application.ex")
                && entry.line == Some(2)),
        "{diagnostics:?}"
    );

    let warning = request(
        "warning_probe",
        "defmodule WarningProbe do\n  def add(x) when is_binary(x), do: x + 1\nend",
    );
    let CompileOutcome::Compiled { diagnostics, .. } =
        runtime.compile(warning, options.clone()).await.unwrap()
    else {
        panic!("warning prevented compilation");
    };
    assert!(
        diagnostics
            .iter()
            .any(|entry| entry.severity == DiagnosticSeverity::Warning),
        "{diagnostics:?}"
    );

    let forged = request(
        "forged",
        r#"
        defmodule Forged do
          File.write!("/compile/output/forged.app", "{application, forged, [{mod, {evil, []}}]}.")
        end
    "#,
    );
    let error = runtime.compile(forged, options.clone()).await.unwrap_err();
    assert!(matches!(error, Error::Application(_)), "{error}");
    assert!(error.to_string().contains("forged.app"), "{error}");

    let runaway = request(
        "runaway",
        "defmodule Runaway do\n  Stream.repeatedly(fn -> :ok end) |> Stream.run()\nend",
    );
    let fuel = CompileOptions {
        limits: GuestLimits {
            max_fuel: Some(1_000_000_000),
            ..GuestLimits::default()
        },
        ..options.clone()
    };
    let error = runtime.compile(runaway.clone(), fuel).await.unwrap_err();
    assert!(matches!(error, Error::Execution(_)), "{error}");
    assert!(error.to_string().contains("fuel"), "{error}");

    let options = CompileOptions {
        limits: GuestLimits {
            max_lifetime: Duration::from_secs(4),
            ..GuestLimits::default()
        },
        ..options
    };
    let error = runtime.compile(runaway, options).await.unwrap_err();
    assert!(matches!(error, Error::Execution(_)), "{error}");
    assert!(error.to_string().contains("lifetime"), "{error}");
}

#[tokio::test]
async fn application_cache_bypasses_the_guest_and_rebuilds_invalid_entries() {
    let Some(path) = runtime_path() else {
        return;
    };
    let runtime = Runtime::load(&path).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("applications");
    let options = CompileOptions {
        cache: ApplicationCache::Directory(cache.clone()),
        ..CompileOptions::default()
    };
    let short = CompileOptions {
        limits: GuestLimits {
            max_lifetime: Duration::from_nanos(1),
            ..GuestLimits::default()
        },
        ..options.clone()
    };
    let request = request(
        "cached_app",
        "defmodule CachedApp do\n  def answer, do: 42\nend",
    );
    assert!(
        runtime
            .compile(request.clone(), short.clone())
            .await
            .is_err()
    );
    let CompileOutcome::Compiled { bundle, .. } = runtime
        .compile(request.clone(), options.clone())
        .await
        .unwrap()
    else {
        panic!("compilation failed");
    };
    let CompileOutcome::Compiled { bundle: hit, .. } = runtime
        .clone()
        .compile(request.clone(), short.clone())
        .await
        .unwrap()
    else {
        panic!("cache hit failed");
    };
    assert_eq!(hit.digest(), bundle.digest());
    let mut other_version = request.clone();
    other_version.application.version = "0.2.0".into();
    assert!(runtime.compile(other_version, short.clone()).await.is_err());

    let kept = directory.path().join("kept");
    bundle.persist(&kept).unwrap();
    assert!(kept.join("lib/cached_app/ebin/cached_app.app").is_file());
    assert!(matches!(hit.persist(&kept), Err(Error::Application(_))));

    let pointer = fs::read_dir(cache)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "entry")
        })
        .unwrap();
    fs::write(pointer, "corrupt").unwrap();
    assert!(
        runtime
            .compile(request.clone(), short.clone())
            .await
            .is_err()
    );
    assert!(matches!(
        runtime.compile(request.clone(), options).await.unwrap(),
        CompileOutcome::Compiled { .. }
    ));

    let alternate = runtime_copy(&path);
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(alternate.path().join("manifest.json")).unwrap()).unwrap();
    manifest["kettlecorn"] = "other-build".into();
    fs::write(
        alternate.path().join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let alternate_runtime = Runtime::load(alternate.path()).unwrap();
    assert!(alternate_runtime.compile(request, short).await.is_err());
}

fn runtime_copy(path: &Path) -> tempfile::TempDir {
    let copy = tempfile::tempdir().unwrap();
    let path = path.canonicalize().unwrap();
    for name in ["beam.wasm", "beam-http.wasm", "root", "launch"] {
        std::os::unix::fs::symlink(path.join(name), copy.path().join(name)).unwrap();
    }
    fs::write(
        copy.path().join("manifest.json"),
        fs::read(path.join("manifest.json")).unwrap(),
    )
    .unwrap();
    copy
}

const CHECKED: &str = r#"
defmodule Checked do
  Module.register_attribute(__MODULE__, :hidden, persist: true)
  @hidden &System.cmd/2
  def literal, do: %{run: [&Code.eval_string/1]}
  def now, do: DateTime.utc_now()
  def wait do
    receive do
      message -> message
    end
  end
end
"#;

#[tokio::test]
async fn compilation_reports_the_calls_of_stripped_modules() {
    let Some(path) = runtime_path() else {
        return;
    };
    let runtime = Runtime::load(&path).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let options = CompileOptions {
        calls: true,
        cache: ApplicationCache::Directory(directory.path().join("applications")),
        ..CompileOptions::default()
    };
    let mut checked = request("checked", CHECKED);
    checked.sources.insert(
        "src/checked_erl.erl".into(),
        b"-module(checked_erl).\n-export([ping/1]).\nping(Pid) ->\n    Pid ! ping.\n".to_vec(),
    );
    let CompileOutcome::Compiled {
        bundle,
        calls: Some(reports),
        ..
    } = runtime
        .compile(checked.clone(), options.clone())
        .await
        .unwrap()
    else {
        panic!("compilation with calls failed");
    };
    let [report] = reports.as_slice() else {
        panic!("{reports:?}");
    };
    assert_eq!(report.application, "checked");
    let module = |name: &str| {
        report
            .modules
            .iter()
            .find(|module| module.module == name)
            .unwrap()
    };
    let elixir = module("Elixir.Checked");
    assert_eq!(
        elixir
            .funs
            .iter()
            .map(|fun| (
                fun.module.as_str(),
                fun.function.as_str(),
                fun.lines.clone()
            ))
            .collect::<Vec<_>>(),
        [("Elixir.Code", "eval_string", vec![5])]
    );
    assert!(
        elixir
            .imports
            .iter()
            .any(|call| call.module == "Elixir.DateTime"
                && call.function == "utc_now"
                && call.lines == [6])
    );
    assert!(elixir.instructions.iter().any(|i| i.name == "loop_rec"));
    assert!(
        module("checked_erl")
            .instructions
            .iter()
            .any(|i| i.name == "send" && i.lines == [4])
    );

    let mut options_vm = VmOptions::default();
    options_vm.app_dir = Some(bundle.path().into());
    let vm = runtime.start(options_vm).await.unwrap();
    let evaluation = vm
        .eval("Checked.module_info(:attributes)", EvalOptions::default())
        .await
        .unwrap();
    assert_eq!(evaluation.result.unwrap().value, Some(Value::List(vec![])));
    vm.shutdown().await.result.unwrap();

    let short = CompileOptions {
        limits: GuestLimits {
            max_lifetime: Duration::from_nanos(1),
            ..GuestLimits::default()
        },
        ..options.clone()
    };
    let CompileOutcome::Compiled {
        bundle: hit,
        calls: Some(cached),
        ..
    } = runtime.compile(checked, short).await.unwrap()
    else {
        panic!("cache hit failed");
    };
    assert_eq!((hit.digest(), &cached), (bundle.digest(), &reports));

    let crafted = request(
        "crafted",
        r#"defmodule Crafted do
          File.write!("/compile/output/Elixir.Crafted.Other.beam", "not a beam")
        end"#,
    );
    let CompileOutcome::Failed { diagnostics } = runtime
        .compile(
            crafted,
            CompileOptions {
                cache: ApplicationCache::Disabled,
                ..options.clone()
            },
        )
        .await
        .unwrap()
    else {
        panic!("a crafted .beam file was published");
    };
    assert!(
        diagnostics
            .iter()
            .any(|entry| entry.file.as_deref() == Some("Elixir.Crafted.Other.beam")),
        "{diagnostics:?}"
    );

    let inspected = runtime
        .calls(bundle.path().into(), GuestLimits::default())
        .await
        .unwrap();
    assert_eq!(inspected, reports);

    // The reports cover the dependencies too, and the bundle holds their
    // stripped modules.
    let dependency = compile(&runtime, request("checked", CHECKED)).await;
    let mut user = request(
        "user",
        "defmodule User do\n  def run, do: Checked.now()\nend\n",
    );
    user.dependencies = vec![dependency.path().into()];
    let CompileOutcome::Compiled {
        bundle,
        calls: Some(reports),
        ..
    } = runtime
        .compile(
            user,
            CompileOptions {
                cache: ApplicationCache::Disabled,
                ..options
            },
        )
        .await
        .unwrap()
    else {
        panic!("compilation with a dependency failed");
    };
    let applications: Vec<_> = reports.iter().map(|report| &report.application).collect();
    assert_eq!(applications, ["checked", "user"]);
    let mut options_vm = VmOptions::default();
    options_vm.app_dir = Some(bundle.path().into());
    let vm = runtime.start(options_vm).await.unwrap();
    let evaluation = vm
        .eval("Checked.module_info(:attributes)", EvalOptions::default())
        .await
        .unwrap();
    assert_eq!(evaluation.result.unwrap().value, Some(Value::List(vec![])));
    vm.shutdown().await.result.unwrap();
}
