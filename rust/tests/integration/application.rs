use crate::support::{
    cache_hit_limits, compile, request, runtime_path, start_bundle, uncached_compile, value,
};
use kettlecorn::{
    ApplicationCache, ApplicationResource, Compilation, CompileOptions, CompileRequest,
    DiagnosticSeverity, Error, GuestLimits, Runtime, StartModule, Value, VmOptions,
};
use std::fs;
use std::path::Path;
use std::time::Duration;

#[tokio::test]
async fn persist_rejects_symlinks_before_publishing() {
    let runtime = crate::support::require_runtime!();
    let bundle = compile(
        &runtime,
        request("publish_test", "defmodule PublishTest do end"),
    )
    .await;
    std::os::unix::fs::symlink("app", bundle.path().join("link")).unwrap();
    let destination = tempfile::tempdir().unwrap();
    let publish = bundle.persist(destination.path().join("bundle"));
    assert!(matches!(publish, Err(Error::Application(_))), "{publish:?}");
    assert!(fs::read_dir(destination.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn persist_rejects_changes_to_the_bundle() {
    let runtime = crate::support::require_runtime!();
    let bundle = compile(
        &runtime,
        request("publish_test", "defmodule PublishTest do end"),
    )
    .await;
    fs::write(
        bundle.path().join("sys.config"),
        "[{publish_test, [{changed, true}]}].",
    )
    .unwrap();
    let destination = tempfile::tempdir().unwrap();
    let result = bundle.persist(destination.path().join("bundle"));
    assert!(matches!(result, Err(Error::Application(error))
        if error.to_string().contains("bundle files changed since creation")));
    assert!(fs::read_dir(destination.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn compiles_mixed_sources_with_dependency_macros_and_boots_selected_apps() {
    let runtime = crate::support::require_runtime!();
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
    assert!(
        format!("{error:#}").contains("Elixir.ScriptHelper"),
        "{error}"
    );

    let mut shadow = request("shadow_helper", "defmodule ScriptHelper do end");
    shadow.dependencies.push(helper.path().into());
    let Err(Error::Compile { diagnostics }) = runtime.compile(shadow, uncached_compile()).await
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

    let disabled = uncached_compile();
    let library = request("shadow_library", "defmodule Jason do end");
    let Err(Error::Compile { diagnostics }) = runtime.compile(library, disabled.clone()).await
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
    assert!(format!("{error:#}").contains("stdlib"), "{error}");
}

#[tokio::test]
async fn returns_compiler_diagnostics_and_bounds_compile_time_code() {
    let runtime = crate::support::require_runtime!();
    let options = uncached_compile();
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
    let Err(Error::Compile { diagnostics }) = runtime.compile(invalid, options.clone()).await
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
    let Compilation { diagnostics, .. } = runtime.compile(warning, options.clone()).await.unwrap();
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
          File.write!("/job/output/forged.app", "{application, forged, [{mod, {evil, []}}]}.")
        end
    "#,
    );
    let error = runtime.compile(forged, options.clone()).await.unwrap_err();
    assert!(matches!(error, Error::Application(_)), "{error}");
    assert!(format!("{error:#}").contains("forged.app"), "{error}");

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
    assert!(format!("{error:#}").contains("fuel"), "{error}");

    let options = CompileOptions {
        limits: GuestLimits {
            max_lifetime: Duration::from_secs(4),
            ..GuestLimits::default()
        },
        ..options
    };
    let error = runtime.compile(runaway, options).await.unwrap_err();
    assert!(matches!(error, Error::Execution(_)), "{error}");
    assert!(format!("{error:#}").contains("lifetime"), "{error}");
}

#[tokio::test]
async fn application_cache_bypasses_the_guest_and_rebuilds_invalid_entries() {
    let runtime = crate::support::require_runtime!();
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("applications");
    let options = CompileOptions {
        cache: ApplicationCache::Directory(cache.clone()),
        ..CompileOptions::default()
    };
    let short = CompileOptions {
        limits: cache_hit_limits(&options.limits),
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
    let Compilation { bundle, .. } = runtime
        .compile(request.clone(), options.clone())
        .await
        .unwrap();
    let Compilation { bundle: hit, .. } = runtime
        .clone()
        .compile(request.clone(), short.clone())
        .await
        .unwrap();
    assert_eq!(hit.digest(), bundle.digest());
    let mut other_version = request.clone();
    other_version.application.version = "0.2.0".into();
    assert!(runtime.compile(other_version, short.clone()).await.is_err());

    let kept = directory.path().join("kept");
    bundle.persist(&kept).unwrap();
    assert!(kept.join("lib/cached_app/ebin/cached_app.app").is_file());
    let empty = directory.path().join("empty");
    fs::create_dir(&empty).unwrap();
    assert!(matches!(hit.persist(&empty), Err(Error::Application(_))));
    assert!(fs::read_dir(empty).unwrap().next().is_none());

    let artifact = fs::read_dir(cache)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "bundle")
        })
        .unwrap();
    fs::write(artifact, "corrupt").unwrap();
    assert!(
        runtime
            .compile(request.clone(), short.clone())
            .await
            .is_err()
    );
    assert!(runtime.compile(request.clone(), options).await.is_ok());

    let alternate = runtime_with_different_digest(&runtime_path().unwrap());
    let alternate_runtime = Runtime::load(alternate.path()).unwrap();
    assert!(alternate_runtime.compile(request, short).await.is_err());
}

fn runtime_with_different_digest(path: &Path) -> tempfile::TempDir {
    let copy = tempfile::tempdir().unwrap();
    let path = path.canonicalize().unwrap();
    for name in ["beam.wasm", "beam-http.wasm", "root", "manifest.json"] {
        std::os::unix::fs::symlink(path.join(name), copy.path().join(name)).unwrap();
    }

    let launch = copy.path().join("launch");
    fs::create_dir(&launch).unwrap();
    for entry in fs::read_dir(path.join("launch")).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "application-digest" {
            let mut digest = fs::read_to_string(entry.path()).unwrap();
            let first = if digest.starts_with('0') { "1" } else { "0" };
            digest.replace_range(..1, first);
            fs::write(launch.join(name), digest).unwrap();
        } else {
            std::os::unix::fs::symlink(entry.path(), launch.join(name)).unwrap();
        }
    }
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

fn checked_request() -> CompileRequest {
    let mut checked = request("checked", CHECKED);
    checked.sources.insert(
        "src/checked_erl.erl".into(),
        b"-module(checked_erl).\n-export([ping/1]).\nping(Pid) ->\n    Pid ! ping.\n".to_vec(),
    );
    checked
}

async fn checked_compilation(runtime: &Runtime) -> kettlecorn::Compilation {
    runtime
        .compile(
            checked_request(),
            CompileOptions {
                calls: true,
                ..uncached_compile()
            },
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn compilation_reports_calls_and_boots_stripped_modules() {
    let runtime = crate::support::require_runtime!();
    let compiled = checked_compilation(&runtime).await;
    let bundle = compiled.bundle;
    let reports = compiled.calls.unwrap();
    let [report] = reports.as_slice() else {
        panic!("{reports:?}");
    };
    assert_eq!(report.application, "checked");
    assert_eq!(
        report.resource,
        ApplicationResource::Valid {
            applications: Some(["kernel", "stdlib", "elixir"].map(str::to_owned).into()),
            optional_applications: Some(Vec::new()),
            included_applications: false,
            start_phases: false,
            start_module: StartModule::Absent,
        }
    );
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

    let vm = start_bundle(&runtime, &bundle).await;
    assert_eq!(
        value(&vm, "Checked.module_info(:attributes)").await,
        Some(Value::List(vec![]))
    );
    vm.shutdown().await.result.unwrap();
}

#[tokio::test]
async fn compilation_caches_calls_with_the_bundle() {
    let runtime = crate::support::require_runtime!();
    let directory = tempfile::tempdir().unwrap();
    let options = CompileOptions {
        calls: true,
        cache: ApplicationCache::Directory(directory.path().join("applications")),
        ..CompileOptions::default()
    };
    let checked = checked_request();
    let result = runtime
        .compile(checked.clone(), options.clone())
        .await
        .unwrap();
    let short = CompileOptions {
        limits: cache_hit_limits(&options.limits),
        ..options.clone()
    };
    let Compilation {
        bundle: hit,
        calls: Some(cached),
        ..
    } = runtime.compile(checked, short).await.unwrap()
    else {
        panic!("cache hit failed");
    };
    assert_eq!(
        (hit.digest(), &cached),
        (result.bundle.digest(), result.calls.as_ref().unwrap())
    );
}

#[tokio::test]
async fn compilation_rejects_unreadable_beams_during_inspection() {
    let runtime = crate::support::require_runtime!();
    let crafted = request(
        "crafted",
        r#"defmodule Crafted do
          File.write!("/job/output/Elixir.Crafted.Other.beam", "not a beam")
        end"#,
    );
    let Err(Error::Compile { diagnostics }) = runtime
        .compile(
            crafted,
            CompileOptions {
                cache: ApplicationCache::Disabled,
                calls: true,
                ..CompileOptions::default()
            },
        )
        .await
    else {
        panic!("a crafted .beam file was published");
    };
    assert!(
        diagnostics
            .iter()
            .any(|entry| entry.file.as_deref() == Some("Elixir.Crafted.Other.beam")),
        "{diagnostics:?}"
    );
}

#[tokio::test]
async fn inspects_calls_and_reports_invalid_application_resources() {
    let runtime = crate::support::require_runtime!();
    let compiled = checked_compilation(&runtime).await;
    let bundle = compiled.bundle;
    let reports = compiled.calls.unwrap();
    let inspected = runtime
        .calls(bundle.path().into(), GuestLimits::default())
        .await
        .unwrap();
    assert_eq!(inspected, reports);

    for resource in [
        "{application, checked, [{applications, []}, {applications, [ssl]}]}.",
        "{application, checked, [{env, [{sample, fun erlang:abs/1}]}]}.",
    ] {
        fs::write(bundle.path().join("lib/checked/ebin/checked.app"), resource).unwrap();
        let inspected = runtime
            .calls(bundle.path().into(), GuestLimits::default())
            .await
            .unwrap();
        assert_eq!(inspected[0].resource, ApplicationResource::Invalid);
    }
}

#[tokio::test]
async fn compilation_inspects_and_strips_dependency_modules() {
    let runtime = crate::support::require_runtime!();
    // The reports cover the dependencies too, and the bundle holds their
    // stripped modules.
    let dependency = compile(&runtime, request("checked", CHECKED)).await;
    let mut user = request(
        "user",
        "defmodule User do\n  def run, do: Checked.now()\nend\n",
    );
    user.dependencies = vec![dependency.path().into()];
    let Compilation {
        bundle,
        calls: Some(reports),
        ..
    } = runtime
        .compile(
            user,
            CompileOptions {
                cache: ApplicationCache::Disabled,
                calls: true,
                ..CompileOptions::default()
            },
        )
        .await
        .unwrap()
    else {
        panic!("compilation with a dependency failed");
    };
    let applications: Vec<_> = reports.iter().map(|report| &report.application).collect();
    assert_eq!(applications, ["checked", "user"]);
    let vm = start_bundle(&runtime, &bundle).await;
    assert_eq!(
        value(&vm, "Checked.module_info(:attributes)").await,
        Some(Value::List(vec![]))
    );
    vm.shutdown().await.result.unwrap();
}
