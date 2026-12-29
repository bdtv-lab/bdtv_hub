use std::collections::HashMap;

use kyori_component_json::{ClickEvent, Color, Component, HoverEvent, NamedColor, UuidRepr};

use crate::app;

/// 根据 State 构建 玩家列表
pub async fn list(state: &app::State) -> Vec<Component> {
    let mut list = Vec::new();

    let online_players = state.online_players.lock().await;

    // 同一玩家可能同时存在于多个服务器
    // 只保留心跳最新的那一条
    let mut latest = HashMap::new();
    // 遍历服务器
    for (server, players) in online_players.values() {
        // 遍历玩家
        for (uuid, (player, last_heartbeat)) in players.iter() {
            let entry = latest
                .entry(uuid)
                .or_insert((server, player, last_heartbeat));
            // 如果心跳更新，则替换之前的
            if last_heartbeat > entry.2 {
                *entry = (server, player, last_heartbeat);
            }
        }
    }

    // 按去重后的归属服务器重新分组
    let mut grouped: HashMap<&str, (_, Vec<_>)> = HashMap::new();
    for (server, player, _) in latest.into_values() {
        grouped
            .entry(server.slug.as_str())
            .or_insert_with(|| (server, Vec::new()))
            .1
            .push(player);
    }

    // 给服务器排个序
    let mut servers: Vec<_> = grouped.into_values().collect();
    servers.sort_by(|(a, _), (b, _)| a.slug.cmp(&b.slug));

    // 采用索引计数以绘制分隔符
    for (index, (server, mut server_players)) in servers.into_iter().enumerate() {
        if index > 0 {
            list.push(Component::from("\n"));
        }

        // 服务器名称与命令建议
        list.push(
            Component::text(&server.nickname)
                .color(Some(Color::Named(NamedColor::Green)))
                .click_event(Some(ClickEvent::SuggestCommand {
                    command: format!("!!goto {}", server.slug),
                }))
                .hover_event(Some(HoverEvent::ShowText {
                    value: Component::text("点击前往"),
                })),
        );
        // 服务器名称与玩家之间的空格
        list.push(Component::from(" "));

        // 给玩家也排序
        server_players.sort_by_key(|player| player.nickname.to_lowercase());

        for (index, player) in server_players.into_iter().enumerate() {
            if index > 0 {
                list.push(Component::text(", ").color(Some(Color::Named(NamedColor::White))));
            }
            // 玩家名称与实体显示 hover
            list.push(
                Component::text(&player.nickname)
                    .color(Some(Color::Named(NamedColor::Yellow)))
                    .hover_event(Some(HoverEvent::ShowEntity {
                        name: Some(Component::text(&player.nickname)),
                        id: "minecraft:player".to_string(),
                        uuid: UuidRepr::String(player.uuid.to_string()),
                    })),
            );
        }
    }

    list
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use azalea_chat::FormattedText;
    use serde::Deserialize;
    use tokio::time::Instant;
    use uuid::Uuid;

    use super::*;
    use crate::types::{Player, Server};

    #[tokio::test]
    async fn list_deduplicates_by_latest_heartbeat_and_sorts() {
        let state = app::State::new(None);
        let main = Server {
            nickname: "主服".to_string(),
            slug: "main".to_string(),
            address: "127.0.0.1".to_string(),
            port: 25565,
        };
        let lounge = Server {
            nickname: "休息服".to_string(),
            slug: "lounge".to_string(),
            address: "127.0.0.1".to_string(),
            port: 25567,
        };
        let steve = Player {
            nickname: "Steve".to_string(),
            uuid: Uuid::from_u128(1),
        };
        let alex = Player {
            nickname: "Alex".to_string(),
            uuid: Uuid::from_u128(2),
        };

        state.mark_players_as_online(&main, &[steve.clone(), alex.clone()]).await;
        // Make Steve's heartbeat on main older than lounge
        {
            let mut players = state.online_players.lock().await;
            players.get_mut("main").unwrap().1.get_mut(&steve.uuid).unwrap().1 =
                Instant::now() - Duration::from_secs(10);
        }
        state.mark_player_as_online(&lounge, &steve).await;

        let components = list(&state).await;
        let json = serde_json::to_value(components).unwrap();
        let rendered = FormattedText::deserialize(&json).unwrap().to_string();
        assert_eq!(rendered, "休息服 Steve\n主服 Alex");
    }
}
