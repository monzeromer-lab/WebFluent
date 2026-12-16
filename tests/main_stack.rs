//! `wf` runs in the megabyte of stack Windows gives a main thread.
//!
//! Linux and macOS give eight, so a debug build that needed more than one
//! passed there and overflowed on Windows, before it had read its arguments.

#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output};

/// `wf` with `args`, its main thread held to 1 MB as on Windows.
fn wf_in_a_megabyte(dir: &Path, args: &str) -> Output {
    Command::new("sh")
        .args(["-c", &format!("ulimit -s 1024 && exec \"$WF\" {args}")])
        .env("WF", env!("CARGO_BIN_EXE_wf"))
        .current_dir(dir)
        .output()
        .expect("sh runs")
}

#[test]
fn every_command_has_the_stack_it_needs() {
    let dir = std::env::temp_dir().join(format!("wf-main-stack-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/pages")).unwrap();
    std::fs::write(dir.join("webfluent.app.json"), r#"{ "name": "deep" }"#).unwrap();
    // Close to as deep as the parser allows.
    let depth = webfluent::syntax::parser::MAX_NESTING * 8 / 10;
    std::fs::write(
        dir.join("src/pages/Home.wf"),
        format!(
            "page Home(path: \"/\", title: \"Deep\") {{\n{}Text(\"x\")\n{}}}\n",
            "Stack {\n".repeat(depth),
            "}\n".repeat(depth),
        ),
    )
    .unwrap();

    for args in ["--version", "check", "build", "fmt"] {
        let out = wf_in_a_megabyte(&dir, args);
        assert!(
            out.status.success(),
            "wf {args}: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // The status a command ends with is still the process's.
    let out = wf_in_a_megabyte(&dir, "no-such-command");
    assert_eq!(out.status.code(), Some(2));
    let _ = std::fs::remove_dir_all(&dir);
}
