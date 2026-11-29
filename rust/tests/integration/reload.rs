use crate::support::{compile, request, start_bundle, value};
use kettlecorn::{ApplicationBundle, Error, Purge, ReloadOptions, Runtime, Value};

async fn version(runtime: &Runtime, n: u32) -> ApplicationBundle {
    let source = format!(
        "defmodule Counter do\n  def version, do: {n}\n  def wait, do: (receive do :stop -> :ok end)\nend\n"
    );
    compile(runtime, request("counter", &source)).await
}

#[tokio::test]
async fn reloads_changed_modules_and_refuses_old_code_in_use() {
    let runtime = crate::support::require_runtime!();
    let v1 = version(&runtime, 1).await;
    let vm = start_bundle(&runtime, &v1).await;
    value(&vm, "Process.register(spawn(&Counter.wait/0), :waiter)").await;

    let v2 = version(&runtime, 2).await;
    std::fs::write(
        v2.path().join("sys.config"),
        ["[].", &" ".repeat(9 * 1024 * 1024)].concat(),
    )
    .unwrap();
    let reloaded = vm
        .reload(v2.path(), ReloadOptions::default())
        .await
        .unwrap();
    assert_eq!(reloaded.loaded, ["Elixir.Counter"]);
    assert_eq!(value(&vm, "Counter.version()").await, Some(Value::from(2)));

    let v3 = version(&runtime, 3).await;
    match vm.reload(v3.path(), ReloadOptions::default()).await {
        Err(Error::Reload(kettlecorn::ReloadFailure::Rejected { reason, names })) => {
            assert_eq!(
                (reason, names),
                (
                    kettlecorn::ReloadReason::OldCodeInUse,
                    vec!["Elixir.Counter".into()]
                )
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

fn refusal(result: Result<kettlecorn::Reloaded, Error>) -> (kettlecorn::ReloadReason, Vec<String>) {
    match result {
        Err(Error::Reload(kettlecorn::ReloadFailure::Rejected { reason, names })) => {
            (reason, names)
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn checks_a_reload_before_it_purges_or_replaces_anything() {
    let runtime = crate::support::require_runtime!();
    let v1 = version(&runtime, 1).await;
    let vm = start_bundle(&runtime, &v1).await;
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
        (kettlecorn::ReloadReason::NoProcess, vec!["missing".into()])
    );
    let taken = compile(
        &runtime,
        request(
            "other",
            "defmodule Counter do\n  def version, do: :other\nend\n",
        ),
    )
    .await;
    assert_eq!(
        refusal(vm.reload(taken.path(), ReloadOptions::default()).await),
        (
            kettlecorn::ReloadReason::ModuleConflict,
            vec!["Elixir.Counter".into()]
        )
    );
    let app_file = v3.path().join("lib/counter/ebin/counter.app");
    let resource = std::fs::read(&app_file).unwrap();
    std::fs::remove_file(&app_file).unwrap();
    assert!(matches!(
        vm.reload(v3.path(), ReloadOptions::default()).await,
        Err(Error::InvalidRequest(error)) if error.to_string().contains("missing counter.app")
    ));
    std::fs::write(app_file, resource).unwrap();
    let empty = v3.path().join("lib/empty");
    std::fs::create_dir(&empty).unwrap();
    assert!(matches!(
        vm.reload(v3.path(), ReloadOptions::default()).await,
        Err(Error::InvalidRequest(error)) if error.to_string().contains("missing empty.app")
    ));
    std::fs::remove_dir(empty).unwrap();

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
        (
            kettlecorn::ReloadReason::ModuleConflict,
            vec!["Elixir.String".into()]
        )
    );

    let protected = runtime_module.path().join("lib/stdlib/ebin");
    std::fs::create_dir_all(&protected).unwrap();
    std::fs::write(protected.join("stdlib.app"), b"{application,stdlib,[]}.").unwrap();
    assert_eq!(
        refusal(
            vm.reload(runtime_module.path(), ReloadOptions::default())
                .await
        ),
        (
            kettlecorn::ReloadReason::ProtectedApplication,
            vec!["stdlib".into()]
        )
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
