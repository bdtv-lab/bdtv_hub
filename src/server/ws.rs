mod chat;
mod heartbeat;

use std::sync::Arc;

use axum::{
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};

use crate::{
    app,
    config::node::NodeConfig,
    server::ws::{chat::PlayerChat, heartbeat::HeartBeat},
    types::{Player, Server},
};

#[derive(Deserialize, Debug, Clone)]
pub struct WhitelistSync {
    pub server: Server,
    pub players: Vec<Player>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
#[serde(tag = "action", content = "data")]
/// 来自客户端的事件
pub enum EventFromClient {
    Heartbeat(HeartBeat),
    PlayerChat(PlayerChat),
    WhitelistSync(WhitelistSync),
}

#[derive(Debug, Deserialize)]
pub struct WsParams {
    slug: String,
}

pub(super) async fn ws_connect(
    ws: WebSocketUpgrade,
    Query(params): Query<WsParams>,
    State(state): State<Arc<app::State>>,
    State(cfg): State<Arc<NodeConfig>>,
    State(token): State<CancellationToken>,
) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state, cfg, token, params.slug))
}

async fn handle_socket(
    mut socket: WebSocket,
    state: Arc<app::State>,
    cfg: Arc<NodeConfig>,
    token: CancellationToken,
    server_slug: String,
) {
    debug!("websocket upgraded with client: {}", server_slug);

    let mut event_to_client_rx = state.get_event_to_client_rx();

    loop {
        tokio::select! {
            // 服务端停机时主动关闭 WebSocket，避免 axum 优雅关闭卡住
            _ = token.cancelled() => {
                let _ = socket.send(Message::Close(None)).await;
                break;
            }

            // ws 接收端
            // 接受来自 ws 客户端的事件
            msg = socket.recv() => {
                let Some(msg) = msg else { break };
                let msg = match msg {
                    Ok(msg) => msg,
                    Err(e) => {
                        debug!("websocket receive error from client({}): {}", server_slug, e);
                        break;
                    }
                };
                match msg {
                    Message::Text(text) => {
                        match serde_json::from_str::<EventFromClient>(&text) {
                            Ok(event) => handle_event_from_client(event, &state, &cfg).await,
                            Err(e) => warn!("invalid event from client({}): {}", server_slug, e),
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }

            // ws 发送端
            // 主动发送 ws 到客户端
            event_wrapper = event_to_client_rx.recv() => {
                match event_wrapper {
                    Ok(event_wrapper) => {
                        // 检查是否属于事件接收者
                        if !event_wrapper.audience.includes(&server_slug) {
                            trace!("ignored event to client({})", server_slug);
                            continue;
                        }

                        // 尝试序列化并发送事件
                        let serded_event = match serde_json::to_string(&event_wrapper.event) {
                            Ok(s) => s,
                            Err(e) => {
                                error!("can not serialize event for client({}): {}", server_slug, e);
                                continue;
                            }
                        };

                        if let Err(e) = socket.send(Message::Text(serded_event.into())).await {
                            debug!("can not send to client({}): {}, closing socket", server_slug, e);
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => warn!("MC ws client({}) lagged, dropped {n} events", server_slug),
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    debug!("websocket disconnected from client: {}", server_slug);
}

/// 处理来自 MC 服务器的事件
async fn handle_event_from_client(
    event: EventFromClient,
    state: &app::State,
    cfg: &NodeConfig,
) {
    match event {
        // 心跳事件
        EventFromClient::Heartbeat(heart_beat) => {
            trace!(
                "Heartbeat received for server {}, with {} players",
                heart_beat.server.slug,
                heart_beat.players.len()
            );
            heartbeat::beat(state, heart_beat).await;
        }

        // 玩家聊天事件
        EventFromClient::PlayerChat(chat) => {
            info!(
                "{} in {} said: {}",
                chat.player.nickname, chat.server.slug, chat.content
            );

            // 检查是否匹配排除规则
            if cfg
                .chat
                .ignored_regex
                .iter()
                .any(|regex| regex.is_match(&chat.content))
            {
                debug!("ignored chat \"{}\" by regex pattern(s)", chat.content)
            } else {
                chat::received_player_chat(state, chat);
            }
        }

        // 白名单同步事件
        EventFromClient::WhitelistSync(sync) => {
            debug!(
                "whitelist synced from server {} ({} players)",
                sync.server.slug,
                sync.players.len()
            );
            state.update_whitelist(&sync.server.slug, sync.players).await;
        }
    }
}
