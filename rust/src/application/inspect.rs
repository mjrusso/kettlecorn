use super::GuestLimits;
use super::bundle::{self, Applications, Files};
use super::job::{Access, Job};
use crate::Runtime;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Imports, literal function references, and selected instructions for each module.
/// The report uses stripped `.beam` files. Names are strings, and source lines
/// come from the module's line table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallReport {
    pub application: String,
    pub modules: Vec<ModuleCalls>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleCalls {
    pub module: String,
    /// Every entry in the import table, including BIFs such as `erlang:send/2`.
    pub imports: Vec<Call>,
    /// Funs that instructions load as literal operands, such as `&Code.eval_string/1`,
    /// with the lines of those instructions.
    pub funs: Vec<Call>,
    /// `apply`, `apply_last`, `send`, `loop_rec`, `wait`, and `wait_timeout`.
    pub instructions: Vec<Instruction>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    pub module: String,
    pub function: String,
    pub arity: u32,
    pub lines: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    pub name: String,
    pub lines: Vec<u32>,
}

/// A `.beam` file the reader refused, and why.
#[derive(Clone, Debug, Deserialize)]
pub(super) struct Refused {
    pub application: String,
    pub file: String,
    pub message: String,
}

pub(super) struct Inspection {
    pub reports: Vec<CallReport>,
    /// The stripped `.beam` files the reports describe, by application.
    pub stripped: Applications,
    pub refused: Vec<Refused>,
}

#[derive(Deserialize)]
struct Report {
    applications: Vec<CallReport>,
    errors: Vec<Refused>,
}

const MAX_REPORT: u64 = 16 * 1024 * 1024;

/// Reads `beams` (application → `.beam` file name → contents) in a fresh guest that
/// loads none of them.
pub(super) async fn inspect(
    runtime: &Runtime,
    beams: Applications,
    limits: &GuestLimits,
) -> Result<Inspection> {
    let staged = beams.clone();
    let runtime = runtime.clone();
    let limits = limits.clone();
    let job = tokio::task::spawn_blocking(move || {
        Job::stage(
            &runtime,
            ("reader", "Elixir.Kettlecorn.Inspector", "inspect"),
            &limits,
            Access::default(),
            |workspace| {
                std::fs::create_dir(workspace.join("input"))?;
                // An application with no modules still gets a report.
                for (app, files) in &staged {
                    let directory = workspace.join("input").join(app);
                    std::fs::create_dir(&directory)?;
                    bundle::write_files(&directory, files)?;
                }
                Ok(())
            },
        )
    })
    .await??;
    job.run().await?;
    tokio::task::spawn_blocking(move || collect(&job, &beams))
        .await
        .context("join reader result")?
}

fn collect(job: &Job, beams: &Applications) -> Result<Inspection> {
    let workspace = job.workspace()?;
    let report: Report = serde_json::from_slice(&bundle::read_regular(
        &workspace.join("report.json"),
        MAX_REPORT,
    )?)
    .context("parse reader report")?;
    let mut stripped = Applications::new();
    let mut seen = BTreeSet::new();
    let mut remaining = bundle::MAX_BYTES;
    for refused in &report.errors {
        ensure!(
            beams
                .get(&refused.application)
                .is_some_and(|files| files.contains_key(&refused.file))
                && seen.insert((refused.application.clone(), refused.file.clone())),
            "reader refused an unknown file {:?}",
            refused.file
        );
    }
    ensure!(
        report
            .applications
            .iter()
            .map(|report| &report.application)
            .eq(beams.keys()),
        "reader reported other applications"
    );
    for report in &report.applications {
        let output = workspace.join("output").join(&report.application);
        let mut files = Files::new();
        for module in &report.modules {
            let file = format!("{}.beam", module.module);
            ensure!(
                beams[&report.application].contains_key(&file)
                    && seen.insert((report.application.clone(), file.clone())),
                "reader reported an unknown module {:?}",
                module.module
            );
            let bytes = bundle::read_regular(&output.join(&file), remaining)?;
            remaining -= bytes.len() as u64;
            files.insert(file, bytes);
        }
        stripped.insert(report.application.clone(), files);
    }
    ensure!(
        seen.len() == beams.values().map(Files::len).sum::<usize>(),
        "reader skipped files"
    );
    Ok(Inspection {
        reports: report.applications,
        stripped,
        refused: report.errors,
    })
}
