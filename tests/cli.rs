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

#[test]
fn shutdown_succeeds_without_a_server() {
    let temp = TempDir::new().unwrap();
    let binary = std::fs::canonicalize(assert_cmd::cargo::cargo_bin!("razel")).unwrap();

    // As in the teardown of Bazel's integration tests. Like Bazel's shutdown, it runs outside
    // a workspace too.
    Command::new(&binary)
        .current_dir(temp.path())
        .args(["--nohome_rc", "--nosystem_rc", "shutdown"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty());

    Command::new(&binary)
        .current_dir(temp.path())
        .args(["shutdown", "--iff_heap_size_greater_than=100"])
        .assert()
        .success();

    Command::new(&binary)
        .args(["shutdown", "now"])
        .assert()
        .code(2);
}

#[test]
fn clean_runs_in_a_workspace() {
    let temp = TempDir::new().unwrap();
    let binary = std::fs::canonicalize(assert_cmd::cargo::cargo_bin!("razel")).unwrap();

    // Like Bazel's clean, it fails outside a workspace.
    Command::new(&binary)
        .current_dir(temp.path())
        .arg("clean")
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "razel 'clean' must be invoked from within a workspace",
        ));

    std::fs::write(temp.path().join("MODULE.bazel"), "").unwrap();
    let package = temp.path().join("package");
    std::fs::create_dir(&package).unwrap();
    for args in [
        &["clean"][..],
        &["clean", "--expunge"],
        &["clean", "--expunge_async"],
    ] {
        Command::new(&binary)
            .current_dir(&package)
            .args(args)
            .assert()
            .success()
            .stdout(predicate::str::is_empty());
    }
}

/// The tokio console, which razel serves only when `TOKIO_CONSOLE_BIND` asks for it.
mod console {
    use super::*;

    const BIND_VAR: &str = "TOKIO_CONSOLE_BIND";

    #[test]
    fn empty_tokio_console_bind_leaves_console_off() {
        // console-subscriber would panic on an empty address.
        Command::new(assert_cmd::cargo::cargo_bin!("razel"))
            .env(BIND_VAR, "")
            .arg("version")
            .assert()
            .success()
            .stderr(predicate::str::is_empty());
    }

    /// Commands that run until the test lets them finish, so that the console has time to start.
    /// They read the query from `/dev/stdin`.
    #[cfg(unix)]
    mod waiting {
        use super::*;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::process::{Child, Stdio};
        use std::time::{Duration, Instant};

        /// Starts a razel command that runs until its stdin closes, with `TOKIO_CONSOLE_BIND`
        /// set to `bind` if given.
        fn start(temp: &TempDir, bind: Option<&str>) -> Child {
            let binary = std::fs::canonicalize(assert_cmd::cargo::cargo_bin!("razel")).unwrap();
            let mut command = std::process::Command::new(binary);
            command
                .current_dir(temp.path())
                .args(["query", "--query_file=/dev/stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            match bind {
                Some(bind) => command.env(BIND_VAR, bind),
                None => command.env_remove(BIND_VAR),
            };
            command.spawn().unwrap()
        }

        /// Closes the command's stdin, and returns its stderr once it exits.
        fn finish(razel: Child) -> String {
            let output = razel.wait_with_output().unwrap();
            String::from_utf8(output.stderr).unwrap()
        }

        #[test]
        fn console_is_off_by_default() {
            // Hold the console's default port, as a concurrent razel serving the console would.
            // If something else holds it already, it's held all the same.
            let _held = TcpListener::bind("127.0.0.1:6669");
            let temp = TempDir::new().unwrap();
            let razel = start(&temp, None);
            // When the console was always on, razel had failed to serve it, and panicked, by now.
            std::thread::sleep(Duration::from_millis(500));

            let stderr = finish(razel);
            assert!(!stderr.contains("panicked"), "{stderr}");
            assert!(!stderr.contains("console"), "{stderr}");
        }

        #[test]
        fn console_serves_on_tokio_console_bind() {
            // A free port, for razel to listen on once this listener closes.
            let addr = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap();
            let temp = TempDir::new().unwrap();
            let razel = start(&temp, Some(&addr.to_string()));

            // The console starts listening on its own thread.
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut connection = loop {
                match TcpStream::connect(addr) {
                    Ok(connection) => break connection,
                    Err(_) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(error) => panic!("the console isn't listening on {addr}: {error}"),
                }
            };

            // The console's gRPC server starts an HTTP/2 connection with a SETTINGS frame.
            connection
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            connection
                .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
                .unwrap();
            let mut frame_header = [0; 9];
            connection.read_exact(&mut frame_header).unwrap();
            assert_eq!(frame_header[3], 0x4, "frame type of {frame_header:?}");
            drop(connection);

            let stderr = finish(razel);
            assert!(!stderr.contains("panicked"), "{stderr}");
        }
    }
}
