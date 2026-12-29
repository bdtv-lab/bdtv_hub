mod goto;
mod motd;
mod ws;

use std::sync::Arc;

use axum::{Router, extract::FromRef, routing::get};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::{
    app,
    config::{AppConfig, node::NodeConfig},
};

#[derive(Clone, FromRef)]
/// HTTP 服务器专用的状态
///
/// 包含对 MC 服务器的事件配置
struct ServerState {
    app: Arc<app::State>,
    cfg: Arc<NodeConfig>,
    token: CancellationToken,
}

/// 启动 HTTP 服务器
///
/// 这个 HTTP 服务器会接受来自 MCDR 插件发出的请求，并给予相应回复
///
/// MCDR 有能力通过这个中心服务器获取整个服务器集群的状态
pub async fn http_server(config: AppConfig, state: Arc<app::State>, token: CancellationToken) {
    let app = Router::new()
        .route("/motd", get(motd::get_motd))
        .route("/servers", get(goto::get_servers))
        .route("/ws", get(ws::ws_connect))
        .with_state(ServerState {
            app: state,
            cfg: Arc::new(config.node),
            token: token.clone(),
        });

    // 绑定 TCP 监听器
    let listener = match TcpListener::bind(&config.listen).await {
        Ok(l) => l,
        Err(e) => {
            error!("can not bind to {}: {}", config.listen, e);
            token.cancel();
            return;
        }
    };

    if let Ok(local_addr) = listener.local_addr() {
        info!("listening on http://{}", local_addr);
    }

    // 启动 HTTP 服务器
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(token.clone().cancelled_owned())
        .await
    {
        error!("server error: {e}");
        token.cancel();
    }
}
