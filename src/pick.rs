//! Сверка запроса с результатами поиска Spotify (порт из форка).

use serde_json::Value;

const ACCEPT_SCORE: f32 = 0.6;
/// Сколько слов считаем строчкой из песни: без артиста и вместе с ним.
const LINE_WORDS: usize = 5;
const LINE_WORDS_WITH_ARTIST: usize = 3;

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
    "песню", "песня", "трек", "альбом", "группы", "группу", "исполнителя", "плейлист", "подкаст", "выпуск", "эпизод", "the",
];

/// «Песни Кино»: в поиске лишние, а в названии своего плейлиста («Мои треки») важны.
const SONG_WORDS: &[&str] = &["песни", "песен", "треки", "треков", "музыка", "музыку"];
/// После этих слов называют исполнителя.
const ARTIST_WORDS: &[&str] = &[
    "группа", "группы", "группу", "исполнитель", "исполнителя", "певец", "певца", "певица", "певицу", "певицы", "артист", "артиста",
];

/// После этого слова называют исполнителя: «группа», «певицу».
pub fn names_artist_next(word: &str) -> bool {
    ARTIST_WORDS.contains(&word)
}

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

/// Как слово звучит: «Скриптонит» и Skryptonite, «Макс» и Max, «Рианна» и Rihanna.
fn sound(s: &str) -> String {
    let t = translit(s).replace('x', "ks").replace("ck", "k").replace('w', "v").replace('y', "i");
    let mut out = String::with_capacity(t.len());
    let mut it = t.chars().peekable();
    while let Some(ch) = it.next() {
        let ch = match ch {
            // Немая «e» на конце слова: Billie, Skryptonite.
            'e' if it.peek().is_none_or(|n| *n == ' ') && out.ends_with(char::is_alphanumeric) => continue,
            'h' if !out.ends_with(['s', 'c', 'z', 'k']) => continue,
            'c' if it.peek() != Some(&'h') => 'k',
            c => c,
        };
        if !out.ends_with(ch) {
            out.push(ch);
        }
    }
    out
}

/// Имена звучат одинаково; в длинном прощаем одну букву.
fn sounds_same(a: &str, b: &str) -> bool {
    let (a, b) = (sound(a), sound(b));
    a == b || (a.chars().count() >= 6 && distance(&a, &b) <= 1)
}

/// Запрос — имя артиста целиком или его фамилия: «Меладзе» — это Valery Meladze, но «Время» — не «Время и Стекло».
fn names_whole_artist(words: &[String], name: &str) -> bool {
    let name = norm(name);
    let known = |w: &String| w.chars().count() >= 4 && name.split(' ').any(|n| sounds_same(w, n));
    let surname = || words.last().zip(name.split(' ').next_back()).is_some_and(|(w, n)| sounds_same(w, n));
    sounds_same(&words.join(" "), &name) || (words.iter().all(known) && surname())
}

fn query_words(query: &str) -> Vec<String> {
    norm(query).split(' ').filter(|w| !w.is_empty() && !STOP_WORDS.contains(w)).map(str::to_string).collect()
}

const ALBUM: &[&str] = &["альбом", "альбома", "album"];
/// Просят песню, а не альбом: «песню Старый альбом».
const ONE_SONG: &[&str] = &["песню", "песня", "трек"];
/// Слова вокруг названия: «весь альбом Ночь от Кино». Не в счёт, если в самом названии их нет.
const AROUND: &[&str] = &["от", "by", "весь", "целиком", "полностью"];
/// «Последний альбом Кино»: из найденных берём самый поздний.
const LATEST: &[&str] = &["последний", "новый", "свежий", "latest", "new", "last"];

/// «Альбом Группа крови», «Кино album»: что искать среди альбомов. Модель пишет это слово и по-английски.
pub fn album_name(query: &str) -> Option<String> {
    let said = norm(query);
    let (album, rest): (Vec<&str>, Vec<&str>) = said.split(' ').partition(|w| ALBUM.contains(w));
    let song = rest.iter().any(|w| ONE_SONG.contains(w));
    (!album.is_empty() && !song && rest.iter().any(|w| !w.is_empty())).then(|| rest.join(" "))
}

/// Слово об исполнителе, пусть и в другом падеже: «Моргенштерна».
fn of_artist(word: &String, artists: &str) -> bool {
    score(std::slice::from_ref(word), artists) > 0.0 || names_artist(word, artists)
}

/// Исполнитель назван целиком, но пишется иначе: «Леди Гага», «Арктик Манкис», «Рамштайн». Его уже нашёл Spotify,
/// поэтому прощаем больше, чем в обычном поиске.
fn is_artist(words: &[String], artists: &str) -> bool {
    let (said, name) = (sound(&words.join(" ")), sound(&norm(artists)));
    names_whole_artist(words, artists) || (said.chars().count() >= 8 && distance(&said, &name) <= 2)
}

/// Альбом, который назвали: «Моргенштерна Легендарная пыль». Одного исполнителя мало: иначе вместо альбома, которого нет,
/// включался бы другой его альбом. Назвали только исполнителя — подойдёт любой.
pub fn album(name: &str, search: &Value) -> Option<Pick> {
    let words = query_words(name);
    let fits = |a: &&Value| {
        let (title, artists) = (s(a, "/name"), artist_names(a));
        let in_title = |w: &String| score(std::slice::from_ref(w), title) > 0.0;
        let idle = |w: &String| [AROUND, LATEST, ARTIST_WORDS].iter().any(|list| list.contains(&w.as_str()));
        let words: Vec<String> = words.iter().filter(|w| !idle(w) || in_title(w)).cloned().collect();
        let named: Vec<String> = words.iter().filter(|w| !of_artist(w, &artists)).cloned().collect();
        // «На» и «в» есть в половине названий. Другое дело альбом «AM», который так и называется.
        let heard = named.iter().any(|w| in_title(w) && (w.chars().count() >= 3 || norm(title) == *w));
        !s(a, "/uri").is_empty()
            && !words.is_empty()
            && (named.is_empty()
                || is_artist(&words, &artists)
                || score(&named, title) >= ACCEPT_SCORE
                || (heard && score(&words, &format!("{title} {artists}")) >= ACCEPT_SCORE))
    };
    let mut found: Vec<&Value> = search.pointer("/albums/items")?.as_array()?.iter().filter(fits).collect();
    let said = |a: &Value, w: &String| score(std::slice::from_ref(w), s(a, "/name")) > 0.0;
    let mut only = |good: &dyn Fn(&Value) -> bool| {
        let any = found.iter().any(|a| good(a));
        if any {
            found.retain(|a| good(a));
        }
        any
    };
    // Назвали исполнителя: чужой альбом с тем же названием не нужен.
    only(&|a| words.iter().any(|w| of_artist(w, &artist_names(a))));
    // «Последний герой» — это название, если сказали его целиком, а «последний альбом Кино» — просьба.
    let latest: Vec<&String> = words.iter().filter(|w| LATEST.contains(&w.as_str())).collect();
    let whole = |a: &Value| norm(s(a, "/name")).split(' ').all(|t| words.iter().any(|w| score(std::slice::from_ref(w), t) > 0.0));
    let newest = !latest.is_empty() && !only(&|a| latest.iter().all(|w| said(a, w)) && whole(a));
    let by_date = || found.iter().filter(|a| s(a, "/album_type") != "single").max_by_key(|a| s(a, "/release_date"));
    // «Кино» — альбом-тёзка, а не другой; «Ночь» — не «Ночь (концерт)».
    let titled = || found.iter().filter(|a| words.iter().any(|w| said(a, w))).min_by_key(|a| norm(s(a, "/name")).split(' ').count());
    let a = if newest { by_date() } else { titled() }.or(found.first())?;
    Some(Pick { uri: s(a, "/uri").to_string(), label: format!("{} — {}", artist_names(a), s(a, "/name")) })
}

/// Песня, у которой «альбом» в самом названии: «Старый альбом», «Дембельский альбом Солдаты».
pub fn song_named_album(query: &str, search: &Value) -> Option<Pick> {
    let words = query_words(query);
    let asked = |t: &&Value| {
        let (title, artists) = (s(t, "/name"), artist_names(t));
        !s(t, "/uri").is_empty()
            && norm(title).split(' ').any(|w| ALBUM.contains(&w))
            && words.iter().all(|w| AROUND.contains(&w.as_str()) || score(std::slice::from_ref(w), title) > 0.0 || of_artist(w, &artists))
    };
    let t = search.pointer("/tracks/items")?.as_array()?.iter().find(asked)?;
    Some(Pick { uri: s(t, "/uri").to_string(), label: format!("{} — {}", artist_names(t), s(t, "/name")) })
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
    let tr_hay = sound(&plain);
    let tr_hits = words.iter().filter(|w| word_hit(&sound(w), &tr_hay)).count();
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

/// Расстояние Левенштейна: сколько букв отличается.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let cost = if x == *y { diag } else { diag + 1 };
            diag = row[j + 1];
            row[j + 1] = cost.min(diag + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// Слово запроса — имя артиста, возможно расслышанное с ошибкой: «Миладзе» и Meladze.
fn names_artist(word: &str, artists: &str) -> bool {
    let w = translit(word);
    let slips = match w.chars().count() {
        0..=4 => return false,
        5..=7 => 1,
        _ => 2,
    };
    translit(&norm(artists)).split(' ').any(|a| a.chars().count() >= 5 && distance(&w, a) <= slips)
}

/// Песню просят строчкой из текста. Spotify ищет и по тексту, но в ответе его нет, поэтому
/// названию верить нельзя: нужен артист из запроса или одна песня в выдаче дважды.
fn by_line(words: &[String], search: &Value) -> Option<Pick> {
    let tracks: Vec<&Value> = search.pointer("/tracks/items")?.as_array()?.iter().filter(|t| !s(t, "/uri").is_empty() && !s(t, "/name").is_empty()).collect();
    let named = tracks.iter().find(|t| {
        let artists = artist_names(t);
        let rest = words.iter().filter(|w| !names_artist(w, &artists)).count();
        rest < words.len() && rest >= LINE_WORDS_WITH_ARTIST
    });
    let found = named.or_else(|| {
        let top = tracks.first()?;
        let again = tracks[1..].iter().any(|t| norm(s(t, "/name")) == norm(s(top, "/name")));
        (words.len() >= LINE_WORDS && again).then_some(top)
    })?;
    Some(Pick { uri: s(found, "/uri").to_string(), label: format!("{} — {}", artist_names(found), s(found, "/name")) })
}

/// Сколько из найденных песен должны быть его, чтобы поверить похожему имени и чтобы поверить без имени.
const LEADER_SONGS: usize = 2;
const LEADER_SONGS_UNNAMED: usize = 3;

/// Запрос — артист, которого Spotify пишет иначе. Сам поиск его узнаёт: ставит первым и отдаёт
/// его песни. Чужой трек с этим словом в названии артиста не заменяет.
///
/// `band` — исполнителя назвали прямо («группа …»): хватит того, что его песен большинство. Песни, найденные
/// по самому слову «группа», не в счёт: на «группу Любэ» Spotify отдаёт «Группу крови».
fn leader(words: &[String], search: &Value, band: bool) -> Option<Pick> {
    let first = search.pointer("/artists/items")?.as_array()?.iter().find(|a| !a.is_null())?;
    let (uri, name) = (s(first, "/uri"), s(first, "/name"));
    if uri.is_empty() || name.is_empty() {
        return None;
    }
    let by_him = |t: &&Value| t.get("artists").and_then(Value::as_array).is_some_and(|a| a.iter().any(|x| s(x, "/name") == name));
    let tracks = search.pointer("/tracks/items")?.as_array()?;
    let off_topic = |t: &&Value| band && norm(s(t, "/name")).split(' ').any(|w| ARTIST_WORDS.contains(&w));
    let songs: Vec<&Value> = tracks.iter().filter(by_him).filter(|t| !off_topic(t)).collect();
    let named = names_whole_artist(words, name);
    // «Тупак» и 2Pac по буквам не сверить: верим поиску, если это не название песни и не «артист + что-то».
    let unnamed = || {
        if band {
            return songs.len() >= LEADER_SONGS_UNNAMED;
        }
        words.len() <= 2
            && songs.len() >= LEADER_SONGS_UNNAMED
            && tracks.first().is_some_and(|t| norm(s(t, "/name")) != words.join(" "))
            && !words.iter().any(|w| names_whole_artist(std::slice::from_ref(w), name))
            && !songs.iter().any(|t| score(words, s(t, "/name")) > 0.0)
    };
    ((named && songs.len() >= LEADER_SONGS) || unnamed()).then(|| Pick { uri: uri.to_string(), label: name.to_string() })
}

struct Cand {
    uri: String,
    label: String,
    hay: String,
    is_artist: bool,
    is_track: bool,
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
            out.push(Cand { uri: uri.to_string(), label, hay, is_artist, is_track: *sec == "tracks", name: name.to_string() });
        }
    }
    out
}

/// Сверка: берём первый результат Spotify, в котором узнаётся запрос (≥ 0.6 слов),
/// иначе пробуем узнать песню по строчке из текста.
pub fn pick(query: &str, kind: Kind, search: &Value) -> Option<Pick> {
    let mut words = query_words(query);
    if words.iter().any(|w| !SONG_WORDS.contains(&w.as_str())) {
        words.retain(|w| !SONG_WORDS.contains(&w.as_str()));
    }
    if words.is_empty() {
        return None;
    }
    if kind == Kind::Any {
        if let Some((a, t)) = requested_song(query) {
            return exact_song(search, a, t);
        }
        let q = norm(query);
        let mut names: Vec<_> = search
            .pointer("/artists/items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .chain(
                search
                    .pointer("/tracks/items")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .flat_map(|t| t["artists"].as_array().into_iter().flatten()),
            )
            .map(|a| norm(s(a, "/name")))
            .filter(|n| !n.is_empty())
            .collect();
        names.sort_by_key(|n| std::cmp::Reverse(n.len()));
        if !names.contains(&q) && album_name(query).is_none() {
            for artist in names {
                if let Some(t) = q.strip_prefix(&format!("{artist} ")) {
                    return exact_song(search, &artist, t);
                }
            }
        }
    }
    let cands = candidates(kind, search);
    let said: Vec<String> = norm(query).split(' ').map(str::to_string).collect();
    // Назвали исполнителя: песня с его именем в названии не подходит, если только вся просьба — не её название.
    if let Some(name) = artist_name(query).filter(|_| kind == Kind::Any) {
        return song_called(query, search, true).or_else(|| band(&name, search, false));
    }
    // Вся просьба — в названии песни: «Музыка нас связала».
    let whole = |c: &Cand| (c.is_track || c.is_artist) && score(&said, &c.hay) == 1.0;
    if said != words && cands.iter().any(whole) {
        let cands: Vec<Cand> = cands.into_iter().filter(whole).collect();
        return find(&said, kind, search, &cands);
    }
    let chosen = find(&words, kind, search, &cands)?;
    if kind == Kind::Any
        && chosen.uri.starts_with("spotify:artist:")
        && norm(query).starts_with(&format!("{} ", norm(&chosen.label)))
    {
        return None;
    }
    Some(chosen)
}

/// Песня, которая так и называется: «Группа крови», «включи группу крови». `known` — её поёт кто-то из
/// найденных исполнителей: иначе «группа Queen» включала бы чужую песню с этим названием.
pub fn song_called(query: &str, search: &Value, known: bool) -> Option<Pick> {
    let said: Vec<String> = norm(query).split(' ').map(str::to_string).collect();
    let artists = search.pointer("/artists/items").and_then(Value::as_array);
    let artists: Vec<&str> = artists.into_iter().flatten().map(|a| s(a, "/name")).collect();
    let titled = |t: &&Value| {
        let title = norm(s(t, "/name"));
        let title: Vec<&str> = title.split(' ').collect();
        title.len() == said.len() && title.iter().zip(&said).all(|(a, b)| same_word(a, b))
    };
    let sung = |t: &&Value| !known || t["artists"].as_array().is_some_and(|a| a.iter().any(|x| artists.contains(&s(x, "/name"))));
    let t = search.pointer("/tracks/items")?.as_array()?.iter().find(|t| !s(t, "/uri").is_empty() && titled(t) && sung(t))?;
    Some(Pick { uri: s(t, "/uri").to_string(), label: format!("{} — {}", artist_names(t), s(t, "/name")) })
}

/// Исполнитель, которого назвали прямо: «группа Мираж», «певица Земфира». `name` — имя без этого слова.
/// `loose` — прощать букву и в коротком имени: «Любэ» в Spotify — Lube.
pub fn band(name: &str, search: &Value, loose: bool) -> Option<Pick> {
    let words: Vec<String> = name.split(' ').map(str::to_string).collect();
    let artists: Vec<&Value> = search.pointer("/artists/items")?.as_array()?.iter().filter(|a| !s(a, "/uri").is_empty()).collect();
    let found = |fits: &dyn Fn(&str) -> bool| {
        let a = artists.iter().find(|a| fits(s(a, "/name")))?;
        Some(Pick { uri: s(a, "/uri").to_string(), label: s(a, "/name").to_string() })
    };
    let (heard, near) = (sound(name), |n: &str| sound(&norm(n)));
    let slip = |n: &str| loose && heard.chars().count() >= 4 && distance(&heard, &near(n)) <= 1;
    leader(&words, search, true).or_else(|| found(&|n| names_band(&words, n))).or_else(|| found(&slip))
}

/// «Павел Усанов (группа ЛЮБЭ)» — не группа Любэ, а «группа Ветер» — это Ветер.
fn names_band(words: &[String], name: &str) -> bool {
    let full = norm(name);
    let own: Vec<&str> = full.split(' ').filter(|w| !ARTIST_WORDS.contains(w)).collect();
    if own.len() == full.split(' ').count() { names_whole_artist(words, name) } else { sounds_same(&words.join(" "), &own.join(" ")) }
}

fn find(words: &[String], kind: Kind, search: &Value, cands: &[Cand]) -> Option<Pick> {
    let q_full = words.join(" ");
    if kind == Kind::Artist
        && let Some(c) = cands.iter().find(|c| names_whole_artist(words, &c.name))
    {
        return Some(Pick { uri: c.uri.clone(), label: c.label.clone() });
    }
    if kind == Kind::Any {
        if let Some(p) = leader(words, search, false) {
            return Some(p);
        }
        let q_tr = translit(&q_full);
        let exact = cands.iter().find(|c| {
            c.is_artist && {
                let n = norm(&c.name);
                n == q_full || translit(&n) == q_tr
            }
        });
        // Тёзка песни: группа «Группа крови» есть, но просят песню Кино.
        let song = cands.iter().find(|c| c.is_track && norm(&c.name) == q_full);
        let sings = |c: &Cand| cands.iter().any(|t| t.is_track && t.label.starts_with(&c.name));
        if let Some(c) = exact.map(|a| if sings(a) { a } else { song.unwrap_or(a) }) {
            return Some(Pick { uri: c.uri.clone(), label: c.label.clone() });
        }
    }
    // «Скриптонит 104» — два артиста: подборка с ними лучше одного их трека.
    let titled = |c: &&Cand| score(words, &c.name) > 0.0;
    let fits = |c: &&Cand| score(words, &c.hay) >= ACCEPT_SCORE;
    cands
        .iter()
        .find(|c| fits(c) && titled(c))
        .or_else(|| cands.iter().find(fits))
        .map(|c| Pick { uri: c.uri.clone(), label: c.label.clone() })
        .or_else(|| matches!(kind, Kind::Any | Kind::Track).then(|| by_line(words, search)).flatten())
}

#[cfg(test)]
fn fixture(name: &str) -> Value {
    let text = match name {
        "search_kino.json" => include_str!("../tests/fixtures/search_kino.json"),
        "search_obzor.json" => include_str!("../tests/fixtures/search_obzor.json"),
        "search_podcast.json" => include_str!("../tests/fixtures/search_podcast.json"),
        "search_line_artist.json" => include_str!("../tests/fixtures/search_line_artist.json"),
        "search_line.json" => include_str!("../tests/fixtures/search_line.json"),
        "search_artists.json" => include_str!("../tests/fixtures/search_artists.json"),
        "search_recipe.json" => include_str!("../tests/fixtures/search_recipe.json"),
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
        assert_eq!(own("мои треки", &[serde_json::json!({"Title": "Мои треки Shazam"})]).map(|p| s(p, "/Title")), Some("Мои треки Shazam"));
    }

    /// Ответ Spotify на поиск альбомов: исполнитель, название, год.
    fn albums(list: &[(&str, &str, &str)]) -> Value {
        let items: Vec<Value> = list.iter().map(|(artist, name, year)| {
            serde_json::json!({"uri": format!("spotify:album:{name}"), "name": name, "artists": [{"name": artist}], "release_date": year, "album_type": if *name == "Сингл" { "single" } else { "album" }})
        }).collect();
        serde_json::json!({"albums": {"items": items}})
    }

    /// Живая проверка 02.01: «альбом Моргенштерна Червячки». Такого нет, и другой его альбом вместо него не нужен.
    #[test]
    fn missing_album_is_not_replaced_by_another_one() {
        let search = albums(&[("MORGENSHTERN", "ЛЕГЕНДАРНАЯ ПЫЛЬ", "2020"), ("Michael Jackson", "Thriller", "1982"), ("Кино", "На заре", "1990"), ("Кино", "Ночь", "1986"), ("Lady Gaga", "MAYHEM", "2025")]);
        for missing in ["моргенштерна червячки", "morgenshtern червячки", "michael jackson червячки", "кино червячки", "кино на луне", "весь альбом червячки от кино", "леди гага червячки", "червячки"] {
            assert_eq!(album(missing, &search), None, "{missing}");
        }
    }

    /// А те, что есть, находятся и с лишним словом, и с именем, написанным по-русски.
    #[test]
    fn existing_album_is_found_however_it_is_asked() {
        for (said, artist, title) in [
            ("моргенштерна легендарная пыль", "MORGENSHTERN", "ЛЕГЕНДАРНАЯ ПЫЛЬ"), ("michael jackson thriller", "Michael Jackson", "Thriller"),
            ("thriller by michael jackson", "Michael Jackson", "Thriller"), ("группа крови", "Кино", "Группа крови"), ("группа крови группы кино", "Кино", "Группа крови"),
            ("ночь от кино", "Кино", "Ночь"), ("весь ночь кино", "Кино", "Ночь"), ("кино ночь целиком", "Кино", "Ночь"),
            ("леди гага mayhem", "Lady Gaga", "MAYHEM"), ("дафт панк discovery", "Daft Punk", "Discovery"), ("арктик манкис am", "Arctic Monkeys", "AM"),
            ("депеш мод violator", "Depeche Mode", "Violator"), ("пост мэлоун austin", "Post Malone", "AUSTIN"),
            // Назвали только исполнителя.
            ("моргенштерна", "MORGENSHTERN", "ЛЕГЕНДАРНАЯ ПЫЛЬ"), ("леди гага", "Lady Gaga", "MAYHEM"), ("билли айлиш", "Billie Eilish", "HIT ME HARD AND SOFT"),
            ("дафт панк", "Daft Punk", "Discovery"), ("арктик манкис", "Arctic Monkeys", "AM"), ("рамштайн", "Rammstein", "Mutter"),
            ("певицы земфира", "Zemfira", "Вендетта"), ("группа сплин", "Сплин", "Гранатовый альбом"),
        ] {
            let found = album(said, &albums(&[(artist, title, "2000")]));
            assert_eq!(found.map(|p| p.label), Some(format!("{artist} — {title}")), "{said}");
        }
        let kino = albums(&[("Кино", "Группа крови", "1988-01-01"), ("Кино", "Сингл", "2022-05-01"), ("Кино", "Кино", "1990-12-01"), ("Кино", "Ночь", "1986")]);
        let named = |q: &str| album(q, &kino).map(|p| p.uri);
        assert_eq!(named("кино").as_deref(), Some("spotify:album:Кино"), "тёзка группы");
        assert_eq!(named("последний кино").as_deref(), Some("spotify:album:Кино"), "самый поздний, но не сингл");
        assert_eq!(named("новый ночь кино").as_deref(), Some("spotify:album:Ночь"));
    }

    /// Альбом из живой проверки 02.01. «Последний» здесь — часть названия, а не просьба о самом новом.
    #[test]
    fn last_hero_is_a_title_and_not_the_latest_album() {
        let search = albums(&[("Другие", "Последний герой", "2021"), ("Kino", "Последний герой (Tribute)", "2020"), ("Kino", "Последний герой", "1989"), ("Kino", "Ночь", "1986")]);
        let found = |q: &str| album(q, &search).map(|p| p.label);
        for said in ["кино последний герой", "последний герой от кино", "kino последний герой"] {
            assert_eq!(found(said).as_deref(), Some("Kino — Последний герой"), "{said}");
        }
        assert_eq!(found("последний герой").as_deref(), Some("Другие — Последний герой"), "без исполнителя верим порядку Spotify");
        assert_eq!(found("последний кино").as_deref(), Some("Kino — Последний герой (Tribute)"), "самый поздний у Кино");
        let world = albums(&[("Trivium", "Brave New World", "2023"), ("Iron Maiden", "Brave New World", "2000"), ("Iron Maiden", "Senjutsu", "2021")]);
        assert_eq!(album("iron maiden brave new world", &world).map(|p| p.label).as_deref(), Some("Iron Maiden — Brave New World"));
        assert_eq!(album("iron maiden latest", &world).map(|p| p.label).as_deref(), Some("Iron Maiden — Senjutsu"));
    }

    #[test]
    fn song_may_be_called_an_album() {
        let search = found(&[("Небо", "Другие"), ("Дембельский альбом", "Солдаты")]);
        for asked in ["дембельский альбом", "дембельский альбом солдаты", "дембельский альбом группы солдаты"] {
            assert_eq!(song_named_album(asked, &search).map(|p| p.uri).as_deref(), Some("spotify:track:Дембельский альбом"), "{asked}");
        }
        for other in ["альбом небо", "альбом солдаты небо", "гранатовый альбом"] {
            assert_eq!(song_named_album(other, &search), None, "{other}");
        }
        assert_eq!((album_name("песню старый альбом"), album_name("кино album")), (None, Some("кино".to_string())));
    }

    fn found(names: &[(&str, &str)]) -> Value {
        let items: Vec<Value> = names.iter().map(|(name, artist)| {
            serde_json::json!({"uri": format!("spotify:track:{name}"), "name": name, "artists": [{"name": artist}]})
        }).collect();
        serde_json::json!({"tracks": {"items": items}, "artists": {"items": [{"uri": "spotify:artist:a", "name": "Alisa"}]}})
    }

    #[test]
    fn word_band_is_not_part_of_the_name() {
        // Песня «Алиса» есть и у других, но просят группу.
        let v = found(&[("Алиса", "Секрет"), ("Небо славян", "Alisa")]);
        for q in ["группа Алиса", "группу Алиса", "группы Алиса", "песни группы Алиса", "исполнитель Алиса"] {
            assert_eq!(pick(q, Kind::Any, &v).unwrap().uri, "spotify:artist:a", "{q}");
        }
        assert_eq!(pick("группа Мираж", Kind::Any, &found(&[("Мираж", "Другие")])), None, "ищем среди исполнителей");
        assert_eq!(artist_name("песни группы Алиса").as_deref(), Some("алиса"));
        assert_eq!(artist_name("Певица Земфира").as_deref(), Some("земфира"));
        assert_eq!(artist_name("группа"), None);
        assert_eq!(artist_name("песни кино"), None);
        assert_eq!(artist_name("кино"), None);
    }

    /// Ответы Spotify от 28.12.2026: «группу Кино» включало «Я слушал группу КИНО», «группа Ленинград» — «Группу крови».
    #[test]
    fn band_is_an_artist_unless_the_song_is_called_so() {
        let all: Value = serde_json::from_str(include_str!("../tests/fixtures/search_bands.json")).unwrap();
        let got = |q: &str| pick(q, Kind::Any, &all[q]).map(|p| format!("{} {}", p.uri.split(':').nth(1).unwrap(), p.label));
        for (q, want) in [
            ("группа алиса", "Alisa"), ("группу кино", "Kino"), ("группа кино", "Kino"),
            ("группу ленинград", "Leningrad"), ("группа ленинград", "Leningrad"), ("группу король и шут", "Korol i Shut"),
            ("певицу земфиру", "Zemfira"), ("группа ддт", "ДДТ"), ("группу звери", "Zveri"),
            ("исполнителя макс корж", "Max Korzh"), ("группа сплин", "Splean"), ("группа земляне", "Zemlyane"),
        ] {
            assert_eq!(got(q), Some(format!("artist {want}")), "{q}");
        }
        for q in ["группа крови", "группу крови"] {
            assert_eq!(got(q).as_deref(), Some("track Kino — Группа крови"), "{q}");
        }
        assert_eq!(song_called("группа Queen", &all["группа Queen"], false).unwrap().label, "ZaraZa — Группа Queen", "если группы нет совсем");
        // Самих групп в общем поиске нет: дальше ищем среди исполнителей.
        for q in ["группа любэ", "группу любэ", "группа Queen", "группу мираж", "группу агата кристи"] {
            assert_eq!(got(q), None, "{q}");
        }
        let by_name = |name: &str, answer: &str, loose| band(name, &all[answer], loose).map(|p| p.label);
        assert_eq!(by_name("мираж", "мираж", false).as_deref(), Some("Mirage"), "есть и песня «мираж», но просят группу");
        assert_eq!(by_name("агата кристи", "агата кристи", false).as_deref(), Some("Agatha Christie"));
        assert_eq!(by_name("любэ", "любэ", false), None);
        assert_eq!(by_name("любэ", "любэ, исполнители", true).as_deref(), Some("Lube"));
    }

    #[test]
    fn whole_title_wins_over_a_part_of_it() {
        let v = found(&[("Нас связала", "Другие"), ("Музыка нас связала", "Мираж")]);
        assert_eq!(pick("музыка нас связала", Kind::Any, &v).unwrap().uri, "spotify:track:Музыка нас связала");
        let v = found(&[("Небо славян", "Alisa")]);
        assert_eq!(pick("песни небо славян", Kind::Any, &v).unwrap().uri, "spotify:track:Небо славян");
    }

    #[test] fn pick_artist_for_band_name() { let v = fixture("search_kino.json"); assert!(pick("кино", Kind::Any, &v).unwrap().uri.starts_with("spotify:artist:")); }
    #[test] fn pick_rejects_video_like_query() { let v = fixture("search_obzor.json"); assert!(pick("обзор айфона 17", Kind::Any, &v).is_none()); }
    #[test] fn pick_podcast_show() { let v = fixture("search_podcast.json"); assert!(pick("Lex Fridman Podcast", Kind::Podcast, &v).unwrap().uri.starts_with("spotify:show:")); }
    /// Лог 25.12: песню просят строчкой из текста, артист распознан с опечаткой.
    #[test] fn pick_song_by_line_and_misheard_artist() {
        let v = fixture("search_line_artist.json");
        let p = pick("Миладзе Откуда ты на мою голову взялась", Kind::Any, &v).unwrap();
        assert_eq!(p.label, "Valery Meladze, Вахтанг — Свет уходящего солнца");
        assert!(p.uri.starts_with("spotify:track:"));
    }
    #[test] fn pick_song_by_line_alone() {
        let v = fixture("search_line.json");
        let p = pick("Откуда ты на мою голову взялась", Kind::Any, &v).unwrap();
        assert_eq!(p.label, "Valery Meladze, Вахтанг — Свет уходящего солнца");
    }
    #[test] fn pick_line_needs_enough_words() {
        let v = fixture("search_line_artist.json");
        assert!(pick("Миладзе новый клип", Kind::Any, &v).is_none());
        assert!(pick("рецепт борща с говядиной", Kind::Any, &fixture("search_recipe.json")).is_none());
    }
    #[test] fn pick_line_is_only_for_songs() {
        assert!(pick("Миладзе Откуда ты на мою голову взялась", Kind::Album, &fixture("search_line_artist.json")).is_none());
    }
    /// Лог 25.12: «включи Скриптонита» включало чужой ремикс с этим словом в названии,
    /// потому что в Spotify артист записан латиницей: Skryptonite.
    #[test] fn pick_artist_spelled_differently() {
        let v = fixture("search_artists.json");
        for (q, name) in [
            ("Скриптонит", "Skryptonite"), ("Рианна", "Rihanna"), ("Металлика", "Metallica"), ("Макс Корж", "Max Korzh"),
            ("Меладзе", "Valery Meladze"), ("Билли Айлиш", "Billie Eilish"), ("Тупак", "2Pac"), ("Оксимирон", "Oxxxymiron"), ("Баста", "Basta"),
        ] {
            let p = pick(q, Kind::Any, &v[q]).unwrap_or_else(|| panic!("{q}"));
            assert_eq!(p.label, name, "{q}");
            assert!(p.uri.starts_with("spotify:artist:"), "{q}");
        }
        assert_eq!(pick("Скриптонит", Kind::Artist, &v["Скриптонит"]).unwrap().label, "Skryptonite");
    }
    #[test] fn pick_two_artists_prefer_a_collection() {
        let v = fixture("search_artists.json");
        assert!(pick("Скриптонит 104", Kind::Any, &v["Скриптонит 104"]).unwrap().uri.starts_with("spotify:playlist:"));
    }
    #[test] fn pick_song_stays_a_song() {
        let v = fixture("search_artists.json");
        for (q, label) in [
            ("Скриптонит Это любовь", "Skryptonite — Это любовь"), ("Скриптонит Цепи", "Skryptonite, 104 — Цепи"),
            ("Пачка сигарет", "Kino — Пачка сигарет"), ("Группа крови", "Kino — Группа крови"), ("Криптонит", "Ksenia Buzina — Криптонит"),
            ("Время", "Max Korzh — Время"),
        ] {
            assert_eq!(pick(q, Kind::Any, &v[q]).unwrap().label, label, "{q}");
        }
    }
    #[test] fn pick_skips_nulls() { let v = serde_json::json!({"tracks":{"items":[null]}}); assert!(pick("что угодно", Kind::Any, &v).is_none()); }
}

pub fn requested_song(q: &str) -> Option<(&str, &str)> {
    let q = q.trim();
    let bare = ["трек ", "песню ", "песня "]
        .iter()
        .find_map(|p| q.strip_prefix(p))
        .unwrap_or(q);
    for sep in [" — ", " – ", " - "] {
        if let Some((a, t)) = bare.split_once(sep)
            && !norm(a).is_empty()
            && !norm(t).is_empty()
        {
            return Some((a.trim(), t.trim()));
        }
    }
    if bare != q && !norm(bare).is_empty() {
        return Some(("", bare));
    }
    None
}

pub fn exact_song(search: &Value, artist: &str, title: &str) -> Option<Pick> {
    let (a, t) = (norm(artist), norm(title));
    search.pointer("/tracks/items")?.as_array()?.iter().find_map(|it| {
        let uri = s(it, "/uri");
        let name = s(it, "/name");
        if !uri.starts_with("spotify:track:") || it["is_playable"] == false || norm(name) != t {
            return None;
        }
        let names = artist_names(it);
        if !a.is_empty() && norm(&names) != a && !it["artists"].as_array()?.iter().any(|v| norm(s(v, "/name")) == a) {
            return None;
        }
        Some(Pick {
            uri: uri.into(),
            label: format!("{names} — {name}"),
        })
    })
}

#[test]
fn precise_songs() {
    let v = serde_json::json!({"artists":{"items":[{"name":"DemoBand","uri":"spotify:artist:a"}]},
        "tracks":{"items":[
        {"name":"TestSong","uri":"spotify:track:s","artists":[{"name":"DemoBand"}]},
        {"name":"DemoBand","uri":"spotify:track:c","artists":[{"name":"Cover"}]},
        {"name":"DemoBand (Live)","uri":"spotify:track:l","artists":[{"name":"DemoBand"}]},
        {"name":"DemoBand","uri":"spotify:track:r","artists":[{"name":"DemoBand"}]}]}});
    assert_eq!(requested_song("DemoBand — DemoBand"), Some(("DemoBand", "DemoBand")));
    assert_eq!(exact_song(&v, "demoband", "DemoBand").unwrap().uri, "spotify:track:r");
    assert!(exact_song(&v, "DemoBand", "Нет такой").is_none());
    assert_eq!(requested_song("Sample 123"), None);
    assert_eq!(pick("DemoBand DemoBand", Kind::Any, &v).unwrap().uri, "spotify:track:r");
    assert_eq!(pick("DemoBand", Kind::Any, &v).unwrap().uri, "spotify:artist:a");
    assert!(pick("DemoBand Нет такой", Kind::Any, &v).is_none());
}
