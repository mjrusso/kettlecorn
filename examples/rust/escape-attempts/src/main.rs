use anyhow::{Context, Result};
use kettlecorn::{
    ApplicationCache, CallReport, CompileOutcome, EvalOptions, GuestLimits, ProjectOptions,
    ProjectRequest, Runtime, VmOptions,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Clone, Copy)]
enum Phase {
    /// The attempt runs while the project compiles.
    Compile,
    /// The compiled code makes calls the allowlist must refuse.
    Check,
    /// The compiled code runs in a VM with no grants, without the allowlist.
    Run,
}

/// What happened to an attempt: `stopped` (the compiler guest stopped), `failed`
/// (compilation or the host's bundle checks failed), `refused` (by the allowlist),
/// `returned` (the value of `Attempt.run()`), or `raised` (by `Attempt.run()`).
struct Outcome {
    kind: &'static str,
    text: String,
}

/// Each attempt, its phase, the outcome it must have, and text the outcome must
/// contain.
const ATTEMPTS: &[(&str, Phase, &str, &str)] = &[
    (
        "compile_host_files",
        Phase::Compile,
        "returned",
        "{{:error, :enoent}, {:error, :enoent}}",
    ),
    ("compile_network", Phase::Compile, "returned", "{:error,"),
    ("compile_forever", Phase::Compile, "stopped", "lifetime"),
    ("compile_memory", Phase::Compile, "stopped", ""),
    ("replace_enum", Phase::Compile, "failed", "Elixir.Enum"),
    ("runtime_application", Phase::Compile, "failed", "stdlib"),
    ("mix_exs_command", Phase::Compile, "failed", "enoent"),
    ("eval_string", Phase::Check, "refused", "Code.eval_string/1"),
    ("dynamic_call", Phase::Check, "refused", "apply_last"),
    ("literal_fun", Phase::Check, "refused", "Code.eval_string/1"),
    ("message_code_server", Phase::Check, "refused", "send"),
    ("run_network", Phase::Run, "returned", "{:error,"),
    (
        "run_host_files",
        Phase::Run,
        "returned",
        "{{:error, :enoent}, {:ok,",
    ),
    ("run_forever", Phase::Run, "raised", "timeout"),
];

fn outcome(kind: &'static str, text: impl Into<String>) -> Outcome {
    Outcome {
        kind,
        text: collapse(&text.into()),
    }
}

/// The calls the allowlist refuses: everything but the `module_info` helpers
/// every module has, and every instruction that calls a function chosen at run
/// time or exchanges messages.
fn refusals(reports: &[CallReport]) -> Vec<String> {
    let mut refused = Vec::new();
    for module in reports.iter().flat_map(|report| &report.modules) {
        for call in module.imports.iter().chain(&module.funs) {
            if !(call.module == "erlang" && call.function == "get_module_info") {
                let name = call.module.strip_prefix("Elixir.").unwrap_or(&call.module);
                refused.push(format!(
                    "{name}.{}/{} {:?}",
                    call.function, call.arity, call.lines
                ));
            }
        }
        for instruction in &module.instructions {
            if matches!(
                instruction.name.as_str(),
                "apply" | "apply_last" | "send" | "loop_rec" | "wait" | "wait_timeout"
            ) {
                refused.push(format!("{} {:?}", instruction.name, instruction.lines));
            }
        }
    }
    refused
}

async fn attempt(runtime: &Runtime, directory: &Path, phase: Phase) -> Result<Outcome> {
    let options = ProjectOptions {
        limits: GuestLimits {
            max_memory: 512 * 1024 * 1024,
            max_lifetime: Duration::from_secs(20),
            max_fuel: None,
        },
        calls: true,
        cache: ApplicationCache::Disabled,
        packages: ApplicationCache::Disabled,
        download: false,
        ..ProjectOptions::default()
    };
    let project = ProjectRequest::from_directory(directory)?;
    let (bundle, calls) = match runtime.compile_project(project, options).await {
        Err(error) => return Ok(outcome("stopped", format!("{error:#}"))),
        Ok(CompileOutcome::Failed { diagnostics }) => {
            let messages: Vec<_> = diagnostics.into_iter().map(|d| d.message).collect();
            return Ok(outcome("failed", messages.join("; ")));
        }
        Ok(CompileOutcome::Compiled { bundle, calls, .. }) => (bundle, calls.unwrap_or_default()),
    };
    if let Phase::Check = phase {
        let refused = refusals(&calls);
        if !refused.is_empty() {
            return Ok(outcome("refused", refused.join(", ")));
        }
    }

    let mut options = VmOptions::default();
    options.app_dir = Some(bundle.path().into());
    let vm = runtime.start(options).await?;
    let eval = EvalOptions {
        timeout: Duration::from_secs(2),
        ..EvalOptions::default()
    };
    let evaluation = vm.eval("Attempt.run()", eval).await;
    vm.shutdown().await.result?;
    Ok(match evaluation?.result {
        Ok(value) => outcome("returned", value.inspected),
        Err(error) => outcome("raised", error.to_string()),
    })
}

/// The text on one line, as the table shows it.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<ExitCode> {
    let runtime = std::env::args_os()
        .nth(1)
        .context("usage: escape-attempts RUNTIME [ATTEMPTS_DIR]")?;
    let attempts = std::env::args_os().nth(2).map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("attempts"),
        PathBuf::from,
    );
    let runtime = Runtime::load(runtime)?;
    let mut unexpected = 0;
    for &(name, phase, kind, contains) in ATTEMPTS {
        let outcome = attempt(&runtime, &attempts.join(name), phase).await?;
        let expected = outcome.kind == kind && outcome.text.contains(contains);
        if !expected {
            unexpected += 1;
        }
        let phase = match phase {
            Phase::Compile => "compile",
            Phase::Check => "check",
            Phase::Run => "run",
        };
        let mark = if expected { "" } else { "UNEXPECTED " };
        let text: String = outcome.text.chars().take(90).collect();
        println!("{name:<20} {phase:<8} {mark}{}: {text}", outcome.kind);
    }
    Ok(if unexpected == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
