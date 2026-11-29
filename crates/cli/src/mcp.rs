//! Read-only MCP tools backed by the same per-network REST API as the explorer.
use anyhow::{bail, Context, Result};
use axum::{
    extract::ConnectInfo,
    http::{header, request::Parts},
    Router,
};
use reqwest::{Client, Url};
use rmcp::{
    handler::server::tool::Extension,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ErrorData, ServerHandler,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_INDEX: u16 = i16::MAX as u16;

#[derive(Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Network {
    Mainnet,
    Testnet,
}

impl Network {
    fn name(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Testnet => "testnet",
        }
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
struct TxArgs {
    network: Network,
    /// Transaction hash: 0x followed by 64 hexadecimal characters.
    tx_hash: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct CellArgs {
    network: Network,
    /// Transaction hash: 0x followed by 64 hexadecimal characters.
    tx_hash: String,
    /// Decimal output index (0–32767).
    output_index: u16,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct SyncArgs {
    network: Network,
}

#[derive(Clone)]
struct Explorer {
    routes: ToolRouter<Self>,
    client: Client,
    origins: Arc<HashMap<&'static str, Url>>,
    version: String,
}

#[tool_router(router = routes)]
impl Explorer {
    #[tool(
        description = "Read CKB transaction details by hash.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_transaction(
        &self,
        Parameters(args): Parameters<TxArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let hash = normalize_hash(&args.tx_hash)?;
        self.get(
            args.network,
            &format!("transactions/{hash}/detail"),
            false,
            &parts,
        )
        .await
    }

    #[tool(
        description = "Read a live or spent CKB Cell by transaction hash and output index.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_cell(
        &self,
        Parameters(args): Parameters<CellArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let hash = normalize_hash(&args.tx_hash)?;
        if args.output_index > MAX_OUTPUT_INDEX {
            return Err(ErrorData::invalid_params(
                "output_index must be 0–32767",
                None,
            ));
        }
        self.get(
            args.network,
            &format!("cells/{hash}/{}", args.output_index),
            false,
            &parts,
        )
        .await
    }

    #[tool(
        description = "Read CKBadger's latest indexed block and sync status.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_sync_status(
        &self,
        Parameters(args): Parameters<SyncArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        self.get(args.network, "statistics/network", true, &parts)
            .await
    }
}

#[tool_handler(router = self.routes)]
impl ServerHandler for Explorer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ckbadger", self.version.clone()))
    }
}

impl Explorer {
    async fn get(
        &self,
        network: Network,
        path: &str,
        sync_only: bool,
        parts: &Parts,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(base) = self.origins.get(network.name()) else {
            return Err(ErrorData::invalid_params("network is not configured", None));
        };
        let url = base
            .join(path)
            .expect("tool paths are relative to the API base");
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        let client_ip = ckbadger_api::utils::resolve_client_ip(
            peer.map(|address| address.0.ip()),
            &parts.headers,
        )
        .ok_or_else(|| ErrorData::internal_error("MCP client address unavailable", None))?;
        let result = match read_json(&self.client, url, client_ip).await {
            Ok(data) if !sync_only => Ok(data),
            Ok(data) if data["latestBlock"].is_u64() && data["syncStatus"].is_object() => {
                Ok(json!({ "latestBlock": data["latestBlock"], "syncStatus": data["syncStatus"] }))
            }
            Ok(_) => Err("CKBadger did not return a valid sync status".to_string()),
            Err(error) => Err(error),
        };
        Ok(match result {
            Ok(data) => CallToolResult::structured(data),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error)]),
        })
    }
}

fn normalize_hash(hash: &str) -> Result<String, ErrorData> {
    if hash.len() != 66
        || !hash.starts_with("0x")
        || !hash.as_bytes()[2..].iter().all(u8::is_ascii_hexdigit)
    {
        return Err(ErrorData::invalid_params(
            "tx_hash must be a 0x-prefixed 32-byte hexadecimal hash",
            None,
        ));
    }
    Ok(hash.to_ascii_lowercase())
}

async fn read_json(client: &Client, url: Url, client_ip: IpAddr) -> Result<Value, String> {
    fn transport_error(error: reqwest::Error) -> String {
        if error.is_timeout() {
            "CKBadger API request timed out"
        } else {
            "CKBadger API request failed"
        }
        .to_string()
    }
    let client_ip = client_ip.to_string();
    let mut response = client
        .get(url)
        .header(header::ACCEPT, "application/json")
        .header("x-forwarded-for", &client_ip)
        .header("x-real-ip", &client_ip)
        .send()
        .await
        .map_err(transport_error)?;
    if !response.status().is_success() {
        return Err(format!(
            "CKBadger API returned HTTP {}",
            response.status().as_u16()
        ));
    }
    if response.content_length().unwrap_or(0) > MAX_RESPONSE_BYTES as u64 {
        return Err("CKBadger API response exceeds 1 MiB".into());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(body.len()) {
            return Err("CKBadger API response exceeds 1 MiB".into());
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<Value>(&body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| "CKBadger API did not return a JSON object".into())
}

pub fn router<'a>(
    targets: impl IntoIterator<Item = (&'a str, &'a str, u16)>,
    version: &str,
) -> Result<Router> {
    let mut origins = HashMap::new();
    for (network, host, port) in targets {
        let name = ckbadger_config::canonical_network_name(network)?;
        let mut url = Url::parse("http://localhost/api/v1/")?;
        match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) if ip.is_unspecified() => url.set_host(Some("127.0.0.1"))?,
            Ok(IpAddr::V6(ip)) if ip.is_unspecified() => url.set_host(Some("[::1]"))?,
            Ok(ip) => url
                .set_ip_host(ip)
                .map_err(|_| anyhow::anyhow!("invalid CKBadger API IP"))?,
            Err(_) => url
                .set_host(Some(host))
                .context("invalid CKBadger API host")?,
        }
        url.set_port(Some(port))
            .map_err(|_| anyhow::anyhow!("invalid CKBadger API port"))?;
        if origins.insert(name, url).is_some() {
            bail!("duplicate network {name} in CKBadger MCP");
        }
    }
    let adapter = Explorer {
        routes: Explorer::routes(),
        client: Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()?,
        origins: Arc::new(origins),
        version: version.to_string(),
    };
    let service: StreamableHttpService<_, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(adapter.clone()),
        Default::default(),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_max_request_body_bytes(16 * 1024)
            // Match public REST ingress (including aliases); the SDK still parses
            // the authority, and we neither route by it nor allow browser origins.
            .disable_allowed_hosts()
            .enforce_origin_validation(),
    );
    Ok(Router::new().route_service("/mcp", service))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::Path,
        http::{HeaderMap, StatusCode},
        routing::get,
        Json,
    };
    use ckbadger_api::entry::{build_frontend_router, FrontendNetwork, FrontendServiceConfig};
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    async fn spawn(app: Router) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });
        (port, task)
    }

    #[tokio::test]
    async fn http_tools_use_the_selected_networks_and_validate_inputs() {
        let (mainnet, main_task) = spawn(Router::new().route(
            "/api/v1/cells/{hash}/{index}",
            get(|Path((hash, index)): Path<(String, u16)>| async move {
                if index != 0 {
                    return (StatusCode::NOT_FOUND, Json(json!({})));
                }
                (
                    StatusCode::OK,
                    Json(json!({"txHash": hash, "outputIndex": index})),
                )
            }),
        ))
        .await;
        let (testnet, test_task) = spawn(Router::new()
            .route("/api/v1/transactions/{hash}/detail", get(|Path(hash): Path<String>, headers: HeaderMap| async move {
                Json(json!({"hash": hash, "clientIp": headers["x-forwarded-for"].to_str().unwrap()}))
            }))
            .route("/api/v1/statistics/network", get(|| async {
                Json(json!({"latestBlock": 123, "syncStatus": {"isSyncing": true}, "unused": true}))
            }))
        ).await;
        let frontend = tempfile::tempdir().unwrap();
        std::fs::write(frontend.path().join("index.html"), "<title>fixture</title>").unwrap();
        let config = FrontendServiceConfig {
            host: "127.0.0.1".into(),
            port: 0,
            public_origin: Some("https://explorer.example.com".into()),
            api_port: mainnet,
            ckb_network: "mainnet".into(),
            ckb_rpc_url: String::new(),
            build_version: "test-version".into(),
            frontend_dir: Some(frontend.path().to_path_buf()),
            default_network: "mainnet".into(),
            networks: [("mainnet", mainnet), ("testnet", testnet)]
                .into_iter()
                .map(|(name, port)| FrontendNetwork {
                    name: name.into(),
                    api_host: if name == "mainnet" {
                        "0.0.0.0"
                    } else {
                        "127.0.0.1"
                    }
                    .into(),
                    api_port: port,
                    ckb_rpc_url: String::new(),
                })
                .collect(),
        };
        let router = build_frontend_router(config.clone())
            .unwrap()
            .merge(crate::frontend_mcp_routes(&config).unwrap());
        let (port, mcp_task) = spawn(router).await;
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let rest: Value = client
            .get(format!(
                "http://127.0.0.1:{port}/api/testnet/v1/statistics/network"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rest["latestBlock"], 123);
        let url = format!("http://127.0.0.1:{port}/mcp");
        let req = || {
            client
                .post(&url)
                .header(header::HOST, "explorer.example.com")
                .header(header::ACCEPT, "application/json, text/event-stream")
        };
        let response = req()
            .header(header::ORIGIN, "https://example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let init: Value = req().json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}
        }})).send().await.unwrap().json().await.unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "ckbadger");
        let version = init["result"]["protocolVersion"].as_str().unwrap();
        let list: Value = req()
            .header("MCP-Protocol-Version", version)
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        assert!(tools
            .iter()
            .all(|tool| tool["annotations"]["readOnlyHint"] == true));

        let call = |name: &str, args: Value| {
            let request = req().header("X-Forwarded-For", "203.0.113.7").header("MCP-Protocol-Version", version).json(&json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":name,"arguments":args}
            }));
            async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let hash = format!("0x{}", "ab".repeat(32));
        let tx = call(
            "get_transaction",
            json!({"network": "testnet", "tx_hash": hash}),
        )
        .await;
        assert_eq!(tx["result"]["structuredContent"]["hash"], hash);
        assert_eq!(tx["result"]["structuredContent"]["clientIp"], "203.0.113.7");
        let args = |index| json!({"network": "mainnet", "tx_hash": hash, "output_index": index});
        let cell = call("get_cell", args(0)).await;
        assert_eq!(cell["result"]["structuredContent"]["txHash"], hash);
        let status = call("get_sync_status", json!({"network":"testnet"})).await;
        assert_eq!(
            status["result"]["structuredContent"],
            json!({"latestBlock": 123, "syncStatus": {"isSyncing": true}})
        );
        let rejected = call("get_cell", args(32768)).await;
        assert_eq!(rejected["error"]["code"], -32602);
        let missing = call("get_cell", args(1)).await;
        assert_eq!(missing["result"]["isError"], true);
        assert_eq!(
            missing["result"]["content"][0]["text"],
            "CKBadger API returned HTTP 404"
        );
        for task in [main_task, test_task, mcp_task] {
            task.abort();
        }
    }
}
