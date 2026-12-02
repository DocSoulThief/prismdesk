use clap::Parser;
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(name = "prism-server", about = "PrismDesk public signaling, STUN, and E2EE relay server")]
struct Args {
    /// UDP address to bind (e.g. 0.0.0.0:19444)
    #[arg(short, long, default_value = "0.0.0.0:19444")]
    bind: SocketAddr,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let handle = prism_server::spawn_server(args.bind).await?;
    handle.task.await??;
    Ok(())
}
