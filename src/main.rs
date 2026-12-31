#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "recflare_server=info,tower_http=warn".into()),
        )
        .init();
    if let Err(err) = recflare_server::run().await {
        eprintln!("fatal: {err}");
        std::process::exit(1);
    }
}
