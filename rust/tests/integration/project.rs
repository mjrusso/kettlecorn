use crate::support::{cache_hit_limits, runtime, start_bundle, value};
use kettlecorn::{
    ApplicationCache, Compilation, Error, EvalOptions, LockOptions, ProjectOptions, ProjectRequest,
    Runtime, Value, VmOptions,
};
use std::path::{Path, PathBuf};

#[test]
fn project_directory_reads_share_the_input_budget() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("mix.exs"), b"").unwrap();
    for subdirectory in ["lib", "priv"] {
        let path = root.join(subdirectory);
        std::fs::create_dir(&path).unwrap();
        std::fs::File::create(path.join("large"))
            .unwrap()
            .set_len(33 * 1024 * 1024)
            .unwrap();
    }
    let error = ProjectRequest::from_directory(root).unwrap_err();
    assert!(format!("{error:#}").contains("file is too large"));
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

fn lock_error(outcome: Error) -> String {
    match outcome {
        Error::Compile { mut diagnostics } => {
            let diagnostic = diagnostics.remove(0);
            assert_eq!(diagnostic.file.as_deref(), Some("mix.lock"));
            diagnostic.message
        }
        other => panic!("expected a lock diagnostic, got {other:?}"),
    }
}

#[tokio::test]
async fn compiles_a_project_with_its_locked_package_and_reports_each_application() {
    let runtime = crate::support::require_runtime!();
    let outcome = runtime
        .compile_project(project(), offline(&fixtures().join("packages")))
        .await
        .unwrap();
    let Compilation { bundle, calls, .. } = outcome;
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
async fn rejects_a_lock_for_a_previous_hex_alias() {
    let runtime = crate::support::require_runtime!();
    let mut request = project();
    let mix = request.files.get_mut("mix.exs").unwrap();
    let original = std::str::from_utf8(mix).unwrap();
    let changed = original.replace(
        r#"{:greeting, "~> 0.1"}"#,
        r#"{:greeting, "~> 0.1", hex: :replacement}"#,
    );
    assert_ne!(original, changed);
    *mix = changed.into_bytes();
    let Err(Error::Compile { diagnostics }) = runtime
        .compile_project(request, offline(&fixtures().join("packages")))
        .await
    else {
        panic!("expected a stale lock diagnostic");
    };
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("replacement")),
        "{diagnostics:?}"
    );
}

#[tokio::test]
async fn rejects_path_dependencies_even_when_the_package_is_staged() {
    let runtime = crate::support::require_runtime!();
    let mut request = project();
    let mix = request.files.get_mut("mix.exs").unwrap();
    let original = std::str::from_utf8(mix).unwrap();
    let changed = original.replace(
        r#"{:greeting, "~> 0.1"}"#,
        r#"{:greeting, path: "../deps/greeting"}"#,
    );
    assert_ne!(original, changed);
    *mix = changed.into_bytes();
    let Err(Error::Compile { diagnostics }) = runtime
        .compile_project(request, offline(&fixtures().join("packages")))
        .await
    else {
        panic!("expected the path dependency to be rejected");
    };
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("only Hex packages are supported")),
        "{diagnostics:?}"
    );
}

#[tokio::test]
async fn refuses_packages_that_are_missing_or_do_not_match_the_lock() {
    let runtime = crate::support::require_runtime!();
    let empty = tempfile::tempdir().unwrap();
    let message = lock_error(
        runtime
            .compile_project(project(), offline(empty.path()))
            .await
            .unwrap_err(),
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
            .unwrap_err(),
    );
    assert!(message.contains("greeting 0.1.0"), "{message}");
}

#[tokio::test]
async fn reads_the_lock_without_evaluating_it() {
    let runtime = crate::support::require_runtime!();
    let mut request = project();
    request.files.insert(
        "mix.lock".into(),
        br#"%{"greeting": System.halt()}"#.to_vec(),
    );
    let message = lock_error(
        runtime
            .compile_project(request, offline(&fixtures().join("packages")))
            .await
            .unwrap_err(),
    );
    assert!(message.contains("literal"), "{message}");
}

/// Starts a VM on the compiled project and evaluates `code`.
async fn eval(runtime: &Runtime, outcome: Compilation, code: &str) -> Value {
    let vm = start_bundle(runtime, &outcome.bundle).await;
    let result = value(&vm, code).await.unwrap();
    vm.shutdown().await.result.unwrap();
    result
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
async fn reuses_package_builds_when_only_the_project_code_changes() {
    let runtime = crate::support::require_runtime!();
    let shared = project_with_mix(
        "defmodule Greeter.MixProject do\n  use Mix.Project\n  \
         def project, do: [app: :greeter, version: \"0.1.0\", build_per_environment: false, \
         deps: [{:greeting, \"~> 0.1\"}]]\nend\n",
    );
    for request in [project(), shared] {
        // Let the cache create its directory with private permissions.
        let cache = tempfile::tempdir().unwrap();
        let options = ProjectOptions {
            cache: ApplicationCache::Directory(cache.path().join("cache")),
            reuse_package_builds: true,
            ..offline(&fixtures().join("packages"))
        };
        let code = r#"{Greeter.hello("ada"), Greeting.compiled_at()}"#;
        let compile = async |request: ProjectRequest| {
            let outcome = runtime
                .compile_project(request, options.clone())
                .await
                .unwrap();
            let Value::Tuple(values) = eval(&runtime, outcome, code).await else {
                panic!("expected a tuple");
            };
            values
        };
        let first = compile(request.clone()).await;
        assert_eq!(first[0], Value::from("HELLO, ADA!"));

        let mut edited = request;
        let source = String::from_utf8(edited.files["lib/greeter.ex"].clone()).unwrap();
        edited.files.insert(
            "lib/greeter.ex".into(),
            source
                .replace("Greeting.shout(", "String.downcase(")
                .into_bytes(),
        );
        let second = compile(edited).await;
        assert_eq!(second[0], Value::from("hello, ada!"));
        assert_eq!(second[1], first[1], "the package was compiled again");
    }
}

#[tokio::test]
async fn falls_back_when_the_package_build_report_exceeds_its_budget() {
    let runtime = crate::support::require_runtime!();
    let mut request = project();
    request
        .files
        .get_mut("config/config.exs")
        .unwrap()
        .extend_from_slice(
            br#"
        unless File.dir?("/project/restore") do
          raise String.duplicate("x", 1024 * 1024)
        end
        "#,
        );
    let cache = tempfile::tempdir().unwrap();
    let options = ProjectOptions {
        cache: ApplicationCache::Directory(cache.path().join("cache")),
        reuse_package_builds: true,
        ..offline(&fixtures().join("packages"))
    };
    runtime.compile_project(request, options).await.unwrap();
}

#[tokio::test]
async fn falls_back_when_package_builds_exceed_the_cache_budget() {
    let runtime = crate::support::require_runtime!();
    let mut request = project();
    request
        .files
        .get_mut("config/config.exs")
        .unwrap()
        .extend_from_slice(
            br#"
            File.write!("/project/deps/greeting/lib/cache_padding.ex", """
            defmodule Greeting.CachePadding do
              dir = Mix.Project.app_path()
              File.mkdir_p!(dir)
              File.open!(Path.join(dir, "cache-padding"), [:write, :binary], fn file ->
                {:ok, _} = :file.position(file, 64 * 1024 * 1024)
                :ok = IO.binwrite(file, <<0>>)
              end)
            end
            """)
            "#,
        );
    let cache = tempfile::tempdir().unwrap();
    let options = ProjectOptions {
        cache: ApplicationCache::Directory(cache.path().join("cache")),
        reuse_package_builds: true,
        ..offline(&fixtures().join("packages"))
    };
    runtime.compile_project(request, options).await.unwrap();
}

#[tokio::test]
async fn keys_compiled_projects_by_whether_package_builds_are_reused() {
    let runtime = crate::support::require_runtime!();
    let cache = tempfile::tempdir().unwrap();
    let reuse = ProjectOptions {
        cache: ApplicationCache::Directory(cache.path().join("cache")),
        reuse_package_builds: true,
        ..offline(&fixtures().join("packages"))
    };
    // With no time to run a guest, only a cached bundle compiles.
    let cached_only = |options: &ProjectOptions| ProjectOptions {
        limits: cache_hit_limits(&options.limits),
        ..options.clone()
    };
    let outcome = runtime.compile_project(project(), reuse.clone()).await;
    outcome.unwrap();
    let outcome = runtime
        .compile_project(project(), cached_only(&reuse))
        .await;
    outcome.unwrap();
    let default = ProjectOptions {
        reuse_package_builds: false,
        ..reuse
    };
    let outcome = runtime
        .compile_project(project(), cached_only(&default))
        .await;
    assert!(
        outcome.is_err(),
        "the default build used the bundle built with reuse"
    );
}

#[tokio::test]
async fn compiles_a_project_whose_lock_has_no_prod_packages() {
    let runtime = crate::support::require_runtime!();
    let mut request = project_with_mix(
        "defmodule Greeter.MixProject do\n  use Mix.Project\n  \
         def project, do: [app: :greeter, version: \"0.1.0\", \
         deps: [{:greeting, \"~> 0.1\", only: :dev}]]\nend\n",
    );
    request.files.insert(
        "lib/greeter.ex".into(),
        b"defmodule Greeter do\n  def hello(name), do: \"hi \" <> name\nend\n".to_vec(),
    );
    let outcome = runtime
        .compile_project(request, offline(&fixtures().join("packages")))
        .await
        .unwrap();
    let value = eval(&runtime, outcome, r#"Greeter.hello("ada")"#).await;
    assert_eq!(value, Value::from("hi ada"));
}

#[tokio::test]
async fn reports_the_calls_of_a_project_with_no_modules() {
    let runtime = crate::support::require_runtime!();
    let mut request = project();
    request.files.retain(|path, _| !path.starts_with("lib/"));
    let options = ProjectOptions {
        calls: true,
        ..offline(&fixtures().join("packages"))
    };
    let outcome = runtime.compile_project(request, options).await.unwrap();
    let Compilation {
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

#[tokio::test]
async fn unpacks_a_package_under_the_application_name_the_lock_gives_it() {
    let runtime = crate::support::require_runtime!();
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
async fn compiles_a_project_whose_mix_exs_reads_its_files() {
    let runtime = crate::support::require_runtime!();
    let mut request = project_with_mix(
        "defmodule Greeter.MixProject do\n  use Mix.Project\n  \
         def project, do: [app: :greeter, version: String.trim(File.read!(\"priv/version\")), \
         deps: [{:greeting, \"~> 0.1\"}]]\nend\n",
    );
    request
        .files
        .insert("priv/version".into(), b"0.2.0\n".to_vec());
    let outcome = runtime
        .compile_project(request, offline(&fixtures().join("packages")))
        .await
        .unwrap();
    let value = eval(
        &runtime,
        outcome,
        "to_string(Application.spec(:greeter, :vsn))",
    )
    .await;
    assert_eq!(value, Value::from("0.2.0"));
}

fn project_with_dependency(dependency: &str) -> ProjectRequest {
    let mix = format!(
        "defmodule Locked.MixProject do\n  use Mix.Project\n  \
         def project, do: [app: :locked, version: \"0.1.0\", deps: [{dependency}]]\nend\n"
    );
    ProjectRequest {
        files: [("mix.exs".into(), mix.into_bytes())].into(),
    }
}

#[tokio::test]
async fn refuses_dependencies_other_than_hex_packages_before_resolving() {
    let runtime = crate::support::require_runtime!();
    let request = project_with_dependency(r#"{:plug, git: "https://github.com/elixir-plug/plug"}"#);
    let Error::Compile { diagnostics } = runtime
        .lock_project(request, LockOptions::default())
        .await
        .unwrap_err()
    else {
        panic!("expected a diagnostic");
    };
    assert!(diagnostics[0].message.contains("git"), "{diagnostics:?}");
}

fn lock_options(packages: &Path) -> LockOptions {
    LockOptions {
        packages: ApplicationCache::Directory(packages.join("cache")),
        ..LockOptions::default()
    }
}

/// The root's optional dependency is part of its build, so the lock pins it.
#[tokio::test]
#[ignore = "requires repo.hex.pm"]
async fn resolves_requirements_against_the_hex_registry() {
    let runtime = runtime().expect("set KETTLECORN_TEST_RUNTIME or run just test-network");
    let packages = tempfile::tempdir().unwrap();
    let mut request = project_with_dependency(r#"{:decimal, "~> 2.1", optional: true}"#);
    let lock = runtime
        .lock_project(request.clone(), lock_options(packages.path()))
        .await
        .unwrap();
    let lock = String::from_utf8(lock).unwrap();
    assert!(
        lock.starts_with("%{\n  \"decimal\": {:hex, :decimal, \"2."),
        "{lock}"
    );

    request.files.insert("mix.lock".into(), lock.into_bytes());
    let options = ProjectOptions {
        cache: ApplicationCache::Disabled,
        packages: ApplicationCache::Disabled,
        ..ProjectOptions::default()
    };
    runtime.compile_project(request, options).await.unwrap();
}

/// A lock entry. The resolver reads only an existing lock's versions and
/// dependencies, so the checksums are placeholders.
fn locked(app: &str, version: &str, dependencies: &str) -> String {
    let zeros = "0".repeat(64);
    format!(
        "  \"{app}\": {{:hex, :{app}, \"{version}\", \"{zeros}\", [:mix], [{dependencies}], \
         \"hexpm\", \"{zeros}\"}},\n"
    )
}

#[tokio::test]
#[ignore = "requires repo.hex.pm"]
async fn unlocks_the_pins_a_changed_requirement_conflicts_with() {
    let runtime = runtime().expect("set KETTLECORN_TEST_RUNTIME or run just test-network");
    let mut request = project_with_dependency(
        r#"{:decimal, "~> 2.0"}, {:telemetry_poller, "~> 1.0"}, {:jason, "~> 1.4"}"#,
    );
    let lock = [
        locked("decimal", "1.9.0", ""),
        locked("jason", "1.4.0", ""),
        locked("telemetry", "0.4.3", ""),
        locked(
            "telemetry_poller",
            "0.5.1",
            r#"{:telemetry, "~> 0.4", [hex: :telemetry, repo: "hexpm", optional: false]}"#,
        ),
    ];
    request.files.insert(
        "mix.lock".into(),
        format!("%{{\n{}}}\n", lock.concat()).into_bytes(),
    );
    let packages = tempfile::tempdir().unwrap();
    let lock = runtime
        .lock_project(request, lock_options(packages.path()))
        .await
        .unwrap();
    let lock = String::from_utf8(lock).unwrap();
    for pinned in [
        "\"decimal\": {:hex, :decimal, \"2.",
        "\"jason\": {:hex, :jason, \"1.4.0\"",
        "\"telemetry\": {:hex, :telemetry, \"1.",
        "\"telemetry_poller\": {:hex, :telemetry_poller, \"1.",
    ] {
        assert!(lock.contains(pinned), "{pinned} in {lock}");
    }
}
