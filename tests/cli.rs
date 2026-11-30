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

/// The tokio console, which razel serves only when `TOKIO_CONSOLE_BIND` asks for it.
mod console {
    use super::*;
    use std::net::TcpListener;

    const BIND_VAR: &str = "TOKIO_CONSOLE_BIND";

    #[test]
    fn console_problems_are_warnings() {
        // An address in use, as when another razel serves the console.
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap();
        Command::new(assert_cmd::cargo::cargo_bin!("razel"))
            .env(BIND_VAR, addr.to_string())
            .arg("version")
            .assert()
            .success()
            .stderr(predicate::str::starts_with(format!(
                "WARNING: Not serving the tokio console: can't listen on {addr}: "
            )))
            .stderr(predicate::str::contains("panicked").not());

        // console-subscriber would panic on a malformed address.
        Command::new(assert_cmd::cargo::cargo_bin!("razel"))
            .env(BIND_VAR, "6669")
            .arg("version")
            .assert()
            .success()
            .stderr(predicate::str::starts_with(
                "WARNING: Not serving the tokio console: \
                 TOKIO_CONSOLE_BIND='6669' is not a HOST:PORT address, such as 127.0.0.1:6669: ",
            ))
            .stderr(predicate::str::contains("panicked").not());
        Command::new(assert_cmd::cargo::cargo_bin!("razel"))
            .env(BIND_VAR, "6669")
            .args(["--quiet", "version"])
            .assert()
            .success()
            .stderr(predicate::str::is_empty());

        // An empty address leaves the console off.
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
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpStream;
        use std::process::{Child, Stdio};
        use std::sync::mpsc;
        use std::time::Duration;

        /// A razel command that runs until its stdin closes, as it reads its query from stdin.
        struct Waiting {
            razel: Child,
            stderr: mpsc::Receiver<String>,
        }

        impl Waiting {
            /// Starts the command, with `TOKIO_CONSOLE_BIND` set to `bind` if given.
            fn start(temp: &TempDir, bind: Option<&str>) -> Self {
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
                let mut razel = command.spawn().unwrap();

                // Read stderr on another thread, so that a test can't wait for it forever.
                let stderr = razel.stderr.take().unwrap();
                let (sender, receiver) = mpsc::channel();
                std::thread::spawn(move || {
                    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                });
                Self {
                    razel,
                    stderr: receiver,
                }
            }

            /// The next line of stderr, if razel writes one soon.
            fn stderr_line(&self) -> Option<String> {
                self.stderr.recv_timeout(Duration::from_secs(10)).ok()
            }

            /// Closes razel's stdin, and returns the rest of its stderr once it exits.
            fn finish(mut self) -> String {
                drop(self.razel.stdin.take());
                self.razel.wait().unwrap();
                self.stderr.iter().collect::<Vec<_>>().join("\n")
            }
        }

        #[test]
        fn console_is_off_by_default() {
            // Hold the console's default port, as a concurrent razel serving the console would.
            // If something else holds it already, it's held all the same.
            let _held = TcpListener::bind("127.0.0.1:6669");
            let temp = TempDir::new().unwrap();
            let razel = Waiting::start(&temp, None);
            // When the console was always on, razel had failed to serve it, and panicked, by now.
            std::thread::sleep(Duration::from_millis(500));

            let stderr = razel.finish();
            assert!(!stderr.contains("panicked"), "{stderr}");
            assert!(!stderr.contains("console"), "{stderr}");
        }

        #[test]
        fn console_serves_on_tokio_console_bind() {
            let temp = TempDir::new().unwrap();
            // Port 0 asks the system for a free port, which razel reports.
            let razel = Waiting::start(&temp, Some("127.0.0.1:0"));
            let line = razel.stderr_line().unwrap_or_default();
            let addr = line
                .strip_prefix("INFO: Serving the tokio console on ")
                .unwrap_or_else(|| panic!("unexpected stderr: {line:?}"));

            // The console's gRPC server starts an HTTP/2 connection with a SETTINGS frame.
            let mut connection = TcpStream::connect(addr).unwrap();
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

            let stderr = razel.finish();
            assert!(!stderr.contains("panicked"), "{stderr}");
            assert!(!stderr.contains("tokio console"), "{stderr}");
        }
    }
}
