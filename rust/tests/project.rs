use kettlecorn::{
    ApplicationCache, CompileOutcome, EvalOptions, ProjectOptions, ProjectRequest, Runtime, Value,
    VmOptions,
};
use std::path::{Path, PathBuf};

fn runtime() -> Option<Runtime> {
    std::env::var_os("KETTLECORN_TEST_RUNTIME").map(|path| Runtime::load(path).unwrap())
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn offline(package_directory: &Path) -> ProjectOptions {
    ProjectOptions {
        calls: true,
        cache: ApplicationCache::Disabled,
        package_directory: Some(package_directory.into()),
        packages: ApplicationCache::Disabled,
        download: false,
        ..ProjectOptions::default()
    }
}

fn project() -> ProjectRequest {
    ProjectRequest::from_directory(fixtures().join("project")).unwrap()
}

fn lock_error(outcome: CompileOutcome) -> String {
    match outcome {
        CompileOutcome::Failed { mut diagnostics } => {
            let diagnostic = diagnostics.remove(0);
            assert_eq!(diagnostic.file.as_deref(), Some("mix.lock"));
            diagnostic.message
        }
        CompileOutcome::Compiled { .. } => panic!("expected a lock diagnostic"),
    }
}

#[tokio::test]
async fn compiles_a_project_with_its_locked_package_and_reports_each_application() {
    let Some(runtime) = runtime() else {
        return;
    };
    let outcome = runtime
        .compile_project(project(), offline(&fixtures().join("packages")))
        .await
        .unwrap();
    let CompileOutcome::Compiled { bundle, calls, .. } = outcome else {
        panic!("{outcome:?}");
    };
    let applications: Vec<_> = calls
        .unwrap()
        .into_iter()
        .map(|report| report.application)
        .collect();
    assert_eq!(applications, ["greeter", "greeting"]);

    let mut options = VmOptions::default();
    options.app_dir = Some(bundle.path().into());
    let vm = runtime.start(options).await.unwrap();
    let evaluation = vm
        .eval(r#"Greeter.hello("ada")"#, EvalOptions::default())
        .await
        .unwrap();
    assert_eq!(
        evaluation.result.unwrap().value,
        Some(Value::from("HELLO, ADA!"))
    );
    vm.shutdown().await.result.unwrap();
}

#[tokio::test]
async fn refuses_packages_that_are_missing_or_do_not_match_the_lock() {
    let Some(runtime) = runtime() else {
        return;
    };
    let empty = tempfile::tempdir().unwrap();
    let message = lock_error(
        runtime
            .compile_project(project(), offline(empty.path()))
            .await
            .unwrap(),
    );
    assert!(message.contains("greeting 0.1.0"), "{message}");

    let tampered = tempfile::tempdir().unwrap();
    let mut tarball = std::fs::read(fixtures().join("packages/greeting-0.1.0.tar")).unwrap();
    tarball[600] ^= 1;
    std::fs::write(tampered.path().join("greeting-0.1.0.tar"), tarball).unwrap();
    let message = lock_error(
        runtime
            .compile_project(project(), offline(tampered.path()))
            .await
            .unwrap(),
    );
    assert!(message.contains("greeting 0.1.0"), "{message}");
}

#[tokio::test]
async fn reads_the_lock_without_evaluating_it() {
    let Some(runtime) = runtime() else {
        return;
    };
    let mut request = project();
    request.files.insert(
        "mix.lock".into(),
        br#"%{"greeting": System.halt()}"#.to_vec(),
    );
    let message = lock_error(
        runtime
            .compile_project(request, offline(&fixtures().join("packages")))
            .await
            .unwrap(),
    );
    assert!(message.contains("literal"), "{message}");
}

/// Starts a VM on the compiled project and evaluates `code`.
async fn eval(runtime: &Runtime, outcome: CompileOutcome, code: &str) -> Value {
    let CompileOutcome::Compiled { bundle, .. } = outcome else {
        panic!("{outcome:?}");
    };
    let mut options = VmOptions::default();
    options.app_dir = Some(bundle.path().into());
    let vm = runtime.start(options).await.unwrap();
    let evaluation = vm.eval(code, EvalOptions::default()).await.unwrap();
    vm.shutdown().await.result.unwrap();
    evaluation.result.unwrap().value.unwrap()
}

/// The fixture project with `mix.exs` replaced.
fn project_with_mix(mix: &str) -> ProjectRequest {
    let mut request = project();
    request
        .files
        .insert("mix.exs".into(), mix.as_bytes().to_vec());
    request
}

#[tokio::test]
async fn unpacks_a_package_under_the_application_name_the_lock_gives_it() {
    let Some(runtime) = runtime() else {
        return;
    };
    // The `greeting` application published as the Hex package `greeting_package`.
    let packages = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures().join("packages/greeting-0.1.0.tar"),
        packages.path().join("greeting_package-0.1.0.tar"),
    )
    .unwrap();
    let mut request = project_with_mix(
        "defmodule Greeter.MixProject do\n  use Mix.Project\n  \
         def project, do: [app: :greeter, version: \"0.1.0\", \
         deps: [{:greeting, \"~> 0.1\", hex: :greeting_package}]]\nend\n",
    );
    let lock = String::from_utf8(request.files["mix.lock"].clone()).unwrap();
    request.files.insert(
        "mix.lock".into(),
        lock.replace(":hex, :greeting,", ":hex, :greeting_package,")
            .into_bytes(),
    );
    let outcome = runtime
        .compile_project(request, offline(packages.path()))
        .await
        .unwrap();
    let value = eval(&runtime, outcome, r#"Greeter.hello("ada")"#).await;
    assert_eq!(value, Value::from("HELLO, ADA!"));
}

#[tokio::test]
async fn reports_the_calls_of_a_project_with_no_modules() {
    let Some(runtime) = runtime() else {
        return;
    };
    let mut request = project();
    request.files.retain(|path, _| !path.starts_with("lib/"));
    let options = ProjectOptions {
        calls: true,
        ..offline(&fixtures().join("packages"))
    };
    let outcome = runtime.compile_project(request, options).await.unwrap();
    let CompileOutcome::Compiled {
        calls: Some(calls), ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    let modules: Vec<_> = calls
        .iter()
        .map(|report| (report.application.as_str(), report.modules.len()))
        .collect();
    assert!(modules.contains(&("greeter", 0)), "{modules:?}");
}
