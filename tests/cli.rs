//! Binary-level tests for the warp-nano CLI surface (no Oz).
//! These run the real `warp` binary with a temp discovery dir, so no
//! running Warp app is needed: empty-discovery behaviors are the contract.

use std::path::PathBuf;
use std::process::{Command, Output};

fn temp_discovery_dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("warp-nano-cli-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(test: &str, args: &[&str]) -> (Output, PathBuf) {
    let dir = temp_discovery_dir(test);
    let out = Command::new(env!("CARGO_BIN_EXE_warp"))
        .args(args)
        .env("WARP_LOCAL_CONTROL_DISCOVERY_DIR", &dir)
        .env("WARP_CHANNEL", "warp-oss")
        .env_remove("WARP_OUTPUT_FORMAT")
        .output()
        .expect("spawn warp binary");
    (out, dir)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}
fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn no_args_prints_help() {
    let (out, dir) = run("help", &[]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("completions"), "help should list completions:\n{text}");
    assert!(text.contains("--warpctrl"), "help/about should mention --warpctrl:\n{text}");
    assert!(text.contains("--dump-debug-info"), "help should list dump flag:\n{text}");
    assert!(text.contains("Launch the nano terminal environment"), "help should list term:\n{text}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn version_output() {
    let (out, _) = run("version", &["--version"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "version output: {text}");
}

#[test]
fn completions_bash() {
    let (out, _) = run("completions", &["completions", "bash"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("warp"), "completions should name the binary");
    assert!(text.contains("completions"), "completions should include the subcommand");
}

#[test]
fn warpctrl_completions_bash() {
    let (out, _) = run("ctrl-completions", &["--warpctrl", "completions", "bash"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    // Completions are generated under the invoked binary's name (argv0 is
    // `warp` here; upstream behaves the same and only falls back to
    // "warpctrl" when argv0 is unavailable).
    assert!(text.contains("warp"), "control completions should name the binary");
    assert!(text.contains("instance"), "control completions should include subcommands");
}

#[test]
fn instance_list_empty_is_success() {
    let (out, _) = run("empty-list", &["--warpctrl", "instance", "list"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(
        stdout(&out).trim(),
        "No running Warp instances with local control were found."
    );
}

#[test]
fn instance_list_empty_json() {
    let (out, _) = run("empty-list-json", &["--warpctrl", "--output-format", "json", "instance", "list"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("\"instances\": []"), "json list output: {text}");
}

#[test]
fn app_ping_no_instance_pretty_errors() {
    let (out, _) = run("ping-none", &["--warpctrl", "app", "ping"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("error: no_instance:"), "stderr: {err}");
    assert!(err.contains("no local Warp control instances were discovered"), "stderr: {err}");
}

#[test]
fn app_ping_no_instance_json_errors_structured() {
    let (out, _) = run("ping-none-json", &["--warpctrl", "--output-format", "json", "app", "ping"]);
    assert_eq!(out.status.code(), Some(1));
    let text = stdout(&out);
    assert!(text.contains("\"ok\": false"), "stdout: {text}");
    assert!(text.contains("\"code\": \"no_instance\""), "stdout: {text}");
    assert!(text.contains("no local Warp control instances were discovered"), "stdout: {text}");
}

#[test]
fn tab_create_no_instance_ndjson_errors() {
    let (out, _) = run("tab-none", &["--warpctrl", "--output-format", "ndjson", "tab", "create"]);
    assert_eq!(out.status.code(), Some(1));
    let text = stdout(&out);
    assert!(text.contains("\"ok\":false"), "ndjson error shape: {text}");
    assert!(!text.contains('\n') || text.trim().lines().count() == 1, "ndjson is one line: {text:?}");
}

#[test]
fn oz_subcommands_do_not_exist() {
    for args in [&["agent", "run", "--prompt", "hi"][..], &["run", "list"][..], &["secret", "list"][..]] {
        let (out, _) = run("no-oz", args);
        assert_eq!(out.status.code(), Some(2), "args {args:?} stderr: {}", stderr(&out));
        assert!(stderr(&out).contains("unrecognized subcommand"), "args {args:?} stderr: {}", stderr(&out));
    }
}

#[test]
fn dump_debug_info() {
    let (out, _) = run("dump-info", &["--dump-debug-info"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("Warp version:"), "output: {text}");
    assert!(text.contains("channel:"), "output: {text}");
}

#[test]
fn dump_settings_schema_stdout_and_file() {
    // Upstream: `dump-settings-schema` is a subcommand, not a flag
    // (unlike --dump-debug-info which is a long flag).
    let (out, _) = run("schema-out", &["dump-settings-schema"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("\"$schema\""), "schema output: {text}");
    assert!(text.contains("\"type\": \"object\""), "schema output: {text}");

    let path = std::env::temp_dir().join(format!("warp-nano-schema-{}.json", std::process::id()));
    let (out, _) = run("schema-file", &["dump-settings-schema", path.to_str().unwrap()]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "");
    let file_text = std::fs::read_to_string(&path).unwrap();
    assert!(file_text.contains("\"$schema\""), "file: {file_text}");
    let _ = std::fs::remove_file(path);
}

#[test]
fn worker_stub_explains_exclusion() {
    let (out, _) = run("worker", &["minidump-server", "some-socket"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("minidump-server"), "stderr: {err}");
    assert!(err.contains("not included in warp-nano"), "stderr: {err}");
}

#[test]
fn url_argument_requires_gui() {
    let (out, _) = run("url", &["https://example.com/page"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("requires the Warp GUI"), "stderr: {err}");
    assert!(err.contains("https://example.com/page"), "stderr: {err}");
}

#[test]
fn unknown_flag_is_clap_error() {
    let (out, _) = run("bad-flag", &["--definitely-not-a-flag"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn interactive_ui_menu_runs_actions_and_exits() {
    use std::io::Write as _;
    use std::process::Stdio;

    let dir = temp_discovery_dir("ui");
    let mut child = Command::new(env!("CARGO_BIN_EXE_warp"))
        .arg("ui")
        .env("WARP_LOCAL_CONTROL_DISCOVERY_DIR", &dir)
        .env("WARP_CHANNEL", "warp-oss")
        .env_remove("WARP_OUTPUT_FORMAT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn warp ui");
    // Choice 1 = instance list (empty here), then 0 = exit.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"1\n0\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("warp-nano interactive UI"), "menu header:\n{text}");
    assert!(text.contains("1) List instances"), "menu options:\n{text}");
    assert!(
        text.contains("No running Warp instances with local control were found."),
        "ui action output:\n{text}"
    );
    let _ = std::fs::remove_dir_all(dir);
}
