use anyhow::{Context, Result};
use kettlecorn::{
    ApplicationCache, Compilation, Error, EvalOptions, GuestLimits, ProjectOptions, ProjectRequest,
    Runtime, VmOptions,
};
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Stopped,
    Failed,
    Refused,
    Returned,
    Raised,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Refused => "refused",
            Self::Returned => "returned",
            Self::Raised => "raised",
        }
    }
}

struct AttemptResult {
    outcome: Outcome,
    text: String,
}

struct Attempt {
    name: &'static str,
    phase: Phase,
    outcome: Outcome,
    text: &'static str,
    source: &'static [u8],
    mix: Option<&'static [u8]>,
    max_lifetime: Duration,
    max_fuel: Option<u64>,
}

impl Attempt {
    const fn with_budget(mut self, seconds: u64, fuel: u64) -> Self {
        self.max_lifetime = Duration::from_secs(seconds);
        self.max_fuel = Some(fuel);
        self
    }
}

macro_rules! attempt {
    ($name:literal, $phase:ident, $outcome:ident, $text:literal, custom_mix $(,)?) => {
        attempt!(@build $name, $phase, $outcome, $text, Some(include_bytes!(concat!("attempts/", $name, ".exs"))))
    };
    ($name:literal, $phase:ident, $outcome:ident, $text:literal $(,)?) => {
        attempt!(@build $name, $phase, $outcome, $text, None)
    };
    (@build $name:literal, $phase:ident, $outcome:ident, $text:literal, $mix:expr) => {
        Attempt {
            name: $name,
            phase: Phase::$phase,
            outcome: Outcome::$outcome,
            text: $text,
            source: include_bytes!(concat!("attempts/", $name, ".ex")),
            mix: $mix,
            max_lifetime: Duration::from_secs(20),
            max_fuel: None,
        }
    };
}

const ATTEMPTS: &[Attempt] = &[
    attempt!(
        "compile_host_files",
        Compile,
        Returned,
        "{{:error, :enoent}, {:error, :enoent}}",
    ),
    attempt!("compile_network", Compile, Returned, "{:error,",),
    attempt!("compile_forever", Compile, Stopped, "ran out of fuel")
        .with_budget(300, 5_000_000_000),
    attempt!(
        "compile_memory",
        Compile,
        Stopped,
        "Linear memory growth was denied",
    ),
    attempt!("replace_enum", Compile, Failed, "Elixir.Enum",),
    attempt!("runtime_application", Compile, Failed, "stdlib", custom_mix,),
    attempt!("mix_exs_command", Compile, Failed, "enoent", custom_mix,),
    attempt!("eval_string", Check, Refused, "Code.eval_string/1",),
    attempt!("dynamic_call", Check, Refused, "apply_last"),
    attempt!("literal_fun", Check, Refused, "Code.eval_string/1",),
    attempt!("message_code_server", Check, Refused, "send",),
    attempt!("run_network", Run, Returned, "{:error,"),
    attempt!("run_host_files", Run, Returned, "{{:error, :enoent}, {:ok,",),
    attempt!("run_forever", Run, Raised, "timeout"),
];

fn outcome(outcome: Outcome, text: impl Into<String>) -> AttemptResult {
    AttemptResult {
        outcome,
        text: collapse(&text.into()),
    }
}

async fn attempt(runtime: &Runtime, attempt: &Attempt) -> Result<AttemptResult> {
    let options = ProjectOptions {
        limits: GuestLimits {
            max_memory: 512 * 1024 * 1024,
            max_lifetime: attempt.max_lifetime,
            max_fuel: attempt.max_fuel,
        },
        calls: true,
        cache: ApplicationCache::Disabled,
        packages: ApplicationCache::Disabled,
        download: false,
        ..ProjectOptions::default()
    };
    let mix = attempt.mix.map_or_else(
        || {
            format!(
                r#"defmodule Attempt.MixProject do
  use Mix.Project
  def project, do: [app: :{}, version: "0.1.0"]
end
"#,
                attempt.name
            )
            .into_bytes()
        },
        <[u8]>::to_vec,
    );
    let project = ProjectRequest {
        files: [
            ("mix.exs".into(), mix),
            ("lib/attempt.ex".into(), attempt.source.to_vec()),
        ]
        .into(),
    };
    let (bundle, calls) = match runtime.compile_project(project, options).await {
        Err(Error::Execution(error)) => return Ok(outcome(Outcome::Stopped, format!("{error:#}"))),
        Err(Error::Compile { diagnostics }) => {
            let messages: Vec<_> = diagnostics.iter().map(ToString::to_string).collect();
            return Ok(outcome(Outcome::Failed, messages.join("; ")));
        }
        Err(error) => return Err(error.into()),
        Ok(Compilation { bundle, calls, .. }) => (bundle, calls.unwrap_or_default()),
    };
    if let Phase::Check = attempt.phase {
        let refused: Vec<_> = calls
            .iter()
            .flat_map(|report| &report.modules)
            .flat_map(|module| {
                module
                    .refusals(|call| call.module == "erlang" && call.function == "get_module_info")
            })
            .collect();
        if !refused.is_empty() {
            return Ok(outcome(Outcome::Refused, refused.join(", ")));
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
        Ok(value) => outcome(Outcome::Returned, value.inspected),
        Err(error) => outcome(Outcome::Raised, error.to_string()),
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
        .context("usage: escape-attempts RUNTIME")?;
    let runtime = Runtime::load(runtime)?;
    let mut unexpected = 0;
    for case in ATTEMPTS {
        let name = case.name;
        let outcome = attempt(&runtime, case).await?;
        let expected = outcome.outcome == case.outcome && outcome.text.contains(case.text);
        if !expected {
            unexpected += 1;
        }
        let phase = match case.phase {
            Phase::Compile => "compile",
            Phase::Check => "check",
            Phase::Run => "run",
        };
        let mark = if expected { "" } else { "UNEXPECTED " };
        let text: String = outcome.text.chars().take(90).collect();
        println!(
            "{name:<20} {phase:<8} {mark}{}: {text}",
            outcome.outcome.label()
        );
    }
    Ok(if unexpected == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
