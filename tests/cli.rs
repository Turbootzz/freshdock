//! Binary-level end-to-end tests for the `freshdock` CLI.
//!
//! These run the compiled binary and assert only on paths that resolve *before*
//! the Docker connect — `main` loads config first, so help/version and config
//! errors are deterministic on any machine, with or without a Docker socket.
//! Commands that need a live daemon (`check`/`run` happy paths) are covered
//! library-side by the scheduler tests, not here.

use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_freshdock"))
        .args(args)
        .output()
        .expect("spawn freshdock binary")
}

/// Like [`run`], with extra environment variables on the child (per-child env,
/// so parallel tests can't interfere with each other).
fn run_with_env(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freshdock"));
    cmd.args(args);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output().expect("spawn freshdock binary")
}

/// Write a throwaway config and return its path. Distinct name per test so
/// parallel runs don't collide.
fn temp_config(name: &str, body: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("freshdock-cli-{name}.toml"));
    std::fs::write(&path, body).expect("write temp config");
    path
}

#[test]
fn help_lists_the_subcommands() {
    let out = run(&["--help"]);
    assert!(out.status.success(), "--help should exit 0");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("check"), "help missing `check`: {stdout}");
    assert!(
        stdout.contains("recreate"),
        "help missing `recreate`: {stdout}"
    );
    assert!(stdout.contains("run"), "help missing `run`: {stdout}");
}

#[test]
fn version_exits_zero() {
    let out = run(&["--version"]);
    assert!(out.status.success(), "--version should exit 0");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("freshdock"),
        "version output should name the binary"
    );
}

#[test]
fn run_help_documents_flag_env_vars() {
    let out = run(&["run", "--help"]);
    assert!(out.status.success(), "run --help should exit 0");
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Assert on the var names only — clap's `[env: NAME=value]` rendering
    // embeds ambient values, which would make this flaky.
    for var in [
        "FRESHDOCK_INTERVAL",
        "FRESHDOCK_TICK",
        "FRESHDOCK_STOP_TIMEOUT",
    ] {
        assert!(stdout.contains(var), "run --help missing {var}: {stdout}");
    }
}

#[test]
fn invalid_interval_env_is_a_clap_error() {
    // Flag-shaped env vars fail fast at parse — they *are* the flag — unlike
    // the warn-and-fall-back [settings] overlay.
    let out = run_with_env(&["run"], &[("FRESHDOCK_INTERVAL", "abc")]);
    assert!(!out.status.success(), "a non-numeric interval must error");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid value"),
        "expected a clap parse error, got: {stderr}"
    );
}

#[test]
fn malformed_config_fails_at_parse_before_docker() {
    let cfg = temp_config("malformed", "[unterminated\n");
    let out = run(&["--config", cfg.to_str().unwrap(), "check"]);
    assert!(
        !out.status.success(),
        "malformed config must be a hard error"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("parsing config file"),
        "expected a parse error, got: {stderr}"
    );
    let _ = std::fs::remove_file(&cfg);
}

#[test]
fn explicit_missing_config_path_is_an_error() {
    let out = run(&["--config", "/no/such/dir/freshdock.toml", "check"]);
    assert!(!out.status.success(), "an explicit missing path must error");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("reading config file"),
        "expected a read error, got: {stderr}"
    );
}

#[test]
fn unknown_notification_type_is_a_config_error() {
    let cfg = temp_config(
        "bad-notify",
        "[notifications.x]\ntype = \"bogus\"\nurl = \"https://example.com\"\n",
    );
    let out = run(&["--config", cfg.to_str().unwrap(), "check"]);
    assert!(
        !out.status.success(),
        "an unknown notification type must fail at parse"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("parsing config file"),
        "expected a parse error, got: {stderr}"
    );
    let _ = std::fs::remove_file(&cfg);
}

/// A half-set Portainer backend fails at config load, before any Docker call.
#[test]
fn partial_portainer_env_is_a_config_error_before_docker() {
    let cfg = temp_config("portainer-partial", "");
    let out = Command::new(env!("CARGO_BIN_EXE_freshdock"))
        .args(["--config", cfg.to_str().unwrap(), "check"])
        .env("FRESHDOCK_PORTAINER_URL", "http://portainer:9000")
        .env("FRESHDOCK_PORTAINER_API_KEY", "ptr_do_not_print")
        // An endpoint id inherited from the parent would complete the config.
        .env_remove("FRESHDOCK_PORTAINER_ENDPOINT_ID")
        .output()
        .expect("spawn freshdock binary");
    assert!(
        !out.status.success(),
        "a half-configured Portainer backend must not fall back to local writes"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid Portainer config") && stderr.contains("endpoint_id"),
        "expected a Portainer config error, got: {stderr}"
    );
    assert!(!stderr.contains("ptr_do_not_print"), "{stderr}");
    let _ = std::fs::remove_file(&cfg);
}

/// Portainer mode under the nerdctl runtime fails at config load, before any runtime call.
#[test]
fn portainer_with_nerdctl_is_a_config_error_before_connecting() {
    let cfg = temp_config(
        "portainer-nerdctl",
        "[settings]\nruntime = \"nerdctl\"\n\n[portainer]\nurl = \"http://portainer:9000\"\n\
         api_key = \"ptr_do_not_print\"\nendpoint_id = 3\n",
    );
    let out = Command::new(env!("CARGO_BIN_EXE_freshdock"))
        .args(["--config", cfg.to_str().unwrap(), "check"])
        .env_remove("FRESHDOCK_RUNTIME")
        .output()
        .expect("spawn freshdock binary");
    assert!(
        !out.status.success(),
        "Portainer mode must not silently run against nerdctl"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Portainer mode needs the docker runtime"),
        "expected a runtime config error, got: {stderr}"
    );
    assert!(!stderr.contains("ptr_do_not_print"), "{stderr}");
    let _ = std::fs::remove_file(&cfg);
}
