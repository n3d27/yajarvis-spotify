//! Свет в такт музыке. Белый эквалайзер на кольце рисует мост Soloist: он включён сразу, яркость одна, и ночной режим
//! YaJarvis ему не указ. Ещё мост вспыхивает зелёным на «дальше», «назад» и запуск. Выключатели у моста свои: слово в
//! `data/requests/led`, а что стоит сейчас, видно в `led_state` и `led_fx_state`. Переустановка Soloist их сбрасывает,
//! поэтому смотрим за ними всё время.
//!
//! На Миди и Лайт 2 кольцо под музыку ведёт сам YaJarvis. Вдвоём они мигали бы вразнобой, и мост там молчит.

use jarvis_plugin_sdk::Value;
use serde_json::Map;
use std::path::Path;
use std::time::{Duration, Instant};

/// Когда кольцу гореть.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Light {
    #[default]
    Always,
    /// С такой-то минуты суток по такую-то.
    Day(u32, u32),
    Never,
}

/// Пометка в папке плагина: свет погашен по его настройке. В ней выключатели, которые он трогал: их он вернёт при удалении.
/// Без пометки свет выключил хозяин, и сам плагин его не зажжёт.
const OURS: &str = "light-off";
/// Выключатели моста: эквалайзер и зелёные вспышки. Файл состояния, слова «погасить» и «зажечь».
const LAMPS: [(&str, &str, &str); 2] = [("led_state", "off\n", "on\n"), ("led_fx_state", "f0\n", "f1\n")];
/// Старый мост про вспышки не знает и просьбу забывает: повторяем редко.
const ASK_AGAIN: Duration = Duration::from_secs(600);

impl Light {
    pub fn parse(settings: &Map<String, Value>) -> Self {
        let text = |key: &str| settings.get(key).and_then(Value::as_str).unwrap_or_default();
        match text("light") {
            "Только днём" => Self::Day(minute(text("light_from")).unwrap_or(8 * 60), minute(text("light_to")).unwrap_or(23 * 60)),
            "Никогда" => Self::Never,
            _ => Self::Always,
        }
    }

    /// Гореть ли в эту минуту суток. Сколько времени, неизвестно — горит.
    fn lit(self, now: Option<u32>) -> bool {
        match (self, now) {
            (Self::Never, _) => false,
            (Self::Day(from, to), Some(now)) if from < to => (from..to).contains(&now),
            (Self::Day(from, to), Some(now)) if from > to => now >= from || now < to,
            _ => true,
        }
    }
}

/// Горит ли: пока мост ничего не записал, горит.
fn burns(requests: &Path, lamp: &str) -> bool {
    std::fs::read_to_string(requests.join(lamp)).map_or(true, |s| s.trim() != "off")
}

/// Просьба мосту: через соседний файл, чтобы он не прочитал половину слова.
fn ask(requests: &Path, word: &str) -> bool {
    let draft = requests.join("led.new");
    std::fs::write(&draft, word).and_then(|()| std::fs::rename(&draft, requests.join("led"))).is_ok()
}

/// Следит за выключателями моста и помнит, о чём уже просил.
#[derive(Default)]
pub struct Keeper {
    asked: [Option<(bool, Instant)>; LAMPS.len()],
}

impl Keeper {
    /// Ставит выключатели, как просят настройки. `soloist` — его папка, `data` — папка плагина, `taken` — кольцо занято
    /// YaJarvis, `now` — минута суток. Файл просьбы у моста один, поэтому за раз уходит одно слово: `true` — ушло.
    pub fn keep(&mut self, light: Light, soloist: &Path, data: &Path, taken: bool, now: Option<u32>) -> bool {
        let (requests, mark) = (soloist.join("data/requests"), data.join(OURS));
        if !requests.is_dir() {
            return false;
        }
        let want = !taken && light.lit(now);
        let ours = std::fs::read_to_string(&mark).ok();
        if want && ours.is_none() && !matches!(light, Light::Day(..)) {
            return false;
        }
        // Пометка нужна, даже если свет уже не горит: «Всегда» после «Никогда» должно его зажечь.
        let mut ours = ours.unwrap_or_else(|| {
            let _ = if want { Ok(()) } else { std::fs::write(&mark, "") };
            String::new()
        });
        // Мост ещё не прочитал прошлую просьбу.
        if requests.join("led").exists() {
            return false;
        }
        for ((lamp, off, on), asked) in LAMPS.iter().zip(&mut self.asked) {
            if burns(&requests, lamp) == want {
                *asked = None;
                continue;
            }
            if asked.is_some_and(|(word, at)| word == want && at.elapsed() < ASK_AGAIN) {
                continue;
            }
            if !ask(&requests, if want { on } else { off }) {
                return false;
            }
            *asked = Some((want, Instant::now()));
            if !want && !ours.lines().any(|l| l == *lamp) {
                ours += &format!("{lamp}\n");
                let _ = std::fs::write(&mark, ours);
            }
            return true;
        }
        if want && LAMPS.iter().all(|(lamp, ..)| burns(&requests, lamp)) {
            let _ = std::fs::remove_file(&mark);
        }
        false
    }
}

/// Плагин удаляют: зажигает то, что он погасил. По слову за раз; `false` — возвращать больше нечего.
pub fn give_back(soloist: &Path, data: &Path) -> bool {
    let (requests, mark) = (soloist.join("data/requests"), data.join(OURS));
    let Ok(ours) = std::fs::read_to_string(&mark) else { return false };
    if requests.join("led").exists() {
        return true;
    }
    let Some((lamp, _, on)) = LAMPS.iter().find(|(lamp, ..)| ours.lines().any(|l| l == *lamp)) else { return false };
    let rest: String = ours.lines().filter(|l| l != lamp).map(|l| format!("{l}\n")).collect();
    (burns(&requests, lamp) || ask(&requests, on)) && std::fs::write(&mark, rest).is_ok()
}

/// Кольцо под музыку рисует YaJarvis. На Лайт 2 он видит только ту музыку, что идёт через него самого.
pub fn led_by_yajarvis(root: &str, through_core: bool) -> bool {
    let ring = |led: &str| Path::new(&format!("{root}/sys/class/leds/{led}")).exists();
    ring("cucumber:red:ring0") || (through_core && ring("plum:red:ring1"))
}

/// «08:30» в минуты суток.
fn minute(text: &str) -> Option<u32> {
    let (h, m) = text.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// Который час по поясу из YaJarvis, в минутах суток. `utc` — секунды Unix. Поясов в прошивке нет, а библиотека с ними
/// заняла бы на колонке ещё полмегабайта, поэтому здесь те, что предлагает панель, и соседние.
pub fn local(zone: &str, utc: i64) -> Option<u32> {
    let (hours, summer) = match zone {
        "UTC" | "Etc/UTC" => (0, false),
        "Europe/London" | "Europe/Dublin" | "Europe/Lisbon" => (0, true),
        "Europe/Berlin" | "Europe/Warsaw" | "Europe/Paris" | "Europe/Madrid" | "Europe/Rome" | "Europe/Prague" | "Europe/Vienna"
        | "Europe/Amsterdam" | "Europe/Brussels" | "Europe/Zurich" | "Europe/Budapest" | "Europe/Bratislava" | "Europe/Ljubljana"
        | "Europe/Zagreb" | "Europe/Belgrade" | "Europe/Podgorica" | "Europe/Copenhagen" | "Europe/Stockholm" | "Europe/Oslo" => (1, true),
        "Europe/Kyiv" | "Europe/Kiev" | "Europe/Riga" | "Europe/Vilnius" | "Europe/Tallinn" | "Europe/Helsinki" | "Europe/Athens"
        | "Europe/Sofia" | "Europe/Bucharest" | "Europe/Chisinau" | "Asia/Nicosia" => (2, true),
        "Europe/Kaliningrad" => (2, false),
        "Europe/Moscow" | "Europe/Minsk" | "Europe/Simferopol" | "Europe/Kirov" | "Europe/Volgograd" | "Europe/Istanbul" => (3, false),
        "Europe/Samara" | "Europe/Saratov" | "Europe/Ulyanovsk" | "Europe/Astrakhan" | "Asia/Tbilisi" | "Asia/Yerevan" | "Asia/Baku"
        | "Asia/Dubai" => (4, false),
        "Asia/Yekaterinburg" | "Asia/Almaty" | "Asia/Qostanay" | "Asia/Aqtobe" | "Asia/Aqtau" | "Asia/Atyrau" | "Asia/Oral"
        | "Asia/Qyzylorda" | "Asia/Tashkent" | "Asia/Samarkand" | "Asia/Dushanbe" | "Asia/Ashgabat" => (5, false),
        "Asia/Omsk" | "Asia/Bishkek" => (6, false),
        "Asia/Novosibirsk" | "Asia/Krasnoyarsk" | "Asia/Barnaul" | "Asia/Tomsk" | "Asia/Novokuznetsk" | "Asia/Bangkok" => (7, false),
        "Asia/Irkutsk" => (8, false),
        "Asia/Yakutsk" | "Asia/Chita" => (9, false),
        "Asia/Vladivostok" => (10, false),
        "Asia/Magadan" | "Asia/Sakhalin" => (11, false),
        "Asia/Kamchatka" | "Asia/Anadyr" => (12, false),
        _ => return None,
    };
    let hours = hours + i64::from(summer && is_summer(utc));
    Some(((utc + hours * 3600).rem_euclid(86_400) / 60) as u32)
}

/// Летнее время в Европе: с последнего воскресенья марта по последнее воскресенье октября, перевод в 01:00 UTC.
fn is_summer(utc: i64) -> bool {
    let days = utc.div_euclid(86_400);
    // Год и номер дня в нём, григорианский календарь.
    let era = days + 719_468;
    let doe = era.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    // Год здесь начинается 1 марта: 31 марта — день 30, 31 октября — день 244.
    let begins = days - doy;
    let last_sunday = |day: i64| {
        let date = begins + day;
        // 1 января 1970 года — четверг.
        (date - (date + 4).rem_euclid(7)) * 86_400 + 3600
    };
    (last_sunday(30)..last_sunday(244)).contains(&utc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn light(settings: Value) -> Light {
        Light::parse(settings.as_object().unwrap())
    }

    #[test]
    fn hours_come_from_settings() {
        assert_eq!(light(json!({})), Light::Always);
        assert_eq!(light(json!({"light": "Никогда"})), Light::Never);
        assert_eq!(light(json!({"light": "Только днём"})), Light::Day(480, 1380));
        let late = light(json!({"light": "Только днём", "light_from": "10:30", "light_to": "01:00"}));
        assert_eq!(late, Light::Day(630, 60));
        assert!(late.lit(Some(0)) && late.lit(Some(1439)) && !late.lit(Some(60)) && !late.lit(Some(629)));
        let day = Light::Day(480, 1380);
        assert!(day.lit(Some(480)) && !day.lit(Some(1380)) && !day.lit(Some(479)) && day.lit(None));
        assert!(Light::Day(600, 600).lit(Some(5)), "одинаковые часы — весь день");
    }

    #[test]
    fn clock_follows_the_zone() {
        // 1 января 2027, 19:18 UTC.
        let winter = 1_798_831_080;
        for (zone, clock) in [("UTC", "19:18"), ("Europe/Moscow", "22:18"), ("Europe/Kaliningrad", "21:18"), ("Asia/Vladivostok", "05:18"), ("Europe/Kyiv", "21:18"), ("Europe/Berlin", "20:18"), ("Europe/London", "19:18")] {
            assert_eq!(local(zone, winter), minute(clock), "{zone}");
        }
        assert_eq!(local("Mars/Olympus", winter), None);
        // Перевод часов: 28 марта и 31 октября 2027, 01:00 UTC.
        let (spring, autumn) = (1_806_195_600, 1_824_944_400);
        assert_eq!((local("Europe/Berlin", spring - 60), local("Europe/Berlin", spring)), (minute("01:59"), minute("03:00")));
        assert_eq!((local("Europe/Berlin", autumn - 60), local("Europe/Berlin", autumn)), (minute("02:59"), minute("02:00")));
        assert_eq!(local("Europe/Moscow", spring), minute("04:00"), "в Москве летнего времени нет");
    }

    /// Все пояса, которые предлагает панель YaJarvis 0.11.9.
    #[test]
    fn every_zone_of_the_panel_is_known() {
        for zone in ["Europe/Kaliningrad", "Europe/Moscow", "Europe/Minsk", "Europe/Kyiv", "Europe/Samara", "Asia/Yekaterinburg", "Asia/Almaty", "Asia/Omsk", "Asia/Novosibirsk", "Asia/Krasnoyarsk", "Asia/Irkutsk", "Asia/Yakutsk", "Asia/Vladivostok", "Asia/Magadan", "Asia/Kamchatka", "Europe/Berlin", "Europe/London", "UTC"] {
            assert!(local(zone, 0).is_some(), "{zone}");
        }
    }

    /// Папки Soloist и плагина, и мост, который читает просьбу и запоминает её.
    struct Rig(PathBuf, Keeper);

    impl Rig {
        fn new(tag: &str) -> Rig {
            let dir = std::env::temp_dir().join(format!("spotify-light-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("solo/data/requests")).unwrap();
            std::fs::create_dir_all(dir.join("data")).unwrap();
            Rig(dir, Keeper::default())
        }
        /// Мост читает просьбу, если она есть.
        fn bridge(&self) -> Option<String> {
            let requests = self.0.join("solo/data/requests");
            let word = std::fs::read_to_string(requests.join("led")).ok()?;
            std::fs::remove_file(requests.join("led")).unwrap();
            let (lamp, state) = match word.trim() {
                "f0" => ("led_fx_state", "off\n"),
                "f1" => ("led_fx_state", "on\n"),
                state => ("led_state", if state == "off" { "off\n" } else { "on\n" }),
            };
            std::fs::write(requests.join(lamp), state).unwrap();
            Some(word.trim().to_string())
        }
        fn asked_on(&mut self, light: Light, now: u32, taken: bool) -> String {
            let (solo, data) = (self.0.join("solo"), self.0.join("data"));
            let mut words = Vec::new();
            while self.1.keep(light, &solo, &data, taken, Some(now)) {
                words.extend(self.bridge());
            }
            words.join(" ")
        }
        /// Что попросил плагин.
        fn asked(&mut self, light: Light, now: u32) -> String {
            self.asked_on(light, now, false)
        }
        fn given_back(&self) -> String {
            let mut words = Vec::new();
            while give_back(&self.0.join("solo"), &self.0.join("data")) {
                words.extend(self.bridge());
            }
            words.join(" ")
        }
        fn by_hand(&self, lamp: &str, state: &str) {
            std::fs::write(self.0.join("solo/data/requests").join(lamp), state).unwrap();
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const NOON: u32 = 720;
    const NIGHT: u32 = 120;
    const DAY: Light = Light::Day(480, 1380);

    #[test]
    fn switches_follow_the_setting_and_are_asked_once() {
        let mut rig = Rig::new("setting");
        assert_eq!(rig.asked(Light::Always, NIGHT), "", "по умолчанию не трогаем");
        assert_eq!([rig.asked(DAY, NOON), rig.asked(DAY, NIGHT), rig.asked(DAY, NIGHT), rig.asked(DAY, NOON)], ["", "off f0", "", "on f1"]);
        assert_eq!([rig.asked(Light::Never, NOON), rig.asked(Light::Never, NOON)], ["off f0", ""]);
        // Soloist переустановили: он снова светит.
        for lamp in ["led_state", "led_fx_state"] {
            std::fs::remove_file(rig.0.join("solo/data/requests").join(lamp)).unwrap();
        }
        assert_eq!(rig.asked(Light::Never, NOON), "off f0");
        assert_eq!([rig.asked(Light::Always, NOON), rig.asked(Light::Always, NOON)], ["on f1", ""], "выключали мы — мы и включим");
    }

    /// Живая проверка 02.01: свет был выключен ещё до плагина, и «Никогда», а за ним «Всегда» не делали ничего.
    #[test]
    fn light_switched_off_by_hand_waits_for_a_change_of_the_setting() {
        let mut rig = Rig::new("hand");
        rig.by_hand("led_state", "off\n");
        assert_eq!(rig.asked(Light::Always, NOON), "", "настройку не трогали");
        assert_eq!([rig.asked(Light::Never, NOON), rig.asked(Light::Always, NOON)], ["f0", "on f1"]);
        rig.by_hand("led_state", "off\n");
        assert_eq!([rig.asked(Light::Always, NOON), rig.asked(DAY, NOON)], ["", "on"], "а расписание просили явно");
    }

    /// Жалоба с Миди, 31.12.2026: кольцо мигало то цветом обложки, то белым.
    #[test]
    fn ring_is_left_to_yajarvis_where_it_draws_music() {
        for (led, through_core, taken) in [("cucumber:red:ring0", false, true), ("plum:red:ring1", true, true), ("plum:red:ring1", false, false), ("mini2:red:ring1", true, false)] {
            let mut rig = Rig::new("ring");
            std::fs::create_dir_all(rig.0.join("sys/class/leds").join(led)).unwrap();
            assert_eq!(led_by_yajarvis(rig.0.to_str().unwrap(), through_core), taken, "{led}");
            assert_eq!([rig.asked_on(Light::Always, NOON, taken), rig.asked_on(Light::Always, NOON, taken)], [if taken { "off f0" } else { "" }, ""], "{led}");
        }
    }

    /// Плагин удаляют: горит то, что горело до него.
    #[test]
    fn light_comes_back_when_the_plugin_is_removed() {
        let mut rig = Rig::new("removed");
        assert_eq!((rig.asked(Light::Never, NOON).as_str(), rig.given_back().as_str()), ("off f0", "on f1"));
        let mut rig = Rig::new("removed-hand");
        rig.by_hand("led_state", "off\n");
        assert_eq!((rig.asked(Light::Never, NOON).as_str(), rig.given_back().as_str()), ("f0", "f1"));
        assert_eq!(Rig::new("removed-untouched").given_back(), "");
    }

    #[test]
    fn old_bridge_is_not_asked_in_circles() {
        let mut rig = Rig::new("old");
        rig.by_hand("led_state", "off\n");
        let (solo, data) = (rig.0.join("solo"), rig.0.join("data"));
        let led = solo.join("data/requests/led");
        assert!(rig.1.keep(Light::Never, &solo, &data, false, None));
        // Мост прочитал `f0` и не понял.
        std::fs::remove_file(&led).unwrap();
        assert!(!rig.1.keep(Light::Never, &solo, &data, false, None));
        assert!(!led.exists());
    }

    #[test]
    fn nothing_is_written_without_soloist_or_over_an_unread_request() {
        let mut rig = Rig::new("none");
        let (solo, data, led) = (rig.0.join("solo"), rig.0.join("data"), rig.0.join("solo/data/requests/led"));
        std::fs::write(&led, "on").unwrap();
        assert!(!rig.1.keep(Light::Never, &solo, &data, false, Some(NOON)));
        assert_eq!(std::fs::read_to_string(&led).unwrap(), "on");
        assert!(!rig.1.keep(Light::Never, &rig.0.join("нет"), &data, false, Some(NOON)));
        assert!(!rig.0.join("нет").exists());
    }
}
