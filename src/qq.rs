mod cache;
mod faces;
mod onebot;
mod render;

use std::sync::Arc;

use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use crate::{
    app::{
        EventToClient, EventToQQ, State,
        event::{Audience, event_to_client::GroupMemberSentMsg},
    },
    config::qq::QqConfig,
    qq::{
        cache::QqCache,
        onebot::{OneBotClient, OneBotEvent},
        render::render_group_message,
    },
};

pub async fn qq_connector(
    qq: QqConfig,
    state: Arc<State>,
    mut event_to_qq_rx: Receiver<EventToQQ>,
    token: CancellationToken,
) {
    let group_id = qq.group_id;
    let cache = Arc::new(QqCache::new());
    let (client, mut event_from_qq_rx) = OneBotClient::spawn(qq, Arc::clone(&state), token.clone());

    // 独立顺序消费入站 QQ 事件，防止调用 get_msg / get_group_member_info 时阻塞 MC -> QQ 转发
    let inbound_client = client.clone();
    let inbound_cache = Arc::clone(&cache);
    let inbound_state = Arc::clone(&state);
    let inbound_token = token.clone();
    let inbound_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = inbound_token.cancelled() => break,
                event = event_from_qq_rx.recv() => {
                    let Some(event) = event else { break };
                    match event {
                        OneBotEvent::LifecycleConnect => {
                            if let Ok(info) = inbound_client.get_login_info().await {
                                inbound_cache.set_login_info(info.user_id, info.nickname).await;
                            }
                        }
                        OneBotEvent::GroupMessage(group_msg) if group_msg.group_id == group_id => {
                            let rendered = render_group_message(
                                group_msg,
                                &inbound_client,
                                &inbound_cache,
                                &inbound_state,
                            )
                            .await;
                            debug!(
                                "qq message received from group {}: {}({}): {}",
                                group_id,
                                rendered.sender_nickname,
                                rendered.sender_id,
                                rendered.plain_message
                            );
                            inbound_state.send_event_to_client(
                                EventToClient::GroupMemberSentMsg(GroupMemberSentMsg {
                                    sender_id: rendered.sender_id,
                                    sender_nickname: rendered.sender_nickname,
                                    message: rendered.plain_message,
                                    component: Some(rendered.component),
                                }),
                                Audience::All,
                            );
                        }
                        OneBotEvent::GroupMessage(_) => {}
                    }
                }
            }
        }
    });

    // 出站循环：处理 MC -> QQ 的事件
    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            event = event_to_qq_rx.recv() => {
                let Some(event) = event else { break };
                if !state.is_qq_send_enabled() {
                    debug!("qq send disabled, skipping outbound event: {:?}", event);
                    continue;
                }
                handle_event_to_qq(&client, &cache, group_id, event).await;
            }
        }
    }

    let _ = inbound_task.await;
}

async fn handle_event_to_qq(
    client: &OneBotClient,
    cache: &QqCache,
    group_id: i64,
    event: EventToQQ,
) {
    match event {
        EventToQQ::PlayerJoined(player) => {
            let text = format!("{} 加入了服务器", player.nickname);
            debug!("sending message to QQ: Player {} joined server", player.nickname);
            match client.send_group_msg(group_id, text.clone()).await {
                Ok(resp) => cache.record_proxied_msg(resp.message_id, player, text).await,
                Err(e) => error!("send player joined failed: {e:?}"),
            }
        }
        EventToQQ::PlayerLeft(player) => {
            let text = format!("{} 离开了服务器", player.nickname);
            debug!("sending message to QQ: Player {} left server", player.nickname);
            match client.send_group_msg(group_id, text.clone()).await {
                Ok(resp) => cache.record_proxied_msg(resp.message_id, player, text).await,
                Err(e) => error!("send player left failed: {e:?}"),
            }
        }
        EventToQQ::PlayerCountChanged(count) => {
            if let Err(e) = update_group_card(client, cache, group_id, count).await {
                error!("send player count changed failed: {e:?}");
            }
        }
        EventToQQ::PlayerSentChat(player, content) => {
            let text = format!("{}: {}", player.nickname, content);
            match client.send_group_msg(group_id, text).await {
                Ok(resp) => {
                    cache
                        .record_proxied_msg(resp.message_id, player, content)
                        .await
                }
                Err(e) => error!("send player chat failed: {e:?}"),
            }
        }
    }
}

async fn update_group_card(
    client: &OneBotClient,
    cache: &QqCache,
    group_id: i64,
    count: usize,
) -> anyhow::Result<()> {
    let (user_id, nickname) = match cache.get_login_info().await {
        Some(info) => info,
        None => {
            let resp = client.get_login_info().await?;
            cache
                .set_login_info(resp.user_id, resp.nickname.clone())
                .await;
            (resp.user_id, resp.nickname)
        }
    };

    let card = if count == 0 {
        nickname
    } else {
        format!("{count} 人在线")
    };

    client.set_group_card(group_id, user_id, card).await
}
