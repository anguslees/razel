//! The [tokio console], a debugger for razel's async tasks, which razel serves only on request.
//!
//! Razel commands may run concurrently, and they can't all serve the console on one port, so the
//! console is off unless `TOKIO_CONSOLE_BIND` gives the `HOST:PORT` to serve it on, as in
//! `TOKIO_CONSOLE_BIND=127.0.0.1:6669`. console-subscriber's other `TOKIO_CONSOLE_*` variables
//! then configure it as usual.
//!
//! [tokio console]: https://github.com/tokio-rs/console

use anyhow::Context;
use console_subscriber::{ConsoleLayer, Server, ServerParts};
use std::ffi::OsStr;
use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use tonic::transport::server::TcpIncoming;
use tracing::Subscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::FilterFn;
use tracing_subscriber::registry::LookupSpan;

/// The variable that turns the console on and gives its address, which console-subscriber reads
/// too.
const BIND_VAR: &str = "TOKIO_CONSOLE_BIND";

/// The layer that records what the console shows, if `TOKIO_CONSOLE_BIND` asks for the console.
///
/// A problem serving the console is only a warning: the console is a debugging aid, and another
/// razel command may be serving it already.
pub(crate) fn layer<S>(quiet: bool) -> Option<impl Layer<S>>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    match start(quiet) {
        Ok(Some((layer, addr))) => {
            if !quiet {
                eprintln!("INFO: Serving the tokio console on {addr}");
            }
            Some(layer)
        }
        Ok(None) => None,
        Err(error) => {
            if !quiet {
                eprintln!("WARNING: Not serving the tokio console: {error:#}");
            }
            None
        }
    }
}

/// Starts serving the console, unless `TOKIO_CONSOLE_BIND` is unset or empty.
fn start<S>(quiet: bool) -> anyhow::Result<Option<(impl Layer<S>, SocketAddr)>>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let Some(bind) = std::env::var_os(BIND_VAR).filter(|bind| !bind.is_empty()) else {
        return Ok(None);
    };
    // console-subscriber would panic on a malformed address, and on its own thread on an address
    // in use, so resolve it and listen here. `with_default_env()` below then reads the address
    // without panicking, and the console serves on this listener.
    let addr = resolve(&bind)?;
    let listener = TcpListener::bind(addr).with_context(|| format!("can't listen on {addr}"))?;
    listener.set_nonblocking(true)?;
    // With port 0, the port that the system chose.
    let addr = listener.local_addr()?;

    let (layer, server) = ConsoleLayer::builder().with_default_env().build();
    std::thread::Builder::new()
        .name("console_subscriber".to_owned())
        .spawn(move || serve(server, listener, quiet))
        .context("can't start the console's thread")?;
    let layer = layer.with_filter(FilterFn::new(console_filter));
    Ok(Some((layer, addr)))
}

/// The address that `TOKIO_CONSOLE_BIND` gives, read as console-subscriber reads it.
fn resolve(bind: &OsStr) -> anyhow::Result<SocketAddr> {
    let context = || {
        format!(
            "{BIND_VAR}='{}' is not a HOST:PORT address, such as 127.0.0.1:6669",
            bind.display()
        )
    };
    bind.to_str()
        .with_context(context)?
        .to_socket_addrs()
        .with_context(context)?
        .next()
        .with_context(context)
}

/// The spans and events that the console uses, as `console_subscriber::spawn()` filters them.
fn console_filter(metadata: &tracing::Metadata<'_>) -> bool {
    if metadata.is_event() {
        metadata.target().starts_with("runtime") || metadata.target().starts_with("tokio")
    } else {
        metadata.name().starts_with("runtime.") || metadata.target().starts_with("tokio")
    }
}

/// Serves the console until razel exits.
///
/// Like `console_subscriber::spawn()`, this runs on its own thread and runtime, which it doesn't
/// trace, so that the console doesn't show itself.
fn serve(server: Server, listener: TcpListener, quiet: bool) {
    let _untraced = tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default());
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|runtime| {
            runtime.block_on(async {
                // tonic sets TCP_NODELAY by default only when it listens itself, as it does for
                // console-subscriber.
                let incoming = TcpIncoming::from(tokio::net::TcpListener::from_std(listener)?)
                    .with_nodelay(Some(true));
                let ServerParts {
                    instrument_server,
                    aggregator,
                    ..
                } = server.into_parts();
                let aggregator = tokio::spawn(aggregator.run());
                let served = tonic::transport::Server::builder()
                    .add_service(instrument_server)
                    .serve_with_incoming(incoming)
                    .await;
                aggregator.abort();
                anyhow::Ok(served?)
            })
        });
    if let Err(error) = result
        && !quiet
    {
        eprintln!("WARNING: The tokio console stopped: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_is_host_and_port() {
        assert_eq!(
            resolve(OsStr::new("127.0.0.1:6669")).unwrap(),
            SocketAddr::from(([127, 0, 0, 1], 6669))
        );
        assert_eq!(
            resolve(OsStr::new("[::1]:0")).unwrap(),
            SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0))
        );
        let localhost = resolve(OsStr::new("localhost:6669")).unwrap();
        assert!(localhost.ip().is_loopback());
        assert_eq!(localhost.port(), 6669);

        for bind in [
            "6669",
            "127.0.0.1",
            "127.0.0.1:port",
            "127.0.0.1:65536",
            " ",
        ] {
            let error = resolve(OsStr::new(bind)).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "TOKIO_CONSOLE_BIND='{bind}' is not a HOST:PORT address, such as 127.0.0.1:6669"
                )
            );
        }
    }
}
