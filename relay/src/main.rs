use tautog_relay::{run, DEFAULT_PATH};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), String> {
    let path = std::env::var("TAUTOG_PATH").unwrap_or_else(|_| DEFAULT_PATH.to_string());
    let listen = std::env::var("TAUTOG_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let listener = TcpListener::bind(&listen)
        .await
        .map_err(|err| format!("无法监听 {listen}：{err}"))?;
    run(listener, path).await
}
