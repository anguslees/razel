//! An RBE service for tests: [NativeLink], running in the test process and shared by its tests.
//!
//! [`nativelink()`] starts the service the first time a test calls it, and the service then runs
//! until the process exits. Tests share it rather than each starting their own, as the Remote
//! Execution API addresses blobs and actions by their contents: tests that use different contents
//! don't see each other's.
//!
//! The service has a CAS, an action cache, and an executor that runs actions on this machine, all
//! under one instance name. They keep their data in a scratch directory, which is removed when the
//! process exits.
//!
//! This module only uses crates, not razel, so integration tests can use it too, with
//! `#[path = "../src/rbe/testenv.rs"] mod testenv;`.
//!
//! [NativeLink]: https://github.com/TraceMachina/nativelink

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, mpsc};

/// The instance name of the service's CAS, action cache and executor.
const INSTANCE_NAME: &str = "main";

/// How many times to try listening on a free port: another process can take it first.
const LISTEN_ATTEMPTS: usize = 10;

/// The shared RBE service.
pub(crate) fn nativelink() -> &'static Nativelink {
    static NATIVELINK: LazyLock<Nativelink> =
        LazyLock::new(|| Nativelink::start().expect("failed to start NativeLink for tests"));
    &NATIVELINK
}

/// A NativeLink service running in this process.
#[derive(Debug)]
pub(crate) struct Nativelink {
    endpoint: String,
}

impl Nativelink {
    /// Where the service listens, as a URI like Bazel's `--remote_executor` takes.
    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The instance name to use the service under.
    pub(crate) fn instance_name(&self) -> &str {
        INSTANCE_NAME
    }

    /// Starts NativeLink on a thread and Tokio runtime of its own, so that it outlives the
    /// runtimes of the tests that use it, and returns once it is listening.
    fn start() -> Result<Self, String> {
        let scratch = scratch_directory()
            .map_err(|error| format!("failed to create scratch directory: {error}"))?;
        let (listening_tx, listening_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("nativelink".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .thread_name("nativelink-runtime")
                    .build();
                match runtime {
                    Ok(runtime) => runtime.block_on(serve(&scratch, listening_tx)),
                    Err(error) => drop(listening_tx.send(Err(error.to_string()))),
                }
            })
            .map_err(|error| format!("failed to start NativeLink's thread: {error}"))?;
        let port = listening_rx
            .recv()
            .map_err(|_| "NativeLink stopped while starting".to_owned())??;
        Ok(Self {
            endpoint: format!("grpc://127.0.0.1:{port}"),
        })
    }
}

/// Runs NativeLink, sending the port it listens on to `listening` once it does.
async fn serve(scratch: &Path, listening: mpsc::Sender<Result<u16, String>>) {
    // Keep NativeLink's shutdown channels open while it runs.
    let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
    let mut scheduler_shutdown_rxs = Vec::new();

    let mut attempt = 0;
    let (server, port) = loop {
        attempt += 1;
        let port = match free_port() {
            Ok(port) => port,
            Err(error) => {
                let _ = listening.send(Err(format!("failed to find a free port: {error}")));
                return;
            }
        };
        let config = match nativelink_config::cas_server::CasConfig::try_from_json5_str(&config(
            scratch, port,
        )) {
            Ok(config) => config,
            Err(error) => {
                let _ = listening.send(Err(format!("invalid NativeLink config: {error:?}")));
                return;
            }
        };
        let (scheduler_shutdown_tx, scheduler_shutdown_rx) = tokio::sync::oneshot::channel();
        scheduler_shutdown_rxs.push(scheduler_shutdown_rx);
        match nativelink::build_server(config, shutdown_tx.clone(), scheduler_shutdown_tx).await {
            Ok(server) => break (server, port),
            // Another process took the port.
            Err(error) if error.code == tonic::Code::AlreadyExists && attempt < LISTEN_ATTEMPTS => {
            }
            Err(error) => {
                let _ = listening.send(Err(format!("failed to start NativeLink: {error:?}")));
                return;
            }
        }
    };
    let _ = listening.send(Ok(port));

    // NativeLink serves until the process exits, unless it fails.
    if let Err(error) = futures::future::try_join_all(server.root_futures).await {
        panic!("NativeLink failed: {error:?}");
    }
}

/// A port on which nothing listens, for now.
fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

/// NativeLink's config: one server on `port` with all the services, and one worker that runs
/// actions locally.
///
/// The worker needs its CAS on disk, to link inputs into the actions' directories, so the CAS is
/// a filesystem store in `scratch`. Like production services, the CAS rejects uploads whose
/// contents don't match their digests. The action cache is in memory.
fn config(scratch: &Path, port: u16) -> String {
    let path = |name: &str| {
        serde_json::to_string(&scratch.join(name)).expect("paths serialize to JSON strings")
    };
    let (cas, cas_temp, work) = (path("cas"), path("cas-temp"), path("work"));
    format!(
        r#"{{
            stores: [
                {{
                    name: "WORKER_CAS",
                    fast_slow: {{
                        fast: {{ filesystem: {{ content_path: {cas}, temp_path: {cas_temp} }} }},
                        slow: {{ noop: {{}} }},
                    }},
                }},
                {{
                    name: "CAS",
                    verify: {{
                        backend: {{ ref_store: {{ name: "WORKER_CAS" }} }},
                        verify_size: true,
                        verify_hash: true,
                    }},
                }},
                {{ name: "AC", memory: {{}} }},
            ],
            schedulers: [
                {{
                    name: "SCHEDULER",
                    cache_lookup: {{ ac_store: "AC", scheduler: {{ simple: {{}} }} }},
                }},
            ],
            workers: [
                {{
                    local: {{
                        worker_api_endpoint: {{ uri: "grpc://127.0.0.1:{port}" }},
                        cas_fast_slow_store: "WORKER_CAS",
                        upload_action_result: {{ ac_store: "AC" }},
                        work_directory: {work},
                        platform_properties: {{}},
                    }},
                }},
            ],
            servers: [
                {{
                    name: "rbe",
                    listener: {{
                        http: {{
                            socket_address: "127.0.0.1:{port}",
                            // Grow HTTP/2 windows as the connection allows, as grpc-go's servers,
                            // which serve most REAPI services, do. Otherwise, NativeLink allows
                            // only 1 MiB of each upload in flight.
                            advanced_http: {{ experimental_http2_adaptive_window: true }},
                        }},
                    }},
                    services: {{
                        cas: [{{ instance_name: "{INSTANCE_NAME}", cas_store: "CAS" }}],
                        bytestream: [{{ instance_name: "{INSTANCE_NAME}", cas_store: "CAS" }}],
                        ac: [{{ instance_name: "{INSTANCE_NAME}", ac_store: "AC" }}],
                        execution: [
                            {{
                                instance_name: "{INSTANCE_NAME}",
                                cas_store: "CAS",
                                scheduler: "SCHEDULER",
                            }},
                        ],
                        capabilities: [
                            {{
                                instance_name: "{INSTANCE_NAME}",
                                remote_execution: {{ scheduler: "SCHEDULER" }},
                            }},
                        ],
                        worker_api: {{ scheduler: "SCHEDULER" }},
                    }},
                }},
            ],
        }}"#
    )
}

/// A new directory for the service's data, which is removed when the process exits. Under Bazel,
/// it's in the test's temporary directory, which Bazel also cleans up.
fn scratch_directory() -> std::io::Result<PathBuf> {
    let parent = std::env::var_os("TEST_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let scratch = tempfile::Builder::new()
        .prefix("razel-nativelink-")
        .tempdir_in(parent)?
        .keep();
    remove_at_exit(&scratch);
    Ok(scratch)
}

/// Removes `directory` when the process exits, as statics such as the service aren't dropped.
#[cfg(unix)]
fn remove_at_exit(directory: &Path) {
    static DIRECTORY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

    extern "C" fn remove() {
        if let Some(directory) = DIRECTORY.get() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }

    if DIRECTORY.set(directory.to_owned()).is_ok() {
        // SAFETY: `remove` is a valid `extern "C"` function that can run at any time.
        unsafe { libc::atexit(remove) };
    }
}

#[cfg(not(unix))]
fn remove_at_exit(_directory: &Path) {}

/// An endpoint that forwards to `endpoint`, a `grpc://` URI, delaying the data in each direction by
/// half of `round_trip`, as a distant service would.
///
/// The proxy reads whatever arrives straight away, and only delays forwarding it, so TCP flow
/// control between the proxy and either end doesn't limit throughput: only the latency, and the
/// flow control and concurrency of HTTP/2 and gRPC, do. It runs on the calling Tokio runtime, and
/// stops with it.
pub(crate) async fn with_latency(endpoint: &str, round_trip: std::time::Duration) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    let upstream = endpoint
        .strip_prefix("grpc://")
        .expect("the endpoint is a grpc:// URI")
        .to_owned();
    let one_way = round_trip / 2;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("the proxy can listen on localhost");
    let address = listener.local_addr().expect("the proxy has an address");

    async fn forward(
        mut from: tokio::net::tcp::OwnedReadHalf,
        mut to: tokio::net::tcp::OwnedWriteHalf,
        delay: std::time::Duration,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let read = async move {
            let mut buffer = vec![0; 256 * 1024];
            while let Ok(read @ 1..) = from.read(&mut buffer).await {
                let due = tokio::time::Instant::now() + delay;
                if sender.send((due, buffer[..read].to_vec())).is_err() {
                    break;
                }
            }
        };
        let write = async move {
            while let Some((due, data)) = receiver.recv().await {
                tokio::time::sleep_until(due).await;
                if to.write_all(&data).await.is_err() {
                    return;
                }
            }
            let _ = to.shutdown().await;
        };
        tokio::join!(read, write);
    }

    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let upstream = upstream.clone();
            tokio::spawn(async move {
                let Ok(server) = TcpStream::connect(&upstream).await else {
                    return;
                };
                let _ = (client.set_nodelay(true), server.set_nodelay(true));
                let (client_read, client_write) = client.into_split();
                let (server_read, server_write) = server.into_split();
                tokio::join!(
                    forward(client_read, server_write, one_way),
                    forward(server_read, client_write, one_way),
                );
            });
        }
    });
    format!("grpc://{address}")
}
