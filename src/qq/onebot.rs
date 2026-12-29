use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::header::{AUTHORIZATION, HeaderValue},
    },
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{app::State, config::qq::QqConfig};

/// 宽松的 OneBot v11 消息段：不限制枚举变体，兼容任意 NapCat / LLOneBot / Lagrange 扩展段与混用类型
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawSegment {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub data: Value,
}

impl RawSegment {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            kind: "text".to_string(),
            data: json!({ "text": text.into() }),
        }
    }

    /// 宽松读取字段为字符串：同时接受 JSON 字符串、整数和浮点数
    pub fn data_str(&self, key: &str) -> Option<String> {
        let val = self.data.get(key)?;
        match val {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }

    /// 宽松读取字段为 i64：同时接受整数与数字字符串
    pub fn data_i64(&self, key: &str) -> Option<i64> {
        let val = self.data.get(key)?;
        match val {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    /// 宽松读取字段为 u64：同时接受非负整数与数字字符串
    pub fn data_u64(&self, key: &str) -> Option<u64> {
        let val = self.data.get(key)?;
        match val {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.trim().parse::<u64>().ok(),
            _ => None,
        }
    }
}

/// 兼容 OneBot v11 的 array 与 string 两种 `messagePostFormat`
#[derive(Debug, Clone)]
pub enum MessageContent {
    Segments(Vec<RawSegment>),
    Raw(String),
}

impl Default for MessageContent {
    fn default() -> Self {
        Self::Segments(Vec::new())
    }
}

impl<'de> Deserialize<'de> for MessageContent {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Array(items) => {
                let mut segs = Vec::with_capacity(items.len());
                for item in items {
                    if let Ok(seg) = serde_json::from_value::<RawSegment>(item) {
                        segs.push(seg);
                    }
                }
                Ok(Self::Segments(segs))
            }
            Value::String(s) => Ok(Self::Raw(s)),
            _ => Ok(Self::Segments(Vec::new())),
        }
    }
}

impl MessageContent {
    pub fn into_segments(self) -> Vec<RawSegment> {
        match self {
            Self::Segments(segs) => segs,
            Self::Raw(raw) => parse_cq_string(&raw),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GroupSender {
    #[serde(default)]
    pub user_id: Option<i64>,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub card: Option<String>,
}

impl GroupSender {
    pub fn display_name(&self, fallback_uid: i64) -> String {
        if let Some(card) = self.card.as_deref().map(str::trim)
            && !card.is_empty()
        {
            return card.to_string();
        }
        if let Some(nick) = self.nickname.as_deref().map(str::trim)
            && !nick.is_empty()
        {
            return nick.to_string();
        }
        self.user_id.unwrap_or(fallback_uid).to_string()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GroupMessageEvent {
    #[serde(default)]
    pub self_id: i64,
    pub group_id: i64,
    pub user_id: i64,
    #[serde(default)]
    pub message: MessageContent,
    #[serde(default)]
    pub raw_message: String,
    #[serde(default)]
    pub sender: GroupSender,
}

#[derive(Debug, Clone)]
pub enum OneBotEvent {
    LifecycleConnect,
    GroupMessage(GroupMessageEvent),
}

#[derive(Debug, Clone, Deserialize)]
pub struct SendMsgResp {
    pub message_id: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LoginInfoResp {
    pub user_id: i64,
    #[serde(default)]
    pub nickname: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GroupMemberInfoResp {
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub card: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GetMsgResp {
    #[serde(default)]
    pub sender: GroupSender,
    #[serde(default)]
    pub message: MessageContent,
    #[serde(default)]
    pub raw_message: String,
}

#[derive(Debug, Deserialize)]
struct ApiResponseFrame {
    #[serde(default)]
    status: String,
    #[serde(default)]
    retcode: i64,
    #[serde(default)]
    data: Value,
    #[serde(default)]
    echo: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

struct ClientInner {
    outbound_tx: mpsc::Sender<String>,
    pending: Mutex<HashMap<String, oneshot::Sender<ApiResponseFrame>>>,
    self_id: AtomicI64,
    connected: AtomicBool,
}

#[derive(Clone)]
pub struct OneBotClient {
    inner: Arc<ClientInner>,
}

impl OneBotClient {
    /// 启动轻量 OneBot v11 WebSocket 客户端，返回客户端句柄和事件接收端
    pub fn spawn(
        qq: QqConfig,
        state: Arc<State>,
        token: CancellationToken,
    ) -> (Self, mpsc::Receiver<OneBotEvent>) {
        let (outbound_tx, outbound_rx) = mpsc::channel(256);
        let (event_tx, event_rx) = mpsc::channel(256);

        let inner = Arc::new(ClientInner {
            outbound_tx,
            pending: Mutex::new(HashMap::new()),
            self_id: AtomicI64::new(0),
            connected: AtomicBool::new(false),
        });

        let client = Self {
            inner: Arc::clone(&inner),
        };

        tokio::spawn(run_ws_loop(qq, state, inner, outbound_rx, event_tx, token));

        (client, event_rx)
    }

    pub fn self_id(&self) -> i64 {
        self.inner.self_id.load(Ordering::Relaxed)
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::Relaxed)
    }

    /// 零竞态调用 OneBot v11 API：先注册 echo 回调通道，再发送请求帧
    pub async fn call_api(
        &self,
        action: &str,
        params: Value,
        timeout_dur: Duration,
    ) -> Result<Value> {
        if !self.is_connected() {
            bail!("OneBot WebSocket is not connected");
        }

        let echo = Uuid::new_v4().to_string();
        let payload = serde_json::to_string(&json!({
            "action": action,
            "params": params,
            "echo": echo,
        }))?;

        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending.lock().await;
            pending.insert(echo.clone(), tx);
        }

        if let Err(e) = self.inner.outbound_tx.send(payload).await {
            self.inner.pending.lock().await.remove(&echo);
            bail!("failed to enqueue OneBot API request {action}: {e}");
        }

        let resp = match tokio::time::timeout(timeout_dur, rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => {
                self.inner.pending.lock().await.remove(&echo);
                bail!("OneBot connection closed while waiting for {action}");
            }
            Err(_) => {
                self.inner.pending.lock().await.remove(&echo);
                bail!("OneBot API {action} timed out after {:?}", timeout_dur);
            }
        };

        if resp.retcode != 0 && resp.status != "ok" {
            let msg = resp.message.unwrap_or_default();
            bail!(
                "OneBot API {action} failed: status={}, retcode={}, msg={}",
                resp.status,
                resp.retcode,
                msg
            );
        }

        Ok(resp.data)
    }

    pub async fn send_group_msg(&self, group_id: i64, text: String) -> Result<SendMsgResp> {
        let data = self
            .call_api(
                "send_group_msg",
                json!({
                    "group_id": group_id,
                    "message": [RawSegment::text(text)],
                    "auto_escape": false,
                }),
                Duration::from_secs(10),
            )
            .await?;
        Ok(serde_json::from_value(data)?)
    }

    pub async fn get_login_info(&self) -> Result<LoginInfoResp> {
        let data = self
            .call_api("get_login_info", json!({}), Duration::from_secs(5))
            .await?;
        let resp: LoginInfoResp = serde_json::from_value(data)?;
        if resp.user_id != 0 {
            self.inner.self_id.store(resp.user_id, Ordering::Relaxed);
        }
        Ok(resp)
    }

    pub async fn set_group_card(&self, group_id: i64, user_id: i64, card: String) -> Result<()> {
        let _ = self
            .call_api(
                "set_group_card",
                json!({
                    "group_id": group_id,
                    "user_id": user_id,
                    "card": card,
                }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }

    pub async fn get_msg(&self, message_id: i64, timeout_dur: Duration) -> Result<GetMsgResp> {
        let data = self
            .call_api("get_msg", json!({ "message_id": message_id }), timeout_dur)
            .await?;
        Ok(serde_json::from_value(data)?)
    }

    pub async fn get_group_member_info(
        &self,
        group_id: i64,
        user_id: i64,
        timeout_dur: Duration,
    ) -> Result<GroupMemberInfoResp> {
        let data = self
            .call_api(
                "get_group_member_info",
                json!({
                    "group_id": group_id,
                    "user_id": user_id,
                    "no_cache": false,
                }),
                timeout_dur,
            )
            .await?;
        Ok(serde_json::from_value(data)?)
    }
}

fn build_onebot_ws_url(qq: &QqConfig) -> String {
    let host = qq.host.trim();
    if host.starts_with("ws://") || host.starts_with("wss://") {
        host.to_string()
    } else {
        format!("ws://{}:{}", host, qq.port)
    }
}

async fn run_ws_loop(
    qq: QqConfig,
    state: Arc<State>,
    inner: Arc<ClientInner>,
    mut outbound_rx: mpsc::Receiver<String>,
    event_tx: mpsc::Sender<OneBotEvent>,
    token: CancellationToken,
) {
    let url = build_onebot_ws_url(&qq);
    info!("waiting for QQ ws connection to {}", url);

    loop {
        if token.is_cancelled() {
            break;
        }

        let mut request = match url.clone().into_client_request() {
            Ok(req) => req,
            Err(e) => {
                warn!("invalid QQ WebSocket URL {}: {}", url, e);
                break;
            }
        };

        if let Some(access_token) = qq.token.as_deref().map(str::trim)
            && !access_token.is_empty()
        {
            match HeaderValue::from_str(&format!("Bearer {access_token}")) {
                Ok(val) => {
                    request.headers_mut().insert(AUTHORIZATION, val);
                }
                Err(e) => warn!("invalid QQ access token header: {}", e),
            }
        }

        let ws_stream = tokio::select! {
            _ = token.cancelled() => break,
            res = connect_async(request) => match res {
                Ok((stream, _)) => stream,
                Err(e) => {
                    warn!("QQ WebSocket connect failed ({}): {}, will retry in 3 seconds", url, e);
                    tokio::select! {
                        _ = token.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(3)) => continue,
                    }
                }
            }
        };

        info!("QQ WebSocket connected to {}", url);
        inner.connected.store(true, Ordering::Relaxed);

        let (mut write, mut read) = ws_stream.split();

        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    let _ = write.send(Message::Close(None)).await;
                    break;
                }

                outbound = outbound_rx.recv() => {
                    let Some(text) = outbound else { break };
                    if let Err(e) = write.send(Message::Text(text.into())).await {
                        warn!("QQ WebSocket send failed: {}", e);
                        break;
                    }
                }

                incoming = read.next() => {
                    let Some(frame) = incoming else {
                        warn!("QQ WebSocket stream ended, will reconnect");
                        break;
                    };

                    match frame {
                        Ok(Message::Text(text)) => {
                            handle_incoming_text(text.as_str(), &state, &inner, &event_tx).await;
                        }
                        Ok(Message::Ping(payload)) => {
                            if let Err(e) = write.send(Message::Pong(payload)).await {
                                warn!("QQ WebSocket pong failed: {}", e);
                                break;
                            }
                        }
                        Ok(Message::Close(_)) => {
                            warn!("QQ WebSocket closed by peer, will reconnect");
                            break;
                        }
                        Ok(_) => {}
                        Err(e) => {
                            warn!("QQ WebSocket read error: {}", e);
                            break;
                        }
                    }
                }
            }
        }

        inner.connected.store(false, Ordering::Relaxed);
        // 断连时立刻唤醒并结束所有等待中的 API 调用，避免调用方白等超时
        inner.pending.lock().await.clear();

        if token.is_cancelled() {
            break;
        }

        tokio::select! {
            _ = token.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
    }
}

async fn handle_incoming_text(
    text: &str,
    state: &State,
    inner: &ClientInner,
    event_tx: &mpsc::Sender<OneBotEvent>,
) {
    let val: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            warn!("invalid JSON from QQ WebSocket: {}", e);
            return;
        }
    };

    // 运行时调试开关：跳过高频心跳，打印其余原始 OneBot JSON 以便线上排查新消息格式
    if state.is_qq_dump_enabled() {
        let is_heartbeat = val.get("post_type").and_then(Value::as_str) == Some("meta_event")
            && val.get("meta_event_type").and_then(Value::as_str) == Some("heartbeat");
        if !is_heartbeat {
            info!("[QQ DUMP] {}", text);
        }
    }

    // 1. API 响应帧（无 post_type 且有 echo）
    if val.get("post_type").is_none_or(Value::is_null) {
        if let Ok(resp) = serde_json::from_value::<ApiResponseFrame>(val)
            && let Some(echo) = resp.echo.as_deref()
            && !echo.is_empty()
            && let Some(tx) = inner.pending.lock().await.remove(echo)
        {
            let _ = tx.send(resp);
        }
        return;
    }

    match val.get("post_type").and_then(Value::as_str) {
        Some("meta_event") => {
            if val.get("meta_event_type").and_then(Value::as_str) == Some("lifecycle")
                && val.get("sub_type").and_then(Value::as_str) == Some("connect")
            {
                let self_id = val.get("self_id").and_then(Value::as_i64).unwrap_or(0);
                if self_id != 0 {
                    inner.self_id.store(self_id, Ordering::Relaxed);
                }
                info!("qq connected to user: {}", self_id);
                let _ = event_tx.try_send(OneBotEvent::LifecycleConnect);
            }
        }
        Some("message") => {
            if val.get("message_type").and_then(Value::as_str) != Some("group") {
                return;
            }
            match serde_json::from_value::<GroupMessageEvent>(val) {
                Ok(mut event) => {
                    if event.self_id != 0 {
                        inner.self_id.store(event.self_id, Ordering::Relaxed);
                    }
                    // 若某些实现发空数组但有 raw_message，兜底解析 CQ 字符串
                    if let MessageContent::Segments(ref segs) = event.message
                        && segs.is_empty()
                        && !event.raw_message.is_empty()
                    {
                        event.message = MessageContent::Raw(event.raw_message.clone());
                    }
                    if let Err(e) = event_tx.try_send(OneBotEvent::GroupMessage(event)) {
                        warn!("QQ event queue full or closed, dropping group message: {}", e);
                    }
                }
                Err(e) => {
                    warn!("failed to parse OneBot group message: {}", e);
                }
            }
        }
        other => {
            debug!("ignored OneBot post_type: {:?}", other);
        }
    }
}

/// 反转义 CQ 码文本中的 HTML 实体
pub fn unescape_cq_text(s: &str) -> String {
    s.replace("&#91;", "[")
        .replace("&#93;", "]")
        .replace("&#44;", ",")
        .replace("&amp;", "&")
}

/// 当 OneBot 实现以 string 格式推送消息时的 CQ 码解析兜底
pub fn parse_cq_string(raw: &str) -> Vec<RawSegment> {
    let mut segments = Vec::new();
    let mut rest = raw;

    while let Some(start) = rest.find("[CQ:") {
        if start > 0 {
            let text = unescape_cq_text(&rest[..start]);
            if !text.is_empty() {
                segments.push(RawSegment::text(text));
            }
        }

        let after_prefix = &rest[start + 4..];
        let Some(end) = after_prefix.find(']') else {
            let text = unescape_cq_text(&rest[start..]);
            if !text.is_empty() {
                segments.push(RawSegment::text(text));
            }
            return segments;
        };

        let inner = &after_prefix[..end];
        let mut parts = inner.split(',');
        if let Some(kind) = parts.next().map(str::trim)
            && !kind.is_empty()
        {
            let mut map = serde_json::Map::new();
            for pair in parts {
                if let Some((k, v)) = pair.split_once('=') {
                    map.insert(k.trim().to_string(), Value::String(unescape_cq_text(v)));
                }
            }
            segments.push(RawSegment {
                kind: kind.to_string(),
                data: Value::Object(map),
            });
        }

        rest = &after_prefix[end + 1..];
    }

    if !rest.is_empty() {
        let text = unescape_cq_text(rest);
        if !text.is_empty() {
            segments.push(RawSegment::text(text));
        }
    }

    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_types_and_unknown_segments_without_dropping() {
        let raw = json!({
            "time": 1700000000,
            "self_id": 999999,
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "message_id": 42,
            "group_id": 123456,
            "user_id": 10086,
            "message": [
                { "type": "mface", "data": { "emoji_package_id": 233384, "summary": "[大笑]" } },
                { "type": "face", "data": { "id": 178 } },
                { "type": "file", "data": { "file": "test.litematic", "file_size": 4096 } },
                { "type": "markdown", "data": { "content": "# hello" } }
            ],
            "raw_message": "",
            "sender": { "user_id": 10086, "nickname": "SteveQQ", "card": "Steve" }
        });

        let evt: GroupMessageEvent = serde_json::from_value(raw).unwrap();
        let segs = evt.message.into_segments();
        assert_eq!(segs.len(), 4);
        assert_eq!(segs[0].data_str("emoji_package_id").as_deref(), Some("233384"));
        assert_eq!(segs[1].data_str("id").as_deref(), Some("178"));
        assert_eq!(segs[2].data_u64("file_size"), Some(4096));
        assert_eq!(segs[3].kind, "markdown");
    }

    #[test]
    fn parses_cq_string_fallback_with_html_unescape() {
        let segs = parse_cq_string(
            "坐标 &#91;1, 2&#93; &amp; [CQ:image,summary=&#91;动画表情&#93;,url=https://a.com/?x=1&amp;y=2] 结束",
        );
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].kind, "text");
        assert_eq!(segs[0].data_str("text").as_deref(), Some("坐标 [1, 2] & "));
        assert_eq!(segs[1].kind, "image");
        assert_eq!(segs[1].data_str("summary").as_deref(), Some("[动画表情]"));
        assert_eq!(
            segs[1].data_str("url").as_deref(),
            Some("https://a.com/?x=1&y=2")
        );
        assert_eq!(segs[2].data_str("text").as_deref(), Some(" 结束"));
    }
}
