//! Komendy craft-server (eksperyment): logowanie sesją, otwieranie i zapis plików.
//! Wszystkie żądania HTTP idą przez `request`; w przeglądarce (wasm) zwraca on błąd „niedostępne”.

use crate::{CmdError, CmdResult, Session, p};
use serde_json::{Value, json};
use std::sync::Mutex;

/// Sesja z `server.login` (wartość ciasteczka `session`). Trzymana tylko w pamięci procesu.
static SESSION: Mutex<Option<String>> = Mutex::new(None);

fn session() -> Option<String> {
    SESSION.lock().ok().and_then(|g| g.clone())
}

fn server_base(v: &Value) -> Result<String, CmdError> {
    p::str(v, "server")
        .map(|s| s.trim_end_matches('/').to_string())
        .ok_or_else(|| CmdError::Params("`server` is required: the craft-server address, e.g. https://craft.example".into()))
}

fn api_file(server: &str, file_id: &str) -> String {
    format!("{server}/api/files/{file_id}")
}

/// Wyciąga wartość ciasteczka `session` z linii `Set-Cookie`.
pub(crate) fn session_from_set_cookie(line: &str) -> Option<String> {
    line.split(';').next()?.trim().strip_prefix("session=").filter(|v| !v.is_empty()).map(str::to_string)
}

// ---------- logowanie ----------

/// `server.login`: `server`, `username`, `password`. Zapisuje sesję i zwraca dane konta.
pub(crate) fn server_login(_s: &mut Session, v: &Value) -> CmdResult {
    let server = server_base(v)?;
    let username = p::str(v, "username").ok_or_else(|| CmdError::Params("`username` is required".into()))?;
    let password = p::str(v, "password").ok_or_else(|| CmdError::Params("`password` is required".into()))?;
    let body = json!({ "username": username, "password": password }).to_string();
    let reply = request("POST", &format!("{server}/api/auth/login"), &[("content-type", "application/json".into())], Some(body.as_bytes()))?;
    if !(200..=299).contains(&reply.status) {
        return Err(CmdError::Failed(format!("login failed: the server answered {}", reply.status)));
    }
    let cookie = reply
        .set_cookies()
        .iter()
        .find_map(|c| session_from_set_cookie(c))
        .ok_or_else(|| CmdError::Failed("the server did not start a session".into()))?;
    if let Ok(mut g) = SESSION.lock() {
        *g = Some(cookie.clone());
    }
    let me = get_json(&server, "/api/auth/me", &cookie)?;
    Ok(json!({
        "loggedIn": true,
        "server": server,
        "username": me["username"],
        "isAdmin": me["is_admin"],
        "mustChangePassword": me["must_change_password"],
    }))
}

/// `server.logout`: kasuje sesję po stronie serwera i w pamięci.
pub(crate) fn server_logout(_s: &mut Session, v: &Value) -> CmdResult {
    let server = server_base(v)?;
    if let Some(cookie) = session() {
        let _ = request("POST", &format!("{server}/api/auth/logout"), &[("cookie", format!("session={cookie}"))], None);
    }
    if let Ok(mut g) = SESSION.lock() {
        *g = None;
    }
    Ok(json!({"loggedIn": false}))
}

fn get_json(server: &str, path: &str, cookie: &str) -> Result<Value, CmdError> {
    let reply = request("GET", &format!("{server}{path}"), &[("cookie", format!("session={cookie}"))], None)?;
    if !(200..=299).contains(&reply.status) {
        return Err(CmdError::Failed(format!("the server answered {} for {path}", reply.status)));
    }
    serde_json::from_slice(&reply.body).map_err(|e| CmdError::Failed(format!("bad reply from {path}: {e}")))
}

// ---------- otwieranie ----------

/// `file.openFromServer`: `url` (GET …/api/launch/{token}) albo `server` + `fileId` (wymaga logowania).
/// Plik trafia do katalogu tymczasowego i jest otwierany przez `file.open`.
pub(crate) fn open_from_server(s: &mut Session, v: &Value) -> CmdResult {
    let url = match p::str(v, "url") {
        Some(u) => u.to_string(),
        None => {
            let server = server_base(v)?;
            let file_id = p::str(v, "fileId").ok_or_else(|| CmdError::Params("`fileId` is required with `server`".into()))?;
            launch_url_via_session(&server, file_id)?
        }
    };
    let fetched = fetch(&url)?;
    let dir = std::env::temp_dir().join("craft-storage");
    std::fs::create_dir_all(&dir).map_err(|e| CmdError::Failed(format!("cannot create {}: {e}", dir.display())))?;
    let path = dir.join(&fetched.name);
    std::fs::write(&path, &fetched.bytes).map_err(|e| CmdError::Failed(format!("cannot write {}: {e}", path.display())))?;
    let mut out = super::file::open(s, &json!({"path": path.to_string_lossy()}))?;
    if let Some(o) = out.as_object_mut() {
        o.insert("etag".into(), json!(fetched.etag));
        o.insert("writeToken".into(), json!(fetched.write_token));
    }
    Ok(out)
}

/// Tworzy jednorazowy link pobrania dla pliku, na podstawie sesji z `server.login`.
fn launch_url_via_session(server: &str, file_id: &str) -> Result<String, CmdError> {
    let cookie = session().ok_or_else(|| CmdError::Disabled("log in first (server.login)".into()))?;
    let reply = request("POST", &format!("{}/launch", api_file(server, file_id)), &[("cookie", format!("session={cookie}"))], None)?;
    if !(200..=299).contains(&reply.status) {
        return Err(CmdError::Failed(format!("the server did not create a link: {}", reply.status)));
    }
    let body: Value = serde_json::from_slice(&reply.body).map_err(|e| CmdError::Failed(e.to_string()))?;
    let token = body["launch_token"].as_str().ok_or_else(|| CmdError::Failed("no launch token in the reply".into()))?;
    Ok(format!("{server}/api/launch/{token}"))
}

pub(crate) struct Fetched {
    pub bytes: Vec<u8>,
    pub name: String,
    pub etag: String,
    pub write_token: String,
}

/// Pobiera plik z jednorazowego linku. Nazwa z `X-File-Name` jest procent-kodowana;
/// zostaje z niej sama nazwa pliku, bez katalogów.
pub(crate) fn fetch(url: &str) -> Result<Fetched, CmdError> {
    let reply = request("GET", url, &[], None)?;
    match reply.status {
        200..=299 => {}
        401 => return Err(CmdError::Failed("the launch link has expired or was already used".into())),
        code => return Err(CmdError::Failed(format!("the server answered {code}"))),
    }
    let name = std::path::Path::new(&percent_decode(&reply.header("x-file-name")))
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| CmdError::Failed("the server sent no usable file name".into()))?
        .to_string();
    Ok(Fetched { bytes: reply.body.clone(), name, etag: reply.header("etag"), write_token: reply.header("x-write-token") })
}

/// Dekodowanie %XX w nazwie pliku (jak w craft-server: nie-alfanumeryczne bajty są kodowane).
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(v) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------- zapis ----------

/// Uwierzytelnienie żądania zapisu: token zapisu (craft-helper) albo sesja.
pub(crate) enum Auth {
    Bearer(String),
    Cookie(String),
}

impl Auth {
    fn header(&self) -> (&'static str, String) {
        match self {
            Auth::Bearer(t) => ("authorization", format!("Bearer {t}")),
            Auth::Cookie(c) => ("cookie", format!("session={c}")),
        }
    }
}

/// `file.saveToServer`: `url` albo `server` + `fileId`, `etag` (wersja z otwarcia, np. `"v3"`),
/// `name` (z rozszerzeniem), oraz `token` (token zapisu) albo — bez niego — sesja z `server.login`.
pub(crate) fn save_to_server(s: &mut Session, v: &Value) -> CmdResult {
    let etag = p::str(v, "etag").ok_or_else(|| CmdError::Params("`etag` is required: the version the document was opened at".into()))?;
    let name = p::str(v, "name").ok_or_else(|| CmdError::Params("`name` is required: the file name with its extension".into()))?;
    let url = match p::str(v, "url") {
        Some(u) => u.to_string(),
        None => {
            let server = server_base(v)?;
            let file_id = p::str(v, "fileId").ok_or_else(|| CmdError::Params("`fileId` is required with `server`".into()))?;
            api_file(&server, file_id)
        }
    };
    let auth = match (p::str(v, "token"), session()) {
        (Some(t), _) => Auth::Bearer(t.to_string()),
        (None, Some(c)) => Auth::Cookie(c),
        (None, None) => return Err(CmdError::Params("log in with server.login, or pass `token` (the write token)".into())),
    };
    let bytes = crate::io::save_bytes(name, &s.doc).map_err(CmdError::Failed)?;
    let version = put(&url, &auth, etag, &bytes)?;
    Ok(json!({"saved": true, "version": version}))
}

/// Wysyła bajty z `If-Match`. Zwraca nowy nagłówek `ETag`. Konflikt (412) nie nadpisuje pliku.
pub(crate) fn put(url: &str, auth: &Auth, etag: &str, bytes: &[u8]) -> Result<String, CmdError> {
    let (k, v) = auth.header();
    let reply = request("PUT", url, &[(k, v), ("if-match", etag.to_string())], Some(bytes))?;
    match reply.status {
        200..=299 => Ok(reply.header("etag")),
        412 => Err(CmdError::Failed("the file changed on the server; your copy was not uploaded".into())),
        401 | 403 => Err(CmdError::Failed("the token or session has expired, or is not allowed for this file".into())),
        428 => Err(CmdError::Failed("the server needs the version of the file (If-Match)".into())),
        code => Err(CmdError::Failed(format!("the server answered {code}"))),
    }
}

// ---------- HTTP ----------

pub(crate) struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> String {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()).unwrap_or_default()
    }

    fn set_cookies(&self) -> Vec<String> {
        self.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie")).map(|(_, v)| v.clone()).collect()
    }
}

/// Jedyne miejsce z żądaniami sieciowymi. Nie zgłasza błędów statusu HTTP: to robią wywołujące.
#[cfg(not(target_arch = "wasm32"))]
fn request(method: &str, url: &str, headers: &[(&str, String)], body: Option<&[u8]>) -> Result<Reply, CmdError> {
    let fail = |e: ureq::Error| CmdError::Failed(format!("request failed: {e}"));
    let mut resp = match method {
        "GET" => {
            let mut r = ureq::get(url);
            for (k, v) in headers {
                r = r.header(*k, v.as_str());
            }
            r.config().http_status_as_error(false).build().call().map_err(fail)?
        }
        _ => {
            let mut r = if method == "PUT" { ureq::put(url) } else { ureq::post(url) };
            for (k, v) in headers {
                r = r.header(*k, v.as_str());
            }
            let r = r.config().http_status_as_error(false).build();
            match body {
                Some(b) => r.send(b).map_err(fail)?,
                None => r.send_empty().map_err(fail)?,
            }
        }
    };
    let status = resp.status().as_u16();
    let headers = resp.headers().iter().filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string()))).collect();
    let body = resp.body_mut().read_to_vec().map_err(|e| CmdError::Failed(format!("download interrupted: {e}")))?;
    Ok(Reply { status, headers, body })
}

#[cfg(target_arch = "wasm32")]
fn request(_method: &str, _url: &str, _headers: &[(&str, String)], _body: Option<&[u8]>) -> Result<Reply, CmdError> {
    Err(CmdError::Disabled("craft-server access is not available in the web build yet".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Serwer jednorazowy: czyta żądanie i odpowiada podaną linią statusu oraz nagłówkami.
    fn one_shot(status_line: &'static str, extra: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/files/abc", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 64 * 1024];
            let n = sock.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let reply = format!("{status_line}\r\nContent-Length: 0\r\n{extra}\r\n");
            sock.write_all(reply.as_bytes()).unwrap();
            request
        });
        (url, handle)
    }

    #[test]
    fn put_with_write_token_sends_bearer_and_if_match() {
        let (url, server) = one_shot("HTTP/1.1 200 OK", "ETag: \"v4\"\r\n");
        let etag = put(&url, &Auth::Bearer("tok-123".into()), "\"v3\"", b"docx-bytes").unwrap();
        assert_eq!(etag, "\"v4\"");
        let request = server.join().unwrap().to_lowercase();
        assert!(request.starts_with("put /api/files/abc"));
        assert!(request.contains("authorization: bearer tok-123"));
        assert!(request.contains("if-match: \"v3\""));
    }

    #[test]
    fn put_with_session_sends_cookie_not_bearer() {
        let (url, server) = one_shot("HTTP/1.1 200 OK", "ETag: \"v2\"\r\n");
        put(&url, &Auth::Cookie("sess-9".into()), "\"v1\"", b"x").unwrap();
        let request = server.join().unwrap().to_lowercase();
        assert!(request.contains("cookie: session=sess-9"));
        assert!(!request.contains("authorization:"));
    }

    #[test]
    fn version_conflict_is_reported_and_not_retried() {
        let (url, server) = one_shot("HTTP/1.1 412 Precondition Failed", "");
        let err = put(&url, &Auth::Bearer("tok".into()), "\"v3\"", b"x").unwrap_err();
        assert!(err.to_string().contains("changed on the server"));
        server.join().unwrap();
    }

    #[test]
    fn percent_decoding_restores_the_name() {
        assert_eq!(percent_decode("Umowa%20Q3%20%C5%82%C3%B3d%C5%BA.docx"), "Umowa Q3 łódź.docx");
        assert_eq!(percent_decode("plain.xlsx"), "plain.xlsx");
        assert_eq!(percent_decode("broken%2"), "broken%2");
    }

    #[test]
    fn session_cookie_is_read_from_set_cookie() {
        assert_eq!(session_from_set_cookie("session=abc; HttpOnly; Path=/; SameSite=Strict").as_deref(), Some("abc"));
        assert_eq!(session_from_set_cookie("other=1; Path=/"), None);
        assert_eq!(session_from_set_cookie("session=; Path=/"), None);
    }

    #[test]
    fn file_urls_are_built_from_the_server_address() {
        assert_eq!(api_file("http://h:1", "abc"), "http://h:1/api/files/abc");
        assert_eq!(server_base(&json!({"server": "https://c.example/"})).unwrap(), "https://c.example");
    }
}
