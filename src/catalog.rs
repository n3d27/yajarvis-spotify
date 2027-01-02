use crate::{
    keys::Keys,
    soloist::SpotState,
    web::{self, Base},
};
use serde_json::{Value, json};

pub const TOOL: &str = "spotify_catalog";
pub fn schema() -> Value {
    json!({"type":"function","name":TOOL,
    "description":"Справка Spotify без воспроизведения. current — что играет, альбом, длительность и год, tracks — список песен альбома, releases — дискография, songs — примеры песен группы, artist — сведения для рассказа об исполнителе. Для текущей записи оставь artist и album пустыми. Для целого альбома используй spotify_album. Для выбора песни из текущего альбома передай в play_music запрос «с альбома номер 2» или «с альбома название Пример».",
    "parameters":{"type":"object","properties":{
    "action":{"type":"string","enum":["current","tracks","releases","songs","artist"]},
    "artist":{"type":"string"},"album":{"type":"string"},
    "offset":{"type":"integer","description":"Начальный номер для продолжения, с нуля."}},
    "required":["action"]}})
}
pub(crate) fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn norm(x: &str) -> String {
    x.to_lowercase()
        .replace('ё', "е")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}
fn eq(a: &str, b: &str) -> bool {
    !norm(a).is_empty() && norm(a) == norm(b)
}
pub(crate) fn id(uri: &str, kind: &str) -> Option<String> {
    let x = uri.strip_prefix(&format!("spotify:{kind}:"))?;
    (!x.is_empty() && x.len() <= 64 && x.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| x.into())
}
pub(crate) fn rows(v: &Value) -> &[Value] {
    v["items"].as_array().map(Vec::as_slice).unwrap_or_default()
}
fn by(v: &Value, artist: &str) -> bool {
    v["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|a| eq(s(a, "name"), artist))
}
pub(crate) fn artists(v: &Value) -> String {
    v["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| s(a, "name"))
        .collect::<Vec<_>>()
        .join(", ")
}
pub(crate) fn year(v: &Value) -> &str {
    s(v, "release_date")
        .get(..4)
        .filter(|x| x.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or("год неизвестен")
}
fn release(v: &Value) -> String {
    format!("«{}» ({}, {})", s(v, "name"), year(v), s(v, "album_type"))
}
fn local(v: Option<&SpotState>) -> Result<&SpotState, String> {
    v.filter(|p| p.status == "paused" || (!p.elsewhere && p.status == "playing"))
        .ok_or_else(|| "На колонке нет текущего трека. Уточните исполнителя или альбом.".into())
}
pub struct Catalog<'a> {
    pub keys: &'a Keys,
    pub base: &'a Base,
}
impl Catalog<'_> {
    pub(crate) async fn get(&self, path: &str) -> Result<Value, String> {
        web::app_get(self.keys, self.base, format!("{}/v1/{path}", self.base.api)).await
    }
    async fn search(&self, kind: &str, q: &str) -> Result<Value, String> {
        let v = self
            .get(&format!("search?q={}&type={kind}&limit=10", web::enc(q)))
            .await?;
        Ok(v[format!("{kind}s")].clone())
    }
    async fn artist(&self, name: &str, now: Option<&SpotState>) -> Result<(String, String), String> {
        if name.is_empty() {
            let sp = local(now)?;
            if let Some(key) = id(&sp.artist_uri, "artist") {
                return Ok((key, sp.primary_artist.clone()));
            }
        }
        let name = if name.is_empty() {
            local(now)?.artists.split(", ").next().unwrap_or("")
        } else {
            name
        };
        if name.is_empty() {
            return Err("Уточните исполнителя.".into());
        }
        let page = self.search("artist", name).await?;
        let mut matches = rows(&page).iter().filter(|a| eq(s(a, "name"), name));
        let v = matches.next().ok_or("Точного совпадения имени исполнителя нет.")?;
        if matches.next().is_some() {
            return Err("Есть одноимённые исполнители. Уточните по текущему треку.".into());
        }
        Ok((
            id(s(v, "uri"), "artist").ok_or("Нет идентификатора исполнителя.")?,
            s(v, "name").into(),
        ))
    }
    pub async fn album(&self, artist: &str, title: &str, now: Option<&SpotState>) -> Result<Value, String> {
        if title.is_empty() {
            if !artist.is_empty() {
                return Err("Уточните название альбома.".into());
            }
            let sp = local(now)?;
            if let Some(key) = id(&sp.album_uri, "album") {
                return self.get(&format!("albums/{key}")).await;
            }
            let key = id(&sp.uri, "track").ok_or("Не удалось определить альбом.")?;
            let v = self.get(&format!("tracks/{key}")).await?;
            let key = id(s(&v["album"], "uri"), "album").ok_or("Нет данных об альбоме.")?;
            return self.get(&format!("albums/{key}")).await;
        }
        let page = self.search("album", &format!("{artist} {title}")).await?;
        let mut hits = rows(&page)
            .iter()
            .filter(|v| eq(s(v, "name"), title) && (artist.is_empty() || by(v, artist)) && v["is_playable"] != false);
        let hit = hits.next().ok_or("Точного совпадения альбома в Spotify нет.")?;
        if hits.any(|v| !eq(&artists(hit), &artists(v)) || year(hit) != year(v)) {
            return Err(
                "Есть разные издания с этим названием. Уточните исполнителя или выберите релиз в Spotify.".into(),
            );
        }
        Ok(hit.clone())
    }
    pub async fn info(&self, args: &Value, now: Option<&SpotState>) -> Result<String, String> {
        let action = s(args, "action");
        let name = s(args, "artist").trim();
        let title = s(args, "album").trim();
        let offset = args["offset"].as_u64().unwrap_or(0).min(10000);
        match action {
            "current" => {
                let sp = local(now)?;
                let a = self.album("", "", now).await.unwrap_or_default();
                let album = if s(&a, "name").is_empty() {
                    &sp.album
                } else {
                    s(&a, "name")
                };
                let status = if sp.buffering {
                    "Загрузка"
                } else if sp.status == "paused" {
                    "Пауза"
                } else {
                    "Играет"
                };
                Ok(format!(
                    "{status}. {} — {}. Альбом «{}», {}. Позиция {}:{:02} из {}:{:02}.",
                    sp.artists,
                    sp.title,
                    album,
                    year(&a),
                    sp.pos_ms / 60000,
                    sp.pos_ms / 1000 % 60,
                    sp.dur_ms / 60000,
                    sp.dur_ms / 1000 % 60
                ))
            }
            "tracks" => {
                let a = self.album(name, title, now).await?;
                let key = id(s(&a, "uri"), "album").ok_or("Альбом не определён.")?;
                let mut out = format!("{} — {}. ", artists(&a), release(&a));
                let mut start = offset;
                loop {
                    let page = if start == 0 && !rows(&a["tracks"]).is_empty() {
                        a["tracks"].clone()
                    } else {
                        self.get(&format!("albums/{key}/tracks?limit=10&offset={start}"))
                            .await?
                    };
                    let list = rows(&page);
                    if list.is_empty() {
                        return Err("Spotify не вернул страницу треков.".into());
                    }
                    for t in list {
                        start += 1;
                        out.push_str(&format!("{start}. {}. ", s(t, "name")));
                    }
                    if start >= page["total"].as_u64().or(a["total_tracks"].as_u64()).unwrap_or(start)
                        && page["next"].is_null()
                    {
                        break;
                    }
                    if start - offset >= 100 || out.len() > 4500 {
                        out.push_str(&format!("Продолжение с offset={start}."));
                        break;
                    }
                }
                Ok(out)
            }
            "releases" | "artist" | "songs" => {
                let (key, artist) = self.artist(name, now).await?;
                if action == "songs" {
                    let page = self.search("track", &format!("artist:\"{artist}\"")).await?;
                    let songs: Vec<_> = rows(&page)
                        .iter()
                        .filter(|t| {
                            t["artists"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .any(|a| id(s(a, "uri"), "artist").as_ref() == Some(&key))
                        })
                        .map(|t| s(t, "name"))
                        .collect();
                    if songs.is_empty() {
                        return Err("Нет подтверждённых песен. Запросите releases и затем tracks.".into());
                    }
                    return Ok(format!("{artist}, примеры песен из Spotify — {}.", songs.join(", ")));
                }
                let mut out = format!("Spotify, {artist}. ");
                if action == "artist" {
                    if let Ok(v) = self.get(&format!("artists/{key}")).await {
                        let genres = v["genres"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>();
                        if !genres.is_empty() {
                            out.push_str(&format!("Жанры — {}. ", genres.join(", ")))
                        }
                    }
                    out.push_str("Для биографии сверь веб-источники. ");
                }
                let limit = if action == "artist" { 5 } else { 10 };
                let page = self
                    .get(&format!(
                        "artists/{key}/albums?include_groups=album,single,compilation&limit={limit}&offset={offset}"
                    ))
                    .await?;
                let list = rows(&page);
                let total = page["total"].as_u64().unwrap_or(list.len() as u64);
                out.push_str(&format!(
                    "Релизы, всего {total}. {}",
                    list.iter().map(release).collect::<Vec<_>>().join(", ")
                ));
                let next = offset + list.len() as u64;
                if !list.is_empty() && next < total {
                    out.push_str(&format!(". Продолжение releases с offset={next}."))
                }
                Ok(out)
            }
            _ => Err("Неизвестный вид справки Spotify.".into()),
        }
    }
}
