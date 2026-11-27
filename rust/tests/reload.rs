use kettlecorn::{
    ApplicationBundle, ApplicationCache, ApplicationSpec, CompileOptions, CompileOutcome,
    CompileRequest, Error, EvalOptions, Purge, ReloadOptions, Runtime, Value, VmOptions,
};

async fn version(runtime: &Runtime, n: u32) -> ApplicationBundle {
    let source = format!(
        "defmodule Counter do\n  def version, do: {n}\n  def wait, do: (receive do :stop -> :ok end)\nend\n"
    );
    compile(runtime, "counter", source).await
}

async fn compile(runtime: &Runtime, app: &str, source: String) -> ApplicationBundle {
    let request = CompileRequest {
        application: ApplicationSpec {
            name: app.into(),
            version: "1.0.0".into(),
            applications: ["kernel", "stdlib", "elixir"].map(String::from).into(),
            start_module: None,
        },
        sources: [("lib/counter.ex".into(), source.into_bytes())].into(),
        dependencies: Vec::new(),
    };
    let options = CompileOptions {
        cache: ApplicationCache::Disabled,
        ..CompileOptions::default()
    };
    match runtime.compile(request, options).await.unwrap() {
        CompileOutcome::Compiled { bundle, .. } => bundle,
        CompileOutcome::Failed { diagnostics } => panic!("{diagnostics:?}"),
    }
}

async fn value(vm: &kettlecorn::Vm, code: &str) -> Option<Value> {
    vm.eval(code, EvalOptions::default())
        .await
        .unwrap()
        .result
        .unwrap()
        .value
}

#[tokio::test]
async fn reloads_changed_modules_and_refuses_old_code_in_use() {
    let Some(path) = std::env::var_os("KETTLECORN_TEST_RUNTIME") else {
        return;
    };
    let runtime = Runtime::load(path).unwrap();
    let v1 = version(&runtime, 1).await;
    let mut options = VmOptions::default();
    options.app_dir = Some(v1.path().into());
    let vm = runtime.start(options).await.unwrap();
    value(&vm, "Process.register(spawn(&Counter.wait/0), :waiter)").await;

    let reloaded = vm
        .reload(version(&runtime, 2).await.path(), ReloadOptions::default())
        .await
        .unwrap();
    assert_eq!(reloaded.loaded, ["Elixir.Counter"]);
    assert_eq!(value(&vm, "Counter.version()").await, Some(Value::from(2)));

    let v3 = version(&runtime, 3).await;
    match vm.reload(v3.path(), ReloadOptions::default()).await {
        Err(Error::Reload { reason, names }) => {
            assert_eq!(
                (reason.as_str(), names),
                ("old_code_in_use", vec!["Elixir.Counter".into()])
            );
        }
        other => panic!("{other:?}"),
    }
    let hard = ReloadOptions {
        purge: Purge::Hard,
        ..ReloadOptions::default()
    };
    vm.reload(v3.path(), hard).await.unwrap();
    assert_eq!(value(&vm, "Counter.version()").await, Some(Value::from(3)));
    vm.shutdown().await.result.unwrap();
}

fn refusal(result: Result<kettlecorn::Reloaded, Error>) -> (String, Vec<String>) {
    match result {
        Err(Error::Reload { reason, names }) => (reason, names),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn checks_a_reload_before_it_purges_or_replaces_anything() {
    let Some(path) = std::env::var_os("KETTLECORN_TEST_RUNTIME") else {
        return;
    };
    let runtime = Runtime::load(path).unwrap();
    let v1 = version(&runtime, 1).await;
    let mut options = VmOptions::default();
    options.app_dir = Some(v1.path().into());
    let vm = runtime.start(options).await.unwrap();
    value(&vm, "Process.register(spawn(&Counter.wait/0), :waiter)").await;
    let v2 = version(&runtime, 2).await;
    vm.reload(v2.path(), ReloadOptions::default())
        .await
        .unwrap();
    let again = vm
        .reload(v2.path(), ReloadOptions::default())
        .await
        .unwrap();
    assert_eq!((again.loaded.len(), again.unchanged), (0, 1));

    // :waiter runs the old Counter, which a hard purge would kill.
    let v3 = version(&runtime, 3).await;
    let missing = ReloadOptions {
        purge: Purge::Hard,
        code_change: vec!["missing".into()],
        ..ReloadOptions::default()
    };
    assert_eq!(
        refusal(vm.reload(v3.path(), missing).await),
        ("no_process".into(), vec!["missing".into()])
    );
    let taken = compile(
        &runtime,
        "other",
        "defmodule Counter do\n  def version, do: :other\nend\n".into(),
    )
    .await;
    assert_eq!(
        refusal(vm.reload(taken.path(), ReloadOptions::default()).await),
        ("module_conflict".into(), vec!["Elixir.Counter".into()])
    );
    let runtime_module = version(&runtime, 3).await;
    std::fs::write(
        runtime_module
            .path()
            .join("lib/counter/ebin/Elixir.String.beam"),
        b"not loaded",
    )
    .unwrap();
    assert_eq!(
        refusal(
            vm.reload(runtime_module.path(), ReloadOptions::default())
                .await
        ),
        ("module_conflict".into(), vec!["Elixir.String".into()])
    );

    assert_eq!(
        value(
            &vm,
            "{Counter.version(), Process.alive?(Process.whereis(:waiter))}"
        )
        .await,
        Some(Value::Tuple(vec![Value::from(2), Value::atom("true")]))
    );
    vm.shutdown().await.result.unwrap();
}
