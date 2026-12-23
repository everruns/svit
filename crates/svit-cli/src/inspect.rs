//! Read-only web inspector for `svit serve --inspect <port>`.
//!
//! A browser page shows the memory tree, one value, and the journal as it
//! grows. The HTTP side never touches the process: it forwards each query to
//! the serve loop, which answers between requests like any MCP call.

use serde_json::{Value as Json, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

/// One read-only question for the serve loop.
pub(crate) struct Query {
    /// `read`, `ls`, or `log`, with the MCP tool's arguments.
    pub tool: &'static str,
    pub arguments: Json,
    pub reply: oneshot::Sender<Result<Json, String>>,
}

const MAX_REQUEST_HEAD: usize = 8 * 1024;
const PAGE: &str = include_str!("inspect.html");

/// Binds the inspector on the loopback interface and serves it in the
/// background. Returns the bound port.
pub(crate) async fn start(port: u16, queries: mpsc::Sender<Query>) -> Result<u16, String> {
    // THREAT[TM-INF-003]: The inspector shows process state, so it listens on
    // loopback only and is never reachable from another host.
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|error| format!("cannot bind inspector: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| error.to_string())?
        .port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let queries = queries.clone();
            tokio::spawn(async move {
                let _ = connection(stream, port, queries).await;
            });
        }
    });
    Ok(port)
}

async fn connection(
    mut stream: TcpStream,
    port: u16,
    queries: mpsc::Sender<Query>,
) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut buffer = [0u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer).await?;
        if read == 0 || head.len() + read > MAX_REQUEST_HEAD {
            return respond(&mut stream, 400, "text/plain", "bad request").await;
        }
        head.extend_from_slice(&buffer[..read]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (
        request.next().unwrap_or_default(),
        request.next().unwrap_or_default(),
    );
    let host = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim().to_owned())
        .unwrap_or_default();
    // THREAT[TM-INF-003]: A page on another origin can resolve its own name
    // to 127.0.0.1 (DNS rebinding); only a loopback Host header is served.
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        return respond(&mut stream, 403, "text/plain", "forbidden host").await;
    }
    if method != "GET" {
        return respond(&mut stream, 405, "text/plain", "read-only").await;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let parameters: std::collections::BTreeMap<String, String> =
        url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
    let tool = match path {
        "/" => return respond(&mut stream, 200, "text/html; charset=utf-8", PAGE).await,
        "/api/read" => "read",
        "/api/ls" => "ls",
        "/api/log" => "log",
        _ => return respond(&mut stream, 404, "text/plain", "not found").await,
    };
    let number = |name: &str| {
        parameters
            .get(name)
            .and_then(|value| value.parse::<u64>().ok())
    };
    let arguments = json!({
        "path": parameters.get("path"),
        "after": number("after"),
        "limit": number("limit"),
    });
    let (reply, answer) = oneshot::channel();
    let result = match queries
        .send(Query {
            tool,
            arguments,
            reply,
        })
        .await
    {
        Ok(()) => answer
            .await
            .unwrap_or_else(|_| Err("process stopped".into())),
        Err(_) => Err("process stopped".into()),
    };
    match result {
        Ok(value) => respond(&mut stream, 200, "application/json", &value.to_string()).await,
        Err(error) => {
            let body = json!({"error": error}).to_string();
            respond(&mut stream, 400, "application/json", &body).await
        }
    }
}

async fn respond(
    stream: &mut TcpStream,
    status: u16,
    kind: &str,
    body: &str,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Method Not Allowed",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\ncache-control: no-store\r\nx-content-type-options: nosniff\r\ncontent-security-policy: default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}
