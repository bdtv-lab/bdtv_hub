use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use tokio::sync::Mutex;

use crate::types::Player;

const MAX_PROXIED_MSGS: usize = 2000;
const MAX_FETCHED_MSGS: usize = 500;
const MAX_MEMBER_CACHE: usize = 2000;
const MEMBER_TTL: Duration = Duration::from_secs(600);

/// 由机器人代理 MC 玩家发送到 QQ 群的消息记录
#[derive(Debug, Clone)]
pub struct ProxiedPlayerMsg {
    pub player: Player,
    pub summary: String,
}

/// 已查询过的 QQ 被回复消息缓存项
#[derive(Debug, Clone)]
pub struct CachedReplyInfo {
    pub author_name: String,
    pub author_player: Option<Player>,
    pub from_bot_proxy: bool,
    pub summary: String,
}

struct BoundedMap<K, V> {
    cap: usize,
    order: VecDeque<K>,
    map: HashMap<K, V>,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> BoundedMap<K, V> {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            order: VecDeque::with_capacity(cap),
            map: HashMap::with_capacity(cap),
        }
    }

    fn insert(&mut self, key: K, val: V) {
        if let Some(existing) = self.map.get_mut(&key) {
            *existing = val;
            return;
        }
        if self.map.len() >= self.cap
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }

    fn get(&self, key: &K) -> Option<V> {
        self.map.get(key).cloned()
    }
}

pub struct QqCache {
    proxied_msgs: Mutex<BoundedMap<i64, ProxiedPlayerMsg>>,
    fetched_replies: Mutex<BoundedMap<i64, CachedReplyInfo>>,
    member_names: Mutex<HashMap<i64, (String, Instant)>>,
    login_info: Mutex<Option<(i64, String)>>,
}

impl Default for QqCache {
    fn default() -> Self {
        Self::new()
    }
}

impl QqCache {
    pub fn new() -> Self {
        Self {
            proxied_msgs: Mutex::new(BoundedMap::new(MAX_PROXIED_MSGS)),
            fetched_replies: Mutex::new(BoundedMap::new(MAX_FETCHED_MSGS)),
            member_names: Mutex::new(HashMap::new()),
            login_info: Mutex::new(None),
        }
    }

    pub async fn record_proxied_msg(&self, message_id: i64, player: Player, summary: String) {
        if message_id == 0 {
            return;
        }
        self.proxied_msgs
            .lock()
            .await
            .insert(message_id, ProxiedPlayerMsg { player, summary });
    }

    pub async fn get_proxied_msg(&self, message_id: i64) -> Option<ProxiedPlayerMsg> {
        self.proxied_msgs.lock().await.get(&message_id)
    }

    pub async fn record_reply(&self, message_id: i64, info: CachedReplyInfo) {
        if message_id == 0 {
            return;
        }
        self.fetched_replies.lock().await.insert(message_id, info);
    }

    pub async fn get_reply(&self, message_id: i64) -> Option<CachedReplyInfo> {
        self.fetched_replies.lock().await.get(&message_id)
    }

    pub async fn record_member_name(&self, user_id: i64, name: String) {
        if user_id == 0 || name.is_empty() {
            return;
        }
        let mut map = self.member_names.lock().await;
        if map.len() >= MAX_MEMBER_CACHE && !map.contains_key(&user_id) {
            let now = Instant::now();
            map.retain(|_, (_, ts)| now.duration_since(*ts) < MEMBER_TTL);
            if map.len() >= MAX_MEMBER_CACHE {
                map.clear();
            }
        }
        map.insert(user_id, (name, Instant::now()));
    }

    pub async fn get_member_name(&self, user_id: i64) -> Option<String> {
        let map = self.member_names.lock().await;
        let (name, ts) = map.get(&user_id)?;
        if Instant::now().duration_since(*ts) < MEMBER_TTL {
            Some(name.clone())
        } else {
            None
        }
    }

    pub async fn set_login_info(&self, user_id: i64, nickname: String) {
        *self.login_info.lock().await = Some((user_id, nickname));
    }

    pub async fn get_login_info(&self) -> Option<(i64, String)> {
        self.login_info.lock().await.clone()
    }
}
