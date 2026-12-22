//! Process setup: allocator, asynchronous runtime, signals and environment.

use std::{env, fmt::Display, net::Ipv4Addr, net::Ipv6Addr, str::FromStr, time::Duration};

use anyhow::{Context, Result, anyhow};
use axum::Router;
use jiff::Timestamp;
use mimalloc::MiMalloc;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};

/// Much faster than the allocator of musl, and it returns to the system what the import of a GTFS took up.
#[global_allocator]
static ALLOCATOR: MiMalloc = MiMalloc;

const DEFAULT_PORT: u16 = 3000;

/// Runs a producer until it fails, or until the process is told to stop.
///
/// A single thread is enough for what producers do, which is to wait for their source: there is neither a stack nor an
/// allocator heap by core. Longer computations go through [`compute`].
pub fn run(banner: &str, producer: impl Future<Output = Result<()>>) -> Result<()> {
    println!("{banner}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .thread_keep_alive(Duration::from_secs(1))
        .build()?;
    runtime.block_on(async {
        tokio::select! {
            result = producer => result,
            result = shutdown_signal() => result,
        }
    })
}

/// Resolves on SIGINT or SIGTERM. Explicit handlers are needed as the process is PID 1 in its container.
async fn shutdown_signal() -> Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    Ok(())
}

/// Runs a computation that would otherwise hold the runtime, and with it the requests of the clients. The memory it no
/// longer uses goes back to the system.
pub async fn compute<T: Send + 'static>(computation: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let result = tokio::task::spawn_blocking(move || {
        let result = computation();
        release_memory();
        result
    });
    result.await.context("Interrupted computation")?
}

/// Waits between two readings of the source. What the last one took up is not needed until the next one.
pub async fn rest(duration: Duration) {
    release_memory();
    tokio::time::sleep(duration).await;
}

/// Gives back to the system the memory that this thread no longer uses.
pub fn release_memory() {
    // SAFETY: may be called at any time, from any thread
    unsafe { libmimalloc_sys::mi_collect(true) };
}

/// Binds the port of the environment.
pub async fn listen() -> Result<TcpListener> {
    let port = env_or("PORT", DEFAULT_PORT)?;
    // Both IPv6 and IPv4 at once, or IPv4 only on a host without IPv6
    let listener = match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
            .await
            .with_context(|| format!("Unable to bind port {port}"))?,
    };
    println!("➔ Listening on :{port}");
    Ok(listener)
}

/// Serves the feeds in the background.
pub async fn serve(router: Router) -> Result<()> {
    tokio::spawn(axum::serve(listen().await?, router).into_future());
    Ok(())
}

/// Reads an environment variable. Empty ones are deemed unset.
pub fn env_var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

/// Reads and parses an environment variable, or returns `default` if it is not set.
pub fn env_or<T: FromStr<Err: Display>>(name: &str, default: T) -> Result<T> {
    match env_var(name) {
        Some(value) => value.trim().parse().map_err(|error| anyhow!("Invalid {name} '{value}': {error}")),
        None => Ok(default),
    }
}

/// Current Unix timestamp, in seconds.
pub fn now() -> i64 {
    Timestamp::now().as_second()
}
