//! Minimal JSON-RPC 2.0 client for `deltachat-rpc-server` over stdio.
//!
//! The server reads one JSON request per line on stdin and writes one JSON
//! response or notification per line on stdout. Responses can arrive out of
//! order, so each call waits on its own id.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

/// Largest response line accepted from the server.
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub(crate) struct Rpc {
    stdin: AsyncMutex<ChildStdin>,
    pending: Pending,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    _child: Child,
}

impl Rpc {
    /// Start the RPC server with its accounts in `accounts_dir`.
    pub(crate) fn spawn(program: &str, accounts_dir: &Path) -> Result<Arc<Self>> {
        std::fs::create_dir_all(accounts_dir)
            .with_context(|| format!("create Delta Chat directory {}", accounts_dir.display()))?;
        crate::util::restrict_permissions(accounts_dir, true)
            .with_context(|| format!("restrict Delta Chat directory {}", accounts_dir.display()))?;
        let mut child = Command::new(program)
            .env("DC_ACCOUNTS_PATH", accounts_dir)
            .current_dir(accounts_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("start Delta Chat RPC server {program:?}"))?;
        let stdin = child.stdin.take().context("Delta Chat RPC stdin")?;
        let stdout = child.stdout.take().context("Delta Chat RPC stdout")?;
        let pending: Pending = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        tokio::spawn(read_loop(stdout, pending.clone(), alive.clone()));
        Ok(Arc::new(Self {
            stdin: AsyncMutex::new(stdin),
            pending,
            next_id: AtomicU64::new(1),
            alive,
            _child: child,
        }))
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Call `method` with positional `params` and return its result.
    pub(crate) async fn call(&self, method: &str, params: Value) -> Result<Value> {
        if !self.is_alive() {
            bail!("Delta Chat RPC server is not running");
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let _guard = PendingGuard {
            pending: &self.pending,
            id,
        };
        let mut line = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        line.push(b'\n');
        {
            let mut stdin = self.stdin.lock().await;
            stdin
                .write_all(&line)
                .await
                .context("write to Delta Chat RPC server")?;
            stdin.flush().await.context("flush Delta Chat RPC server")?;
        }
        match rx.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(message)) => Err(anyhow!("Delta Chat {method}: {message}")),
            Err(_) => bail!("Delta Chat RPC server exited during {method}"),
        }
    }
}

/// Removes an abandoned call from the pending table when its future is dropped.
struct PendingGuard<'a> {
    pending: &'a Pending,
    id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

async fn read_loop(stdout: tokio::process::ChildStdout, pending: Pending, alive: Arc<AtomicBool>) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) if line.len() > MAX_LINE_BYTES => break,
            Ok(_) => {}
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if let Some((id, result)) = parse_response(&message) {
            if let Some(tx) = pending.lock().unwrap().remove(&id) {
                let _ = tx.send(result);
            }
        }
    }
    alive.store(false, Ordering::SeqCst);
    pending.lock().unwrap().clear();
}

pub(crate) fn parse_response(message: &Value) -> Option<(u64, Result<Value, String>)> {
    let id = message.get("id")?.as_u64()?;
    if let Some(error) = message.get("error") {
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_string();
        return Some((id, Err(text)));
    }
    Some((
        id,
        Ok(message.get("result").cloned().unwrap_or(Value::Null)),
    ))
}
