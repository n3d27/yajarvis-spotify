//! Кнопки колонки. Их слушает и YaJarvis, и мост Soloist: один ставит паузу, другой тут же её снимает. Начиная с пакета 1.6.5
//! мост умеет кнопки не трогать, но читает эту настройку только при запуске.

use std::io::Write;
use std::path::Path;

/// Настройки моста. Внутри могут быть ключи Spotify, поэтому 0600.
const CONF: &str = "spotify_api.conf";
const SETTING: &str = "HARDWARE_BUTTONS=";
const OURS: &str = "# Плагин Spotify для YaJarvis: кнопки колонки ведёт Джарвис.\nHARDWARE_BUTTONS=\"off\"\n";

/// Оставляет кнопки Джарвису, если мост это умеет. Записанное руками не меняет.
pub fn leave_to_jarvis(soloist: &Path) {
    let conf = match std::fs::read_to_string(soloist.join(CONF)) {
        Ok(conf) => conf,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        // Прочитать не вышло, но файл есть, а в нём ключи: не трогаем.
        Err(_) => return,
    };
    if !conf.lines().any(|l| l.trim_start().starts_with(SETTING)) && known(soloist) {
        // В начало: мост читает только первые два килобайта.
        save(soloist, &format!("{OURS}{conf}"));
    }
}

/// Мост запущен раньше, чем записана настройка: её он ещё не видел.
pub fn unread(soloist: &Path) -> bool {
    let at = |file: &str| std::fs::metadata(soloist.join(file)).and_then(|m| m.modified()).ok();
    std::fs::read_to_string(soloist.join(CONF)).is_ok_and(|conf| conf.contains(OURS)) && at(CONF) > at("data/soloist.pid")
}

/// Плагин удаляют: кнопки снова у моста. `true` — настройка была наша, и мост надо перезапустить.
pub fn give_back(soloist: &Path) -> bool {
    let Ok(conf) = std::fs::read_to_string(soloist.join(CONF)) else { return false };
    let rest = conf.replacen(OURS, "", 1);
    if rest == conf {
        return false;
    }
    if rest.is_empty() { std::fs::remove_file(soloist.join(CONF)).is_ok() } else { save(soloist, &rest) }
}

/// Знает ли мост эту настройку.
fn known(soloist: &Path) -> bool {
    std::fs::read(soloist.join("bin/soloist-bridge")).is_ok_and(|b| b.windows(SETTING.len()).any(|w| w == SETTING.as_bytes()))
}

fn save(soloist: &Path, text: &str) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = soloist.join("spotify_api.conf.new");
    let _ = std::fs::remove_file(&tmp);
    let written = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).and_then(|mut f| {
        f.write_all(text.as_bytes())?;
        f.sync_all()
    });
    written.and_then(|()| std::fs::rename(&tmp, soloist.join(CONF))).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soloist(tag: &str, bridge: &str, conf: Option<&str>) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("spotify-buttons-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/soloist-bridge"), bridge).unwrap();
        if let Some(conf) = conf {
            std::fs::write(dir.join(CONF), conf).unwrap();
        }
        dir
    }

    fn conf(dir: &Path) -> Option<String> {
        std::fs::read_to_string(dir.join(CONF)).ok()
    }

    #[test]
    fn setting_is_written_once_and_taken_back() {
        for (tag, before) in [("none", None), ("keys", Some("SPOTIFY_CLIENT_ID='id'\n# HARDWARE_BUTTONS=\"on\"\n"))] {
            let dir = soloist(tag, "\x7fELF…HARDWARE_BUTTONS=…", before);
            std::fs::create_dir_all(dir.join("data")).unwrap();
            std::fs::write(dir.join("data/soloist.pid"), "1").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(!unread(&dir), "{tag}");
            leave_to_jarvis(&dir);
            assert_eq!(conf(&dir).unwrap(), format!("{OURS}{}", before.unwrap_or_default()));
            assert!(unread(&dir));
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(dir.join("data/soloist.pid"), "2").unwrap();
            leave_to_jarvis(&dir);
            assert!(!unread(&dir), "второй раз незачем");
            assert!(give_back(&dir));
            assert_eq!(conf(&dir).as_deref(), before, "всё как было");
            assert!(!give_back(&dir));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn old_bridge_and_a_handmade_setting_are_left_alone() {
        let dir = soloist("old", "\x7fELF", None);
        leave_to_jarvis(&dir);
        assert!(!unread(&dir) && conf(&dir).is_none());
        std::fs::remove_dir_all(dir).unwrap();
        let hand = "HARDWARE_BUTTONS=\"on\"\n";
        let dir = soloist("hand", "HARDWARE_BUTTONS=", Some(hand));
        leave_to_jarvis(&dir);
        assert!(!unread(&dir) && !give_back(&dir));
        // Комментарий не в UTF-8: ключи из такого файла не должны пропасть.
        let odd = b"# \xca\xeb\xfe\xf7\nSPOTIFY_CLIENT_ID='id'\n";
        std::fs::write(dir.join(CONF), odd).unwrap();
        leave_to_jarvis(&dir);
        assert_eq!(std::fs::read(dir.join(CONF)).unwrap(), odd);
        std::fs::write(dir.join(CONF), hand).unwrap();
        assert_eq!(conf(&dir).as_deref(), Some(hand));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
