use kyori_component_json::Component;
use serde::Serialize;

use crate::types::{Player, Server};

#[derive(Serialize, Debug, Clone)]
pub struct GroupMemberSentMsg {
    /// 发送者 QQ 号
    pub sender_id: i64,
    /// 发送者昵称
    pub sender_nickname: String,
    /// 纯文本摘要（向下兼容旧版节点）
    pub message: String,
    /// Minecraft 1.21.5+ 富文本组件
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component: Option<Component>,
}

#[derive(Serialize, Debug, Clone)]
pub struct ClientSentMsg {
    /// 来源服务器
    pub source: Server,
    /// 发送者
    pub sender: Player,
    /// 消息
    pub message: String,
}

#[derive(Serialize, Debug, Clone)]
pub struct PlayerEvent {
    /// 最后离开的服务器
    pub server: Server,
    /// 离开的玩家
    pub player: Player,
}
