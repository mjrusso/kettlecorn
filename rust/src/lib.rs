//! Run untrusted Elixir and Erlang in a WebAssembly sandbox from Rust.
//! Evaluate code, call guest GenServers, and expose async Rust functions to the guest.
//!
//! The crate embeds Wasmtime in your application process. Each VM has a private
//! filesystem, and network access is off by default.
//!
//! It uses the same guest runtime as [Kettlecorn's Elixir package](https://hex.pm/packages/kettlecorn).
//! Running guest code requires no host Elixir installation.
//!
//! Use [`Runtime::find`] for runtime discovery or [`Runtime::load`] to supply
//! a runtime directory. With the `installer` feature, `Runtime::install()`
//! installs the matching release into the cache shared with Elixir.
//! Call [`Runtime::start`] from a Tokio runtime to boot a VM and evaluate
//! code with [`Vm::eval`].
//! Use [`Runtime::compile`] for Elixir and Erlang sources or
//! [`Runtime::compile_project`] for Mix projects. Both build the application
//! in a separate guest. Boot the resulting [`ApplicationBundle`] with
//! [`VmOptions::app_dir`].
//! Use [`Runtime::start_checkpointable`] and [`Vm::checkpoint`] to capture a
//! running VM and restore copies, or [`CapturedCheckpoint::export`] and
//! [`Runtime::import_checkpoint`] to move a checkpoint between hosts.

mod application;
#[cfg(feature = "cli")]
mod cli;
mod engine;
mod error;
mod protocol;
mod unix;
mod vm;

pub use application::{
    ApplicationBundle, ApplicationCache, ApplicationResource, ApplicationSpec, Call, CallReport,
    Compilation, CompileDiagnostic, CompileOptions, CompileRequest, DiagnosticSeverity,
    GuestLimits, Instruction, LockOptions, ModuleCalls, ProjectOptions, ProjectRequest, Purge,
    ReloadFailure, ReloadOptions, ReloadReason, Reloaded, StartModule, display_module_name,
};
#[cfg(feature = "cli")]
#[doc(hidden)]
pub use cli::main as launch_cli;
pub use engine::{
    CacheLocation, Filesystem, NetworkAccess, NetworkRule, NetworkRules, Preload, Runtime,
    WritableDirs,
};
pub use error::Error;
pub use num_bigint::BigInt;
pub use protocol::Value;
pub use vm::{
    CapturedCheckpoint, EvalOptions, EvalValue, Evaluation, Language, PausedVm, PreparedCheckpoint,
    ScriptError, Shutdown, Stats, Vm, VmOptions,
};
