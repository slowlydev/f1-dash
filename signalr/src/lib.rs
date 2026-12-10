use std::{env, str::FromStr, time::Duration};

use futures::{SinkExt, Stream};
use reqwest::{
    Url,
    header::{self, HeaderValue},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_stream::StreamExt;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest, http::Request};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

const RECORD_SEPARATOR: &str = "\u{001E}";

const INVOCATION: i32 = 1;
const COMPLETION: i32 = 3;

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct NegotiationResponse {
    pub connection_token: Option<String>,
    pub connection_id: Option<String>,
    pub negotiate_version: Option<i32>,
}

struct Negotiation {
    connection_token: Option<String>,
    cookie: String,
}

async fn negotiate(base_url: &str) -> Result<Negotiation, anyhow::Error> {
    let negotiate_url = format!("https://{}/negotiate", base_url);
    let client = reqwest::Client::new();

    let options_res = client
        .request(reqwest::Method::OPTIONS, &negotiate_url)
        .send()
        .await?;

    let cookie = options_res
        .cookies()
        .find(|c| c.name() == "AWSALBCORS")
        .map(|c| format!("AWSALBCORS={}", c.value()))
        .unwrap_or_default();

    debug!(?cookie, "obtained AWSALBCORS cookie");

    let url = Url::parse_with_params(&negotiate_url, &[("negotiateVersion", "1")])?;
    let mut req = client.post(url);
    if !cookie.is_empty() {
        req = req.header(header::COOKIE, &cookie);
    }

    let res = req.send().await?;
    let status = res.status();
    let body = res.text().await?;

    if body.trim().is_empty() {
        return Err(anyhow::anyhow!(
            "SignalR negotiate returned empty response (HTTP {status})"
        ));
    }

    let negotiation: NegotiationResponse = serde_json::from_str(&body).map_err(|e| {
        anyhow::anyhow!(
            "Failed to parse negotiate response: {e} — body: {}",
            &body[..body.len().min(300)]
        )
    })?;

    debug!(?negotiation, "negotiation complete");

    Ok(Negotiation {
        connection_token: negotiation.connection_token,
        cookie,
    })
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub struct SignalrClient {
    pub stream: WsStream,
}

pub async fn create_client(base_url: &str, _hub: &str) -> Result<SignalrClient, anyhow::Error> {
    let negotiation = negotiate(base_url).await?;

    let mut ws_url = Url::parse(&format!("wss://{}", base_url))?;
    if let Some(ref token) = negotiation.connection_token {
        ws_url.query_pairs_mut().append_pair("id", token);
    }

    let ws_url = match env::var_os("F1_DEV_URL") {
        Some(env_url) => Url::from_str(&env_url.into_string().unwrap())?,
        None => ws_url,
    };

    info!("connecting to {ws_url}");

    let mut req: Request<()> = ws_url.into_client_request()?;

    let headers = req.headers_mut();
    headers.insert(header::USER_AGENT, HeaderValue::from_static("BestHTTP"));
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip,identity"),
    );
    if !negotiation.cookie.is_empty() {
        headers.insert(header::COOKIE, negotiation.cookie.parse()?);
    }

    let (mut stream, res) = match https_proxy() {
        Some(proxy) if req.uri().scheme_str() == Some("wss") => {
            let tunnel = connect_tunnel(&proxy, &req).await?;
            tokio_tungstenite::client_async_tls(req, tunnel).await?
        }
        _ => tokio_tungstenite::connect_async(req).await?,
    };
    debug!(?res, "ws connected");

    let json = serialize(&serde_json::json!({"protocol": "json", "version": 1}))?;
    stream.send(Message::text(json)).await?;

    let handshake_response = stream
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("No handshake response"))??;

    match &handshake_response {
        Message::Text(txt) => {
            let msg = deserialize::<Value>(&txt);

            match msg {
                Ok(parsed) => {
                    if let Some(err) = parsed.get("error") {
                        return Err(anyhow::anyhow!("SignalR handshake error: {}", err));
                    }
                    debug!("handshake successful");
                }
                Err(e) => {
                    return Err(anyhow::anyhow!("Failed to parse handshake response: {}", e));
                }
            }
        }
        _ => {
            return Err(anyhow::anyhow!(
                "Unexpected handshake response type: {:?}",
                handshake_response
            ));
        }
    }

    Ok(SignalrClient { stream })
}

fn https_proxy() -> Option<Url> {
    env::var("HTTPS_PROXY")
        .or_else(|_| env::var("https_proxy"))
        .ok()
        .filter(|value| !value.is_empty())
        .and_then(|value| Url::parse(&value).ok())
}

async fn connect_tunnel(proxy: &Url, req: &Request<()>) -> Result<TcpStream, anyhow::Error> {
    let proxy_host = proxy
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("HTTPS_PROXY has no host"))?;
    let proxy_port = proxy.port_or_known_default().unwrap_or(3128);
    let target_host = req
        .uri()
        .host()
        .ok_or_else(|| anyhow::anyhow!("websocket url has no host"))?;
    let target_port = req.uri().port_u16().unwrap_or(443);
    let target = format!("{target_host}:{target_port}");

    info!(proxy = %format!("{proxy_host}:{proxy_port}"), %target, "opening proxy tunnel");

    let mut stream = TcpStream::connect((proxy_host, proxy_port)).await?;
    stream
        .write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
        .await?;

    let mut response = Vec::new();
    let mut byte = [0u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        if response.len() > 8192 {
            return Err(anyhow::anyhow!("proxy CONNECT response too long"));
        }
        if stream.read(&mut byte).await? == 0 {
            return Err(anyhow::anyhow!("proxy closed the connection during CONNECT"));
        }
        response.push(byte[0]);
    }

    let status_line = String::from_utf8_lossy(&response)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    if status_line.split_whitespace().nth(1) != Some("200") {
        return Err(anyhow::anyhow!("proxy refused CONNECT to {target}: {status_line}"));
    }

    Ok(stream)
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Completion {
    r#type: i32,
    invocation_id: String,
    result: Option<Value>,
    error: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvocationMessage {
    r#type: i32,
    invocation_id: String,
    target: String,
    arguments: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeedMessage {
    r#type: i32,
    target: String,
    arguments: (String, Value, String),
}

pub async fn subscribe(
    client: &mut SignalrClient,
    topics: &[&str],
) -> Result<Value, anyhow::Error> {
    let invocation_id = Uuid::new_v4().to_string();

    let invoke = InvocationMessage {
        r#type: INVOCATION,
        invocation_id: invocation_id.clone(),
        target: "Subscribe".to_string(),
        arguments: vec![Value::Array(
            topics
                .iter()
                .map(|&t| Value::String(t.to_string()))
                .collect(),
        )],
    };

    let json = serialize(&invoke)?;

    client.stream.send(Message::text(json)).await?;

    debug!("subscribe invocation sent, waiting for completion...");

    loop {
        let response = client
            .stream
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("No response received from server"))??;

        let Message::Text(txt) = response else {
            continue;
        };

        for msg in split_messages(&txt) {
            let Ok(completion) = deserialize::<Completion>(msg) else {
                continue;
            };

            if completion.r#type != COMPLETION || completion.invocation_id != invocation_id {
                continue;
            }

            if let Some(error) = completion.error {
                return Err(anyhow::anyhow!("Server error: {}", error));
            }

            return completion
                .result
                .ok_or_else(|| anyhow::anyhow!("No result received"));
        }
    }
}

fn serialize<T>(value: &T) -> Result<String, serde_json::Error>
where
    T: ?Sized + Serialize,
{
    let serialized = serde_json::to_string(value)?;
    Ok(serialized + RECORD_SEPARATOR)
}

fn deserialize<T: DeserializeOwned>(input: &str) -> Result<T, serde_json::Error> {
    let stripped = strip_record_separator(input);
    serde_json::from_str(stripped)
}

fn split_messages(input: &str) -> Vec<&str> {
    input
        .split(RECORD_SEPARATOR)
        .filter(|item| !item.trim().is_empty())
        .collect()
}

fn strip_record_separator(input: &str) -> &str {
    input.trim_end_matches(RECORD_SEPARATOR)
}

pub struct UpdateArgs {
    pub topic: String,
    pub data: serde_json::Value,
    pub timestamp: String,
}

fn messages(client: SignalrClient) -> impl Stream<Item = Message> {
    Box::pin(
        client
            .stream
            .timeout(IDLE_TIMEOUT)
            .map_while(|message| match message {
                Ok(Ok(message)) => Some(message),
                Ok(Err(err)) => {
                    error!(?err, "ws error");
                    None
                }
                Err(_) => {
                    warn!(timeout = ?IDLE_TIMEOUT, "no ws messages received, closing stream");
                    None
                }
            }),
    )
}

pub fn listen(client: SignalrClient) -> impl Stream<Item = Vec<UpdateArgs>> {
    messages(client).filter_map(|message| match message {
        Message::Text(txt) => {
            let messages = split_messages(&txt);

            if messages.is_empty() {
                return None;
            }

            let mut results = Vec::new();

            for msg in messages {
                let invocation = match deserialize::<FeedMessage>(msg) {
                    Ok(invocation) => invocation,
                    Err(err) => {
                        debug!(?err, frame = msg, "skipping non-feed signalr frame");
                        continue;
                    }
                };

                if invocation.r#type != INVOCATION || invocation.target != "feed" {
                    continue;
                }

                let (topic, data, timestamp) = invocation.arguments;

                results.push(UpdateArgs {
                    topic,
                    data,
                    timestamp,
                });
            }

            if results.is_empty() {
                return None;
            }

            Some(results)
        }
        _ => None,
    })
}

pub fn listen_raw(client: SignalrClient) -> impl Stream<Item = String> {
    messages(client).filter_map(|message| match message {
        Message::Text(txt) => Some(txt.to_string()),
        _ => None,
    })
}
