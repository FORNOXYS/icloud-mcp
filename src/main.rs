use std::{env, sync::Arc};

use icloud_mcp::config::{Config, Secrets, SignIn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Quiet by default for everything but this crate. The MCP SDK logs whole
    // requests and results at trace, and those hold calendar contents.
    let filter = EnvFilter::try_from_env("LOG_FILTER")
        .unwrap_or_else(|_| EnvFilter::new("warn,icloud_mcp=info"));
    let on_lambda = env::var_os("AWS_LAMBDA_RUNTIME_API").is_some();
    if on_lambda {
        // CloudWatch adds its own timestamp.
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .without_time()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let config = Config::from_env()?;
    let secrets = Arc::new(Secrets::load(matches!(config.sign_in, SignIn::Key)).await?);
    let app = icloud_mcp::app(&config, secrets, on_lambda)?;

    if on_lambda {
        lambda_http::run(app).await
    } else {
        let port = env::var("PORT")
            .ok()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(8787);
        // Loopback only: on a workstation this is for the MCP Inspector.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        tracing::info!(port, "listening on http://127.0.0.1:{port}/mcp");
        axum::serve(listener, app).await?;
        Ok(())
    }
}
