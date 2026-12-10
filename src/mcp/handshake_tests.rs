use super::*;
use http::StatusCode;
use parking_lot::Mutex;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const LATEST: &str = "2026-07-28";
const FALLBACK: &str = "2025-11-25";

#[derive(Clone, Copy)]
enum InitializeReply {
    /// Answers any offer with 2025-11-25, as the spec asks of a server.
    Negotiates,
    /// Fails an offer of 2026-07-28 with HTTP 422 and JSON-RPC -32600,
    /// like mcp.stripe.com.
    RejectsLatest,
    /// Fails every initialize with HTTP 500 and JSON-RPC -32603.
    InternalError,
}

struct Recorded {
    method: String,
    offered: Option<String>,
    protocol_header: Option<String>,
}

type Log = Arc<Mutex<Vec<Recorded>>>;

/// A streamable-HTTP MCP server speaking just enough JSON-RPC for a
/// handshake and `tools/list`, recording every POST it receives.
async fn mock_server(reply: InitializeReply) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log = Log::default();
    let server_log = log.clone();
    tokio::spawn(async move {
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            tokio::spawn(handle(sock, reply, server_log.clone()));
        }
    });
    (format!("http://{addr}/mcp"), log)
}

async fn handle(mut sock: TcpStream, reply: InitializeReply, log: Log) {
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = sock.read(&mut chunk).await.unwrap();
        if n == 0 {
            return;
        }
        request.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&request[..head_end]).to_string();
    let mut lines = head.lines();
    let http_method = lines.next().unwrap().split(' ').next().unwrap().to_string();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    if http_method != "POST" {
        respond(&mut sock, StatusCode::METHOD_NOT_ALLOWED, None, "").await;
        return;
    }
    let length: usize = headers["content-length"].parse().unwrap();
    while request.len() < head_end + length {
        let n = sock.read(&mut chunk).await.unwrap();
        request.extend_from_slice(&chunk[..n]);
    }
    let message: Value = serde_json::from_slice(&request[head_end..head_end + length]).unwrap();
    let method = message["method"].as_str().unwrap().to_string();
    let offered = message["params"]["protocolVersion"]
        .as_str()
        .map(str::to_string);
    log.lock().push(Recorded {
        method: method.clone(),
        offered: offered.clone(),
        protocol_header: headers.get("mcp-protocol-version").cloned(),
    });

    let id = &message["id"];
    let error = |code: i32| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": "rejected"}});
    let result = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
    match method.as_str() {
        "initialize" => match reply {
            InitializeReply::RejectsLatest if offered.as_deref() == Some(LATEST) => {
                let body = error(-32600).to_string();
                respond(&mut sock, StatusCode::UNPROCESSABLE_ENTITY, None, &body).await;
            }
            InitializeReply::InternalError => {
                let body = error(-32603).to_string();
                respond(&mut sock, StatusCode::INTERNAL_SERVER_ERROR, None, &body).await;
            }
            _ => {
                let body = result(json!({
                    "protocolVersion": FALLBACK,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "mock", "version": "0"},
                }))
                .to_string();
                respond(&mut sock, StatusCode::OK, Some("mock-session"), &body).await;
            }
        },
        "tools/list" => {
            let body = result(json!({
                "tools": [{"name": "echo", "inputSchema": {"type": "object"}}],
            }))
            .to_string();
            respond(&mut sock, StatusCode::OK, None, &body).await;
        }
        _ => respond(&mut sock, StatusCode::ACCEPTED, None, "").await,
    }
}

async fn respond(sock: &mut TcpStream, status: StatusCode, session: Option<&str>, body: &str) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if !body.is_empty() {
        head.push_str("Content-Type: application/json\r\n");
    }
    if let Some(session) = session {
        head.push_str(&format!("Mcp-Session-Id: {session}\r\n"));
    }
    head.push_str("\r\n");
    sock.write_all(head.as_bytes()).await.unwrap();
    sock.write_all(body.as_bytes()).await.unwrap();
}

fn offered_versions(log: &Log) -> Vec<String> {
    log.lock()
        .iter()
        .filter(|r| r.method == "initialize")
        .map(|r| r.offered.clone().unwrap())
        .collect()
}

#[tokio::test]
async fn serve_bounded_offers_the_latest_version() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let peer = tokio::spawn(async move {
        let mut server = BufReader::new(server);
        let mut line = String::new();
        server.read_line(&mut line).await.unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        let reply = json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {
                "protocolVersion": LATEST,
                "capabilities": {},
                "serverInfo": {"name": "mock", "version": "0"},
            },
        });
        server
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
        (request["params"]["protocolVersion"].clone(), server)
    });

    let _service = serve_bounded(client, Some(Duration::from_secs(30)), || {
        "MCP server: duplex".to_string()
    })
    .await
    .unwrap();
    let (offered, _server) = peer.await.unwrap();

    assert_eq!(offered, LATEST);
}

#[tokio::test]
async fn http_handshake_falls_back_when_the_server_rejects_the_latest_version() {
    let (url, log) = mock_server(InitializeReply::RejectsLatest).await;

    let service = spawn_http_mcp_server(&url, None, Some(Duration::from_secs(30)))
        .await
        .unwrap();
    let tools = service.list_all_tools().await.unwrap();

    assert_eq!(tools[0].name, "echo");
    assert_eq!(
        service.peer_info().unwrap().protocol_version,
        ProtocolVersion::V_2025_11_25
    );
    assert_eq!(offered_versions(&log), [LATEST, FALLBACK]);
    let log = log.lock();
    let follow_ups: Vec<_> = log.iter().filter(|r| r.method != "initialize").collect();
    assert_eq!(
        follow_ups
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>(),
        ["notifications/initialized", "tools/list"]
    );
    for request in follow_ups {
        assert_eq!(
            request.protocol_header.as_deref(),
            Some(FALLBACK),
            "{}",
            request.method
        );
    }
}

#[tokio::test]
async fn http_handshake_offers_the_latest_version_once_to_a_compliant_server() {
    let (url, log) = mock_server(InitializeReply::Negotiates).await;

    let service = spawn_http_mcp_server(&url, None, Some(Duration::from_secs(30)))
        .await
        .unwrap();
    service.list_all_tools().await.unwrap();

    assert_eq!(offered_versions(&log), [LATEST]);
}

#[tokio::test]
async fn http_handshake_does_not_retry_other_initialize_errors() {
    let (url, log) = mock_server(InitializeReply::InternalError).await;

    let err = spawn_http_mcp_server(&url, None, Some(Duration::from_secs(30)))
        .await
        .unwrap_err();

    assert!(
        matches!(
            err.downcast_ref::<ClientInitializeError>(),
            Some(ClientInitializeError::JsonRpcError(data)) if data.code == ErrorCode::INTERNAL_ERROR
        ),
        "{err:#}"
    );
    assert_eq!(offered_versions(&log), [LATEST]);
}
