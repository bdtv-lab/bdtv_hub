use serde::Deserialize;

use crate::{
    app::{
        self, EventToClient, EventToQQ,
        event::{Audience, event_to_client::ClientSentMsg},
    },
    types::{Player, Server},
};

#[derive(Debug, Clone, Deserialize)]
pub struct PlayerChat {
    pub player: Player,
    pub server: Server,
    pub content: String,
}

pub(super) fn received_player_chat(state: &app::State, payload: PlayerChat) {
    let PlayerChat {
        player,
        server,
        content,
    } = payload;

    // 向 QQ 群发送消息
    state.try_send_event_to_qq(EventToQQ::PlayerSentChat(player.clone(), content.clone()));

    // 向其他 MC 服务器发送消息
    let source_slug = server.slug.clone();
    state.send_event_to_client(
        EventToClient::ClientSentMsg(ClientSentMsg {
            source: server,
            sender: player,
            message: content,
        }),
        Audience::Except(source_slug),
    );
}
