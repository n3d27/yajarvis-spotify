// Album-local selection. Never use search for a position or an explicit album request.
use crate::{
    catalog::{Catalog, artists, id, rows, s, year},
    soloist::SpotState,
};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

fn key(t: &str) -> String {
    t.to_lowercase()
        .replace('ё', "е")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}
fn ordinal(q: &str) -> Option<usize> {
    let mut n = None;
    let mut marker = false;
    for w in q.split_whitespace() {
        let w = w.trim_matches(|c: char| matches!(c, '#' | '№' | '.' | ',' | '!' | '?'));
        if w.is_empty()
            || matches!(
                w,
                "песня"
                    | "песню"
                    | "песни"
                    | "трек"
                    | "трека"
                    | "композицию"
                    | "композиция"
                    | "номер"
                    | "под"
                    | "по"
                    | "счету"
                    | "дорожка"
                    | "дорожку"
            )
        {
            marker = true;
            continue;
        }
        if n.is_some() {
            return None;
        }
        let num = match w {
            "первый" | "первую" | "первая" | "один" => 1,
            "второй" | "вторую" | "вторая" | "два" => 2,
            "третий" | "третью" | "третья" | "три" => 3,
            "четвертый" | "четвертую" | "четвертая" | "четыре" => 4,
            "пятый" | "пятую" | "пятая" | "пять" => 5,
            "шестой" | "шестую" | "шестая" | "шесть" => 6,
            "седьмой" | "седьмую" | "седьмая" | "семь" => 7,
            "восьмой" | "восьмую" | "восьмая" | "восемь" => 8,
            "девятый" | "девятую" | "девятая" | "девять" => 9,
            "десятый" | "десятую" | "десятая" | "десять" => 10,
            _ => w.parse().ok()?,
        };
        n = Some(num);
    }
    if marker || q.chars().all(|c| c.is_ascii_digit()) || q.starts_with(['#', '№']) {
        n
    } else {
        None
    }
}

pub fn usable(p: &SpotState) -> bool {
    !p.album_uri.is_empty() && (p.status == "paused" || (p.status == "playing" && !p.elsewhere))
}
pub struct Request {
    number: Option<usize>,
    title: String,
    artist: String,
    pub strict: bool,
}
impl Request {
    pub fn parse(query: &str) -> Self {
        let q = query.trim().to_lowercase().replace('ё', "е");
        let mut t = q.trim();
        let mut strict = false;
        for tag in [
            "с текущего альбома",
            "из текущего альбома",
            "на текущем альбоме",
            "с этого альбома",
            "из этого альбома",
            "с альбома",
            "из альбома",
        ] {
            if let Some(v) = t.strip_prefix(tag).or_else(|| t.strip_suffix(tag)) {
                t = v.trim();
                strict = true;
                break;
            }
        }
        let named = t.strip_prefix("название ");
        let number = if named.is_some() {
            None
        } else {
            ordinal(t).or_else(|| {
                if strict {
                    ordinal(&format!("номер {t}"))
                } else {
                    None
                }
            })
        };
        let t = named
            .or_else(|| t.strip_prefix("трек "))
            .or_else(|| t.strip_prefix("песню "))
            .or_else(|| t.strip_prefix("песня "))
            .unwrap_or(t);
        let (artist, title) = t
            .split_once(" — ")
            .or_else(|| t.split_once(" – "))
            .or_else(|| t.split_once(" - "))
            .unwrap_or(("", t));
        Self {
            number,
            title: key(title),
            artist: key(artist),
            strict: strict || number.is_some(),
        }
    }
}
#[derive(Default)]
pub struct Cache(Mutex<Option<Index>>);
struct Entry {
    title: String,
    artist: String,
    uri: String,
}
struct Index {
    at: Instant,
    uri: String,
    album: String,
    artist: String,
    year: String,
    tracks: Vec<Entry>,
}
impl Index {
    fn select(&self, req: &Request) -> Result<Option<(String, String)>, String> {
        let entry = if let Some(n) = req.number {
            self.tracks.get(n.wrapping_sub(1)).ok_or_else(|| {
                format!(
                    "В «{}» всего {} треков. Уточните номер от 1 до {}.",
                    self.album,
                    self.tracks.len(),
                    self.tracks.len()
                )
            })?
        } else {
            let mut hits = self.tracks.iter().filter(|t| {
                !req.title.is_empty()
                    && key(&t.title) == req.title
                    && (req.artist.is_empty()
                        || key(&self.artist) == req.artist
                        || t.artist.split(", ").any(|a| key(a) == req.artist))
            });
            let Some(first) = hits.next() else {
                if req.strict {
                    return Err(format!(
                        "В альбоме «{}» такого названия нет. Уточните номер.",
                        self.album
                    ));
                }
                return Ok(None);
            };
            if hits.next().is_some() {
                return Err("В альбоме несколько песен с таким названием. Уточните номер.".into());
            }
            first
        };
        if id(&entry.uri, "track").is_none() {
            return Err("Этот трек недоступен. Другой не включал.".into());
        }
        let artist = if entry.artist.is_empty() {
            &self.artist
        } else {
            &entry.artist
        };
        Ok(Some((entry.uri.clone(), format!("{artist} — {}", entry.title))))
    }
}
impl Cache {
    async fn load(
        &self,
        api: &Catalog<'_>,
        sp: &SpotState,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<Index>>, String> {
        if !usable(sp) {
            return Err("Нет текущего альбома на колонке.".into());
        }
        let mut guard = self.0.lock().await;
        if guard.as_ref().is_some_and(|x| {
            !sp.album_uri.is_empty() && x.uri == sp.album_uri && x.at.elapsed() < Duration::from_secs(1800)
        }) {
            return Ok(guard);
        }
        let a = api.album("", "", Some(sp)).await?;
        let uri = s(&a, "uri");
        let k = id(uri, "album").ok_or("Нет идентификатора альбома.")?;
        if !sp.album_uri.is_empty() && sp.album_uri != uri {
            return Err("Альбом изменился. Уточните запрос.".into());
        }
        let mut tracks = vec![];
        let mut page = a["tracks"].clone();
        if rows(&page).is_empty() {
            page = api.get(&format!("albums/{k}/tracks?limit=50&offset=0")).await?
        }
        loop {
            if rows(&page).is_empty() || page["offset"].as_u64().is_some_and(|n| n != tracks.len() as u64) {
                return Err("Не удалось получить порядок треков.".into());
            }
            for t in rows(&page) {
                tracks.push(Entry {
                    title: s(t, "name").into(),
                    artist: artists(t),
                    uri: if t["is_playable"] == false {
                        String::new()
                    } else {
                        s(t, "uri").into()
                    },
                });
            }
            let start = tracks.len();
            if start >= page["total"].as_u64().or(a["total_tracks"].as_u64()).unwrap_or(0) as usize
                && page["next"].is_null()
            {
                break;
            }
            if start >= 1000 {
                return Err("Слишком большой список треков.".into());
            }
            page = api.get(&format!("albums/{k}/tracks?limit=50&offset={start}")).await?;
        }
        eprintln!(
            "spotify-плагин: сохранён порядок треков альбома, всего {}",
            tracks.len()
        );
        *guard = Some(Index {
            at: Instant::now(),
            uri: uri.into(),
            album: s(&a, "name").into(),
            artist: artists(&a),
            year: year(&a).into(),
            tracks,
        });
        Ok(guard)
    }
    pub fn ready(&self) -> bool {
        self.0
            .try_lock()
            .is_ok_and(|g| g.as_ref().is_some_and(|i| i.at.elapsed() < Duration::from_secs(1800)))
    }
    pub async fn choose(
        &self,
        api: &Catalog<'_>,
        sp: &SpotState,
        req: &Request,
    ) -> Result<Option<(String, String)>, String> {
        match self.load(api, sp).await {
            Ok(g) => g.as_ref().unwrap().select(req),
            Err(_) if !req.strict => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub async fn list(&self, api: &Catalog<'_>, sp: &SpotState, offset: usize) -> Result<String, String> {
        let g = self.load(api, sp).await?;
        let i = g.as_ref().unwrap();
        let mut out = format!("{} — «{}» ({}). ", i.artist, i.album, i.year);
        for (n, t) in i.tracks.iter().enumerate().skip(offset) {
            if out.len() > 4500 || n - offset >= 100 {
                out.push_str(&format!("Продолжение с offset={n}."));
                break;
            }
            out.push_str(&format!("{}. {}. ", n + 1, t.title));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Index {
        let tracks = ["One", "Two", "Three", "Four", "Test's", "Six"]
            .iter()
            .enumerate()
            .map(|(i, t)| Entry {
                title: t.to_string(),
                artist: "Тестовая группа".into(),
                uri: format!("spotify:track:T{}", i + 1),
            })
            .collect();
        Index {
            at: Instant::now(),
            uri: "spotify:album:S".into(),
            artist: "Тестовая группа".into(),
            album: "Demo".into(),
            year: "2016".into(),
            tracks,
        }
    }
    #[test]
    fn paused_album() {
        let mut sp = SpotState {
            album_uri: "spotify:album:S".into(),
            status: "paused".into(),
            elsewhere: true,
            ..Default::default()
        };
        assert!(usable(&sp));
        sp.status = "playing".into();
        assert!(!usable(&sp));
        sp.elsewhere = false;
        assert!(usable(&sp));
    }
    #[test]
    fn local_track() {
        let a = sample();
        for q in [
            "Тестовая группа — Test’s",
            "Test's",
            "с альбома название Test’s",
            "пятую песню",
            "трек №5",
            "номер пять",
            "пятый трек с этого альбома",
            "с альбома номер 5",
            "5",
        ] {
            assert_eq!(
                a.select(&Request::parse(q)).unwrap().unwrap().0,
                "spotify:track:T5",
                "{q}"
            );
        }
        assert!(a.select(&Request::parse("Другая группа — Test's")).unwrap().is_none());
        assert!(a.select(&Request::parse("Sample 123")).unwrap().is_none());
    }
    #[test]
    fn reject_unknown() {
        let mut a = sample();
        for q in ["с альбома название Another", "номер 0", "песню 7"] {
            assert!(a.select(&Request::parse(q)).is_err())
        }
        a.tracks[0].title = "Two".into();
        assert!(a.select(&Request::parse("Two")).is_err());
        a.tracks[1].uri.clear();
        assert!(a.select(&Request::parse("трек 2")).is_err());
    }
}
