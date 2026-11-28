use kettlecorn::Runtime;
use std::path::PathBuf;
use std::sync::LazyLock;

static RUNTIME: LazyLock<Option<Runtime>> =
    LazyLock::new(|| runtime_path().map(|path| Runtime::load(path).unwrap()));

pub fn runtime_path() -> Option<PathBuf> {
    std::env::var_os("KETTLECORN_TEST_RUNTIME").map(PathBuf::from)
}

pub fn runtime() -> Option<Runtime> {
    RUNTIME.clone()
}
