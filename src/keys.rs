//! Ключи Spotify: настройки плагина, затем `spotify_api.conf` Soloist; ротация refresh-токена.
//! Значения ключей нигде не печатаются.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone, Default, PartialEq)]
pub struct Keys {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub liked_uri: String,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Keys(..)")
    }
}

/// Разбор `KEY=value`; значения могут быть в кавычках.
pub fn parse_conf(text: &str) -> Keys {
    let mut c = Keys::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        let v = if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
        {
            &v[1..v.len() - 1]
        } else {
            v
        };
        match k.trim() {
            "SPOTIFY_CLIENT_ID" => c.client_id = v.to_string(),
            "SPOTIFY_CLIENT_SECRET" => c.client_secret = v.to_string(),
            "SPOTIFY_REFRESH_TOKEN" => c.refresh_token = v.to_string(),
            "SPOTIFY_LIKED_URI" => c.liked_uri = v.to_string(),
            _ => {}
        }
    }
    c
}

/// Откуда взято значение ключа.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Source {
    #[default]
    None,
    /// Настройки плагина в панели.
    Panel,
    /// Страница входа плагина (`creds.json`, `token.json`).
    Page,
    /// `spotify_api.conf` Soloist.
    Conf,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sources {
    pub client_id: Source,
    pub client_secret: Source,
    pub refresh_token: Source,
}

/// Папка Soloist по умолчанию (на колонке).
pub const DEFAULT_SOLOIST_DIR: &str = "/data/opt/soloist";

/// Папка Soloist из настроек плагина.
pub fn soloist_dir(settings: &Map<String, Value>) -> String {
    if crate::setup::android::managed() {
        return crate::setup::android::home().to_string_lossy().into_owned();
    }
    settings
        .get("soloist_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SOLOIST_DIR)
        .to_string()
}

pub const CREDS_FILE: &str = "creds.json";
pub const TOKEN_FILE: &str = "token.json";

/// Ключи приложения, сохранённые страницей входа: (client_id, client_secret).
pub fn load_creds(data_dir: &Path) -> (String, String) {
    let v = std::fs::read_to_string(data_dir.join(CREDS_FILE)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let get = |k: &str| v.as_ref().and_then(|v| v.get(k)).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    (get("client_id"), get("client_secret"))
}

/// Пишет `creds.json` атомарно, права 0600.
pub fn save_creds(data_dir: &Path, client_id: &str, client_secret: &str) -> std::io::Result<()> {
    let body = serde_json::json!({"client_id": client_id, "client_secret": client_secret}).to_string();
    write_private(&data_dir.join(CREDS_FILE), &body)
}

/// Токен, полученный на странице входа (поле `page_token` файла токенов).
pub fn page_token(store: &Path) -> String {
    read_store(store).get("page_token").and_then(Value::as_str).unwrap_or("").to_string()
}

fn read_store(store: &Path) -> Value {
    std::fs::read_to_string(store).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null)
}

/// Сохраняет токен со страницы входа. Если токен задан в панели (`panel_set`), запись ротации
/// не трогаем: иначе страничный токен подменил бы токен из панели.
pub fn save_page_token(store: &Path, token: &str, panel_set: bool) -> std::io::Result<()> {
    let body = if panel_set {
        let mut v = read_store(store);
        if !v.is_object() {
            v = serde_json::json!({});
        }
        v["page_token"] = token.into();
        v
    } else {
        serde_json::json!({"page_token": token, "from_settings": digest(token), "refresh_token": token})
    };
    write_private(store, &body.to_string())
}

/// Забывает всё, что сохранила страница: ключи приложения и страничный токен.
pub fn clear_page(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(CREDS_FILE));
    let store = data_dir.join(TOKEN_FILE);
    let v = read_store(&store);
    let page = v.get("page_token").and_then(Value::as_str).unwrap_or("").to_string();
    if page.is_empty() {
        return;
    }
    // Запись ротации относится к страничному токену — удаляем файл; иначе оставляем её для токена из панели.
    if v.get("from_settings").and_then(Value::as_str) == Some(digest(&page).as_str()) {
        let _ = std::fs::remove_file(&store);
    } else if let Some(o) = v.as_object().cloned() {
        let mut o = o;
        o.remove("page_token");
        let _ = write_private(&store, &Value::Object(o).to_string());
    }
}

/// Атомарная запись файла с правами 0600.
pub(crate) fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(body.as_bytes()))
        .and_then(|_| std::fs::rename(&tmp, path))
}

impl Keys {
    /// Настройки плагина важнее конфига; каждый ключ подставляется независимо.
    /// Без страницы входа: см. `resolve_full`.
    pub fn resolve(settings: &Map<String, Value>, soloist_dir: &Path) -> Keys {
        Keys::resolve_full(settings, soloist_dir, Path::new("/nonexistent-spotify-data")).0
    }

    /// Порядок для каждого ключа: настройки панели → страница входа (`creds.json`, токен в
    /// `token.json`) → `spotify_api.conf`.
    pub fn resolve_full(settings: &Map<String, Value>, soloist_dir: &Path, data_dir: &Path) -> (Keys, Sources) {
        let conf = std::fs::read_to_string(soloist_dir.join("spotify_api.conf"))
            .map(|t| parse_conf(&t))
            .unwrap_or_default();
        let (page_id, page_secret) = load_creds(data_dir);
        let page_rt = page_token(&data_dir.join(TOKEN_FILE));
        let pick = |name: &str, page: String, conf: String| -> (String, Source) {
            match settings.get(name).and_then(Value::as_str).map(str::trim) {
                Some(v) if !v.is_empty() => return (v.to_string(), Source::Panel),
                _ => {}
            }
            if !page.is_empty() {
                (page, Source::Page)
            } else if !conf.is_empty() {
                (conf, Source::Conf)
            } else {
                (String::new(), Source::None)
            }
        };
        let (client_id, s_id) = pick("client_id", page_id, conf.client_id);
        let (client_secret, s_secret) = pick("client_secret", page_secret, conf.client_secret);
        let (refresh_token, s_rt) = pick("refresh_token", page_rt, conf.refresh_token);
        let (liked_uri, _) = pick("liked_uri", String::new(), conf.liked_uri);
        (
            Keys { client_id, client_secret, refresh_token, liked_uri },
            Sources { client_id: s_id, client_secret: s_secret, refresh_token: s_rt },
        )
    }

    pub fn can_search(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }

    pub fn has_user(&self) -> bool {
        self.can_search() && !self.refresh_token.is_empty()
    }
}

fn digest(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Токен для работы: ротированный, пока токен в настройках не менялся; иначе из настроек.
pub fn effective_refresh(settings_token: &str, store: &Path) -> String {
    let rotated = std::fs::read_to_string(store).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| {
        let from = v.get("from_settings")?.as_str()?;
        let rt = v.get("refresh_token")?.as_str()?;
        (from == digest(settings_token) && !rt.is_empty()).then(|| rt.to_string())
    });
    rotated.unwrap_or_else(|| settings_token.to_string())
}

/// Сохраняет новый refresh-токен рядом с хешем токена из настроек (файл 0600).
/// Токен со страницы входа (`page_token`) сохраняется как был.
pub fn save_rotated(settings_token: &str, new: &str, store: &Path) {
    let mut body = serde_json::json!({"from_settings": digest(settings_token), "refresh_token": new});
    let page = page_token(store);
    if !page.is_empty() {
        body["page_token"] = page.into();
    }
    if write_private(store, &body.to_string()).is_err() {
        eprintln!("spotify-плагин: не удалось сохранить токен");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("spk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn keys_settings_win_conf_fills_gaps() {
        let d = tmp("gaps");
        std::fs::write(
            d.join("spotify_api.conf"),
            "SPOTIFY_CLIENT_ID=conf-id\nSPOTIFY_CLIENT_SECRET=\"conf-secret\"\nSPOTIFY_REFRESH_TOKEN='conf-rt'\nSPOTIFY_LIKED_URI=spotify:user:testuser:collection\n",
        )
        .unwrap();
        let mut s = Map::new();
        s.insert("client_id".into(), "set-id".into());
        s.insert("client_secret".into(), "".into());
        let k = Keys::resolve(&s, &d);
        assert_eq!(k.client_id, "set-id");
        assert_eq!(k.client_secret, "conf-secret");
        assert_eq!(k.refresh_token, "conf-rt");
        assert_eq!(k.liked_uri, "spotify:user:testuser:collection");
        assert!(k.can_search() && k.has_user());
    }

    #[test]
    fn keys_none_anywhere() {
        let d = tmp("none");
        let k = Keys::resolve(&Map::new(), &d);
        assert!(!k.can_search());
        assert!(!k.has_user());
    }

    #[test]
    fn rotation_used_until_settings_change() {
        let d = tmp("rot");
        let store = d.join("token.json");
        assert_eq!(effective_refresh("A", &store), "A");
        save_rotated("A", "B", &store);
        assert_eq!(effective_refresh("A", &store), "B");
        assert_eq!(effective_refresh("C", &store), "C");
        let text = std::fs::read_to_string(&store).unwrap();
        assert!(!text.contains("\"A\""));
    }

    #[test]
    fn precedence_panel_then_page_then_conf() {
        let solo = tmp("prec-solo");
        let data = tmp("prec-data");
        std::fs::write(
            solo.join("spotify_api.conf"),
            "SPOTIFY_CLIENT_ID=conf-id\nSPOTIFY_CLIENT_SECRET=conf-secret\nSPOTIFY_REFRESH_TOKEN=conf-rt\n",
        )
        .unwrap();
        // Только конфиг.
        let (k, s) = Keys::resolve_full(&Map::new(), &solo, &data);
        assert_eq!((k.client_id.as_str(), s.client_id), ("conf-id", Source::Conf));
        assert_eq!((k.refresh_token.as_str(), s.refresh_token), ("conf-rt", Source::Conf));
        // Страница важнее конфига — для каждого ключа отдельно.
        save_creds(&data, "page-id", "").unwrap();
        save_page_token(&data.join(TOKEN_FILE), "page-rt", false).unwrap();
        let (k, s) = Keys::resolve_full(&Map::new(), &solo, &data);
        assert_eq!((k.client_id.as_str(), s.client_id), ("page-id", Source::Page));
        assert_eq!((k.client_secret.as_str(), s.client_secret), ("conf-secret", Source::Conf));
        assert_eq!((k.refresh_token.as_str(), s.refresh_token), ("page-rt", Source::Page));
        // Панель важнее всего.
        let mut m = Map::new();
        m.insert("client_id".into(), "panel-id".into());
        m.insert("refresh_token".into(), " panel-rt ".into());
        let (k, s) = Keys::resolve_full(&m, &solo, &data);
        assert_eq!((k.client_id.as_str(), s.client_id), ("panel-id", Source::Panel));
        assert_eq!((k.refresh_token.as_str(), s.refresh_token), ("panel-rt", Source::Panel));
        assert_eq!(s.client_secret, Source::Conf);
    }

    #[test]
    fn creds_file_is_private_and_clearable() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("creds");
        save_creds(&d, "id1", "sec1").unwrap();
        let mode = std::fs::metadata(d.join(CREDS_FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!d.join("creds.tmp").exists());
        assert_eq!(load_creds(&d), ("id1".to_string(), "sec1".to_string()));
        save_page_token(&d.join(TOKEN_FILE), "rt", false).unwrap();
        let mode = std::fs::metadata(d.join(TOKEN_FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        clear_page(&d);
        assert_eq!(load_creds(&d), (String::new(), String::new()));
        assert!(page_token(&d.join(TOKEN_FILE)).is_empty());
    }

    #[test]
    fn page_token_rotates_and_survives_panel_token() {
        let d = tmp("pagerot");
        let store = d.join(TOKEN_FILE);
        save_page_token(&store, "P1", false).unwrap();
        assert_eq!(effective_refresh("P1", &store), "P1");
        save_rotated("P1", "P2", &store);
        assert_eq!(effective_refresh("P1", &store), "P2");
        assert_eq!(page_token(&store), "P1");
        // Токен в панели задан: запись ротации страницы не подменяет его.
        save_page_token(&store, "P3", true).unwrap();
        assert_eq!(effective_refresh("PANEL", &store), "PANEL");
        assert_eq!(page_token(&store), "P3");
        // Выход убирает страничный токен, но не ломает токен панели.
        save_rotated("PANEL", "PANEL2", &store);
        clear_page(&d);
        assert!(page_token(&store).is_empty());
        assert_eq!(effective_refresh("PANEL", &store), "PANEL2");
    }
}
