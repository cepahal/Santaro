use crate::{db::Db, router::Router};

use anyhow::Result;
use http_body_util::Full;
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use rusqlite::OpenFlags;
use serde::Serialize;
use std::{
    convert::Infallible,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

#[derive(Serialize)]
struct Runtime {
    version: u8,
    port: u16,
    token: String,
}

// The owner lock stays held until the descriptor has been removed. A second
// stdio instance can still serve MCP and takes over discovery when this exits.
struct Discovery {
    file: PathBuf,
    _lock: File,
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.file);
        crate::discovery::clear_live("santaro");
    }
}

pub struct Bridge {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Bridge {
    pub fn start(directory: PathBuf, router: Arc<Router>) -> Self {
        let stop = CancellationToken::new();
        let cancellation = stop.clone();
        let task = tokio::spawn(async move {
            loop {
                if let Err(error) = listen(&directory, &router, &cancellation).await {
                    tracing::warn!(%error, "Santaro discovery endpoint could not start");
                }
                tokio::select! {
                    () = cancellation.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        });
        Self { stop, task }
    }

    pub async fn close(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

async fn listen(directory: &Path, router: &Arc<Router>, stop: &CancellationToken) -> Result<()> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("runtime.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let runtime = Arc::new(Runtime {
        version: 1,
        port: listener.local_addr()?.port(),
        token: format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ),
    });
    let discovery = Discovery {
        file: directory.join("runtime.json"),
        _lock: lock,
    };
    let temporary = directory.join("runtime.json.tmp");
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut file = options.open(&temporary)?;
    file.write_all(&serde_json::to_vec(&*runtime)?)?;
    drop(file);
    fs::rename(&temporary, &discovery.file)?;
    let http = crate::discovery::Http {
        url: format!("http://127.0.0.1:{}", runtime.port),
        token: Some(runtime.token.clone()),
    };
    if let Err(error) = crate::discovery::santaro(Some(http), directory)
        .and_then(|service| crate::discovery::write(&service))
    {
        tracing::warn!(%error, "Santaro could not register in the agentlink registry");
    }
    let database = directory.join("state.db");
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            Some(_) = clients.join_next(), if !clients.is_empty() => {},
            result = listener.accept(), if clients.len() < 16 => {
                let (socket, _) = result?;
                let runtime = runtime.clone();
                let database = database.clone();
                let router = router.clone();
                clients.spawn(async move {
                    let authorization = format!("Bearer {}", runtime.token);
                    let service = service_fn(|request| respond(request, &authorization, &database, &router));
                    let connection = http1::Builder::new().keep_alive(false)
                        .serve_connection(TokioIo::new(socket), service);
                    let _ = tokio::time::timeout(Duration::from_secs(5), connection).await;
                });
            }
        }
    }
    Ok(())
}

async fn respond(
    request: Request<Incoming>,
    authorization: &str,
    database: &Path,
    router: &Arc<Router>,
) -> std::result::Result<Response<Full<Bytes>>, Infallible> {
    let result = if request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        != Some(authorization)
    {
        (StatusCode::UNAUTHORIZED, Vec::new())
    } else if request.method() != hyper::Method::GET {
        (StatusCode::METHOD_NOT_ALLOWED, Vec::new())
    } else {
        let database = database.to_owned();
        let router = router.clone();
        let uri = request.uri().clone();
        let path = uri.path();
        if path == "/v1/tasks" {
            let query = uri.query().unwrap_or("").to_owned();
            match tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                let connection = rusqlite::Connection::open_with_flags(
                    database,
                    OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                Db::recent_tasks(&connection, &tasks_query(&query))
            })
            .await
            {
                Ok(Ok(body)) => (StatusCode::OK, body),
                _ => (StatusCode::SERVICE_UNAVAILABLE, Vec::new()),
            }
        } else if path == "/v1/claims" {
            match tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                let connection = rusqlite::Connection::open_with_flags(
                    database,
                    OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                Ok(serde_json::to_vec(&Db::claims_snapshot(&connection, 100)?)?)
            })
            .await
            {
                Ok(Ok(body)) => (StatusCode::OK, body),
                _ => (StatusCode::SERVICE_UNAVAILABLE, Vec::new()),
            }
        } else if matches!(path, "/v1/events" | "/v1/usage") {
            let after = uri
                .query()
                .and_then(|query| query.strip_prefix("after="))
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            let usage = path == "/v1/usage";
            match tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                if usage {
                    return Ok(serde_json::to_vec(&router.baton_usage()?)?);
                }
                let connection = rusqlite::Connection::open_with_flags(
                    database,
                    OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                Db::feed(&connection, after)
            })
            .await
            {
                Ok(Ok(body)) => (StatusCode::OK, body),
                _ => (StatusCode::SERVICE_UNAVAILABLE, Vec::new()),
            }
        } else {
            (StatusCode::NOT_FOUND, Vec::new())
        }
    };
    Ok(Response::builder()
        .status(result.0)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(result.1)))
        .expect("static HTTP headers"))
}

/// `under` (a percent-encoded directory) and `limit` from a `/v1/tasks` query.
pub struct TasksQuery {
    pub under: Option<String>,
    pub limit: u32,
}

fn tasks_query(query: &str) -> TasksQuery {
    let mut result = TasksQuery {
        under: None,
        limit: 20,
    };
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "under" => result.under = Some(percent_decode(value)),
            "limit" => {
                if let Ok(limit) = value.parse::<u32>() {
                    result.limit = limit.clamp(1, 100);
                }
            }
            _ => {}
        }
    }
    result
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (b'+', _) => {
                out.push(b' ');
                i += 1;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tasks_query() {
        let q = tasks_query("under=C%3A%5Csrc%5Capp&limit=500");
        assert_eq!(q.under.as_deref(), Some("C:\\src\\app"));
        assert_eq!(q.limit, 100);
        assert_eq!(tasks_query("").limit, 20);
        assert_eq!(percent_decode("a%2"), "a%2");
    }
}
