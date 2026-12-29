mod heartbeat;

use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use smaragdine::Printer;
use tokio::{
    sync::{
        Mutex, broadcast,
        mpsc::{self, error::TrySendError},
    },
    time::Instant,
};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::{
    app::event::{EventToClientWrapper, EventToQQ},
    types::{Player, Server},
};

pub type OnlineServers = HashMap<String, (Server, Instant)>;
pub type OnlinePlayers = HashMap<Uuid, (Player, Instant)>;
pub type ServerOnlinePlayers = HashMap<String, (Server, OnlinePlayers)>;

#[derive(Debug)]
pub struct State {
    pub online_players: Mutex<ServerOnlinePlayers>,
    pub online_servers: Mutex<OnlineServers>,
    /// 各节点上报的白名单玩家，按 server slug 分组
    pub whitelists: Mutex<HashMap<String, Vec<Player>>>,
    pub printer: Printer,

    pub event_to_qq_tx: Option<mpsc::Sender<EventToQQ>>,
    pub event_to_client_tx: broadcast::Sender<EventToClientWrapper>,
    /// 上次上报的去重在线人数
    last_reported_count: AtomicUsize,
    /// 运行时调试开关：是否打印 OneBot 原始 JSON
    qq_dump: AtomicBool,
    /// 运行时调试开关：是否允许向 QQ 发送出站消息（不写入配置）
    qq_send: AtomicBool,
}

impl State {
    pub fn new(event_to_qq_tx: Option<mpsc::Sender<EventToQQ>>) -> Self {
        Self {
            online_players: Mutex::new(HashMap::new()),
            online_servers: Mutex::new(HashMap::new()),
            whitelists: Mutex::new(HashMap::new()),
            printer: Printer::new(),
            event_to_qq_tx,
            event_to_client_tx: broadcast::Sender::new(100),
            last_reported_count: AtomicUsize::new(0),
            qq_dump: AtomicBool::new(false),
            qq_send: AtomicBool::new(true),
        }
    }

    pub fn is_qq_dump_enabled(&self) -> bool {
        self.qq_dump.load(Ordering::Relaxed)
    }

    pub fn set_qq_dump(&self, enabled: bool) {
        self.qq_dump.store(enabled, Ordering::Relaxed);
    }

    pub fn is_qq_send_enabled(&self) -> bool {
        self.qq_send.load(Ordering::Relaxed)
    }

    pub fn set_qq_send(&self, enabled: bool) {
        self.qq_send.store(enabled, Ordering::Relaxed);
    }

    pub async fn update_whitelist(&self, server_slug: &str, players: Vec<Player>) {
        self.whitelists
            .lock()
            .await
            .insert(server_slug.to_string(), players);
    }

    /// 按游戏 ID（忽略大小写与首尾空白）匹配在线玩家或白名单玩家
    pub async fn find_known_player_by_name(&self, name: &str) -> Option<Player> {
        let target = name.trim();
        if target.is_empty() {
            return None;
        }

        // 优先匹配当前在线玩家
        {
            let online = self.online_players.lock().await;
            for (_, players) in online.values() {
                for (player, _) in players.values() {
                    if player.nickname.eq_ignore_ascii_case(target) {
                        return Some(player.clone());
                    }
                }
            }
        }

        // 再匹配各节点同步的白名单
        let whitelists = self.whitelists.lock().await;
        for players in whitelists.values() {
            for player in players {
                if player.nickname.eq_ignore_ascii_case(target) {
                    return Some(player.clone());
                }
            }
        }

        None
    }

    pub fn try_send_event_to_qq(&self, event: EventToQQ) {
        let Some(tx) = &self.event_to_qq_tx else {
            return;
        };

        match tx.try_send(event) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                warn!("QQ event channel is full, dropping event");
            }
            Err(TrySendError::Closed(_)) => {
                debug!("QQ event channel is closed, dropping event");
            }
        }
    }
}
