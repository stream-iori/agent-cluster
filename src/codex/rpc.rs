use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, client_async};

pub(super) struct RpcConnection {
    socket: WebSocketStream<UnixStream>,
    next_id: u64,
}

impl RpcConnection {
    pub(super) async fn open(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path)
            .await
            .with_context(|| format!("connect to App Server at {}", path.display()))?;
        let (socket, _) = client_async("ws://localhost/", stream)
            .await
            .context("App Server WebSocket handshake")?;
        Ok(Self { socket, next_id: 1 })
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"method": method, "id": id, "params": params}))
            .await?;
        Ok(id)
    }

    pub(super) async fn response(
        &mut self,
        request_id: u64,
        keep_notification: impl Fn(&Value) -> bool,
    ) -> Result<(Value, Vec<Value>)> {
        let mut buffered = Vec::new();
        loop {
            let message = self.receive().await?;
            if message.get("method").is_none()
                && message.get("id").and_then(Value::as_u64) == Some(request_id)
            {
                if let Some(error) = message.get("error") {
                    let detail = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("RPC error");
                    bail!("{detail}");
                }
                return Ok((
                    message.get("result").context("RPC result missing")?.clone(),
                    buffered,
                ));
            }
            if keep_notification(&message) {
                ensure!(
                    buffered.len() < 256,
                    "too many events before the turn acknowledgement"
                );
                buffered.push(message);
            }
        }
    }

    pub(super) async fn send(&mut self, message: Value) -> Result<()> {
        self.socket.send(Message::text(message.to_string())).await?;
        Ok(())
    }

    pub(super) async fn receive(&mut self) -> Result<Value> {
        loop {
            match self
                .socket
                .next()
                .await
                .context("App Server disconnected")??
            {
                Message::Text(text) => {
                    let message: Value =
                        serde_json::from_str(&text).context("invalid App Server JSON")?;
                    if let (Some(_), Some(id)) = (message.get("method"), message.get("id")) {
                        self.send(json!({
                            "id": id,
                            "error": {"code": -32601, "message": "Interactive requests are unavailable in this demo"}
                        })).await?;
                        continue;
                    }
                    return Ok(message);
                }
                Message::Ping(_) => self.socket.flush().await?,
                Message::Pong(_) => {}
                Message::Close(_) => bail!("App Server closed the connection"),
                _ => bail!("expected a JSON-RPC text frame from App Server"),
            }
        }
    }
}
