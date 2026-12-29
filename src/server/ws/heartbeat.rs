use serde::Deserialize;

use crate::{
    app,
    types::{Player, Server},
};

#[derive(Debug, Clone, Deserialize)]
pub struct HeartBeat {
    pub server: Server,
    pub players: Vec<Player>,
}

pub(super) async fn beat(state: &app::State, payload: HeartBeat) {
    let HeartBeat { server, players } = payload;

    state.mark_server_as_online(&server).await;
    state.mark_players_as_online(&server, &players).await;
}
