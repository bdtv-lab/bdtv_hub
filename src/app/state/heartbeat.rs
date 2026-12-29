use std::{
    collections::{HashMap, HashSet},
    sync::atomic::Ordering,
};

use tokio::time::Instant;
use tracing::{debug, info};
use uuid::Uuid;

use crate::{
    app::{
        EventToClient, EventToQQ, State,
        event::{Audience, event_to_client::PlayerEvent},
    },
    types::{Player, Server},
};

impl State {
    /// 统计所有服务器内不重复的在线玩家数量
    async fn unique_player_count(&self) -> usize {
        self.online_players
            .lock()
            .await
            .values()
            .flat_map(|(_, players)| players.keys())
            .collect::<HashSet<_>>()
            .len()
    }

    /// 上报去重后的在线人数
    pub async fn report_player_count(&self) {
        let count = self.unique_player_count().await;

        // 与上次上报的值相同则不重复发送
        if self.last_reported_count.swap(count, Ordering::Relaxed) == count {
            return;
        }

        debug!("unique player count changed to {count}");
        self.try_send_event_to_qq(EventToQQ::PlayerCountChanged(count));
    }

    /// 批量标记某服务器内的一组玩家为在线状态
    pub async fn mark_players_as_online(&self, server: &Server, players: &[Player]) {
        if players.is_empty() {
            // 即使当前无玩家，若已存在该服记录也同步最新的服务器元数据
            let mut online_players = self.online_players.lock().await;
            if let Some((stored_server, _)) = online_players.get_mut(&server.slug) {
                *stored_server = server.clone();
            }
            return;
        }

        let joined_events = {
            let mut online_players = self.online_players.lock().await;
            let now = Instant::now();
            let mut joined = Vec::new();

            for player in players {
                let is_new = online_players
                    .get(&server.slug)
                    .is_none_or(|(_, server_players)| !server_players.contains_key(&player.uuid));

                let is_unique_new = !online_players
                    .values()
                    .any(|(_, server_players)| server_players.contains_key(&player.uuid));

                let (stored_server, server_players) = online_players
                    .entry(server.slug.clone())
                    .or_insert_with(|| (server.clone(), HashMap::new()));
                *stored_server = server.clone();
                server_players.insert(player.uuid, (player.clone(), now));

                if is_new || is_unique_new {
                    joined.push((player.clone(), is_unique_new));
                }
            }

            joined
        };

        for (player, is_unique_new) in joined_events {
            // 如果是所有服务器中的新玩家则发送事件
            if is_unique_new {
                info!("player {} joined server {}", player.nickname, server.slug);
                self.try_send_event_to_qq(EventToQQ::PlayerJoined(player.clone()));
            }
            // 否则为已有玩家加入另一台服务器
            else {
                info!(
                    "player {} joined another server {}",
                    player.nickname, server.slug
                );
            }

            // 无论如何，向其他服务器发送玩家加入事件
            self.send_event_to_client(
                EventToClient::PlayerJoin(PlayerEvent {
                    server: server.clone(),
                    player,
                }),
                Audience::Except(server.slug.clone()),
            );
        }
    }

    /// 标记单个玩家为在线状态
    pub async fn mark_player_as_online(&self, server: &Server, player: &Player) {
        self.mark_players_as_online(server, std::slice::from_ref(player))
            .await;
    }

    /// 检查玩家是否超时
    ///
    /// 玩家可能同时在多个服务器上
    ///
    /// 只有从所有服务器上都消失才算离开
    pub async fn check_player_timeouts(&self, timeout: u64) {
        // 限制锁的作用域
        let left_players = {
            let mut online_players = self.online_players.lock().await;
            let now = Instant::now();

            // 剔除所有服务器上的超时玩家
            // 同一名玩家可能在多个服务器上同时超时，保留心跳最新的一条作为最后离开的服务器
            let mut timed_out: HashMap<Uuid, (Server, Player, Instant)> = HashMap::new();
            for (server, players) in online_players.values_mut() {
                players.retain(|uuid, (player, last_heartbeat)| {
                    let alive = now.duration_since(*last_heartbeat).as_secs() <= timeout;
                    if !alive {
                        let should_replace = timed_out
                            .get(uuid)
                            .is_none_or(|(_, _, prev_ts)| *last_heartbeat > *prev_ts);
                        if should_replace {
                            timed_out.insert(*uuid, (server.clone(), player.clone(), *last_heartbeat));
                        }
                    }
                    alive
                });
            }

            // 清理已无玩家的空服务器桶，防止长期运行后残留无效记录
            online_players.retain(|_, (_, players)| !players.is_empty());

            // 仍然存在于其他服务器的玩家为切换服务器的玩家
            let mut left_players = Vec::new();
            for (uuid, (server, player, _)) in timed_out {
                let still_online = online_players
                    .values()
                    .any(|(_, players)| players.contains_key(&uuid));

                if still_online {
                    info!("player {} left server {}", player.nickname, server.slug);
                } else {
                    left_players.push((server, player));
                }
            }

            left_players
        };

        // 发送玩家离开的事件
        // server 是最后离开的 MC 服务器
        for (server, player) in left_players {
            info!(
                "player {} left server {} as last",
                player.nickname, server.slug
            );
            // 发送到其他 MC 服务器
            self.send_event_to_client(
                EventToClient::PlayerLeft(PlayerEvent {
                    server: server.clone(),
                    player: player.clone(),
                }),
                Audience::Except(server.slug),
            );
            // 发送到 QQ 群
            self.try_send_event_to_qq(EventToQQ::PlayerLeft(player));
        }
    }

    pub async fn mark_server_as_online(&self, server: &Server) {
        let mut online_servers = self.online_servers.lock().await;
        let is_new = online_servers
            .insert(server.slug.clone(), (server.clone(), Instant::now()))
            .is_none();

        if is_new {
            info!("server {} is online", server.slug);
        }
    }

    pub async fn check_server_timeouts(&self, timeout: u64) {
        let mut online_servers = self.online_servers.lock().await;
        let now = Instant::now();

        online_servers.retain(|slug, (_, last_heartbeat)| {
            let alive = now.duration_since(*last_heartbeat).as_secs() <= timeout;
            if !alive {
                info!("server {} is offline", slug);
            }
            alive
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::mpsc;
    use uuid::Uuid;

    use super::*;

    fn make_server(slug: &str, nickname: &str, port: u16) -> Server {
        Server {
            nickname: nickname.to_string(),
            slug: slug.to_string(),
            address: "127.0.0.1".to_string(),
            port,
        }
    }

    fn make_player(name: &str, id: u128) -> Player {
        Player {
            nickname: name.to_string(),
            uuid: Uuid::from_u128(id),
        }
    }

    #[tokio::test]
    async fn server_metadata_updates_by_slug_without_duplicates() {
        let state = State::new(None);
        let s1 = make_server("main", "主服", 25565);
        let s1_renamed = make_server("main", "主服改名", 25575);

        state.mark_server_as_online(&s1).await;
        state.mark_server_as_online(&s1_renamed).await;

        let servers = state.online_servers.lock().await;
        assert_eq!(servers.len(), 1);
        assert_eq!(servers.get("main").unwrap().0.nickname, "主服改名");
        assert_eq!(servers.get("main").unwrap().0.port, 25575);
    }

    #[tokio::test]
    async fn player_switch_and_timeout_reports_last_server() {
        let (qq_tx, mut qq_rx) = mpsc::channel(16);
        let state = State::new(Some(qq_tx));
        let mut client_rx = state.get_event_to_client_rx();

        let main = make_server("main", "主服", 25565);
        let lounge = make_server("lounge", "休息服", 25567);
        let steve = make_player("Steve", 1);

        state.mark_player_as_online(&main, &steve).await;
        // Simulate main heartbeat being older than lounge heartbeat
        {
            let mut players = state.online_players.lock().await;
            let (_, main_players) = players.get_mut("main").unwrap();
            let entry = main_players.get_mut(&steve.uuid).unwrap();
            entry.1 = Instant::now() - Duration::from_secs(60);
        }
        state.mark_player_as_online(&lounge, &steve).await;
        // Make lounge also timed out, but more recent than main
        {
            let mut players = state.online_players.lock().await;
            let (_, lounge_players) = players.get_mut("lounge").unwrap();
            let entry = lounge_players.get_mut(&steve.uuid).unwrap();
            entry.1 = Instant::now() - Duration::from_secs(40);
        }

        // Drain join events
        assert!(matches!(qq_rx.try_recv(), Ok(EventToQQ::PlayerJoined(_))));
        assert!(qq_rx.try_recv().is_err());
        let _ = client_rx.try_recv();
        let _ = client_rx.try_recv();

        state.check_player_timeouts(30).await;

        // Empty buckets must be cleaned up
        assert!(state.online_players.lock().await.is_empty());

        // QQ receives PlayerLeft once
        assert!(matches!(qq_rx.try_recv(), Ok(EventToQQ::PlayerLeft(_))));

        // Client receives PlayerLeft referencing `lounge` (the last server)
        let left_evt = client_rx.try_recv().unwrap();
        match left_evt.event {
            EventToClient::PlayerLeft(ev) => {
                assert_eq!(ev.server.slug, "lounge");
                assert_eq!(ev.player.nickname, "Steve");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn unique_player_count_deduplicates_across_servers() {
        let (qq_tx, mut qq_rx) = mpsc::channel(16);
        let state = State::new(Some(qq_tx));

        let main = make_server("main", "主服", 25565);
        let lounge = make_server("lounge", "休息服", 25567);
        let steve = make_player("Steve", 1);

        state.mark_player_as_online(&main, &steve).await;
        state.mark_player_as_online(&lounge, &steve).await;
        let _ = qq_rx.try_recv(); // PlayerJoined

        state.report_player_count().await;
        assert!(matches!(qq_rx.try_recv(), Ok(EventToQQ::PlayerCountChanged(1))));

        // Reporting again with same count should be a no-op
        state.report_player_count().await;
        assert!(qq_rx.try_recv().is_err());
    }
}
