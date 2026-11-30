use assert_cmd::Command;
use assert_fs::TempDir;
use predicates::prelude::*; // Used for writing assertions

#[cfg(bazel)]
mod bep;

#[test]
fn test_razel_version() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("razel"));

    cmd.arg("version");
    cmd.assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));

    Ok(())
}

#[test]
fn test_razel_version_flag() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("razel"));

    cmd.arg("--version");
    cmd.assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));

    Ok(())
}

#[test]
fn bep_file_creation_failure_uses_local_environmental_exit_code() {
    let temp = TempDir::new().unwrap();
    let output = temp.path().join("missing").join("events.json");

    Command::new(assert_cmd::cargo::cargo_bin!("razel"))
        .arg("version")
        .arg(format!("--build_event_json_file={}", output.display()))
        .assert()
        .code(36)
        .stderr(predicate::str::contains("failed to create BEP output file"));
}

#[test]
fn accepts_bazel_startup_options() {
    let temp = TempDir::new().unwrap();
    let rc = temp.path().join("bazelrc");
    std::fs::write(&rc, "common --verbose_failures\n").unwrap();
    let warning = format!(
        "WARNING: Ignoring rc file '{}': razel does not read rc files yet.",
        rc.display()
    );

    // As in Bazel's integration tests.
    Command::new(assert_cmd::cargo::cargo_bin!("razel"))
        .args(["--nohome_rc", "--nosystem_rc"])
        .arg(format!("--bazelrc={}", rc.display()))
        .args(["--output_user_root", "/tmp/razel_output_user_root"])
        .args(["--host_jvm_args", "-Xmx4g", "--batch", "version"])
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")))
        .stderr(predicate::str::contains(warning.as_str()).count(1));

    Command::new(assert_cmd::cargo::cargo_bin!("razel"))
        .arg("--quiet")
        .arg(format!("--bazelrc={}", rc.display()))
        .arg("version")
        .assert()
        .success()
        .stderr(predicate::str::contains("WARNING").not());

    // Like Bazel, a startup option after the command is an unknown command option.
    Command::new(assert_cmd::cargo::cargo_bin!("razel"))
        .args(["version", "--nohome_rc"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("'--nohome_rc'"));
}

#[test]
fn unreadable_rc_file_is_command_line_error() {
    let temp = TempDir::new().unwrap();
    let missing = temp.path().join("missing.bazelrc");

    Command::new(assert_cmd::cargo::cargo_bin!("razel"))
        .arg(format!("--bazelrc={}", missing.display()))
        .arg("version")
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains(format!(
            "Unable to read .bazelrc file '{}'",
            missing.display()
        )));

    // Bazel ignores the rc files after /dev/null.
    Command::new(assert_cmd::cargo::cargo_bin!("razel"))
        .arg("--bazelrc=/dev/null")
        .arg(format!("--bazelrc={}", missing.display()))
        .arg("version")
        .assert()
        .success()
        .stderr(predicate::str::contains("rc file").not());
}
