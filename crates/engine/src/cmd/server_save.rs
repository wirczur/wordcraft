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
    fn version_conflict_is_reported_and_not_retried() {
        let (url, server) = one_shot("HTTP/1.1 412 Precondition Failed", "");
        let err = put(&url, "tok", "\"v3\"", b"x").unwrap_err();
        assert!(err.to_string().contains("changed on the server"));
        server.join().unwrap();
    }
}
