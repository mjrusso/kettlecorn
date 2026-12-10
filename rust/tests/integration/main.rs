mod application;
mod project;
mod reload;
mod scripting;
mod snapshot;
mod support;

#[cfg(feature = "cli")]
mod launcher {
    use std::process::Command;

    #[test]
    fn argument_errors_are_json_reports() {
        let output = Command::new(env!("CARGO_BIN_EXE_kettlecorn-launch"))
            .args([
                "calls",
                "--runtime",
                ".",
                "--request",
                "unused.json",
                "--unknown-option",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stderr.is_empty());
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["outcome"], "error");
        assert!(
            report["message"]
                .as_str()
                .unwrap()
                .contains("unexpected argument '--unknown-option'")
        );
    }

    #[test]
    fn lock_requests_reject_compile_options() {
        let work = tempfile::tempdir().unwrap();
        let request = work.path().join("request.json");
        std::fs::write(&request, br#"{"project":".","options":{"calls":true}}"#).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_kettlecorn-launch"))
            .args(["lock-project", "--runtime", ".", "--request"])
            .arg(request)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stderr.is_empty());
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["outcome"], "error");
        assert!(
            report["message"]
                .as_str()
                .unwrap()
                .contains("unknown field `calls`")
        );
    }
}
