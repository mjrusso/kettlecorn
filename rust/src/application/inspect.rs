use super::GuestLimits;
use super::bundle::{self, Applications, Files};
use super::job::{Job, Kind, Operation};
use crate::engine::runtime_applications::module_name;
use crate::{Error, Runtime};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// Imports, literal function references, and selected instructions for each module.
/// The report uses stripped `.beam` files. Names are strings, and source lines
/// come from the module's line table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallReport {
    /// The application name.
    pub application: String,
    /// One entry per module in the application.
    pub modules: Vec<ModuleCalls>,
    /// Startup properties from the application's `.app` file.
    pub resource: ApplicationResource,
}

/// Startup properties read from the application's `.app` file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ApplicationResource {
    /// The inspector could not read or parse the file as an application
    /// resource.
    Invalid,
    /// The file contains non-ASCII bytes.
    NonAscii,
    /// The file parsed. Individual properties can still be invalid.
    Valid {
        /// `None` means the `applications` property has an invalid value.
        applications: Option<Vec<String>>,
        /// `None` means the `optional_applications` property has an invalid value.
        optional_applications: Option<Vec<String>>,
        /// Whether `included_applications` is set to something other than `[]`
        /// or `undefined`.
        included_applications: bool,
        /// Whether `start_phases` is set to something other than `[]` or
        /// `undefined`.
        start_phases: bool,
        /// The application callback module from the `mod` property.
        start_module: StartModule,
    },
}

/// The `mod` property of an application's `.app` file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StartModule {
    /// The file has no `mod` property.
    Absent,
    /// The `mod` property has an invalid value.
    Invalid,
    /// The callback module.
    Module {
        /// The module name, such as `Elixir.MyApp.Application`.
        name: String,
    },
}

/// The calls and flagged instructions in one module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleCalls {
    /// The module name.
    pub module: String,
    /// Every entry in the import table, including BIFs such as `erlang:send/2`.
    pub imports: Vec<Call>,
    /// Funs that instructions load as literal operands, such as `&Code.eval_string/1`,
    /// with the lines of those instructions.
    pub funs: Vec<Call>,
    /// `apply`, `apply_last`, `send`, `loop_rec`, `wait`, and `wait_timeout`.
    pub instructions: Vec<Instruction>,
}

impl ModuleCalls {
    /// Formats imports and literal function references rejected by `allow`,
    /// followed by every flagged instruction.
    pub fn refusals<'a>(
        &'a self,
        mut allow: impl FnMut(&Call) -> bool + 'a,
    ) -> impl Iterator<Item = String> + 'a {
        let calls = self
            .imports
            .iter()
            .chain(&self.funs)
            .filter(move |call| !allow(call))
            .map(|call| {
                let name = display_module_name(&call.module);
                format!("{name}.{}/{} {:?}", call.function, call.arity, call.lines)
            });
        let instructions = self
            .instructions
            .iter()
            .map(|instruction| format!("{} {:?}", instruction.name, instruction.lines));
        calls.chain(instructions)
    }
}

/// Shortens an Elixir module name for display. Erlang module names are returned as given.
pub fn display_module_name(name: &str) -> &str {
    name.strip_prefix("Elixir.").unwrap_or(name)
}

/// A function a module imports or references.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    /// The called module.
    pub module: String,
    /// The function name.
    pub function: String,
    /// The function's arity.
    pub arity: u32,
    /// Source lines of the calls or references, when the line table has them.
    pub lines: Vec<u32>,
}

/// A flagged BEAM instruction, such as `send` or `apply`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    /// The instruction name.
    pub name: String,
    /// Source lines where the instruction appears, when the line table has them.
    pub lines: Vec<u32>,
}

/// A `.beam` file the reader refused, and why.
#[derive(Clone, Debug, Deserialize)]
struct Refused {
    pub application: String,
    pub file: String,
    pub message: String,
}

pub(super) struct Inspection {
    pub reports: Vec<CallReport>,
    /// The stripped `.beam` files the reports describe, by application.
    pub stripped: Applications,
}

#[derive(Deserialize)]
struct Report {
    applications: Vec<CallReport>,
    errors: Vec<Refused>,
}

/// Inspects bundle files in a guest without loading their modules.
pub(super) async fn inspect(
    runtime: &Runtime,
    files: Applications,
    limits: &GuestLimits,
) -> Result<Inspection, Error> {
    Job::execute(runtime, limits, InspectJob(files)).await
}

struct InspectJob(Applications);

impl Operation for InspectJob {
    const KIND: Kind = Kind::INSPECT;
    type Report = Report;
    type Output = Inspection;

    fn stage(&self, workspace: &Path) -> Result<Vec<u8>> {
        std::fs::create_dir(workspace.join("input"))?;
        for (app, files) in &self.0 {
            let directory = workspace.join("input").join(app);
            std::fs::create_dir(&directory)?;
            bundle::write_files(&directory, files)?;
        }
        Ok(b"{}".to_vec())
    }

    fn collect(self, workspace: &Path, report: Report) -> Result<Inspection, Error> {
        let stripped = collect_stripped(workspace, &report, &self.0).map_err(Error::Application)?;
        if !report.errors.is_empty() {
            return Err(Error::compile(
                report.errors.into_iter().map(refused).collect(),
            ));
        }
        Ok(Inspection {
            reports: report.applications,
            stripped,
        })
    }
}

fn collect_stripped(
    workspace: &Path,
    report: &Report,
    beams: &Applications,
) -> Result<Applications> {
    let mut stripped = Applications::new();
    let mut seen = BTreeSet::new();
    let mut remaining = bundle::MAX_BYTES;
    for refused in &report.errors {
        ensure!(
            module_name(&refused.file).is_some()
                && beams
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
        seen.len()
            == beams
                .values()
                .flat_map(Files::keys)
                .filter(|file| module_name(file).is_some())
                .count(),
        "reader skipped files"
    );
    Ok(stripped)
}

fn refused(refused: Refused) -> super::CompileDiagnostic {
    super::CompileDiagnostic::error(Some(refused.file), refused.message)
}
