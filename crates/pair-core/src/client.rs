//! A connection to a running core, as `pair mcp` and tests use it.
//!
//! Calls are multiplexed: many can wait at once (a `listen` while a `step`
//! plays), and each resolves when its reply arrives.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{Mutex, oneshot};

use crate::discovery::{AGENT_PROTOCOL, Instance};

type Waiting = Arc<std::sync::Mutex<Option<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>>;

pub struct Client {
    write: Mutex<OwnedWriteHalf>,
    waiting: Waiting,
    next: AtomicU64,
}

impl Client {
    /// Connect and say hello. `role` is `agent` or `test`.
    pub async fn connect(inst: &Instance, role: &str) -> Result<Client, String> {
        let stream = TcpStream::connect(("127.0.0.1", inst.port))
            .await
            .map_err(|e| format!("couldn't reach the editor's pair core on port {}: {e}", inst.port))?;
        let _ = stream.set_nodelay(true);
        let (r, mut w) = stream.into_split();
        let hello = json!({"token": inst.token, "role": role, "protocol": AGENT_PROTOCOL});
        w.write_all(format!("{hello}\n").as_bytes()).await.map_err(|e| e.to_string())?;
        let mut lines = BufReader::new(r).lines();
        let first = lines.next_line().await.map_err(|e| e.to_string())?.ok_or("the core closed the connection")?;
        let ack: Value = serde_json::from_str(&first).map_err(|e| e.to_string())?;
        if ack["ok"] != true {
            return Err(format!("the core refused the connection: {}", ack["error"].as_str().unwrap_or("?")));
        }
        let waiting: Waiting = Arc::new(std::sync::Mutex::new(Some(HashMap::new())));
        let w2 = waiting.clone();
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
                let result = match msg.get("error") {
                    Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string()),
                    None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                };
                let tx = w2.lock().unwrap().as_mut().and_then(|m| m.remove(&id));
                if let Some(tx) = tx {
                    let _ = tx.send(result);
                }
            }
            // Fail every call still waiting, and any made from now on.
            let rest = w2.lock().unwrap().take();
            for (_, tx) in rest.into_iter().flatten() {
                let _ = tx.send(Err("the editor's pair core went away".into()));
            }
        });
        Ok(Client { write: Mutex::new(w), waiting, next: AtomicU64::new(1) })
    }

    pub fn is_closed(&self) -> bool {
        self.waiting.lock().unwrap().is_none()
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        match self.waiting.lock().unwrap().as_mut() {
            Some(m) => m.insert(id, tx),
            None => return Err("the editor's pair core went away".into()),
        };
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        {
            let mut w = self.write.lock().await;
            w.write_all(format!("{msg}\n").as_bytes()).await.map_err(|e| e.to_string())?;
        }
        rx.await.map_err(|_| "the editor's pair core went away".to_string())?
    }
}
