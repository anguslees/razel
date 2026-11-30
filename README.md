# Razel

Razel (pronounced "razzle") is a new build tool that aims to be a drop-in replacement for Bazel. It is written in Rust and designed for performance and scalability.

## Features

*   **Bazel Compatibility**: Razel aims to be compatible with existing Bazel projects and BUILD files.
*   **Performance**: Leveraging Rust's performance and concurrency features, Razel is designed to be fast.
*   **Remote first**: Razel leans heavily on [RBE](https://bazel.build/remote/rbe).
*   **Concurrent**: Razel does not use a workspace-wide lock.  Multiple `razel build` commands may execute concurrently.
*   **Serverless**: Razel does not have a separate server process and instead shares state via the local cache.
*   **Modern Tooling**: Built with modern Rust libraries like Tokio, Tonic, and Fastrace.

## Status

This project is in its very early stages of development.

## Debugging

Razel can serve [tokio-console](https://github.com/tokio-rs/console), which shows its async tasks as they run.
The console is off by default, because concurrent razel commands can't all serve it on the same port.
To turn it on, set `TOKIO_CONSOLE_BIND` to the `HOST:PORT` address to serve it on, then connect `tokio-console` to that address:

```sh
TOKIO_CONSOLE_BIND=127.0.0.1:6669 razel query //...
tokio-console http://127.0.0.1:6669
```

Port 0 serves the console on a free port, which razel prints.
The other `TOKIO_CONSOLE_*` variables of [console-subscriber](https://docs.rs/console-subscriber/0.5/console_subscriber/struct.Builder.html#method.with_default_env) configure the console further.
If razel can't serve the console, for example because another command is serving it on the same address, razel warns and runs without it.
