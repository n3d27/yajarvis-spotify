//! Сверка запроса с результатами поиска Spotify (порт из форка).

use serde_json::Value;

const ACCEPT_SCORE: f32 = 0.6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Any,
    Track,
    Artist,
    Album,
    Playlist,
    Podcast,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    pub uri: String,
    pub label: String,
}

const STOP_WORDS: &[&str] = &[
    "песню", "песня", "трек", "альбом", "группа", "группы", "группе", "группу", "группой", "исполнитель", "исполнителя",
    "плейлист", "подкаст", "выпуск", "эпизод", "the",
];
/// «Песни группы Алиса»: в поиске лишние, а в названии своего плейлиста («Мои треки») важны.
const SONG_WORDS: &[&str] = &["песни", "песен", "треки", "треков", "музыка", "музыку"];
/// После этих слов называют исполнителя.
const ARTIST_WORDS: &[&str] = &[
    "группа", "группы", "группу", "исполнитель", "исполнителя", "певец", "певца", "певица", "певицу", "певицы", "артист", "артиста",
];

/// «Группа Алиса», «песни группы Алиса» → «алиса».
pub fn artist_name(query: &str) -> Option<String> {
    let q = norm(query);
    let mut words = q.split(' ').skip_while(|w| SONG_WORDS.contains(w));
    let named = ARTIST_WORDS.contains(&words.next()?);
    Some(words.collect::<Vec<_>>().join(" ")).filter(|name| named && !name.is_empty())
}

fn norm(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars().flat_map(|c| c.to_lowercase()) {
        let ch = if ch == 'ё' { 'е' } else { ch };
        out.push(if ch.is_alphanumeric() { ch } else { ' ' });
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Кириллица → латиница: «Кино» в запросе должно совпасть с артистом Kino.
fn translit(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let t = match ch {
            'а' => "a", 'б' => "b", 'в' => "v", 'г' => "g", 'д' => "d", 'е' => "e", 'ж' => "zh", 'з' => "z",
            'и' => "i", 'й' => "y", 'к' => "k", 'л' => "l", 'м' => "m", 'н' => "n", 'о' => "o", 'п' => "p",
            'р' => "r", 'с' => "s", 'т' => "t", 'у' => "u", 'ф' => "f", 'х' => "h", 'ц' => "ts", 'ч' => "ch",
            'ш' => "sh", 'щ' => "sch", 'ъ' | 'ь' => "", 'ы' => "y", 'э' => "e", 'ю' => "yu", 'я' => "ya",
            _ => {
                out.push(ch);
                continue;
            }
        };
        out.push_str(t);
    }
    out
}

fn query_words(query: &str) -> Vec<String> {
    norm(query).split(' ').filter(|w| !w.is_empty() && !STOP_WORDS.contains(w)).map(str::to_string).collect()
}

fn word_hit(word: &str, hay: &str) -> bool {
    if word.chars().count() >= 3 {
        hay.contains(word)
    } else {
        hay.split(' ').any(|t| t == word)
    }
}

fn score(words: &[String], hay: &str) -> f32 {
    if words.is_empty() {
        return 0.0;
    }
    let plain = norm(hay);
    let plain_hits = words.iter().filter(|w| word_hit(w, &plain)).count();
    let tr_hay = translit(&plain);
    let tr_hits = words.iter().filter(|w| word_hit(&translit(w), &tr_hay)).count();
    plain_hits.max(tr_hits) as f32 / words.len() as f32
}

/// Слова, по которым плейлист узнают на слух: без «мой» и «плейлист», кириллица и латиница равны.
pub fn own_words(text: &str) -> Vec<String> {
    let mine = ["мой", "мои", "моего", "моем", "моих", "свой", "мою", "моя", "мое"];
    query_words(text).iter().filter(|w| !mine.contains(&w.as_str())).map(|w| translit(w)).collect()
}

/// «Дорога» и «дорогу» — одно слово: отличаться может только окончание.
fn same_word(a: &str, b: &str) -> bool {
    let common = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    let tail = a.chars().count().max(b.chars().count()) - common;
    tail == 0 || (common >= 3 && tail <= 1) || (common >= 4 && tail <= 2)
}

/// Плейлист хозяина, который назвали голосом: точное название, иначе самое короткое со всеми словами запроса.
pub fn own<'a>(query: &str, playlists: &'a [Value]) -> Option<&'a Value> {
    let full = norm(query);
    if let Some(p) = playlists.iter().find(|p| !full.is_empty() && norm(s(p, "/Title")) == full) {
        return Some(p);
    }
    let words = own_words(query);
    if words.is_empty() {
        return None;
    }
    let rows: Vec<_> = playlists.iter().map(|p| (p, own_words(s(p, "/Title")))).collect();
    let all_heard = |title: &[String]| words.iter().all(|w| title.iter().any(|t| same_word(w, t)));
    let exact = rows.iter().find(|(_, title)| *title == words);
    exact.or_else(|| rows.iter().filter(|(_, title)| all_heard(title)).min_by_key(|(_, title)| title.len())).map(|(p, _)| *p)
}

fn s<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or("")
}

fn artist_names(v: &Value) -> String {
    v.get("artists")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.get("name").and_then(Value::as_str)).collect::<Vec<_>>().join(", "))
        .unwrap_or_default()
}

struct Cand {
    uri: String,
    label: String,
    hay: String,
    is_artist: bool,
    name: String,
}

fn candidates(kind: Kind, search: &Value) -> Vec<Cand> {
    let sections: &[&str] = match kind {
        Kind::Any => &["tracks", "artists", "albums", "playlists"],
        Kind::Track => &["tracks"],
        Kind::Artist => &["artists"],
        Kind::Album => &["albums"],
        Kind::Playlist => &["playlists"],
        Kind::Podcast => &["shows", "episodes"],
    };
    let mut out = Vec::new();
    for sec in sections {
        let Some(items) = search.pointer(&format!("/{sec}/items")).and_then(Value::as_array) else { continue };
        for it in items {
            if it.is_null() {
                continue;
            }
            let uri = s(it, "/uri");
            let name = s(it, "/name");
            if uri.is_empty() || name.is_empty() {
                continue;
            }
            let (label, hay, is_artist) = match *sec {
                "tracks" | "albums" => {
                    let a = artist_names(it);
                    let label = if a.is_empty() { name.to_string() } else { format!("{a} — {name}") };
                    (label, format!("{name} {a}"), false)
                }
                "artists" => (name.to_string(), name.to_string(), true),
                "playlists" => (name.to_string(), format!("{name} {}", s(it, "/owner/display_name")), false),
                "shows" => (name.to_string(), format!("{name} {}", s(it, "/publisher")), false),
                _ => (name.to_string(), format!("{name} {} {}", s(it, "/show/name"), s(it, "/show/publisher")), false),
            };
            out.push(Cand { uri: uri.to_string(), label, hay, is_artist, name: name.to_string() });
        }
    }
    out
}

/// Сверка: берём первый результат Spotify, в котором узнаётся запрос (≥ 0.6 слов).
pub fn pick(query: &str, kind: Kind, search: &Value) -> Option<Pick> {
    let mut words = query_words(query);
    if words.iter().any(|w| !SONG_WORDS.contains(&w.as_str())) {
        words.retain(|w| !SONG_WORDS.contains(&w.as_str()));
    }
    if words.is_empty() {
        return None;
    }
    let cands = candidates(kind, search);
    let q_full = words.join(" ");
    if kind == Kind::Any {
        let q_tr = translit(&q_full);
        let exact = cands.iter().find(|c| {
            c.is_artist && {
                let n = norm(&c.name);
                n == q_full || translit(&n) == q_tr
            }
        });
        if let Some(c) = exact {
            return Some(Pick { uri: c.uri.clone(), label: c.label.clone() });
        }
    }
    // «Группа крови» — вся просьба в названии: такой результат важнее, чем совпавший без «группы».
    let said: Vec<String> = norm(query).split(' ').map(str::to_string).collect();
    cands
        .iter()
        .find(|c| score(&said, &c.hay) == 1.0)
        .or_else(|| cands.iter().find(|c| score(&words, &c.hay) >= ACCEPT_SCORE))
        .map(|c| Pick { uri: c.uri.clone(), label: c.label.clone() })
}

#[cfg(test)]
fn fixture(name: &str) -> Value {
    let text = match name {
        "search_kino.json" => include_str!("../tests/fixtures/search_kino.json"),
        "search_obzor.json" => include_str!("../tests/fixtures/search_obzor.json"),
        "search_podcast.json" => include_str!("../tests/fixtures/search_podcast.json"),
        _ => panic!("unknown fixture {name}"),
    };
    serde_json::from_str(text).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_playlist_is_recognised_by_ear() {
        let rows: Vec<Value> = ["Рок 90-х", "Рок", "В дорогу", "Chill Vibes", "Мой рок", "Срок годности"]
            .iter().map(|t| serde_json::json!({"Title": t})).collect();
        let heard = |q: &str| own(q, &rows).map(|p| s(p, "/Title"));
        assert_eq!(heard("рок"), Some("Рок"));
        assert_eq!(heard("плейлист мой рок"), Some("Рок"));
        assert_eq!(heard("мой рок"), Some("Мой рок"));
        assert_eq!(heard("рок 90 х"), Some("Рок 90-х"));
        assert_eq!(heard("дорога"), Some("В дорогу"));
        assert_eq!(heard("чилл"), Some("Chill Vibes"));
        assert_eq!(heard("рок для бега"), None, "чужое название ищем во всём Spotify");
        assert_eq!(heard("мой плейлист"), None);
        assert_eq!(heard(""), None);
    }

    fn found(names: &[(&str, &str)]) -> Value {
        let items: Vec<Value> = names.iter().map(|(name, artist)| {
            serde_json::json!({"uri": format!("spotify:track:{name}"), "name": name, "artists": [{"name": artist}]})
        }).collect();
        serde_json::json!({"tracks": {"items": items}, "artists": {"items": [{"uri": "spotify:artist:a", "name": "Alisa"}]}})
    }

    #[test]
    fn word_band_is_not_part_of_the_name() {
        let v = found(&[("Небо славян", "Alisa")]);
        for q in ["группа Алиса", "группу Алиса", "группы Алиса", "песни группы Алиса", "исполнитель Алиса"] {
            assert_eq!(pick(q, Kind::Any, &v).unwrap().uri, "spotify:artist:a", "{q}");
        }
        assert_eq!(artist_name("песни группы Алиса").as_deref(), Some("алиса"));
        assert_eq!(artist_name("Певица Земфира").as_deref(), Some("земфира"));
        assert_eq!(artist_name("группа"), None);
        assert_eq!(artist_name("песни кино"), None);
        assert_eq!(artist_name("кино"), None);
    }

    #[test]
    fn whole_title_wins_over_a_part_of_it() {
        let v = found(&[("Крови", "Другие"), ("Группа крови", "Кино")]);
        assert_eq!(pick("группа крови", Kind::Any, &v).unwrap().uri, "spotify:track:Группа крови");
        assert_eq!(own("мои треки", &[serde_json::json!({"Title": "Мои треки Shazam"})]).map(|p| s(p, "/Title")), Some("Мои треки Shazam"));
    }

    #[test] fn pick_artist_for_band_name() { let v = fixture("search_kino.json"); assert!(pick("кино", Kind::Any, &v).unwrap().uri.starts_with("spotify:artist:")); }
    #[test] fn pick_rejects_video_like_query() { let v = fixture("search_obzor.json"); assert!(pick("обзор айфона 17", Kind::Any, &v).is_none()); }
    #[test] fn pick_podcast_show() { let v = fixture("search_podcast.json"); assert!(pick("Lex Fridman Podcast", Kind::Podcast, &v).unwrap().uri.starts_with("spotify:show:")); }
    #[test] fn pick_skips_nulls() { let v = serde_json::json!({"tracks":{"items":[null]}}); assert!(pick("что угодно", Kind::Any, &v).is_none()); }
}
