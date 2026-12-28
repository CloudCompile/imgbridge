use std::net::SocketAddr;

use imgbridge::{app, AppState};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port = std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3000);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("imgbridge listening on http://{addr}");
    axum::serve(listener, app(AppState::from_env())).await?;
    Ok(())
}
