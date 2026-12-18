//! Авторизованный клиент HoYoLAB для пользовательских данных карты.
//!
//! Эндпоинты найдены в официальном JS интерактивной карты:
//! - `GET  /common/map_user/ys_obc/v1/user/info` — профиль аккаунта;
//! - `GET  /common/map_user/ys_obc/v1/map/point/mark_map_point_list` — отмеченные метки;
//! - `POST /common/map_user/ys_obc/v1/map/point/batch_mark_map_point` — пачка
//!   изменений `{point_id, is_delete}` (0 = отметить, 1 = снять).

use std::{
    collections::HashSet,
    fmt,
    time::Duration,
};

use serde::{Deserialize, Serialize};

pub const API_BASE: &str = "https://sg-public-api.hoyolab.com/common/map_user/ys_obc";
pub const MAP_ID: i64 = 2;
pub const APP_SN: &str = "ys_obc";

// ── Ошибки ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// Токен истёк или неверный.
    Auth { retcode: i32, message: String },
    /// Сервер вернул ошибку.
    Api { retcode: i32, message: String },
    Http(String),
    Network(String),
    Parse(String),
}

impl ApiError {
    pub fn is_auth(&self) -> bool {
        matches!(self, ApiError::Auth { .. })
    }

    #[allow(dead_code)]
    pub fn retcode(&self) -> Option<i32> {
        match self {
            ApiError::Auth { retcode, .. } | ApiError::Api { retcode, .. } => Some(*retcode),
            _ => None,
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Auth { retcode, message } => {
                write!(f, "HoYoLAB: сессия недействительна ({retcode}: {message})")
            }
            ApiError::Api { retcode, message } => {
                write!(f, "HoYoLAB API {retcode}: {message}")
            }
            ApiError::Http(message) => write!(f, "HTTP: {message}"),
            ApiError::Network(message) => write!(f, "Сеть: {message}"),
            ApiError::Parse(message) => write!(f, "Ответ: {message}"),
        }
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

// ── Модели ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserInfo {
    pub uid: String,
    pub nickname: String,
    pub avatar: String,
}

/// Отмеченная на карте точка: `id` — id отметки, `point_id` — id метки карты.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MarkPoint {
    #[serde(default)]
    pub id: i64,
    pub point_id: i64,
    #[serde(default)]
    pub label_id: Option<i64>,
}

#[derive(Deserialize)]
struct Envelope {
    retcode: i32,
    #[serde(default)]
    message: String,
    data: Option<serde_json::Value>,
}

fn parse_envelope(body: &str) -> ApiResult<serde_json::Value> {
    let envelope: Envelope =
        serde_json::from_str(body).map_err(|e| ApiError::Parse(e.to_string()))?;
    if envelope.retcode == 0 {
        return envelope
            .data
            .ok_or_else(|| ApiError::Parse("пустой data".to_string()));
    }
    let message = envelope.message;
    let lower = message.to_lowercase();
    if is_auth_retcode(envelope.retcode)
        || lower.contains("login")
        || lower.contains("not log")
        || lower.contains("cookie")
        || lower.contains("token")
    {
        Err(ApiError::Auth {
            retcode: envelope.retcode,
            message,
        })
    } else {
        Err(ApiError::Api {
            retcode: envelope.retcode,
            message,
        })
    }
}

fn is_auth_retcode(code: i32) -> bool {
    matches!(code, -100 | -101 | 100 | 101 | 10001)
}

fn value_str(value: &serde_json::Value, keys: &[&str]) -> String {
    for key in keys {
        match value.get(*key) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => return s.clone(),
            Some(serde_json::Value::Number(n)) => return n.to_string(),
            _ => {}
        }
    }
    String::new()
}

/// Разобрать ответ `/v1/user/info`.
pub fn parse_user_info(body: &str) -> ApiResult<UserInfo> {
    let data = parse_envelope(body)?;
    Ok(UserInfo {
        uid: value_str(&data, &["uid", "id", "account_id", "mid"]),
        nickname: value_str(&data, &["nickname", "nick_name", "name", "uname"]),
        avatar: value_str(&data, &["avatar_url", "avatar", "head_icon"]),
    })
}

/// Разобрать ответ `/v1/map/point/mark_map_point_list`.
pub fn parse_mark_list(body: &str) -> ApiResult<Vec<MarkPoint>> {
    let data = parse_envelope(body)?;
    let list = data
        .get("list")
        .cloned()
        .or_else(|| data.as_array().map(|a| serde_json::Value::Array(a.clone())))
        .ok_or_else(|| ApiError::Parse("нет списка отмеченных меток".to_string()))?;
    serde_json::from_value::<Vec<MarkPoint>>(list).map_err(|e| ApiError::Parse(e.to_string()))
}

pub fn mark_ids(points: &[MarkPoint]) -> HashSet<i64> {
    points.iter().map(|p| p.point_id).collect()
}

// ── Cookie ─────────────────────────────────────────────────────────────────

/// Привести вставленную строку к виду `name=value; name2=value2`.
/// Поддерживает префикс `Cookie:`, переводы строк и лишние пробелы.
pub fn normalize_cookie(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Пустая cookie-строка".to_string());
    }
    let without_prefix = trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed)
        .trim();

    let mut pairs = Vec::new();
    for part in without_prefix.split([';', '\n', '\r']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if value.chars().any(|c| c.is_control()) {
            return Err("Cookie содержит управляющие символы".to_string());
        }
        pairs.push(format!("{name}={}", value.trim()));
    }

    if pairs.is_empty() {
        return Err("Не найдено ни одной пары name=value".to_string());
    }
    Ok(pairs.join("; "))
}

/// Собрать cookie из ltoken и ltuid (имена выбираются по префиксу `v2_`).
pub fn cookie_from_tokens(ltoken: &str, ltuid: &str) -> Result<String, String> {
    let ltoken = ltoken.trim();
    let ltuid = ltuid.trim();
    if ltoken.is_empty() || ltuid.is_empty() {
        return Err("Нужны оба значения: ltoken и ltuid".to_string());
    }
    if !ltuid.chars().all(|c| c.is_ascii_digit()) {
        return Err("ltuid должен быть числом".to_string());
    }
    let (token_name, uid_name) = if ltoken.starts_with("v2_") {
        ("ltoken_v2", "ltuid_v2")
    } else {
        ("ltoken", "ltuid")
    };
    Ok(format!("{token_name}={ltoken}; {uid_name}={ltuid}"))
}

// ── HTTP ───────────────────────────────────────────────────────────────────

fn client() -> ApiResult<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent("EasyImpact/0.1 (fan-made Genshin map companion)")
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| ApiError::Network(e.to_string()))
}

fn handle_response(response: reqwest::blocking::Response) -> ApiResult<String> {
    let status = response.status();
    let body = response
        .text()
        .map_err(|e| ApiError::Network(e.to_string()))?;
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(ApiError::Auth {
            retcode: status.as_u16() as i32,
            message: body.chars().take(200).collect(),
        });
    }
    if !status.is_success() {
        return Err(ApiError::Http(format!(
            "{status}: {}",
            body.chars().take(200).collect::<String>()
        )));
    }
    Ok(body)
}

fn get(cookie: &str, url: &str) -> ApiResult<String> {
    let response = client()?
        .get(url)
        .header(reqwest::header::COOKIE, cookie)
        .header(reqwest::header::REFERER, "https://act.hoyolab.com/")
        .send()
        .map_err(|e| ApiError::Network(e.to_string()))?;
    handle_response(response)
}

fn post(cookie: &str, url: &str, body: &serde_json::Value) -> ApiResult<String> {
    let response = client()?
        .post(url)
        .header(reqwest::header::COOKIE, cookie)
        .header(reqwest::header::REFERER, "https://act.hoyolab.com/")
        .json(body)
        .send()
        .map_err(|e| ApiError::Network(e.to_string()))?;
    handle_response(response)
}

// ── Запросы ────────────────────────────────────────────────────────────────

/// Профиль аккаунта HoYoLAB (используется и для проверки cookie).
pub fn fetch_user_info(cookie: &str, lang: &str) -> ApiResult<UserInfo> {
    let url = format!(
        "{API_BASE}/v1/user/info?map_id={MAP_ID}&app_sn={APP_SN}&lang={lang}"
    );
    parse_user_info(&get(cookie, &url)?)
}

/// Список отмеченных меток аккаунта.
pub fn fetch_marks(cookie: &str, lang: &str) -> ApiResult<Vec<MarkPoint>> {
    let url = format!(
        "{API_BASE}/v1/map/point/mark_map_point_list?map_id={MAP_ID}&app_sn={APP_SN}&lang={lang}"
    );
    parse_mark_list(&get(cookie, &url)?)
}

/// Отправить пачку изменений: `(point_id, is_delete)`.
pub fn push_marks(cookie: &str, lang: &str, changes: &[(i64, bool)]) -> ApiResult<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let list: Vec<BatchItem> = changes
        .iter()
        .map(|(point_id, delete)| BatchItem {
            point_id: *point_id,
            is_delete: i32::from(*delete),
        })
        .collect();

    #[derive(Serialize)]
    struct Body<'a> {
        map_id: i64,
        app_sn: &'a str,
        lang: &'a str,
        list: Vec<BatchItem>,
    }

    let body = serde_json::to_value(Body {
        map_id: MAP_ID,
        app_sn: APP_SN,
        lang,
        list,
    })
    .map_err(|e| ApiError::Parse(e.to_string()))?;

    let url = format!("{API_BASE}/v1/map/point/batch_mark_map_point");
    parse_envelope(&post(cookie, &url, &body)?)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct BatchItem {
    point_id: i64,
    is_delete: i32,
}

// ── Слияние локального и удалённого состояния ──────────────────────────────

/// Объединить удалённые метки с локальными изменениями.
/// `baseline` — состояние сервера на момент последней синхронизации.
pub fn merge_remote(
    local: &HashSet<i64>,
    remote: &HashSet<i64>,
    baseline: Option<&HashSet<i64>>,
) -> HashSet<i64> {
    match baseline {
        // Первая синхронизация: ничего не теряем.
        None => local.union(remote).copied().collect(),
        Some(base) => {
            let mut merged = remote.clone();
            // Локально добавленные после синхронизации.
            for id in local.difference(base) {
                merged.insert(*id);
            }
            // Локально снятые после синхронизации.
            for id in base.difference(local) {
                merged.remove(id);
            }
            merged
        }
    }
}

/// Изменения для отправки: `(point_id, is_delete)`.
pub fn push_changes(local: &HashSet<i64>, baseline: Option<&HashSet<i64>>) -> Vec<(i64, bool)> {
    let mut changes: Vec<(i64, bool)> = match baseline {
        // Первая отправка: только добавляем, ничего не удаляем.
        None => local.iter().map(|id| (*id, false)).collect(),
        Some(base) => {
            let mut changes: Vec<(i64, bool)> =
                local.difference(base).map(|id| (*id, false)).collect();
            changes.extend(base.difference(local).map(|id| (*id, true)));
            changes
        }
    };
    changes.sort_unstable();
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[i64]) -> HashSet<i64> {
        ids.iter().copied().collect()
    }

    #[test]
    fn normalizes_cookie_input() {
        assert_eq!(
            normalize_cookie("Cookie: ltoken_v2=a; ltuid_v2=1;\n foo=bar").unwrap(),
            "ltoken_v2=a; ltuid_v2=1; foo=bar"
        );
        assert!(normalize_cookie("   ").is_err());
        assert!(normalize_cookie("no equals here").is_err());
    }

    #[test]
    fn builds_cookie_from_tokens() {
        assert_eq!(
            cookie_from_tokens("abc", "123").unwrap(),
            "ltoken=abc; ltuid=123"
        );
        assert_eq!(
            cookie_from_tokens("v2_abc", "123").unwrap(),
            "ltoken_v2=v2_abc; ltuid_v2=123"
        );
        assert!(cookie_from_tokens("", "123").is_err());
        assert!(cookie_from_tokens("abc", "not-a-number").is_err());
    }

    #[test]
    fn parses_user_info() {
        let body = r#"{"retcode":0,"message":"OK","data":{"uid":"81234567","nickname":"Traveler","avatar_url":"https://x/a.png"}}"#;
        let info = parse_user_info(body).unwrap();
        assert_eq!(info.uid, "81234567");
        assert_eq!(info.nickname, "Traveler");
        assert_eq!(info.avatar, "https://x/a.png");

        // Альтернативные имена полей.
        let body = r#"{"retcode":0,"message":"OK","data":{"id":42,"nick_name":"Paimon"}}"#;
        let info = parse_user_info(body).unwrap();
        assert_eq!(info.uid, "42");
        assert_eq!(info.nickname, "Paimon");
    }

    #[test]
    fn parses_mark_list() {
        let body = r#"{"retcode":0,"message":"OK","data":{"list":[
            {"id":10,"point_id":100,"label_id":5},
            {"id":11,"point_id":101}
        ]}}"#;
        let marks = parse_mark_list(body).unwrap();
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0], MarkPoint { id: 10, point_id: 100, label_id: Some(5) });
        assert_eq!(marks[1].point_id, 101);
        assert_eq!(mark_ids(&marks), set(&[100, 101]));

        // data может быть сразу массивом.
        let body = r#"{"retcode":0,"message":"OK","data":[{"point_id":7}]}"#;
        assert_eq!(parse_mark_list(body).unwrap()[0].point_id, 7);
    }

    #[test]
    fn classifies_errors() {
        let expired = parse_mark_list(r#"{"retcode":-100,"message":"Login expired"}"#).unwrap_err();
        assert!(expired.is_auth());
        assert_eq!(expired.retcode(), Some(-100));

        let other = parse_mark_list(r#"{"retcode":-1,"message":"system busy"}"#).unwrap_err();
        assert!(!other.is_auth());

        let bad = parse_mark_list("not json").unwrap_err();
        assert!(matches!(bad, ApiError::Parse(_)));
    }

    #[test]
    fn merges_remote_with_local_changes() {
        let local = set(&[1, 2, 5]);
        let remote = set(&[1, 2, 3]);
        let base = set(&[1, 2, 3]);

        // 5 добавлен локально, 3 снят локально.
        assert_eq!(merge_remote(&local, &remote, Some(&base)), set(&[1, 2, 5]));

        // Первая синхронизация: объединение.
        assert_eq!(merge_remote(&local, &remote, None), set(&[1, 2, 3, 5]));
    }

    #[test]
    fn computes_push_changes() {
        let local = set(&[1, 2, 5]);
        let base = set(&[1, 2, 3]);
        assert_eq!(
            push_changes(&local, Some(&base)),
            vec![(3, true), (5, false)]
        );
        assert_eq!(push_changes(&local, None), vec![(1, false), (2, false), (5, false)]);
        assert!(push_changes(&set(&[]), None).is_empty());
    }
}
