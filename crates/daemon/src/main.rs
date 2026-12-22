use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use fake_usbd::backend::UsbBackend;
use fake_usbd::clock::Clock;
use fake_usbd::engine::{self, EngineConfig};
use fake_usbd::server::{self, ServerConfig};
use fake_usbd_protocol::{DeviceProfile, DisconnectPolicy, MAX_WS_MESSAGE_BYTES};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "fake-usbd", version, about = "Remote USB gadget emulation daemon")]
struct Cli {
    /// Listen address for the WebSocket control server.
    #[arg(long, default_value = "127.0.0.1:8080", env = "FAKE_USBD_LISTEN")]
    listen: SocketAddr,

    /// Optional pre-shared bearer token. Prefer setting FAKE_USBD_TOKEN in the
    /// environment (for example via a mode-0600 EnvironmentFile) to avoid
    /// exposing the token in /proc/<pid>/cmdline.
    #[arg(long, env = "FAKE_USBD_TOKEN", value_parser = parse_non_empty_token)]
    auth_token: Option<String>,

    /// Optional startup JSON device profile to load into Configured state.
    #[arg(long)]
    profile: Option<PathBuf>,

    /// Immediately attach the startup profile (requires --profile).
    #[arg(long, requires = "profile")]
    attach_on_start: bool,

    /// Default UDC driver name override (profile fields take precedence).
    #[arg(long)]
    udc_driver: Option<String>,

    /// Default UDC device name override (profile fields take precedence).
    #[arg(long)]
    udc_device: Option<String>,

    /// Log level filter (RUST_LOG takes precedence when set).
    #[arg(long, default_value = "info")]
    log_level: String,
}

fn parse_non_empty_token(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err("auth token must not be empty".to_owned());
    }
    Ok(value.to_owned())
}

fn load_startup_profile(
    path: &Path,
) -> Result<(DeviceProfile, fake_usbd_protocol::CompiledDescriptors, Vec<String>), String> {
    let file = File::open(path).map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    let limit = (MAX_WS_MESSAGE_BYTES as u64) + 1;
    let mut buf = Vec::new();
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    if buf.len() > MAX_WS_MESSAGE_BYTES {
        return Err(format!(
            "profile {} exceeds maximum size of {MAX_WS_MESSAGE_BYTES} bytes",
            path.display()
        ));
    }
    let profile: DeviceProfile = serde_json::from_slice(&buf)
        .map_err(|err| format!("failed to parse {}: {err}", path.display()))?;
    let compiled = profile
        .validate_and_compile()
        .map_err(|err| format!("invalid profile {}: {err}", path.display()))?;
    Ok((profile, compiled.descriptors, compiled.warnings))
}

fn build_backend() -> Arc<dyn UsbBackend> {
    #[cfg(target_os = "linux")]
    {
        Arc::new(fake_usbd::backend::raw_gadget::RawGadgetBackend)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Arc::new(fake_usbd::backend::StubBackend)
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn run_daemon(cli: Cli) -> ExitCode {
    let startup_profile = match cli.profile.as_deref() {
        Some(path) => match load_startup_profile(path) {
            Ok((profile, compiled, warnings)) => {
                for warning in &warnings {
                    tracing::warn!(profile = %profile.name, warning = %warning, "profile warning");
                }
                if cli.attach_on_start && profile.disconnect_policy == DisconnectPolicy::Detach {
                    tracing::warn!(
                        profile = %profile.name,
                        "startup profile uses disconnect_policy=detach; the first controller \
                         disconnect will detach the gadget"
                    );
                }
                Some((profile, compiled, warnings))
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to load startup profile");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let listener = match TcpListener::bind(cli.listen).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(addr = %cli.listen, error = %err, "failed to bind TCP listener");
            return ExitCode::FAILURE;
        }
    };

    let local_addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(err) => {
            tracing::error!(error = %err, "failed to query bound local address");
            return ExitCode::FAILURE;
        }
    };

    if !local_addr.ip().to_canonical().is_loopback() && cli.auth_token.is_none() {
        tracing::warn!(
            addr = %local_addr,
            "listening on a non-loopback address without authentication; \
             any reachable peer can emulate arbitrary USB devices"
        );
    }

    let backend = build_backend();
    let (engine_handles, engine_task) = engine::spawn(EngineConfig {
        backend,
        default_udc_driver: cli.udc_driver,
        default_udc_device: cli.udc_device,
        startup_profile,
        clock: Clock::real(),
    });

    if cli.attach_on_start
        && let Err((code, msg)) = engine_handles.attach_startup().await
    {
        tracing::error!(code = ?code, error = %msg, "attach-on-start failed");
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let _ = engine_handles
            .urgent_tx
            .send(engine::UrgentCmd::Shutdown { done: done_tx })
            .await;
        let _ = done_rx.await;
        let _ = engine_task.await;
        return ExitCode::FAILURE;
    }

    tracing::info!(addr = %local_addr, auth_enabled = cli.auth_token.is_some(), "fake-usbd listening");

    let serve_res = server::serve(
        listener,
        ServerConfig {
            auth_token: cli.auth_token,
            engine: engine_handles,
            clock: Clock::real(),
            pre_auth_active: None,
        },
        shutdown_signal(),
    )
    .await;

    let _ = engine_task.await;

    match serve_res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "server exited with error");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    fake_usbd::backend::raw_gadget::block_sigusr1();

    let cli = Cli::parse();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(&cli.log_level));
    tracing_subscriber::fmt().with_env_filter(env_filter).init();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            tracing::error!(error = %err, "failed to build Tokio runtime");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(run_daemon(cli))
}
