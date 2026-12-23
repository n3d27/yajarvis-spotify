//! Медиатека для «Плеера» панели: «Мне нравится», плейлисты, альбомы и поиск.
//! Разбор ответов Spotify отделён от запросов и проверяется тестами.

use crate::keys::Keys;
use crate::music::link;
use crate::web::{self, Base};
use serde_json::{Value, json};
use std::path::Path;

/// Сколько треков и плейлистов показываем: больше панели и колонке ни к чему.
const MAX_ITEMS: u64 = 500;
const PAGE: u64 = 50;
/// «Мне нравится» в панели — плейлист с этим ID.
pub const LIKED_ID: &str = "liked";
pub const RELOGIN: &str = "Чтобы видеть плейлисты, войдите в Spotify: Настройки → Плагины → Spotify → «Настроить Spotify».";

fn text<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or("")
}

/// Обложка поменьше: в списке она размером с палец.
fn image(v: &Value) -> &str {
    let Some(images) = v.get("images").and_then(Value::as_array) else { return "" };
    let small = images.iter().rev().find(|i| i.get("width").and_then(Value::as_u64).is_some_and(|w| w >= 100));
    small.or(images.first()).map_or("", |i| text(i, "/url"))
}

fn artists(v: &Value) -> String {
    let names = v.get("artists").and_then(Value::as_array).into_iter().flatten();
    names.filter_map(|a| a.get("name").and_then(Value::as_str)).collect::<Vec<_>>().join(", ")
}

/// Трек для панели. Локальные файлы и удалённые треки Spotify отдаёт без нормального uri.
pub fn track(v: &Value) -> Option<Value> {
    let uri = text(v, "/uri");
    if !uri.starts_with("spotify:track:") && !uri.starts_with("spotify:episode:") {
        return None;
    }
    Some(json!({
        "ID": uri, "Title": text(v, "/name"), "Author": artists(v), "Album": text(v, "/album/name"),
        "Art": v.get("album").map_or(image(v), image), "Url": link(uri), "kind": "track",
        "Duration": v.get("duration_ms").and_then(Value::as_u64).unwrap_or(0) as f64 / 1000.0,
    }))
}

/// Треки страницы: Spotify кладёт трек в `track`, в новых ответах — в `item`.
pub fn tracks(page: &Value) -> Vec<Value> {
    let items = page.get("items").and_then(Value::as_array).into_iter().flatten();
    items.filter_map(|i| track(i.get("item").or(i.get("track")).unwrap_or(i))).collect()
}

/// Плейлист или альбом для панели. В списках поиска Spotify встречаются `null`.
pub fn container(v: &Value, kind: &str) -> Option<Value> {
    let uri = text(v, "/uri");
    if uri.is_empty() {
        return None;
    }
    let author = if kind == "album" { artists(v) } else { text(v, "/owner/display_name").to_string() };
    let count = ["/items/total", "/tracks/total", "/total_tracks"].iter().find_map(|p| v.pointer(p).and_then(Value::as_u64));
    Some(json!({
        "ID": uri, "Title": text(v, "/name"), "Author": author, "Art": image(v), "Thumb": image(v),
        "Url": link(uri), "kind": kind, "Count": count.map_or(String::new(), |n| n.to_string()),
    }))
}

pub fn containers(page: &Value, kind: &str) -> Vec<Value> {
    page.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(|v| container(v, kind)).collect()
}

/// Выдача поиска: треки, потом альбомы и плейлисты.
pub fn search_items(v: &Value) -> Vec<Value> {
    let mut out = v.get("tracks").map(tracks).unwrap_or_default();
    out.extend(v.get("albums").map(|p| containers(p, "album")).unwrap_or_default());
    out.extend(v.get("playlists").map(|p| containers(p, "playlist")).unwrap_or_default());
    out
}

/// ID из `spotify:playlist:ID`.
fn id_of<'a>(uri: &'a str, kind: &str) -> Option<&'a str> {
    uri.strip_prefix("spotify:")?.strip_prefix(kind)?.strip_prefix(':').filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()))
}

pub struct Api<'a> {
    pub keys: &'a Keys,
    pub base: &'a Base,
    pub store: &'a Path,
}

impl Api<'_> {
    async fn get(&self, path: &str) -> Result<Value, (u16, String)> {
        web::user_get(self.keys, self.base, self.store, format!("{}{path}", self.base.api)).await
    }

    /// Страницы по `PAGE`; первую ждём, чтобы узнать длину, остальные — по три сразу.
    async fn pages(&self, path: &str) -> Result<Vec<Value>, (u16, String)> {
        let first = self.get(&format!("{path}?limit={PAGE}")).await?;
        let total = web::parse_total(&first).min(MAX_ITEMS);
        let more = |n: u64| async move {
            if n * PAGE < total { self.get(&format!("{path}?limit={PAGE}&offset={}", n * PAGE)).await.ok() } else { None }
        };
        let mut out = vec![first];
        for n in (1..total.div_ceil(PAGE)).step_by(3) {
            let (a, b, c) = tokio::join!(more(n), more(n + 1), more(n + 2));
            out.extend([a, b, c].into_iter().flatten());
        }
        Ok(out)
    }

    pub async fn liked(&self) -> Result<Vec<Value>, String> {
        let pages = self.pages("/v1/me/tracks").await.map_err(|(_, e)| e)?;
        Ok(pages.iter().flat_map(tracks).collect())
    }

    /// Медиатека целиком. Без прав на плейлисты остаются лайки и подсказка войти заново.
    pub async fn library(&self) -> Result<Value, String> {
        let (liked, lists, albums) =
            tokio::join!(self.get("/v1/me/tracks?limit=1"), self.pages("/v1/me/playlists"), self.pages("/v1/me/albums"));
        let liked = liked.map_err(|(_, e)| e)?;
        let (playlists, error) = match lists {
            Ok(pages) => (pages.iter().flat_map(|p| containers(p, "playlist")).collect(), String::new()),
            Err((401 | 403, _)) => (Vec::new(), RELOGIN.to_string()),
            Err((_, e)) => (Vec::new(), e),
        };
        let saved = |p: &Value| p.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(|i| container(i.get("album")?, "album")).collect::<Vec<_>>();
        let albums: Vec<Value> = albums.unwrap_or_default().iter().flat_map(saved).collect();
        Ok(json!({
            "liked_count": web::parse_total(&liked), "playlists": playlists, "albums": albums, "error": error,
            "sections": [{"id": "wave", "label": "Рекомендации", "kind": "mix", "icon": "radio", "query": "мои рекомендации"}],
        }))
    }

    pub async fn items(&self, uri: &str) -> Result<Vec<Value>, String> {
        if uri == LIKED_ID {
            return self.liked().await;
        }
        if let Some(id) = id_of(uri, "album") {
            let album = self.get(&format!("/v1/albums/{id}")).await.map_err(|(_, e)| e)?;
            let art = image(&album);
            let mut list = album.get("tracks").map(tracks).unwrap_or_default();
            list.iter_mut().for_each(|t| t["Art"] = json!(art));
            return Ok(list);
        }
        let id = id_of(uri, "playlist").ok_or("неизвестный плейлист")?;
        let pages = match self.pages(&format!("/v1/playlists/{id}/items")).await {
            Err((404, _)) => self.pages(&format!("/v1/playlists/{id}/tracks")).await,
            other => other,
        };
        match pages {
            Ok(p) => Ok(p.iter().flat_map(tracks).collect()),
            Err((403 | 404, _)) => Err("Spotify не отдаёт список треков этого плейлиста, но включить его можно".into()),
            Err((_, e)) => Err(e),
        }
    }
}

pub async fn search(keys: &Keys, base: &Base, query: &str) -> Result<Vec<Value>, String> {
    let url = format!("{}/v1/search?q={}&type=track,album,playlist&limit=10", base.api, web::enc(query));
    web::app_get(keys, base, url).await.map(|v| search_items(&v))
}

/// Ссылка на трек или список из панели, а не слова для поиска.
pub fn is_uri(s: &str) -> bool {
    ["track", "album", "playlist", "artist", "episode", "show"].iter().any(|k| id_of(s, k).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_track(n: u32) -> Value {
        json!({"uri": format!("spotify:track:t{n}"), "name": format!("Песня {n}"), "duration_ms": 61_000,
            "artists": [{"name": "Кино"}, {"name": "Цой"}],
            "album": {"name": "Группа крови", "images": [{"url": "big", "width": 640}, {"url": "mid", "width": 300}, {"url": "tiny", "width": 64}]}})
    }

    #[test]
    fn track_has_panel_fields() {
        let t = track(&raw_track(1)).unwrap();
        assert_eq!(t["ID"], "spotify:track:t1");
        assert_eq!((t["Title"].clone(), t["Author"].clone()), (json!("Песня 1"), json!("Кино, Цой")));
        assert_eq!((t["Art"].clone(), t["Duration"].clone()), (json!("mid"), json!(61.0)));
        assert_eq!(t["Url"], "https://open.spotify.com/track/t1");
    }

    #[test]
    fn tracks_read_old_and_new_shape_and_skip_junk() {
        let page = json!({"items": [{"track": raw_track(1)}, {"item": raw_track(2)}, raw_track(3), {"track": null},
            {"track": {"uri": "spotify:local:a:b:c:1", "name": "файл"}}]});
        let ids: Vec<_> = tracks(&page).iter().map(|t| t["ID"].clone()).collect();
        assert_eq!(ids, ["spotify:track:t1", "spotify:track:t2", "spotify:track:t3"]);
    }

    #[test]
    fn playlist_and_album_rows() {
        let page = json!({"items": [null, {"uri": "spotify:playlist:p1", "name": "Дорога", "images": null,
            "owner": {"display_name": "Test User"}, "tracks": {"total": 12}}]});
        let rows = containers(&page, "playlist");
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0]["Title"].clone(), rows[0]["Count"].clone(), rows[0]["Art"].clone()), (json!("Дорога"), json!("12"), json!("")));
        let new = container(&json!({"uri": "spotify:playlist:p2", "name": "x", "items": {"total": 3}}), "playlist").unwrap();
        assert_eq!(new["Count"], "3");
        let album = container(&json!({"uri": "spotify:album:a", "name": "x", "total_tracks": 9, "artists": [{"name": "Кино"}]}), "album").unwrap();
        assert_eq!((album["Count"].clone(), album["Author"].clone(), album["kind"].clone()), (json!("9"), json!("Кино"), json!("album")));
    }

    #[test]
    fn search_lists_tracks_first() {
        let v = json!({"playlists": {"items": [null, {"uri": "spotify:playlist:p", "name": "p"}]},
            "tracks": {"items": [raw_track(1)]}, "albums": {"items": [{"uri": "spotify:album:a", "name": "a"}]}});
        let kinds: Vec<_> = search_items(&v).iter().map(|t| t["kind"].clone()).collect();
        assert_eq!(kinds, ["track", "album", "playlist"]);
    }

    #[test]
    fn only_clean_ids_reach_the_url() {
        assert_eq!(id_of("spotify:playlist:37i9dQ", "playlist"), Some("37i9dQ"));
        assert_eq!(id_of("spotify:playlist:../me", "playlist"), None);
        assert!(is_uri("spotify:track:abc") && !is_uri("кино") && !is_uri("spotify:track:"));
    }
}
