//! File › Save to Server (eksperyment): wysyła dokument do craft-server tokenem zapisu,
//! który craft-helper dostaje przy otwieraniu pliku. Tylko buildy natywne; w przeglądarce
//! komenda zgłasza, że nie jest dostępna.

use crate::{CmdError, CmdResult, Session, p};
use serde_json::{Value, json};

/// Parametry: `url` (PUT `…/api/files/{id}`), `token` (token zapisu), `etag` (wersja z otwarcia,
/// np. `"v3"`, wysyłana jako `If-Match`), `name` (nazwa pliku na serwerze, z rozszerzeniem).
pub(crate) fn save_to_server(s: &mut Session, v: &Value) -> CmdResult {
    let url = p::str(v, "url").ok_or_else(|| CmdError::Params("`url` is required: PUT …/api/files/{id}".into()))?;
    let token = p::str(v, "token").ok_or_else(|| CmdError::Params("`token` is required: the write token".into()))?;
    let etag = p::str(v, "etag").ok_or_else(|| CmdError::Params("`etag` is required: the version the document was opened at".into()))?;
    let name = p::str(v, "name").ok_or_else(|| CmdError::Params("`name` is required: the file name with its extension".into()))?;
    let bytes = crate::io::save_bytes(name, &s.doc).map_err(CmdError::Failed)?;
    let version = put(url, token, etag, &bytes)?;
    Ok(json!({"saved": true, "version": version}))
}

/// Wysyła bajty z `If-Match`. Zwraca nowy nagłówek `ETag`. Konflikt (412) nie nadpisuje pliku.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn put(url: &str, token: &str, etag: &str, bytes: &[u8]) -> Result<String, CmdError> {
    let resp = ureq::put(url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("If-Match", etag)
        .config()
        .http_status_as_error(false)
        .build()
        .send(bytes)
        .map_err(|e| CmdError::Failed(format!("upload failed: {e}")))?;
    match resp.status().as_u16() {
        200..=299 => Ok(resp.headers().get("etag").and_then(|h| h.to_str().ok()).unwrap_or_default().to_string()),
        412 => Err(CmdError::Failed("the file changed on the server; your copy was not uploaded".into())),
        401 | 403 => Err(CmdError::Failed("the write token has expired or is not allowed for this file".into())),
        428 => Err(CmdError::Failed("the server needs the version of the file (If-Match)".into())),
        code => Err(CmdError::Failed(format!("the server answered {code}"))),
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn put(_url: &str, _token: &str, _etag: &str, _bytes: &[u8]) -> Result<String, CmdError> {
    Err(CmdError::Disabled("Save to Server is not available in the web build yet".into()))
}

/// File › Open from Server (eksperyment): pobiera plik przez `GET /api/launch/{token}`, zapisuje
/// go w katalogu tymczasowym pod nazwą z `X-File-Name` i otwiera zwykłym `file.open`. Zwraca też
/// `etag` i token zapisu, żeby kolejny `file.saveToServer` miał wszystko, czego potrzebuje.
pub(crate) fn open_from_server(s: &mut Session, v: &Value) -> CmdResult {
    let url = p::str(v, "url").ok_or_else(|| CmdError::Params("`url` is required: GET …/api/launch/{token}".into()))?;
    let fetched = fetch(url)?;
    let dir = std::env::temp_dir().join("craft-storage");
    std::fs::create_dir_all(&dir).map_err(|e| CmdError::Failed(format!("cannot create {}: {e}", dir.display())))?;
    let path = dir.join(&fetched.name);
    std::fs::write(&path, &fetched.bytes).map_err(|e| CmdError::Failed(format!("cannot write {}: {e}", path.display())))?;
    let path_text = path.to_string_lossy().into_owned();
    let mut out = super::file::open(s, &json!({"path": path_text}))?;
    if let Some(o) = out.as_object_mut() {
        o.insert("etag".into(), json!(fetched.etag));
        o.insert("writeToken".into(), json!(fetched.write_token));
    }
    Ok(out)
}

pub(crate) struct Fetched {
    pub bytes: Vec<u8>,
    pub name: String,
    pub etag: String,
    pub write_token: String,
}

/// Pobiera plik z tokenu jednorazowego. Nazwa z `X-File-Name` jest procent-kodowana, a ścieżka
/// zostaje samą nazwą pliku (bez katalogów).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn fetch(url: &str) -> Result<Fetched, CmdError> {
    let mut resp =
        ureq::get(url).config().http_status_as_error(false).build().call().map_err(|e| CmdError::Failed(format!("download failed: {e}")))?;
    match resp.status().as_u16() {
        200..=299 => {}
        401 => return Err(CmdError::Failed("the launch link has expired or was already used".into())),
        code => return Err(CmdError::Failed(format!("the server answered {code}"))),
    }
    let header = |name: &str| resp.headers().get(name).and_then(|h| h.to_str().ok()).unwrap_or_default().to_string();
    let raw_name = header("x-file-name");
    let name = std::path::Path::new(&percent_decode(&raw_name))
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| CmdError::Failed("the server sent no usable file name".into()))?
        .to_string();
    let etag = header("etag");
    let write_token = header("x-write-token");
    let bytes = resp.body_mut().read_to_vec().map_err(|e| CmdError::Failed(format!("download interrupted: {e}")))?;
    Ok(Fetched { bytes, name, etag, write_token })
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn fetch(_url: &str) -> Result<Fetched, CmdError> {
    Err(CmdError::Disabled("Open from Server is not available in the web build yet".into()))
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

#[cfg(test)]
mod tests {
    use super::put;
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
    fn sends_bearer_and_if_match_and_returns_new_etag() {
        let (url, server) = one_shot("HTTP/1.1 200 OK", "ETag: \"v4\"\r\n");
        let etag = put(&url, "tok-123", "\"v3\"", b"docx-bytes").unwrap();
        assert_eq!(etag, "\"v4\"");
        let request = server.join().unwrap().to_lowercase();
        assert!(request.starts_with("put /api/files/abc"));
        assert!(request.contains("authorization: bearer tok-123"));
        assert!(request.contains("if-match: \"v3\""));
    }

    #[test]
    fn percent_decoding_restores_the_name() {
        assert_eq!(super::percent_decode("Umowa%20Q3%20%C5%82%C3%B3d%C5%BA.docx"), "Umowa Q3 łódź.docx");
        assert_eq!(super::percent_decode("plain.xlsx"), "plain.xlsx");
        assert_eq!(super::percent_decode("broken%2"), "broken%2");
    }

    #[test]
    fn version_conflict_is_reported_and_not_retried() {
        let (url, server) = one_shot("HTTP/1.1 412 Precondition Failed", "");
        let err = put(&url, "tok", "\"v3\"", b"x").unwrap_err();
        assert!(err.to_string().contains("changed on the server"));
        server.join().unwrap();
    }
}
