//! Свет в такт музыке. Белый эквалайзер на кольце рисует мост Soloist: он включён сразу, яркость одна, и ночной режим
//! YaJarvis ему не указ. Выключатель у моста свой: слово `off` или `on` в `data/requests/led`, а что стоит сейчас,
//! видно в `led_state`. Переустановка Soloist его сбрасывает, поэтому смотрим за ним всё время.
//!
//! На Миди и Лайт 2 кольцо под музыку ведёт сам YaJarvis. Вдвоём они мигали бы вразнобой, и мост там молчит всегда.

use jarvis_plugin_sdk::Value;
use serde_json::Map;
use std::path::Path;

/// Когда кольцу гореть.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Light {
    #[default]
    Always,
    /// С такой-то минуты суток по такую-то.
    Day(u32, u32),
    Never,
}

/// Пометка в папке плагина: свет выключил он. Выключенный хозяином сам он не включит.
const OURS: &str = "light-off";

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

    /// Ставит выключатель моста, как просят настройки. `soloist` — его папка, `data` — папка плагина, `root` пуст везде,
    /// кроме тестов, `now` — минута суток.
    pub fn keep(self, soloist: &Path, data: &Path, root: &str, now: Option<u32>) {
        let requests = soloist.join("data/requests");
        let (ask, mark) = (requests.join("led"), data.join(OURS));
        // Мост ещё не прочитал прошлую просьбу, или Soloist не установлен.
        if !requests.is_dir() || ask.exists() {
            return;
        }
        let burns = std::fs::read_to_string(requests.join("led_state")).map_or(true, |s| s.trim() != "off");
        let want = !led_by_yajarvis(root) && self.lit(now);
        let word = match (want, burns) {
            (false, true) => "off\n",
            (true, false) if mark.exists() || matches!(self, Self::Day(..)) => "on\n",
            _ => return,
        };
        // Через соседний файл: мост не должен прочитать половину слова.
        let draft = requests.join("led.new");
        if std::fs::write(&draft, word).and_then(|()| std::fs::rename(&draft, &ask)).is_ok() {
            let _ = if want { std::fs::remove_file(mark) } else { std::fs::write(mark, "") };
        }
    }
}

/// Кольцо под музыку рисует YaJarvis: Станция Миди и Лайт 2.
fn led_by_yajarvis(root: &str) -> bool {
    ["cucumber:red:ring0", "plum:red:ring1"].iter().any(|led| Path::new(&format!("{root}/sys/class/leds/{led}")).exists())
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
        "Europe/London" | "Europe/Lisbon" => (0, true),
        "Europe/Berlin" | "Europe/Warsaw" | "Europe/Paris" | "Europe/Madrid" | "Europe/Rome" | "Europe/Prague" | "Europe/Vienna"
        | "Europe/Amsterdam" | "Europe/Belgrade" => (1, true),
        "Europe/Kyiv" | "Europe/Kiev" | "Europe/Riga" | "Europe/Vilnius" | "Europe/Tallinn" | "Europe/Helsinki" | "Europe/Athens"
        | "Europe/Sofia" | "Europe/Bucharest" | "Europe/Chisinau" => (2, true),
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

    /// Папки Soloist, плагина и корень, и мост, который читает просьбу и запоминает её.
    struct Rig(PathBuf);

    impl Rig {
        fn new(tag: &str) -> Rig {
            let dir = std::env::temp_dir().join(format!("spotify-light-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("solo/data/requests")).unwrap();
            std::fs::create_dir_all(dir.join("data")).unwrap();
            Rig(dir)
        }
        /// Что попросил плагин.
        fn asked(&self, light: Light, now: u32) -> String {
            light.keep(&self.0.join("solo"), &self.0.join("data"), self.0.to_str().unwrap(), Some(now));
            let (led, state) = (self.0.join("solo/data/requests/led"), self.0.join("solo/data/requests/led_state"));
            let word = std::fs::read_to_string(&led).unwrap_or_default();
            if !word.is_empty() {
                std::fs::rename(led, state).unwrap();
            }
            word.trim().to_string()
        }
        fn state(&self, word: Option<&str>) {
            let state = self.0.join("solo/data/requests/led_state");
            match word {
                Some(word) => std::fs::write(state, word).unwrap(),
                None => std::fs::remove_file(state).unwrap(),
            }
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const NOON: u32 = 720;
    const NIGHT: u32 = 120;

    #[test]
    fn switch_follows_the_setting_and_is_asked_once() {
        let rig = Rig::new("setting");
        let day = Light::Day(480, 1380);
        assert_eq!(rig.asked(Light::Always, NIGHT), "", "по умолчанию не трогаем");
        assert_eq!((rig.asked(day, NOON), rig.asked(day, NIGHT), rig.asked(day, NIGHT), rig.asked(day, NOON)), ("".into(), "off".into(), "".into(), "on".into()));
        assert_eq!((rig.asked(Light::Never, NOON), rig.asked(Light::Never, NOON)), ("off".into(), "".into()));
        // Soloist переустановили: он снова светит.
        rig.state(None);
        assert_eq!(rig.asked(Light::Never, NOON), "off");
        assert_eq!(rig.asked(Light::Always, NOON), "on", "выключали мы — мы и включим");
    }

    #[test]
    fn light_switched_off_by_hand_stays_off() {
        let rig = Rig::new("hand");
        rig.state(Some("off\n"));
        assert_eq!(rig.asked(Light::Always, NOON), "");
        assert_eq!(rig.asked(Light::Day(480, 1380), NOON), "on", "а расписание просили явно");
    }

    /// Жалоба с Миди, 31.12.2026: кольцо мигало то цветом обложки, то белым.
    #[test]
    fn ring_is_left_to_yajarvis_where_it_draws_music() {
        for led in ["cucumber:red:ring0", "plum:red:ring1"] {
            let rig = Rig::new(&led[..4]);
            std::fs::create_dir_all(rig.0.join("sys/class/leds").join(led)).unwrap();
            assert_eq!((rig.asked(Light::Always, NOON), rig.asked(Light::Always, NOON)), ("off".into(), "".into()), "{led}");
        }
    }

    #[test]
    fn nothing_is_written_without_soloist_or_over_an_unread_request() {
        let rig = Rig::new("none");
        let led = rig.0.join("solo/data/requests/led");
        std::fs::write(&led, "on").unwrap();
        Light::Never.keep(&rig.0.join("solo"), &rig.0.join("data"), "", Some(NOON));
        assert_eq!(std::fs::read_to_string(&led).unwrap(), "on");
        Light::Never.keep(&rig.0.join("нет"), &rig.0.join("data"), "", Some(NOON));
        assert!(!rig.0.join("нет").exists());
    }
}
