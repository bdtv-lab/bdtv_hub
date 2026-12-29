use std::{sync::OnceLock, time::Duration};

use kyori_component_json::{
    ClickEvent, Color, Component, HoverEvent, NamedColor, TextDecoration, UuidRepr,
};
use regex::Regex;
use serde_json::Value;

use crate::{
    app::State,
    qq::{
        cache::{CachedReplyInfo, QqCache},
        faces::face_name,
        onebot::{GroupMessageEvent, OneBotClient, RawSegment, parse_cq_string},
    },
    types::Player,
};

const API_LOOKUP_TIMEOUT: Duration = Duration::from_millis(1200);
const LINK_COLOR_HEX: &str = "#55AAFF";
const CARD_TITLE_MAX_CHARS: usize = 24;
const FILE_NAME_MAX_CHARS: usize = 24;
const REPLY_SUMMARY_MAX_CHARS: usize = 60;

#[derive(Debug, Clone)]
pub struct RenderedGroupMsg {
    pub sender_id: i64,
    pub sender_nickname: String,
    /// 干净的纯文本摘要（供旧版节点兜底与日志记录）
    pub plain_message: String,
    /// MC 1.21.5+ 富文本组件（以 "" 开头防止样式继承泄漏与 MCDR header 丢失）
    pub component: Component,
}

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"https?://[^\s<>"'\u{3000}]+"#).expect("valid url regex"))
}

fn mc_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_]{3,16}$").expect("valid mc id regex"))
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    let mut iter = trimmed.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        match iter.next() {
            Some(ch) => out.push(ch),
            None => return out,
        }
    }
    if iter.next().is_some() {
        out.push('…');
    }
    out
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn trim_url_trailing(raw: &str) -> (&str, &str) {
    let mut end = raw.len();
    while end > 0 {
        let slice = &raw[..end];
        let Some(ch) = slice.chars().next_back() else {
            break;
        };
        let strip = match ch {
            '.' | ',' | ';' | '!' | '?' | '。' | '，' | '！' | '？' | '、' | '）' | '】'
            | '」' | '》' => true,
            ')' => {
                let opens = slice.chars().filter(|&c| c == '(').count();
                let closes = slice.chars().filter(|&c| c == ')').count();
                closes > opens
            }
            ']' => {
                let opens = slice.chars().filter(|&c| c == '[').count();
                let closes = slice.chars().filter(|&c| c == ']').count();
                closes > opens
            }
            _ => false,
        };
        if strip {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    (&raw[..end], &raw[end..])
}

fn build_hover_lines(lines: &[(&str, Color)]) -> HoverEvent {
    let mut parts: Vec<Component> = Vec::with_capacity(lines.len() * 2 + 1);
    parts.push(Component::from(""));
    for (idx, (text, color)) in lines.iter().enumerate() {
        if idx > 0 {
            parts.push(Component::from("\n"));
        }
        parts.push(Component::text(*text).color(Some(color.clone())));
    }
    HoverEvent::ShowText {
        value: Component::Array(parts),
    }
}

fn player_entity_hover(player: &Player) -> HoverEvent {
    HoverEvent::ShowEntity {
        name: Some(Component::text(&player.nickname)),
        id: "minecraft:player".to_string(),
        uuid: UuidRepr::String(player.uuid.to_string()),
    }
}

fn append_text_with_links(parts: &mut Vec<Component>, plain: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    plain.push_str(text);

    let mut last = 0;
    for m in url_regex().find_iter(text) {
        if m.start() > last {
            parts.push(Component::text(&text[last..m.start()]).color(Some(Color::Named(NamedColor::White))));
        }

        let (url, trailing) = trim_url_trailing(m.as_str());
        if is_http_url(url) {
            let hover_lines = [
                ("点击打开链接", Color::Named(NamedColor::White)),
                (url, Color::Named(NamedColor::Gray)),
            ];
            parts.push(
                Component::text(url)
                    .color(Some(Color::Hex(LINK_COLOR_HEX.to_string())))
                    .decoration(TextDecoration::Underlined, Some(true))
                    .click_event(Some(ClickEvent::OpenUrl {
                        url: url.to_string(),
                    }))
                    .hover_event(Some(build_hover_lines(&hover_lines))),
            );
            if !trailing.is_empty() {
                parts.push(Component::text(trailing).color(Some(Color::Named(NamedColor::White))));
            }
        } else {
            parts.push(Component::text(m.as_str()).color(Some(Color::Named(NamedColor::White))));
        }

        last = m.end();
    }

    if last < text.len() {
        parts.push(Component::text(&text[last..]).color(Some(Color::Named(NamedColor::White))));
    }
}

#[derive(Debug, Default)]
struct ParsedJsonCard {
    source: Option<String>,
    title: Option<String>,
    desc: Option<String>,
    url: Option<String>,
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_json_card(raw: &str) -> ParsedJsonCard {
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return ParsedJsonCard::default();
    };

    let prompt = non_empty_str(root.get("prompt"));
    let meta = root.get("meta");

    // 1. QQ 小程序（如哔哩哔哩、知乎、小红书）
    if let Some(detail) = meta.and_then(|m| m.get("detail_1")) {
        let source = non_empty_str(detail.get("title")).or_else(|| non_empty_str(root.get("desc")));
        let title = non_empty_str(detail.get("desc")).or(prompt);
        let url = non_empty_str(detail.get("qqdocurl")).or_else(|| non_empty_str(detail.get("url")));
        return ParsedJsonCard {
            source,
            title,
            desc: None,
            url,
        };
    }

    // 2. 结构化网页 / 新闻分享卡片
    if let Some(news) = meta.and_then(|m| m.get("news")) {
        let source = non_empty_str(news.get("tag")).or_else(|| non_empty_str(root.get("desc")));
        let title = non_empty_str(news.get("title")).or(prompt);
        let desc = non_empty_str(news.get("desc"));
        let url = non_empty_str(news.get("jumpUrl")).or_else(|| non_empty_str(news.get("url")));
        return ParsedJsonCard {
            source,
            title,
            desc,
            url,
        };
    }

    // 3. 音乐卡片
    if let Some(music) = meta.and_then(|m| m.get("music")) {
        let source = non_empty_str(music.get("tag")).or_else(|| Some("音乐".to_string()));
        let title = non_empty_str(music.get("title")).or(prompt);
        let desc = non_empty_str(music.get("desc"));
        let url = non_empty_str(music.get("jumpUrl")).or_else(|| non_empty_str(music.get("musicUrl")));
        return ParsedJsonCard {
            source,
            title,
            desc,
            url,
        };
    }

    // 4. 合并转发 / 聊天记录 / 通用卡片兜底
    let cleaned_prompt = prompt.map(|p| {
        p.trim_start_matches("[分享]")
            .trim_start_matches("[QQ小程序]")
            .trim()
            .to_string()
    });
    ParsedJsonCard {
        source: non_empty_str(root.get("desc")),
        title: cleaned_prompt.filter(|s| !s.is_empty()),
        desc: None,
        url: None,
    }
}

/// 将任意消息段数组压缩为简洁纯文本摘要（供被回复消息悬停展示）
pub fn segments_to_plain_summary(segments: &[RawSegment]) -> String {
    let mut out = String::new();
    for seg in segments {
        match seg.kind.as_str() {
            "text" => {
                if let Some(t) = seg.data_str("text") {
                    out.push_str(&t);
                }
            }
            "image" => {
                let is_flash = seg.data_str("type").as_deref() == Some("flash");
                let is_sticker = seg.data_i64("sub_type") == Some(1)
                    || seg.data_str("summary").as_deref() == Some("[动画表情]");
                if is_flash {
                    out.push_str("[闪照]");
                } else if is_sticker {
                    out.push_str("[动画表情]");
                } else {
                    out.push_str("[图片]");
                }
            }
            "mface" => {
                let label = seg
                    .data_str("summary")
                    .map(|s| s.trim_matches(['[', ']', ' ']).to_string())
                    .filter(|s| !s.is_empty());
                match label {
                    Some(l) => out.push_str(&format!("[{l}]")),
                    None => out.push_str("[商城表情]"),
                }
            }
            "face" => {
                let id = seg.data_str("id").unwrap_or_default();
                match face_name(&id) {
                    Some(name) => out.push_str(&format!("[{name}]")),
                    None => out.push_str("[表情]"),
                }
            }
            "at" => {
                let qq = seg.data_str("qq").unwrap_or_default();
                if qq.eq_ignore_ascii_case("all") {
                    out.push_str("@全体成员");
                } else if let Some(name) = seg.data_str("name").filter(|s| !s.is_empty()) {
                    out.push('@');
                    out.push_str(name.trim_start_matches('@'));
                } else if !qq.is_empty() {
                    out.push('@');
                    out.push_str(&qq);
                }
            }
            "json" => {
                let raw = seg.data_str("data").unwrap_or_default();
                let card = parse_json_card(&raw);
                match (card.source, card.title) {
                    (Some(src), Some(title)) => {
                        out.push_str(&format!("[{src} {}]", truncate_chars(&title, CARD_TITLE_MAX_CHARS)))
                    }
                    (_, Some(title)) => {
                        out.push_str(&format!("[分享 {}]", truncate_chars(&title, CARD_TITLE_MAX_CHARS)))
                    }
                    _ => out.push_str("[卡片消息]"),
                }
            }
            "share" | "music" | "custom_music" => {
                if let Some(title) = seg.data_str("title").filter(|s| !s.is_empty()) {
                    out.push_str(&format!("[分享 {}]", truncate_chars(&title, CARD_TITLE_MAX_CHARS)));
                } else {
                    out.push_str("[分享]");
                }
            }
            "xml" => out.push_str("[卡片消息]"),
            "record" => out.push_str("[语音]"),
            "video" => out.push_str("[视频]"),
            "file" => {
                let fname = seg
                    .data_str("name")
                    .or_else(|| seg.data_str("file"))
                    .filter(|s| !s.is_empty());
                match fname {
                    Some(f) => out.push_str(&format!("[文件 {}]", truncate_chars(&f, FILE_NAME_MAX_CHARS))),
                    None => out.push_str("[文件]"),
                }
            }
            "forward" => out.push_str("[合并转发]"),
            "location" => out.push_str("[位置]"),
            "rps" => out.push_str("[猜拳]"),
            "dice" => out.push_str("[掷骰子]"),
            "poke" | "shake" => out.push_str("[戳一戳]"),
            "reply" => {}
            _ => out.push_str("[其他消息]"),
        }
    }
    out.trim().to_string()
}

/// 冷启动兜底：识别机器人重启前代发的 "<玩家ID>: <内容>" 或 "<玩家ID> 加入了服务器"
async fn parse_bot_proxied_fallback(plain_text: &str, state: &State) -> Option<(String, Option<Player>, String)> {
    let trimmed = plain_text.trim();
    if let Some((prefix, body)) = trimmed.split_once(": ") {
        let candidate = prefix.trim();
        if let Some(player) = state.find_known_player_by_name(candidate).await {
            return Some((player.nickname.clone(), Some(player), body.trim().to_string()));
        }
        if mc_id_regex().is_match(candidate) {
            return Some((candidate.to_string(), None, body.trim().to_string()));
        }
    }

    for suffix in [" 加入了服务器", " 离开了服务器"] {
        if let Some(candidate) = trimmed.strip_suffix(suffix)
            && let Some(player) = state.find_known_player_by_name(candidate).await
        {
            return Some((player.nickname.clone(), Some(player), trimmed.to_string()));
        }
    }

    None
}

async fn resolve_reply(
    reply_id: i64,
    bot_self_id: i64,
    client: &OneBotClient,
    cache: &QqCache,
    state: &State,
) -> Option<CachedReplyInfo> {
    // 1. 优先命中机器人代理消息缓存（零延迟、权威归属）
    if let Some(proxied) = cache.get_proxied_msg(reply_id).await {
        return Some(CachedReplyInfo {
            author_name: proxied.player.nickname.clone(),
            author_player: Some(proxied.player),
            from_bot_proxy: true,
            summary: proxied.summary,
        });
    }

    // 2. 命中已查询过的回复缓存
    if let Some(cached) = cache.get_reply(reply_id).await {
        return Some(cached);
    }

    // 3. 按需通过 OneBot get_msg 拉取原消息（限时 1.2s，超时优雅降级）
    let msg = client.get_msg(reply_id, API_LOOKUP_TIMEOUT).await.ok()?;
    let mut segments = msg.message.into_segments();
    if segments.is_empty() && !msg.raw_message.is_empty() {
        segments = parse_cq_string(&msg.raw_message);
    }
    let summary = segments_to_plain_summary(&segments);

    let sender_uid = msg.sender.user_id.unwrap_or(0);
    let info = if bot_self_id != 0 && sender_uid == bot_self_id {
        // 机器人发出的旧消息（重启前发送），尝试反推原 MC 玩家
        if let Some((name, player, content)) = parse_bot_proxied_fallback(&summary, state).await {
            CachedReplyInfo {
                author_name: name,
                author_player: player,
                from_bot_proxy: true,
                summary: content,
            }
        } else {
            let bot_name = msg.sender.display_name(bot_self_id);
            CachedReplyInfo {
                author_name: bot_name,
                author_player: None,
                from_bot_proxy: false,
                summary,
            }
        }
    } else {
        let raw_name = msg.sender.display_name(sender_uid);
        if sender_uid != 0 && !raw_name.is_empty() {
            cache.record_member_name(sender_uid, raw_name.clone()).await;
        }
        let matched = state.find_known_player_by_name(&raw_name).await;
        let author_name = matched
            .as_ref()
            .map(|p| p.nickname.clone())
            .unwrap_or(raw_name);
        CachedReplyInfo {
            author_name,
            author_player: matched,
            from_bot_proxy: false,
            summary,
        }
    };

    cache.record_reply(reply_id, info.clone()).await;
    Some(info)
}

async fn resolve_member_name(
    group_id: i64,
    user_id: i64,
    inline_name: Option<String>,
    client: &OneBotClient,
    cache: &QqCache,
) -> String {
    if let Some(name) = inline_name
        .map(|s| s.trim().trim_start_matches('@').trim().to_string())
        .filter(|s| !s.is_empty())
    {
        cache.record_member_name(user_id, name.clone()).await;
        return name;
    }

    if let Some(cached) = cache.get_member_name(user_id).await {
        return cached;
    }

    if let Ok(member) = client
        .get_group_member_info(group_id, user_id, API_LOOKUP_TIMEOUT)
        .await
    {
        let name = if !member.card.trim().is_empty() {
            member.card.trim().to_string()
        } else if !member.nickname.trim().is_empty() {
            member.nickname.trim().to_string()
        } else {
            user_id.to_string()
        };
        cache.record_member_name(user_id, name.clone()).await;
        return name;
    }

    user_id.to_string()
}

fn ensure_space_if_needed(parts: &mut Vec<Component>, plain: &mut String) {
    if !plain.is_empty() && !plain.ends_with(char::is_whitespace) {
        parts.push(Component::from(" "));
        plain.push(' ');
    }
}

/// 将 OneBot 群消息渲染为 Minecraft 1.21.5+ 富文本组件与纯文本摘要
pub async fn render_group_message(
    event: GroupMessageEvent,
    client: &OneBotClient,
    cache: &QqCache,
    state: &State,
) -> RenderedGroupMsg {
    let raw_sender_name = event.sender.display_name(event.user_id);
    cache
        .record_member_name(event.user_id, raw_sender_name.clone())
        .await;

    let sender_player = state.find_known_player_by_name(&raw_sender_name).await;
    let sender_nickname = sender_player
        .as_ref()
        .map(|p| p.nickname.clone())
        .unwrap_or(raw_sender_name);

    let bot_self_id = if event.self_id != 0 {
        event.self_id
    } else {
        client.self_id()
    };

    let segments = event.message.into_segments();

    // 先解析回复段（若有），供后续将自动附带的 @机器人 重映射为 @原玩家
    let reply_seg_id = segments
        .iter()
        .find(|s| s.kind == "reply")
        .and_then(|s| s.data_i64("id"));
    let has_reply = segments.iter().any(|s| s.kind == "reply");
    let reply_info = match reply_seg_id {
        Some(id) => resolve_reply(id, bot_self_id, client, cache, state).await,
        None => None,
    };

    // 根数组必须以空字符串开头，确保样式不向后泄漏且 MCDR RTextList 不丢失首项
    let mut parts: Vec<Component> = vec![Component::from("")];
    let mut plain = String::new();

    // 消息头: QQ <昵称>
    parts.push(Component::text("QQ ").color(Some(Color::Named(NamedColor::Aqua))));

    let uid_str = event.user_id.to_string();
    let sender_hover = if let Some(ref player) = sender_player {
        let player_line = format!("游戏玩家 {}", player.nickname);
        let qq_line = format!("QQ {uid_str}");
        build_hover_lines(&[
            (&player_line, Color::Named(NamedColor::Gold)),
            (&qq_line, Color::Named(NamedColor::Gray)),
            ("点击复制 QQ 号", Color::Named(NamedColor::DarkGray)),
        ])
    } else {
        let qq_line = format!("QQ {uid_str}");
        build_hover_lines(&[
            (&qq_line, Color::Named(NamedColor::Gray)),
            ("点击复制 QQ 号", Color::Named(NamedColor::DarkGray)),
        ])
    };

    parts.push(
        Component::text(format!("<{sender_nickname}>"))
            .color(Some(Color::Named(NamedColor::White)))
            .hover_event(Some(sender_hover))
            .click_event(Some(ClickEvent::CopyToClipboard { value: uid_str })),
    );
    parts.push(Component::from(" "));

    // 回复标签（置顶显示于正文前）
    if has_reply {
        if let Some(ref info) = reply_info {
            let mut hover_items: Vec<(String, Color)> = vec![(
                format!("回复 {}", info.author_name),
                if info.author_player.is_some() || info.from_bot_proxy {
                    Color::Named(NamedColor::Gold)
                } else {
                    Color::Named(NamedColor::White)
                },
            )];
            if !info.summary.is_empty() {
                hover_items.push((
                    truncate_chars(&info.summary, REPLY_SUMMARY_MAX_CHARS),
                    Color::Named(NamedColor::Gray),
                ));
            }
            let hover_refs: Vec<(&str, Color)> = hover_items
                .iter()
                .map(|(t, c)| (t.as_str(), c.clone()))
                .collect();
            let hover = build_hover_lines(&hover_refs);

            let name_color = if info.author_player.is_some() || info.from_bot_proxy {
                Color::Named(NamedColor::Gold)
            } else {
                Color::Named(NamedColor::White)
            };

            parts.push(
                Component::text("[回复 ")
                    .color(Some(Color::Named(NamedColor::Gray)))
                    .hover_event(Some(hover.clone())),
            );
            parts.push(
                Component::text(&info.author_name)
                    .color(Some(name_color))
                    .hover_event(Some(hover.clone())),
            );
            parts.push(
                Component::text("]")
                    .color(Some(Color::Named(NamedColor::Gray)))
                    .hover_event(Some(hover)),
            );
            plain.push_str(&format!("[回复 {}]", info.author_name));
        } else {
            parts.push(Component::text("[回复]").color(Some(Color::Named(NamedColor::Gray))));
            plain.push_str("[回复]");
        }
    }

    let mut seen_remapped_bot_at = false;

    for seg in &segments {
        match seg.kind.as_str() {
            "reply" => {}

            "text" => {
                let raw_text = seg.data_str("text").unwrap_or_default();
                if raw_text.is_empty() {
                    continue;
                }
                // 避免回复标签或 @ 后再叠加连续空格，同时保证紧贴时有一个空格
                if !plain.is_empty() {
                    if raw_text.starts_with(char::is_whitespace) {
                        if plain.ends_with(char::is_whitespace) {
                            append_text_with_links(&mut parts, &mut plain, raw_text.trim_start());
                        } else {
                            let rest = raw_text.trim_start();
                            if !rest.is_empty() {
                                parts.push(Component::from(" "));
                                plain.push(' ');
                                append_text_with_links(&mut parts, &mut plain, rest);
                            }
                        }
                    } else {
                        if plain.ends_with(']') {
                            parts.push(Component::from(" "));
                            plain.push(' ');
                        }
                        append_text_with_links(&mut parts, &mut plain, &raw_text);
                    }
                } else {
                    append_text_with_links(&mut parts, &mut plain, &raw_text);
                }
            }

            "at" => {
                let qq = seg.data_str("qq").unwrap_or_default();
                if qq.eq_ignore_ascii_case("all") {
                    ensure_space_if_needed(&mut parts, &mut plain);
                    parts.push(
                        Component::text("@全体成员")
                            .color(Some(Color::Named(NamedColor::Gold)))
                            .hover_event(Some(build_hover_lines(&[(
                                "提及全体群成员",
                                Color::Named(NamedColor::Gray),
                            )]))),
                    );
                    plain.push_str("@全体成员");
                    continue;
                }

                let target_uid = qq.parse::<i64>().unwrap_or(0);

                // 当回复机器人代理的玩家消息且群内 @ 了机器人时，自动重映射为 @原玩家
                if bot_self_id != 0
                    && target_uid == bot_self_id
                    && let Some(ref info) = reply_info
                    && info.from_bot_proxy
                {
                    if seen_remapped_bot_at {
                        continue;
                    }
                    seen_remapped_bot_at = true;
                    ensure_space_if_needed(&mut parts, &mut plain);

                    let hover = if let Some(ref player) = info.author_player {
                        player_entity_hover(player)
                    } else {
                        let line = format!("游戏玩家 {}", info.author_name);
                        build_hover_lines(&[(&line, Color::Named(NamedColor::Gold))])
                    };
                    let label = format!("@{}", info.author_name);
                    parts.push(
                        Component::text(&label)
                            .color(Some(Color::Named(NamedColor::Gold)))
                            .hover_event(Some(hover)),
                    );
                    plain.push_str(&label);
                    continue;
                }

                // 普通 @：先查群名片，再匹配白名单玩家
                let display = if bot_self_id != 0 && target_uid == bot_self_id {
                    if let Some(inline) = seg
                        .data_str("name")
                        .map(|s| s.trim().trim_start_matches('@').trim().to_string())
                        .filter(|s| !s.is_empty())
                    {
                        inline
                    } else if let Some((_, bot_nick)) = cache.get_login_info().await
                        && !bot_nick.is_empty()
                    {
                        bot_nick
                    } else {
                        resolve_member_name(event.group_id, target_uid, None, client, cache).await
                    }
                } else if target_uid != 0 {
                    resolve_member_name(
                        event.group_id,
                        target_uid,
                        seg.data_str("name"),
                        client,
                        cache,
                    )
                    .await
                } else {
                    qq.clone()
                };

                ensure_space_if_needed(&mut parts, &mut plain);

                if let Some(player) = state.find_known_player_by_name(&display).await {
                    let label = format!("@{}", player.nickname);
                    parts.push(
                        Component::text(&label)
                            .color(Some(Color::Named(NamedColor::Gold)))
                            .hover_event(Some(player_entity_hover(&player))),
                    );
                    plain.push_str(&label);
                } else {
                    let label = format!("@{display}");
                    let qq_line = format!("QQ {qq}");
                    parts.push(
                        Component::text(&label)
                            .color(Some(Color::Named(NamedColor::Aqua)))
                            .hover_event(Some(build_hover_lines(&[(
                                &qq_line,
                                Color::Named(NamedColor::Gray),
                            )]))),
                    );
                    plain.push_str(&label);
                }
            }

            "image" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                let is_flash = seg.data_str("type").as_deref() == Some("flash");
                let summary = seg
                    .data_str("summary")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let is_sticker = seg.data_i64("sub_type") == Some(1)
                    || summary.as_deref() == Some("[动画表情]");
                let label = if is_flash {
                    "[闪照]"
                } else if is_sticker {
                    "[动画表情]"
                } else {
                    "[图片]"
                };

                let url = seg.data_str("url").filter(|u| is_http_url(u));
                let file_size = seg.data_u64("file_size").map(format_bytes);

                let mut hover_items: Vec<(String, Color)> =
                    vec![(label.trim_matches(['[', ']']).to_string(), Color::Named(NamedColor::White))];
                if let Some(ref s) = summary
                    && s != "[图片]"
                    && s != "[动画表情]"
                    && s != label
                {
                    hover_items.push((truncate_chars(s, 40), Color::Named(NamedColor::Gray)));
                }
                if let Some(ref sz) = file_size {
                    hover_items.push((format!("大小 {sz}"), Color::Named(NamedColor::Gray)));
                }
                if url.is_some() {
                    hover_items.push(("点击查看原图".to_string(), Color::Hex(LINK_COLOR_HEX.to_string())));
                }
                let hover_refs: Vec<(&str, Color)> = hover_items
                    .iter()
                    .map(|(t, c)| (t.as_str(), c.clone()))
                    .collect();

                let mut comp = Component::text(label)
                    .color(Some(Color::Hex(LINK_COLOR_HEX.to_string())))
                    .hover_event(Some(build_hover_lines(&hover_refs)));
                if let Some(u) = url {
                    comp = comp
                        .decoration(TextDecoration::Underlined, Some(true))
                        .click_event(Some(ClickEvent::OpenUrl { url: u }));
                }
                parts.push(comp);
                plain.push_str(label);
            }

            "mface" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                let inner = seg
                    .data_str("summary")
                    .map(|s| s.trim_matches(['[', ']', ' ']).to_string())
                    .filter(|s| !s.is_empty());
                let label = match inner {
                    Some(name) => format!("[{name}]"),
                    None => "[商城表情]".to_string(),
                };
                let url = seg.data_str("url").filter(|u| is_http_url(u));

                let mut hover_items: Vec<(String, Color)> =
                    vec![("商城表情".to_string(), Color::Named(NamedColor::White))];
                if url.is_some() {
                    hover_items.push(("点击查看原图".to_string(), Color::Hex(LINK_COLOR_HEX.to_string())));
                }
                let hover_refs: Vec<(&str, Color)> = hover_items
                    .iter()
                    .map(|(t, c)| (t.as_str(), c.clone()))
                    .collect();

                let mut comp = Component::text(&label)
                    .color(Some(Color::Named(NamedColor::LightPurple)))
                    .hover_event(Some(build_hover_lines(&hover_refs)));
                if let Some(u) = url {
                    comp = comp.click_event(Some(ClickEvent::OpenUrl { url: u }));
                }
                parts.push(comp);
                plain.push_str(&label);
            }

            "face" => {
                let id = seg.data_str("id").unwrap_or_default();
                let label = match face_name(&id) {
                    Some(name) => format!("[{name}]"),
                    None => "[表情]".to_string(),
                };
                let hover_line = if id.is_empty() {
                    "QQ 表情".to_string()
                } else {
                    format!("QQ 表情 #{id}")
                };
                parts.push(
                    Component::text(&label)
                        .color(Some(Color::Named(NamedColor::Yellow)))
                        .hover_event(Some(build_hover_lines(&[(
                            &hover_line,
                            Color::Named(NamedColor::Gray),
                        )]))),
                );
                plain.push_str(&label);
            }

            "json" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                let raw = seg.data_str("data").unwrap_or_default();
                let card = parse_json_card(&raw);
                let url = card.url.filter(|u| is_http_url(u));

                let label = match (&card.source, &card.title) {
                    (Some(src), Some(title)) => {
                        format!("[{src} {}]", truncate_chars(title, CARD_TITLE_MAX_CHARS))
                    }
                    (None, Some(title)) => {
                        format!("[分享 {}]", truncate_chars(title, CARD_TITLE_MAX_CHARS))
                    }
                    (Some(src), None) => format!("[{src}]"),
                    (None, None) => "[卡片消息]".to_string(),
                };

                let mut hover_items: Vec<(String, Color)> = Vec::new();
                if let Some(ref title) = card.title {
                    hover_items.push((truncate_chars(title, 80), Color::Named(NamedColor::White)));
                } else {
                    hover_items.push(("卡片消息".to_string(), Color::Named(NamedColor::White)));
                }
                if let Some(ref desc) = card.desc {
                    hover_items.push((truncate_chars(desc, 100), Color::Named(NamedColor::Gray)));
                }
                if let Some(ref u) = url {
                    hover_items.push((truncate_chars(u, 80), Color::Named(NamedColor::DarkGray)));
                    hover_items.push(("点击打开链接".to_string(), Color::Hex(LINK_COLOR_HEX.to_string())));
                }
                let hover_refs: Vec<(&str, Color)> = hover_items
                    .iter()
                    .map(|(t, c)| (t.as_str(), c.clone()))
                    .collect();

                let mut comp = Component::text(&label)
                    .color(Some(Color::Named(NamedColor::Gold)))
                    .hover_event(Some(build_hover_lines(&hover_refs)));
                if let Some(u) = url {
                    comp = comp
                        .decoration(TextDecoration::Underlined, Some(true))
                        .click_event(Some(ClickEvent::OpenUrl { url: u }));
                }
                parts.push(comp);
                plain.push_str(&label);
            }

            "share" | "music" | "custom_music" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                let is_music = seg.kind == "music" || seg.kind == "custom_music";
                let tag = if is_music { "音乐" } else { "分享" };
                let title = seg.data_str("title").filter(|s| !s.is_empty());
                let content = seg.data_str("content").filter(|s| !s.is_empty());
                let url = seg.data_str("url").filter(|u| is_http_url(u));

                let label = match &title {
                    Some(t) => format!("[{tag} {}]", truncate_chars(t, CARD_TITLE_MAX_CHARS)),
                    None => format!("[{tag}]"),
                };
                let mut hover_items: Vec<(String, Color)> = vec![(
                    title.unwrap_or_else(|| tag.to_string()),
                    Color::Named(NamedColor::White),
                )];
                if let Some(c) = content {
                    hover_items.push((truncate_chars(&c, 100), Color::Named(NamedColor::Gray)));
                }
                if let Some(ref u) = url {
                    hover_items.push((truncate_chars(u, 80), Color::Named(NamedColor::DarkGray)));
                    hover_items.push(("点击打开链接".to_string(), Color::Hex(LINK_COLOR_HEX.to_string())));
                }
                let hover_refs: Vec<(&str, Color)> = hover_items
                    .iter()
                    .map(|(t, c)| (t.as_str(), c.clone()))
                    .collect();

                let mut comp = Component::text(&label)
                    .color(Some(Color::Named(NamedColor::Gold)))
                    .hover_event(Some(build_hover_lines(&hover_refs)));
                if let Some(u) = url {
                    comp = comp
                        .decoration(TextDecoration::Underlined, Some(true))
                        .click_event(Some(ClickEvent::OpenUrl { url: u }));
                }
                parts.push(comp);
                plain.push_str(&label);
            }

            "xml" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                parts.push(
                    Component::text("[卡片消息]")
                        .color(Some(Color::Named(NamedColor::Gold)))
                        .hover_event(Some(build_hover_lines(&[(
                            "XML 卡片消息",
                            Color::Named(NamedColor::Gray),
                        )]))),
                );
                plain.push_str("[卡片消息]");
            }

            "record" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                parts.push(
                    Component::text("[语音]")
                        .color(Some(Color::Named(NamedColor::Green)))
                        .hover_event(Some(build_hover_lines(&[(
                            "语音消息",
                            Color::Named(NamedColor::Gray),
                        )]))),
                );
                plain.push_str("[语音]");
            }

            "video" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                let url = seg.data_str("url").filter(|u| is_http_url(u));
                let mut hover_items: Vec<(String, Color)> =
                    vec![("视频消息".to_string(), Color::Named(NamedColor::White))];
                if url.is_some() {
                    hover_items.push(("点击打开视频".to_string(), Color::Hex(LINK_COLOR_HEX.to_string())));
                }
                let hover_refs: Vec<(&str, Color)> = hover_items
                    .iter()
                    .map(|(t, c)| (t.as_str(), c.clone()))
                    .collect();

                let mut comp = Component::text("[视频]")
                    .color(Some(Color::Hex(LINK_COLOR_HEX.to_string())))
                    .hover_event(Some(build_hover_lines(&hover_refs)));
                if let Some(u) = url {
                    comp = comp
                        .decoration(TextDecoration::Underlined, Some(true))
                        .click_event(Some(ClickEvent::OpenUrl { url: u }));
                }
                parts.push(comp);
                plain.push_str("[视频]");
            }

            "file" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                let fname = seg
                    .data_str("name")
                    .or_else(|| seg.data_str("file"))
                    .filter(|s| !s.is_empty());
                let size = seg.data_u64("file_size").map(format_bytes);
                let url = seg.data_str("url").filter(|u| is_http_url(u));

                let label = match &fname {
                    Some(f) => format!("[文件 {}]", truncate_chars(f, FILE_NAME_MAX_CHARS)),
                    None => "[文件]".to_string(),
                };
                let mut hover_items: Vec<(String, Color)> = vec![(
                    fname.unwrap_or_else(|| "群文件".to_string()),
                    Color::Named(NamedColor::White),
                )];
                if let Some(sz) = size {
                    hover_items.push((format!("大小 {sz}"), Color::Named(NamedColor::Gray)));
                }
                if url.is_some() {
                    hover_items.push(("点击下载文件".to_string(), Color::Hex(LINK_COLOR_HEX.to_string())));
                }
                let hover_refs: Vec<(&str, Color)> = hover_items
                    .iter()
                    .map(|(t, c)| (t.as_str(), c.clone()))
                    .collect();

                let mut comp = Component::text(&label)
                    .color(Some(Color::Named(NamedColor::Yellow)))
                    .hover_event(Some(build_hover_lines(&hover_refs)));
                if let Some(u) = url {
                    comp = comp
                        .decoration(TextDecoration::Underlined, Some(true))
                        .click_event(Some(ClickEvent::OpenUrl { url: u }));
                }
                parts.push(comp);
                plain.push_str(&label);
            }

            "forward" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                parts.push(
                    Component::text("[合并转发]")
                        .color(Some(Color::Named(NamedColor::Gray)))
                        .hover_event(Some(build_hover_lines(&[(
                            "合并转发聊天记录",
                            Color::Named(NamedColor::Gray),
                        )]))),
                );
                plain.push_str("[合并转发]");
            }

            "location" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                let title = seg.data_str("title").filter(|s| !s.is_empty());
                let label = match &title {
                    Some(t) => format!("[位置 {}]", truncate_chars(t, CARD_TITLE_MAX_CHARS)),
                    None => "[位置]".to_string(),
                };
                let content = seg.data_str("content").filter(|s| !s.is_empty());
                let mut hover_items: Vec<(String, Color)> = vec![(
                    title.unwrap_or_else(|| "位置共享".to_string()),
                    Color::Named(NamedColor::White),
                )];
                if let Some(c) = content {
                    hover_items.push((c, Color::Named(NamedColor::Gray)));
                }
                let hover_refs: Vec<(&str, Color)> = hover_items
                    .iter()
                    .map(|(t, c)| (t.as_str(), c.clone()))
                    .collect();
                parts.push(
                    Component::text(&label)
                        .color(Some(Color::Named(NamedColor::Green)))
                        .hover_event(Some(build_hover_lines(&hover_refs))),
                );
                plain.push_str(&label);
            }

            "rps" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                parts.push(Component::text("[猜拳]").color(Some(Color::Named(NamedColor::Yellow))));
                plain.push_str("[猜拳]");
            }

            "dice" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                parts.push(Component::text("[掷骰子]").color(Some(Color::Named(NamedColor::Yellow))));
                plain.push_str("[掷骰子]");
            }

            "poke" | "shake" => {
                ensure_space_if_needed(&mut parts, &mut plain);
                parts.push(Component::text("[戳一戳]").color(Some(Color::Named(NamedColor::Yellow))));
                plain.push_str("[戳一戳]");
            }

            other => {
                ensure_space_if_needed(&mut parts, &mut plain);
                let hover_line = format!("未知消息段 {other}");
                parts.push(
                    Component::text("[其他消息]")
                        .color(Some(Color::Named(NamedColor::Gray)))
                        .hover_event(Some(build_hover_lines(&[(
                            &hover_line,
                            Color::Named(NamedColor::Gray),
                        )]))),
                );
                plain.push_str("[其他消息]");
            }
        }
    }

    RenderedGroupMsg {
        sender_id: event.user_id,
        sender_nickname,
        plain_message: plain.trim().to_string(),
        component: Component::Array(parts),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::*;
    use crate::{config::qq::QqConfig, qq::onebot::MessageContent};

    fn dummy_client() -> OneBotClient {
        let token = CancellationToken::new();
        token.cancel();
        let (client, _rx) = OneBotClient::spawn(
            QqConfig {
                host: "127.0.0.1".to_string(),
                port: 1,
                token: None,
                group_id: 123456,
            },
            Arc::new(State::new(None)),
            token,
        );
        client
    }

    #[tokio::test]
    async fn remaps_reply_and_at_bot_to_proxied_mc_player() {
        let state = State::new(None);
        let steve = Player {
            nickname: "Steve".to_string(),
            uuid: Uuid::from_u128(1),
        };
        let alex = Player {
            nickname: "Alex".to_string(),
            uuid: Uuid::from_u128(2),
        };
        state
            .update_whitelist("main", vec![steve.clone(), alex.clone()])
            .await;

        let cache = QqCache::new();
        cache
            .record_proxied_msg(555, steve.clone(), "今晚打龙吗".to_string())
            .await;

        let evt = GroupMessageEvent {
            self_id: 999999,
            group_id: 123456,
            user_id: 10002,
            message: MessageContent::Segments(vec![
                RawSegment {
                    kind: "reply".to_string(),
                    data: json!({ "id": "555" }),
                },
                RawSegment {
                    kind: "at".to_string(),
                    data: json!({ "qq": "999999" }),
                },
                RawSegment {
                    kind: "at".to_string(),
                    data: json!({ "qq": "999999" }), // NTQQ duplicate @bot
                },
                RawSegment::text(" 走起！"),
            ]),
            raw_message: String::new(),
            sender: crate::qq::onebot::GroupSender {
                user_id: Some(10002),
                nickname: Some("AlexQQ".to_string()),
                card: Some("alex".to_string()), // case-insensitive match to Alex
            },
        };

        let rendered = render_group_message(evt, &dummy_client(), &cache, &state).await;
        assert_eq!(rendered.sender_nickname, "Alex");
        assert_eq!(rendered.plain_message, "[回复 Steve] @Steve 走起！");

        let json_val = serde_json::to_value(&rendered.component).unwrap();
        let arr = json_val.as_array().unwrap();
        assert_eq!(arr[0], json!(""));
        let serialized = json_val.to_string();
        assert!(serialized.contains("\"show_entity\""));
        assert!(serialized.contains("今晚打龙吗"));
        assert!(!serialized.contains("999999"));
    }

    #[test]
    fn parses_bili_and_news_json_cards() {
        let bili = json!({
            "app": "com.tencent.miniapp_01",
            "desc": "哔哩哔哩",
            "meta": {
                "detail_1": {
                    "title": "哔哩哔哩",
                    "desc": "【MC生电】全自动潜影贝农场",
                    "qqdocurl": "https://b23.tv/BV1xx411c7mD"
                }
            }
        })
        .to_string();
        let card = parse_json_card(&bili);
        assert_eq!(card.source.as_deref(), Some("哔哩哔哩"));
        assert_eq!(card.title.as_deref(), Some("【MC生电】全自动潜影贝农场"));
        assert_eq!(card.url.as_deref(), Some("https://b23.tv/BV1xx411c7mD"));

        let news = json!({
            "app": "com.tencent.structmsg",
            "meta": {
                "news": {
                    "tag": "网页链接",
                    "title": "BDTV 文档",
                    "desc": "查看指令",
                    "jumpUrl": "https://bdtv.mygo.plus/"
                }
            }
        })
        .to_string();
        let card2 = parse_json_card(&news);
        assert_eq!(card2.source.as_deref(), Some("网页链接"));
        assert_eq!(card2.title.as_deref(), Some("BDTV 文档"));
        assert_eq!(card2.url.as_deref(), Some("https://bdtv.mygo.plus/"));
    }

    #[test]
    fn trims_trailing_punctuation_from_urls() {
        let (u, t) = trim_url_trailing("https://bdtv.mygo.plus/axis/。");
        assert_eq!(u, "https://bdtv.mygo.plus/axis/");
        assert_eq!(t, "。");

        let (u2, t2) = trim_url_trailing("https://zh.minecraft.wiki/w/红石(机制))");
        assert_eq!(u2, "https://zh.minecraft.wiki/w/红石(机制)");
        assert_eq!(t2, ")");
    }
}
