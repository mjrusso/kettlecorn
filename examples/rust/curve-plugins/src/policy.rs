use anyhow::{Context, Result};
use kettlecorn::{
    ApplicationBundle, ApplicationResource, Call, CallReport, Compilation, StartModule,
};
use std::collections::BTreeMap;

type Applications = BTreeMap<String, BTreeMap<String, Vec<u8>>>;

// The allowlist governs calls from the plugin. Dependency code must match the trusted build.
fn allowed(call: &Call) -> bool {
    let Call {
        module,
        function,
        arity,
        ..
    } = call;
    let function = function.as_str();
    match module.as_str() {
        "Elixir.Curves"
        | "Elixir.Curves.Transform"
        | "Elixir.Enum"
        | "Elixir.List"
        | "Elixir.Map" => true,
        "Elixir.Curves.Svg" => function == "render",
        // These take a function to call later, which the report cannot see.
        "Elixir.Zoi" => !matches!(function, "lazy" | "refine" | "transform"),
        "erlang" => matches!(
            (function, *arity),
            ("get_module_info", 1 | 2)
                | (
                    "+" | "-" | "*" | "/" | "div" | "rem" | "==" | "<" | ">" | "=<" | ">=",
                    2
                )
                | (
                    "abs" | "float" | "round" | "trunc" | "length" | "hd" | "tl",
                    1
                )
        ),
        _ => false,
    }
}

pub(super) struct ApplicationReview {
    pub application: String,
    pub modules: usize,
    pub finding: Finding,
}

pub(super) enum Finding {
    Checked,
    Trusted,
    Refused,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Checked => "checked against the allowlist",
            Self::Trusted => "matches the trusted build",
            Self::Refused => "refused",
        })
    }
}

pub(super) struct Review {
    pub applications: Vec<ApplicationReview>,
    pub refused: Vec<String>,
}

pub(super) fn verify(plugin: &Compilation, baseline: &Compilation) -> Result<Review> {
    let calls = plugin.calls.as_deref().context("no call reports")?;
    let trusted_calls = baseline
        .calls
        .as_deref()
        .context("no call reports for the trusted build")?;
    let bundle = &plugin.bundle;
    let trusted = &baseline.bundle;
    let entry = calls
        .iter()
        .find(|report| report.application == bundle.application())
        .context("missing call report for the plugin entry application")?;
    let mut trusted_applications = trusted.applications()?;
    trusted_applications.remove(trusted.application());
    let mut review = check(
        bundle.application(),
        calls,
        &bundle.applications()?,
        &trusted_applications,
    );
    // A plugin's sys.config can change how unchanged dependencies behave at startup.
    let config = |bundle: &ApplicationBundle| std::fs::read(bundle.path().join("sys.config"));
    if config(bundle)? != config(trusted)? {
        review.refused.push("the plugin has configuration".into());
    }
    review.refused.extend(check_resource(
        entry,
        trusted_dependencies(trusted.application(), trusted_calls)?,
    ));
    Ok(review)
}

fn check(
    plugin: &str,
    calls: &[CallReport],
    applications: &Applications,
    trusted: &Applications,
) -> Review {
    let mut refused = Vec::new();
    let mut reviewed = Vec::new();
    for report in calls {
        let role = if report.application == plugin {
            for module in &report.modules {
                let name = kettlecorn::display_module_name(&module.module);
                refused.extend(
                    module
                        .refusals(allowed)
                        .map(|call| format!("{name} calls {call}")),
                );
            }
            Finding::Checked
        } else if trusted
            .get(&report.application)
            .is_some_and(|files| applications.get(&report.application) == Some(files))
        {
            Finding::Trusted
        } else {
            refused.push(format!(
                "{} does not match the trusted build",
                report.application
            ));
            Finding::Refused
        };
        reviewed.push(ApplicationReview {
            application: report.application.clone(),
            modules: report.modules.len(),
            finding: role,
        });
    }
    Review {
        applications: reviewed,
        refused,
    }
}

fn trusted_dependencies<'a>(trusted: &str, reports: &'a [CallReport]) -> Result<&'a [String]> {
    reports
        .iter()
        .find_map(|report| {
            if report.application == trusted
                && let ApplicationResource::Valid { applications, .. } = &report.resource
            {
                applications.as_deref()
            } else {
                None
            }
        })
        .context("the trusted project's application resource")
}

fn check_resource(report: &CallReport, allowed: &[String]) -> Vec<String> {
    let plugin = &report.application;
    let ApplicationResource::Valid {
        applications,
        optional_applications,
        included_applications,
        start_phases,
        start_module,
    } = &report.resource
    else {
        return vec![
            if matches!(report.resource, ApplicationResource::NonAscii) {
                "the plugin's application resource is not ASCII".into()
            } else {
                format!("expected a valid .app file for {plugin}")
            },
        ];
    };
    let mut refused = Vec::new();
    for (key, names) in [
        ("applications", applications),
        ("optional_applications", optional_applications),
    ] {
        match names {
            Some(names) => refused.extend(
                names
                    .iter()
                    .filter(|app| !allowed.contains(app))
                    .map(|app| format!("the plugin starts {app}")),
            ),
            None => refused.push(format!("the plugin's {key} is not a list of names")),
        }
    }
    for (key, set) in [
        ("included_applications", included_applications),
        ("start_phases", start_phases),
    ] {
        if *set {
            refused.push(format!("the plugin sets {key}"));
        }
    }
    match start_module {
        StartModule::Absent => {}
        StartModule::Module { name }
            if report.modules.iter().any(|module| &module.module == name) => {}
        _ => refused.push("the plugin's start module is not one of its modules".into()),
    }
    refused
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(application: &str) -> CallReport {
        CallReport {
            application: application.into(),
            modules: Vec::new(),
            resource: ApplicationResource::Invalid,
        }
    }

    fn bundle(applications: &[(&str, &[u8])]) -> Applications {
        applications
            .iter()
            .map(|(app, bytes)| {
                let files = [("ebin/module.beam".to_owned(), bytes.to_vec())];
                ((*app).to_owned(), files.into())
            })
            .collect()
    }

    #[test]
    fn refuses_a_dependency_that_differs_from_the_trusted_build() {
        let trusted = bundle(&[("curves", b"curves")]);
        let applications = bundle(&[("plugin", b""), ("curves", b"changed"), ("other", b"")]);
        let reports = [report("plugin"), report("curves"), report("other")];
        let refused = check("plugin", &reports, &applications, &trusted).refused;
        assert_eq!(
            refused,
            [
                "curves does not match the trusted build",
                "other does not match the trusted build"
            ]
        );
        let applications = bundle(&[("plugin", b""), ("curves", b"curves")]);
        let refused = check("plugin", &reports[..2], &applications, &trusted).refused;
        assert!(refused.is_empty(), "{refused:?}");
    }

    #[test]
    fn refuses_a_resource_that_starts_more_than_the_plugin_and_trusted_applications() {
        let mut plugin = report("plugin");
        let allowed = ["kernel", "stdlib", "curves"].map(str::to_owned);
        plugin.resource = ApplicationResource::Valid {
            applications: Some(vec!["kernel".into(), "curves".into()]),
            optional_applications: Some(vec![]),
            included_applications: false,
            start_phases: false,
            start_module: StartModule::Absent,
        };
        assert!(check_resource(&plugin, &allowed).is_empty());

        plugin.resource = ApplicationResource::Valid {
            applications: Some(vec!["kernel".into(), "ssl".into()]),
            optional_applications: Some(vec![]),
            included_applications: true,
            start_phases: true,
            start_module: StartModule::Module {
                name: "Elixir.Zoi".into(),
            },
        };
        assert_eq!(
            check_resource(&plugin, &allowed),
            [
                "the plugin starts ssl",
                "the plugin sets included_applications",
                "the plugin sets start_phases",
                "the plugin's start module is not one of its modules",
            ]
        );
    }
}
