//! Контракт музыкального провайдера ядра (`provides: ["music"]`, ядро 0.10.28+):
//! разбор `{op, args}`, ответы `Track` / `Remote` / `Snapshot` и свои быстрые фразы.

use crate::pick::Kind;
use crate::soloist::SpotState;
use serde_json::{Value, json};

pub const SOURCE_ID: &str = "spotify";
pub const SOURCE_NAME: &str = "Spotify";

/// Что именно играть.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    Find(Kind),
    Liked,
    LikedShuffle,
    Wave,
    /// Просто музыка, без названия.
    Music,
}

/// Запрос ядра к музыкальному провайдеру.
#[derive(Clone, Debug, PartialEq)]
pub enum Req {
    Play { query: String },
    PlayId { id: String, title: String },
    PlayLiked { shuffle: bool },
    PlayPlaylist { id: String, query: String, shuffle: bool },
    Related,
    /// Альбом, плейлист или лайки целиком в очередь.
    QueueList,
    Enqueue { query: String, title: String },
    Library { refresh: bool },
    Items { id: String, refresh: bool },
    Search { query: String },
    /// Подсказок к поиску у Spotify нет.
    Suggest,
    Pause,
    Resume,
    Stop,
    Next,
    Prev,
    /// Секунды: `delta` — сдвиг, а с `abs` — сама позиция.
    Seek { delta: Option<f64>, abs: bool },
    Repeat(bool),
    Like { on: bool, id: String },
    State,
    Snapshot,
    Unknown(String),
}

fn s(args: &Value, k: &str) -> String {
    args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn b(args: &Value, k: &str, default: bool) -> bool {
    args.get(k).and_then(Value::as_bool).unwrap_or(default)
}

pub fn parse(params: &Value) -> Req {
    let op = params.get("op").and_then(Value::as_str).unwrap_or("");
    let a = params.get("args").unwrap_or(&Value::Null);
    match op {
        // Просят просто музыку: ядро оставляет выбор плагину.
        "play" if b(a, "autoplay", false) => Req::Play { query: "музыка".into() },
        "play" => Req::Play { query: s(a, "query") },
        "play_id" => Req::PlayId { id: s(a, "id"), title: s(a, "title") },
        "play_liked" | "play_playlist" | "play_album" if b(a, "queue", false) => Req::QueueList,
        "play_liked" => Req::PlayLiked { shuffle: b(a, "shuffle", false) },
        "play_playlist" => Req::PlayPlaylist { id: s(a, "id"), query: s(a, "query"), shuffle: b(a, "shuffle", false) },
        "play_album" => Req::PlayPlaylist { id: s(a, "id"), query: s(a, "title"), shuffle: b(a, "shuffle", false) },
        "library" => Req::Library { refresh: b(a, "refresh", false) },
        "playlist_items" => Req::Items { id: s(a, "id"), refresh: b(a, "refresh", false) },
        "search" => Req::Search { query: s(a, "query") },
        "suggest" => Req::Suggest,
        "related" => Req::Related,
        "enqueue" => Req::Enqueue { query: s(a, "query"), title: s(a, "title") },
        "pause" => Req::Pause,
        "resume" => Req::Resume,
        "stop" => Req::Stop,
        "next" => Req::Next,
        "prev" => Req::Prev,
        "seek" => Req::Seek { delta: a.get("delta").and_then(Value::as_f64), abs: b(a, "abs", false) },
        "repeat" => Req::Repeat(b(a, "on", true)),
        "like" => Req::Like { on: b(a, "liked", true), id: s(a, "id") },
        "state" => Req::State,
        "snapshot" => Req::Snapshot,
        other => Req::Unknown(other.to_string()),
    }
}

/// Позиция для `seek` в мс, не меньше нуля.
pub fn seek_target(pos_ms: u64, delta: Option<f64>, abs: bool) -> Option<u64> {
    let from = if abs { 0.0 } else { pos_ms as f64 / 1000.0 };
    Some(((from + delta?).max(0.0) * 1000.0) as u64)
}

/// Что плагин знает сверх Soloist.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    /// Ядро остановило источник (`stop`) и ничего нового не включали.
    pub stopped: bool,
    /// Запуск в работе: что включаем.
    pub starting: Option<String>,
}

/// `spotify:track:ID` → `https://open.spotify.com/track/ID`.
pub fn link(uri: &str) -> String {
    let parts: Vec<&str> = uri.split(':').collect();
    match parts.as_slice() {
        ["spotify", kind, id] if !id.is_empty() => format!("https://open.spotify.com/{kind}/{id}"),
        _ => String::new(),
    }
}

pub fn track(sp: &SpotState) -> Value {
    let mut row = json!({"ID": sp.uri, "Title": sp.title, "Author": sp.artists, "Art": sp.cover, "Url": link(&sp.uri)});
    if !sp.album.is_empty() {
        row["Album"] = json!(sp.album);
    }
    row
}

fn label(sp: &SpotState) -> String {
    let text = if sp.artists.is_empty() {
        format!("«{}»", sp.title)
    } else {
        format!("«{}» — {}", sp.title, sp.artists)
    };
    if sp.album.is_empty() {
        text
    } else {
        format!("{text}, альбом «{}»", sp.album)
    }
}

pub fn remote(sp: Option<&SpotState>, v: &View) -> Value {
    if let Some(what) = &v.starting {
        return json!({"playing": true, "active": true, "paused": false, "repeat": false,
            "cur": {"Title": what}, "pos": 0.0, "status": format!("Включаю {what}")});
    }
    // Чужая музыка для ядра не играет: иначе оно ставило бы её на паузу, а потом включало уже здесь.
    let sp = sp.filter(|s| s.status != "playing" || !s.elsewhere);
    let idle = json!({"playing": false, "active": false, "paused": false, "repeat": false, "cur": null, "pos": 0.0, "status": ""});
    match sp {
        // Остановленный Spotify остаётся источником на паузе: ядро опрашивает только активный
        // источник и иначе не заметит, что Soloist снова заиграл.
        Some(sp) if v.stopped => json!({"playing": false, "active": true, "paused": true, "repeat": sp.repeat == "track",
            "cur": track(sp), "pos": sp.pos_ms as f64 / 1000.0, "dur": sp.dur_ms as f64 / 1000.0, "status": format!("На паузе {}", label(sp))}),
        None if v.stopped => idle,
        Some(sp) => {
            let playing = sp.status == "playing";
            let paused = sp.status == "paused";
            let status = if playing { format!("Играет {}", label(sp)) } else { format!("На паузе {}", label(sp)) };
            json!({"playing": playing, "active": true, "paused": paused, "repeat": sp.repeat == "track",
                "cur": track(sp), "pos": sp.pos_now() as f64 / 1000.0, "dur": sp.dur_ms as f64 / 1000.0, "status": status})
        }
        None => idle,
    }
}

/// `liked` — известные лайки (uri): по ним панель рисует сердечки. `None` — вход не выполнен.
pub fn snapshot(sp: Option<&SpotState>, v: &View, liked: Option<&[String]>, next: &[Value]) -> Value {
    let r = remote(sp, v);
    let sp = sp.filter(|s| v.starting.is_none() && (s.status != "playing" || !s.elsewhere));
    // На повторе следующим будет этот же трек, а не то, что стоит за ним в плейлисте.
    let again = sp.filter(|s| s.repeat == "track").map(track);
    let next = again.as_ref().map_or(next, std::slice::from_ref);
    json!({
        "source": SOURCE_ID,
        "source_name": SOURCE_NAME,
        "playing": r["playing"],
        "paused": r["paused"],
        "loading": v.starting.is_some(),
        "track": sp.map_or(Value::Null, track),
        "pos": r["pos"],
        "dur": sp.map_or(0.0, |s| s.dur_ms as f64 / 1000.0),
        "next": if sp.is_some() { next } else { &[] },
        "queue": 0,
        "can_next": sp.is_some(),
        "can_like": liked.is_some() && sp.is_some(),
        "liked": sp.is_some_and(|s| liked.is_some_and(|l| l.contains(&s.uri))),
        "liked_ids": liked.unwrap_or_default(),
        "repeat": r["repeat"],
        "cover": sp.map_or("", |s| s.cover.as_str()),
        "link": sp.map_or(String::new(), |s| link(&s.uri)),
        "error": "",
    })
}

/// Своя быстрая фраза.
#[derive(Clone, Debug, PartialEq)]
pub enum Phrase {
    /// «… в спотифай»: что и как включить.
    Play { want: Want, query: String },
    /// «Перемешай» / «по порядку» — только пока играет Spotify.
    Shuffle(bool),
    /// «Включи спотифай»: ни трека, ни исполнителя не назвали.
    Open,
}

const PREPS: &[&str] = &["в", "во", "на", "через", "из", "по", "с"];
const NAMES: &[&str] = &[
    "спотифай", "спотифая", "спотифаю", "спотифаем", "спотифае", "спотифайе", "спотифи", "спотифу", "spotify",
];
const VERBS: &[&str] = &[
    "включи", "включай", "поставь", "запусти", "сыграй", "играй", "вруби", "давай", "найди", "мне", "пожалуйста",
];
const WAVE: &[&str] = &["моя волна", "мою волну", "волну", "рекомендации", "мои рекомендации"];
const SHUFFLE_ON: &[&str] = &[
    "перемешай", "перемешай треки", "перемешай музыку", "включи перемешивание", "включи вперемешку", "вперемешку",
];
const SHUFFLE_OFF: &[&str] = &["выключи перемешивание", "по порядку", "играй по порядку", "включи по порядку"];

/// Слова, из которых бывает просьба «моё любимое»; хотя бы одно должно быть из `LIKED_KEYS`.
const LIKED_WORDS: &[&str] = &[
    "мое", "мои", "мою", "моя", "мой", "моих", "и", "песни", "треки", "музыку", "музыка", "песен", "треков",
];
const LIKED_KEYS: &[&str] = &["любим", "лайк", "понравивш"];
const SHUFFLE_MARKERS: &[&str] = &["в случайном порядке", "вперемешку"];
const PLAY_VERBS: &[&str] = &["включи", "включай", "поставь", "запусти", "сыграй", "вруби"];

const ORDER_VERBS: &[&str] = &["играй", "найди"];
/// Слова вопроса или рассказа: без глагола запуска такая фраза — не заказ музыки.
const TALK: &[&str] = &[
    "ты", "вы", "где", "что", "кто", "как", "когда", "почему", "зачем", "или", "ли", "какой", "какая", "какое", "какие",
    "есть", "играет", "играют", "сейчас", "это",
    "просил", "просила", "говорил", "говорила", "сказал", "сказала", "хотел", "хотела",
];

/// Вопрос или упрёк, а не просьба: «ты включил на ютубе или на спотифае», «я просил на спотифае».
/// На них отвечает ассистент.
fn is_talk(words: &[&str]) -> bool {
    !words.iter().any(|w| PLAY_VERBS.contains(w) || ORDER_VERBS.contains(w))
        && words.iter().any(|w| TALK.contains(w) || w.starts_with("включил") || w.starts_with("включен"))
}

/// Слова, из которых бывает просьба «включи какую-нибудь музыку» (как `plain_music_query` ядра).
const MUSIC_WORDS: &[&str] = &["музыка", "музыку", "музыки", "музычку", "что-нибудь", "чего-нибудь"];
const MUSIC_FILLERS: &[&str] = &["какую", "какую-нибудь", "нибудь", "любую", "просто", "уже", "нам"];
const MINE: &[&str] = &["мой", "моего", "мои", "моих", "свой", "своего"];
const PLAYLIST_WORDS: &[&str] = &["плейлист", "плейлиста"];

/// «Включи-ка», «поставь-ка»: с дефисом приходит от модели, а `normalize` заменяет дефис пробелом («включи ка»).
fn verb_base(w: &str) -> &str {
    w.strip_suffix("-ка").unwrap_or(w)
}

fn is_verb(w: &str) -> bool {
    w == "ка" || VERBS.contains(&verb_base(w))
}

fn is_play_verb(w: &str) -> bool {
    PLAY_VERBS.contains(&verb_base(w))
}

/// «Плейлист рок», «мой плейлист рок» — что после слова «плейлист». «Мой плейлист» — пустая строка.
pub fn playlist_name(query: &str) -> Option<String> {
    let q = plain(query);
    let mut words = q.split_whitespace().skip_while(|w| is_verb(w)).skip_while(|w| MINE.contains(w));
    PLAYLIST_WORDS.contains(&words.next()?).then(|| words.collect::<Vec<_>>().join(" "))
}

/// Запрос без слов о перемешивании, если они в нём есть.
pub fn unmixed(query: &str) -> Option<String> {
    let q = plain(query);
    Some(strip_shuffle(&q)).filter(|bare| *bare != q)
}

/// Фраза без слов о перемешивании.
fn strip_shuffle(text: &str) -> String {
    let mut t = format!(" {text} ");
    for m in SHUFFLE_MARKERS {
        t = t.replace(&format!(" {m} "), " ");
    }
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plain(text: &str) -> String {
    let s: String = text
        .to_lowercase()
        .replace('ё', "е")
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { ' ' })
        .collect();
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Что просят свободными словами: любимое, волну или поиск. Модель часто присылает
/// «моё любимое» запросом поиска, а не отдельной операцией.
pub fn want_of(query: &str) -> Want {
    let mut q = plain(query);
    let mut shuffle = false;
    for m in SHUFFLE_MARKERS {
        if let Some(i) = q.find(m) {
            q.replace_range(i..i + m.len(), " ");
            shuffle = true;
        }
    }
    let words: Vec<&str> = q.split_whitespace().collect();
    let key = |w: &&str| LIKED_KEYS.iter().any(|k| w.starts_with(k));
    if words.iter().any(key) && words.iter().all(|w| key(w) || LIKED_WORDS.contains(w)) {
        return if shuffle { Want::LikedShuffle } else { Want::Liked };
    }
    let asked = || words.iter().skip_while(|w| is_verb(w));
    if asked().any(|w| MUSIC_WORDS.contains(w)) && asked().all(|w| MUSIC_WORDS.contains(w) || MUSIC_FILLERS.contains(w) || is_verb(w)) {
        return Want::Music;
    }
    if !shuffle && (WAVE.contains(&words.join(" ").as_str()) || asks_recommendations(&words)) {
        return Want::Wave;
    }
    Want::Find(Kind::Any)
}

/// «…из моих рекомендаций», «по моей волне»: модель дописывает к просьбе настроение и глагол.
/// Рекомендации Spotify по настроению не фильтруются, поэтому уточнения не нужны.
fn asks_recommendations(words: &[&str]) -> bool {
    let mine = |w: &str| w.starts_with("мо");
    words.iter().any(|w| w.starts_with("рекомендац"))
        || words.windows(2).any(|p| mine(p[0]) && p[1].starts_with("волн"))
}

/// Управление тем, что играет: ловим сами, только когда ядро потеряло Spotify из виду.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Like(bool),
    What,
    Pause,
    Resume,
    Next,
    Prev,
}

const CONTROLS: &[(&[&str], Control)] = &[
    (&["лайк", "поставь лайк", "лайкни", "нравится", "добавь в любимые", "мне нравится"], Control::Like(true)),
    (&["дизлайк", "убери лайк", "убери из любимых", "удали из любимых", "не нравится"], Control::Like(false)),
    (
        &["что играет", "что сейчас играет", "что за песня", "какая песня", "что это за песня", "что за трек", "какой трек"],
        Control::What,
    ),
    (&["пауза", "поставь на паузу", "стоп", "останови", "останови музыку", "выключи музыку"], Control::Pause),
    (
        &["продолжи", "продолжай", "продолжи играть", "продолжай играть", "продолжи музыку", "продолжай музыку", "играй дальше", "сними с паузы"],
        Control::Resume,
    ),
    (
        &["дальше", "следующий", "следующая", "следующее", "следующий трек", "следующую", "пропусти", "переключи"],
        Control::Next,
    ),
    (&["назад", "предыдущий", "предыдущая", "предыдущий трек", "верни назад"], Control::Prev),
];

/// Фраза управления целиком (нормализованная). `None` — не она.
pub fn control(text: &str) -> Option<Control> {
    CONTROLS.iter().find(|(words, _)| words.contains(&text)).map(|(_, c)| *c)
}

/// «Включи Моргенштерна вперемешку»: музыку назвали, найдёт и включит её модель.
pub fn shuffles_named(text: &str) -> bool {
    text.split_whitespace().any(|w| PLAY_VERBS.contains(&w)) && SHUFFLE_MARKERS.iter().any(|m| text.contains(m))
}

/// «Включи группу Скриптонит», «включи мою любимую»: речь точно о музыке. Если умный дом работает через
/// Алису, ядро любое «включи …» считает командой умного дома и отдаёт ей, а она ищет песню сама.
/// «Группу ламп» и просьбы к другим сервисам не трогаем.
pub fn names_music(text: &str) -> bool {
    // Лайки и плейлисты ядро разбирает само и отдаёт модели.
    const MUSIC: &[&str] = &["песн", "трек", "альбом", "любим"];
    const NOT_OURS: &[&str] = &[
        "яндекс", "ютуб", "ютьюб", "youtube", "у алисы", "на алисе", "радио", "подкаст", "сценари", "режим", "устройств", "свет", "ламп", "люстр", "лент", "торшер",
        "розетк", "телевизор", "кондиц", "кондер", "вентилятор", "обогрев", "увлажнит", "очистит", "пылесос", "робот", "чайник", "штор", "занавес",
    ];
    let mut words = text.split_whitespace();
    let asked = words.next().is_some_and(|w| PLAY_VERBS.contains(&w));
    let music = |w: &str| MUSIC.iter().any(|m| w.starts_with(m)) || matches!(w, "музыка" | "музыку" | "музыки" | "музычку") || crate::pick::names_artist_next(w);
    asked && words.any(music) && !NOT_OURS.iter().any(|w| text.contains(w))
}

/// «Какие у меня плейлисты»: ядро отдаёт такой вопрос Алисе, а она наших плейлистов не знает.
pub fn asks_playlists(text: &str) -> bool {
    text.starts_with("какие ") && text.contains(" плейлист") && !text.contains("яндекс")
}

/// «Включи спотифай», «запусти мой Spotify»: кроме глагола и названия, в просьбе ничего нет.
fn opens(text: &str) -> bool {
    let (names, rest): (Vec<&str>, Vec<&str>) = text.split_whitespace().partition(|w| NAMES.contains(w));
    names.len() == 1 && rest.iter().any(|w| is_play_verb(w)) && rest.iter().all(|w| is_verb(w) || MINE.contains(w))
}

/// Разбор нормализованной фразы (нижний регистр, ё→е, без знаков). `None` — не наша.
pub fn phrase(text: &str) -> Option<Phrase> {
    if SHUFFLE_ON.contains(&text) {
        return Some(Phrase::Shuffle(true));
    }
    if SHUFFLE_OFF.contains(&text) {
        return Some(Phrase::Shuffle(false));
    }
    if opens(text) {
        return Some(Phrase::Open);
    }
    let mut words: Vec<&str> = text.split_whitespace().collect();
    let at = words.windows(2).position(|w| PREPS.contains(&w[0]) && NAMES.contains(&w[1]))?;
    words.drain(at..at + 2);
    if is_talk(&words) {
        return None;
    }
    // «сделай громкость шесть и включи …»: просьба — после последнего глагола запуска.
    if let Some(i) = words.iter().rposition(|w| is_play_verb(w)) {
        words.drain(..=i);
    }
    while words.first().is_some_and(|w| is_verb(w)) {
        words.remove(0);
    }
    let rest = words.join(" ");
    if rest.is_empty() {
        return None;
    }
    let bare = strip_shuffle(&rest);
    if bare.is_empty() {
        return Some(Phrase::Shuffle(true));
    }
    let want = match want_of(&rest) {
        Want::Find(_) => match playlist_name(&rest) {
            // «Включи мой плейлист»: какой именно, знает модель, у неё есть список плейлистов.
            Some(q) if q.is_empty() => return None,
            Some(q) => return Some(Phrase::Play { want: Want::Find(Kind::Playlist), query: q }),
            None => Want::Find(Kind::Any),
        },
        w => w,
    };
    let query = if matches!(want, Want::Find(_)) { bare } else { String::new() };
    Some(Phrase::Play { want, query })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(status: &str) -> SpotState {
        SpotState {
            status: status.into(),
            uri: "spotify:track:abc".into(),
            title: "Группа крови".into(),
            artists: "Кино".into(),
            cover: "https://i.scdn.co/x".into(),
            pos_ms: 12_500,
            dur_ms: 240_000,
            repeat: "off".into(),
            ..Default::default()
        }
    }

    #[test]
    fn parses_ops() {
        assert_eq!(parse(&json!({"op":"play","args":{"query":" кино "}})), Req::Play { query: "кино".into() });
        assert_eq!(parse(&json!({"op":"play_liked","args":{"shuffle":true,"queue":false}})), Req::PlayLiked { shuffle: true });
        // «Включи музыку» без названия: выбирает плагин, а не поиск по слову «Музыка».
        assert_eq!(parse(&json!({"op":"play","args":{"query":"Музыка","autoplay":true}})), Req::Play { query: "музыка".into() });
        assert_eq!(parse(&json!({"op":"play","args":{"query":"Музыка","autoplay":false}})), Req::Play { query: "Музыка".into() });
        assert_eq!(
            parse(&json!({"op":"play_playlist","args":{"query":"рок","shuffle":false}})),
            Req::PlayPlaylist { id: "".into(), query: "рок".into(), shuffle: false }
        );
        assert_eq!(parse(&json!({"op":"pause","args":null})), Req::Pause);
        assert_eq!(parse(&json!({"op":"seek","args":{"delta":-10}})), Req::Seek { delta: Some(-10.0), abs: false });
        assert_eq!(parse(&json!({"op":"seek","args":{"delta":30.0,"abs":true}})), Req::Seek { delta: Some(30.0), abs: true });
        assert_eq!(parse(&json!({"op":"repeat","args":{"on":false}})), Req::Repeat(false));
        assert_eq!(parse(&json!({"op":"like","args":{"liked":false}})), Req::Like { on: false, id: "".into() });
        assert_eq!(parse(&json!({"op":"propose","args":{"query":"x"}})), Req::Unknown("propose".into()));
        assert_eq!(parse(&json!({})), Req::Unknown("".into()));
    }

    #[test]
    fn seek_target_shifts_or_sets_and_clamps() {
        assert_eq!(seek_target(12_000, Some(10.0), false), Some(22_000));
        assert_eq!(seek_target(12_000, Some(-30.0), false), Some(0));
        assert_eq!(seek_target(12_000, Some(5.0), true), Some(5_000));
        assert_eq!(seek_target(12_000, Some(0.0), true), Some(0));
        assert_eq!(seek_target(12_000, None, true), None);
    }

    #[test]
    fn track_has_core_field_names() {
        assert_eq!(
            track(&sp("playing")),
            json!({"ID":"spotify:track:abc","Title":"Группа крови","Author":"Кино","Art":"https://i.scdn.co/x","Url":"https://open.spotify.com/track/abc"})
        );
        assert_eq!(link("spotify:user:x:collection"), "");
    }

    #[test]
    fn remote_reports_playing_and_paused() {
        let r = remote(Some(&sp("playing")), &View::default());
        assert_eq!(r["playing"], true);
        assert_eq!(r["active"], true);
        assert_eq!(r["paused"], false);
        assert_eq!(r["pos"], 12.5);
        // Без длины песни колонка вместо «осталось до конца» показывает часы (жалоба со Станции Миди).
        assert_eq!(r["dur"], 240.0);
        assert_eq!(remote(Some(&sp("paused")), &View { stopped: true, ..Default::default() })["dur"], 240.0);
        assert_eq!(r["cur"]["Title"], "Группа крови");
        assert_eq!(r["status"], "Играет «Группа крови» — Кино");
        let r = remote(Some(&sp("paused")), &View::default());
        assert_eq!((r["playing"].clone(), r["paused"].clone(), r["active"].clone()), (json!(false), json!(true), json!(true)));
        assert_eq!(r["status"], "На паузе «Группа крови» — Кино");
    }

    #[test]
    fn stopped_is_paused_but_active_and_starting_is_playing() {
        // Ядро опрашивает только активный источник: «неактивен» после stop — и оно не заметит,
        // что Soloist снова заиграл (позвали Алису, а музыку включили с телефона).
        let r = remote(Some(&sp("playing")), &View { stopped: true, ..Default::default() });
        assert_eq!((r["active"].clone(), r["playing"].clone(), r["paused"].clone()), (json!(true), json!(false), json!(true)));
        assert!(r["status"].as_str().unwrap().starts_with("На паузе"), "{r}");
        assert!(!r["cur"].is_null(), "{r}");
        let r = remote(None, &View::default());
        assert_eq!(r["active"], false);
        let r = remote(None, &View { stopped: true, starting: Some("«Кино»".into()), ..Default::default() });
        assert_eq!(r["playing"], true);
        assert_eq!(r["cur"]["Title"], "«Кино»");
    }

    #[test]
    fn repeat_track_is_reported() {
        let mut s = sp("playing");
        s.repeat = "track".into();
        assert_eq!(remote(Some(&s), &View::default())["repeat"], true);
        s.repeat = "context".into();
        assert_eq!(remote(Some(&s), &View::default())["repeat"], false);
    }

    #[test]
    fn repeated_track_is_the_next_one_too() {
        let next = [json!({"ID": "spotify:track:other"})];
        let shown = |s: &SpotState| snapshot(Some(s), &View::default(), None, &next)["next"][0]["ID"].clone();
        let mut s = sp("playing");
        assert_eq!(shown(&s), "spotify:track:other");
        s.repeat = "track".into();
        assert_eq!(shown(&s), "spotify:track:abc");
    }

    #[test]
    fn snapshot_fields() {
        let v = snapshot(Some(&sp("playing")), &View::default(), Some(&[]), &[]);
        assert_eq!(v["source"], "spotify");
        assert_eq!(v["source_name"], "Spotify");
        assert_eq!(v["playing"], true);
        assert_eq!(v["dur"], 240.0);
        assert_eq!(v["can_like"], true);
        assert_eq!(v["link"], "https://open.spotify.com/track/abc");
        assert_eq!(v["track"]["Author"], "Кино");
        let v = snapshot(None, &View::default(), Some(&[]), &[]);
        assert_eq!(v["playing"], false);
        assert_eq!(v["track"], Value::Null);
        assert_eq!(v["can_like"], false);
        assert_eq!(snapshot(Some(&sp("playing")), &View::default(), None, &[])["can_like"], false);
    }

    fn play(want: Want, q: &str) -> Option<Phrase> {
        Some(Phrase::Play { want, query: q.into() })
    }

    #[test]
    fn want_of_understands_just_music() {
        for q in [
            "музыка",
            "Музыку",
            "включи музыку",
            "включи-ка музыку",
            "включи ка музыку",
            "поставь-ка мне какую-нибудь музыку",
            "какую-нибудь музыку",
            "просто музыку",
            "поставь мне какую нибудь музыку",
            "что-нибудь",
            "музыку вперемешку",
        ] {
            assert_eq!(want_of(q), Want::Music, "{q}");
        }
        assert_eq!(want_of("любимая музыка"), Want::Liked);
        for q in ["музыка нас связала", "музыка для сна", "нам"] {
            assert_eq!(want_of(q), Want::Find(Kind::Any), "{q}");
        }
    }

    #[test]
    fn playlist_name_is_what_follows_the_word() {
        assert_eq!(playlist_name("плейлист рок").as_deref(), Some("рок"));
        assert_eq!(playlist_name("Мой плейлист рок").as_deref(), Some("рок"));
        assert_eq!(playlist_name("включи мой плейлист").as_deref(), Some(""));
        assert_eq!(playlist_name("включи-ка мой плейлист").as_deref(), Some(""));
        assert_eq!(playlist_name("Плейлист").as_deref(), Some(""));
        assert_eq!(playlist_name("рок"), None);
        assert_eq!(playlist_name("мой рок"), None);
        assert_eq!(playlist_name(""), None);
    }

    #[test]
    fn unmixed_drops_only_the_shuffle_words() {
        assert_eq!(unmixed("Кино вперемешку").as_deref(), Some("кино"));
        assert_eq!(unmixed("плейлист рок в случайном порядке").as_deref(), Some("плейлист рок"));
        assert_eq!(unmixed("Кино"), None);
    }

    #[test]
    fn phrase_my_playlist() {
        let play = |want, query: &str| Some(Phrase::Play { want, query: query.into() });
        assert_eq!(phrase("жалюзи включи мой плейлист в спотифай"), None);
        assert_eq!(phrase("включи мой плейлист рок в спотифай"), play(Want::Find(Kind::Playlist), "рок"));
        assert_eq!(phrase("включи музыку в спотифай"), play(Want::Music, ""));
        for open in ["включи спотифай", "включи мой спотифай", "включи ка спотифай", "запусти spotify пожалуйста", "давай включи мне спотифай"] {
            assert_eq!(phrase(open), Some(Phrase::Open), "{open}");
        }
        for other in ["спотифай", "мой спотифай", "выключи спотифай", "ты включил спотифай", "включи свет и спотифай", "включи спотифай на кухне", "не включи спотифай"] {
            assert_ne!(phrase(other), Some(Phrase::Open), "{other}");
        }
        assert_eq!(phrase("включи ка музыку в спотифай"), play(Want::Music, ""));
        assert_eq!(phrase("включи ка кино в спотифай"), play(Want::Find(Kind::Any), "кино"));
    }

    #[test]
    fn phrase_catches_service_in_any_case() {
        assert_eq!(phrase("включи кино в спотифай"), play(Want::Find(Kind::Any), "кино"));
        assert_eq!(phrase("включи кино в спотифае"), play(Want::Find(Kind::Any), "кино"));
        assert_eq!(phrase("поставь группу крови через спотифай"), play(Want::Find(Kind::Any), "группу крови"));
        assert_eq!(phrase("включи в spotify земфиру"), play(Want::Find(Kind::Any), "земфиру"));
        assert_eq!(phrase("кино на спотифае"), play(Want::Find(Kind::Any), "кино"));
    }

    #[test]
    fn phrase_liked_wave_playlist() {
        assert_eq!(phrase("включи мое любимое в спотифай"), play(Want::Liked, ""));
        assert_eq!(phrase("включи мои лайки в спотифае вперемешку"), play(Want::LikedShuffle, ""));
        assert_eq!(phrase("включи в спотифай любимое в случайном порядке"), play(Want::LikedShuffle, ""));
        assert_eq!(phrase("включи мою волну в спотифай"), play(Want::Wave, ""));
        assert_eq!(phrase("включи плейлист рок в спотифай"), play(Want::Find(Kind::Playlist), "рок"));
    }

    #[test]
    fn want_of_understands_liked_in_free_words() {
        assert_eq!(want_of("моё любимое"), Want::Liked);
        assert_eq!(want_of("Мое любимое"), Want::Liked);
        assert_eq!(want_of("мое любимое, мои любимые песни"), Want::Liked);
        assert_eq!(want_of("мои лайки"), Want::Liked);
        assert_eq!(want_of("любимые треки"), Want::Liked);
        assert_eq!(want_of("любимое вперемешку"), Want::LikedShuffle);
        assert_eq!(want_of("мои любимые в случайном порядке"), Want::LikedShuffle);
        assert_eq!(want_of("моя волна"), Want::Wave);
        assert_eq!(want_of("рекомендации"), Want::Wave);
    }

    #[test]
    fn want_of_finds_recommendations_in_long_model_queries() {
        // Модель сама дописывает настроение и глагол: так было в логе 19.12.
        assert_eq!(want_of("современная спокойная музыка из моих рекомендаций"), Want::Wave);
        assert_eq!(want_of("включи что-нибудь интересное из моих рекомендаций"), Want::Wave);
        assert_eq!(want_of("мои рекомендации"), Want::Wave);
        assert_eq!(want_of("включи мою волну"), Want::Wave);
        assert_eq!(want_of("что-нибудь по моей волне"), Want::Wave);
    }

    #[test]
    fn want_of_leaves_real_searches_alone() {
        assert_eq!(want_of("волна"), Want::Find(Kind::Any));
        assert_eq!(want_of("девятый вал волна"), Want::Find(Kind::Any));
        assert_eq!(want_of("кино"), Want::Find(Kind::Any));
        assert_eq!(want_of("песню моё любимое"), Want::Find(Kind::Any));
        assert_eq!(want_of("любимые песни кино"), Want::Find(Kind::Any));
        assert_eq!(want_of("мои песни"), Want::Find(Kind::Any));
        assert_eq!(want_of(""), Want::Find(Kind::Any));
    }

    #[test]
    fn phrase_only_shuffle_word_turns_shuffle_on() {
        assert_eq!(phrase("вперемешку с spotify"), Some(Phrase::Shuffle(true)));
        assert_eq!(phrase("включи в спотифай в случайном порядке"), Some(Phrase::Shuffle(true)));
    }

    #[test]
    fn phrase_takes_the_request_after_the_last_play_verb() {
        assert_eq!(phrase("сделай громкость шесть и включи мое любимое в спотифай"), play(Want::Liked, ""));
        assert_eq!(phrase("стоп и поставь кино в спотифай"), play(Want::Find(Kind::Any), "кино"));
    }

    #[test]
    fn phrase_search_drops_shuffle_words() {
        assert_eq!(phrase("включи кино вперемешку в спотифай"), play(Want::Find(Kind::Any), "кино"));
    }

    #[test]
    fn phrase_liked_in_free_words() {
        assert_eq!(phrase("включи мое любимое мои любимые песни в spotify"), play(Want::Liked, ""));
    }

    #[test]
    fn control_phrases() {
        assert_eq!(control("лайк"), Some(Control::Like(true)));
        assert_eq!(control("поставь лайк"), Some(Control::Like(true)));
        assert_eq!(control("добавь в любимые"), Some(Control::Like(true)));
        assert_eq!(control("убери лайк"), Some(Control::Like(false)));
        assert_eq!(control("дизлайк"), Some(Control::Like(false)));
        assert_eq!(control("что играет"), Some(Control::What));
        assert_eq!(control("что сейчас играет"), Some(Control::What));
        assert_eq!(control("что за песня"), Some(Control::What));
        assert_eq!(control("пауза"), Some(Control::Pause));
        assert_eq!(control("стоп"), Some(Control::Pause));
        for go in ["продолжи", "продолжай", "продолжай играть", "продолжи музыку", "продолжай музыку", "играй дальше"] {
            assert_eq!(control(go), Some(Control::Resume), "{go}");
        }
        assert_eq!(control("дальше"), Some(Control::Next));
        assert_eq!(control("следующий трек"), Some(Control::Next));
        assert_eq!(control("назад"), Some(Control::Prev));
        assert_eq!(control("предыдущая"), Some(Control::Prev));
        assert_eq!(control("что такое лайк"), None);
        assert_eq!(control("включи кино"), None);
    }

    /// Лог 25.12: вопрос «на чём играет» уходил в поиск и обрывал ответ Джарвиса.
    #[test]
    fn phrase_leaves_questions_to_the_assistant() {
        for q in [
            "сервис ты включил на ютубе или на спотифае",
            "ты включил jarvis где ты включил на spotify",
            "что играет на спотифае",
            "какая песня сейчас играет в спотифае",
            "почему ты не включил кино на спотифае",
            "это включено на спотифае",
            "ты можешь включить кино на спотифае",
        ] {
            assert_eq!(phrase(q), None, "{q}");
        }
    }

    #[test]
    fn phrase_with_a_play_verb_may_hold_question_words() {
        assert_eq!(phrase("включи где ты на спотифае"), play(Want::Find(Kind::Any), "где ты"));
        assert_eq!(phrase("ты включи кино на спотифае"), play(Want::Find(Kind::Any), "кино"));
        assert_eq!(phrase("найди где ты на спотифае"), play(Want::Find(Kind::Any), "где ты"));
    }

    #[test]
    fn phrase_ignores_other_text() {
        assert_eq!(phrase("включи кино"), None);
        assert_eq!(phrase("я просил на spotify"), None);
        assert!(phrase("я просил включи кино в спотифай").is_some());
        assert_eq!(phrase("включи в спотифай"), None);
        assert_eq!(phrase("какая погода в москве"), None);
        assert_eq!(phrase("спотифай"), None);
    }

    #[test]
    fn phrase_shuffle() {
        assert_eq!(phrase("перемешай"), Some(Phrase::Shuffle(true)));
        assert_eq!(phrase("включи перемешивание"), Some(Phrase::Shuffle(true)));
        assert_eq!(phrase("по порядку"), Some(Phrase::Shuffle(false)));
        assert_eq!(phrase("перемешай колоду"), None);
    }
}
