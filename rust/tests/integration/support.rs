use kettlecorn::{
    ApplicationBundle, ApplicationCache, ApplicationSpec, CompileOptions, CompileRequest,
    EvalOptions, GuestLimits, Runtime, Value, Vm, VmOptions,
};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

static RUNTIME: LazyLock<Option<Runtime>> =
    LazyLock::new(|| runtime_path().map(|path| Runtime::load(path).unwrap()));

pub fn runtime_path() -> Option<PathBuf> {
    std::env::var_os("KETTLECORN_TEST_RUNTIME").map(PathBuf::from)
}

pub fn runtime() -> Option<Runtime> {
    RUNTIME.clone()
}

macro_rules! require_runtime {
    () => {
        match $crate::support::runtime() {
            Some(runtime) => runtime,
            None => return,
        }
    };
}

pub(crate) use require_runtime;

pub fn uncached_compile() -> CompileOptions {
    CompileOptions {
        cache: ApplicationCache::Disabled,
        ..CompileOptions::default()
    }
}

pub fn cache_hit_limits(limits: &GuestLimits) -> GuestLimits {
    GuestLimits {
        max_lifetime: Duration::from_nanos(1),
        ..limits.clone()
    }
}

pub fn request(name: &str, source: &str) -> CompileRequest {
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

pub async fn compile(runtime: &Runtime, request: CompileRequest) -> ApplicationBundle {
    runtime
        .compile(request, uncached_compile())
        .await
        .unwrap()
        .bundle
}

pub async fn start_bundle(runtime: &Runtime, bundle: &ApplicationBundle) -> Vm {
    let mut options = VmOptions::default();
    options.app_dir = Some(bundle.path().into());
    runtime.start(options).await.unwrap()
}

pub async fn value(vm: &Vm, code: &str) -> Option<Value> {
    vm.eval(code, EvalOptions::default())
        .await
        .unwrap()
        .result
        .unwrap()
        .value
}
