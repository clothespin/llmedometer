//! The minimal local web dashboard (`llmedomed --serve`).
//!
//! A tiny loopback HTTP server, built on [`tiny_http`] (no web framework, no
//! GUI dependencies), that exposes three routes:
//!
//!   * `GET /`           — the dashboard (embedded HTML, self-contained binary)
//!   * `GET /api/state`  — the current `StateFile` (includes the `active` set)
//!   * `GET /healthz`    — liveness probe
//!   * anything else     — `404`
//!
//! Design invariants:
//!
//! * **Zero provider API calls.** `--serve` is a pure reader. The watcher
//!   (`llmedomed --watch`) is the only process that talks to providers and the
//!   only writer of `latest.json`. This module never fetches a meter.
//! * **Reads fresh per request.** `/api/state` re-reads the state file on every
//!   call (no in-memory cache), so the dashboard tracks the watcher's latest
//!   snapshot. If the file is missing or corrupt it returns `503`, never stale
//!   or partial data.
//! * **Loopback by default.** Binds `127.0.0.1` unless `--bind` says otherwise;
//!   never LAN-open by default.
//!
//! "Active" animation signal: the watcher samples socket-level activity
//! (see `crate::activity`) and writes the result into the state file as
//! `active`; this module just serves it. Nothing here is harness-specific.

use std::io;
use std::path::PathBuf;

use tiny_http::{Header, Request, Response, Server, StatusCode};

/// The embedded dashboard page. Inlined at build time so the binary ships it
/// with no external file dependency.
const HTML: &str = include_str!("../web/index.html");

/// Everything the server needs to serve a request. Cloned per-request so the
/// handler stays cheap and testable.
#[derive(Debug, Clone)]
pub struct Dashboard {
    /// Where the watcher writes its snapshot (`~/.cache/llmedomed/latest.json`).
    pub state_file: PathBuf,
}

/// Map a request URL (leading slash, optional `?query`) to a route. Pure and
/// total — the `404` case is explicit so it is trivially testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Home,
    ApiState,
    Healthz,
    NotFound,
}

fn route(url: &str) -> Route {
    let path = url.split('?').next().unwrap_or(url);
    match path {
        "/" => Route::Home,
        "/api/state" => Route::ApiState,
        "/healthz" => Route::Healthz,
        _ => Route::NotFound,
    }
}

/// Build the `/api/state` response: the fresh state file, verbatim. Returns
/// `503` when the state file is missing or not valid JSON (we never serve a
/// stale or partial snapshot).
fn api_state(dash: &Dashboard) -> (StatusCode, String) {
    let raw = match std::fs::read_to_string(&dash.state_file) {
        Ok(r) => r,
        Err(_) => return (StatusCode(503), json_err("state file unavailable")),
    };
    if serde_json::from_str::<serde_json::Value>(&raw).is_err() {
        return (StatusCode(503), json_err("state file corrupt"));
    }
    (StatusCode(200), raw)
}

fn json_err(msg: &str) -> String {
    serde_json::json!({ "error": msg }).to_string()
}

fn send(req: Request, status: StatusCode, body: String, is_json: bool) -> io::Result<()> {
    let content_type = if is_json {
        "application/json; charset=utf-8"
    } else {
        "text/html; charset=utf-8"
    };
    // Static, always-valid headers: `from_bytes` can only fail on malformed
    // header text, which can't happen for these literals, so expect is fine.
    let type_header = Header::from_bytes(b"Content-Type".as_slice(), content_type.as_bytes())
        .expect("valid Content-Type header");
    let cache_header = Header::from_bytes(b"Cache-Control".as_slice(), b"no-store".as_slice())
        .expect("valid Cache-Control header");
    let response = Response::from_string(body)
        .with_status_code(status)
        .with_header(type_header)
        .with_header(cache_header);
    req.respond(response)
}

/// Handle a single request: route it, build the response, send it.
fn handle_one(dash: &Dashboard, req: Request) -> io::Result<()> {
    let url = req.url().to_string();
    let (status, body, is_json) = match route(&url) {
        Route::Home => (StatusCode(200), HTML.to_string(), false),
        Route::ApiState => {
            let (s, b) = api_state(dash);
            (s, b, true)
        }
        Route::Healthz => (StatusCode(200), "ok".to_string(), true),
        Route::NotFound => (StatusCode(404), json_err("not found"), true),
    };
    send(req, status, body, is_json)
}

/// Run the dashboard server until the process is killed (Ctrl-C / SIGTERM).
///
/// `bind` is a `host:port` (e.g. `127.0.0.1:47842`). tiny_http's model is one
/// connection handled at a time in this simple loop, which is plenty for a
/// local single-user dashboard and keeps the implementation lean.
pub fn serve(dash: &Dashboard, bind: &str) -> anyhow::Result<()> {
    let server = Server::http(bind).map_err(|e| anyhow::anyhow!("bind {bind}: {e}"))?;
    let addr = server.server_addr();
    eprintln!(
        "llmedomed dashboard on http://{addr}/\n  state: {}",
        dash.state_file.display()
    );
    while let Ok(req) = server.recv() {
        if let Err(e) = handle_one(dash, req) {
            eprintln!("request error: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // --- pure route matching -------------------------------------------------
    #[test]
    fn routes_map() {
        assert_eq!(route("/"), Route::Home);
        assert_eq!(route("/?x=1"), Route::Home);
        assert_eq!(route("/api/state"), Route::ApiState);
        assert_eq!(route("/api/state?x=1"), Route::ApiState);
        assert_eq!(route("/healthz"), Route::Healthz);
        assert_eq!(route("/nope"), Route::NotFound);
        assert_eq!(route("/api/state/extra"), Route::NotFound);
    }

    fn dash(state_file: &std::path::Path) -> Dashboard {
        Dashboard {
            state_file: state_file.to_path_buf(),
        }
    }

    /// Start a real server on an ephemeral loopback port, let it handle exactly
    /// `n` requests, then shut it down. Runs `f` against the live base URL.
    fn with_server(d: Dashboard, n: u32, f: impl FnOnce(&str)) {
        let server = Server::http("127.0.0.1:0").expect("bind");
        let addr = match server.server_addr() {
            tiny_http::ListenAddr::IP(ip) => ip,
            _ => panic!("expected an IP listen address"),
        };
        let base = format!("http://{addr}");
        let h = std::thread::spawn(move || {
            let mut count = 0u32;
            while count < n {
                match server.recv() {
                    Ok(req) => {
                        let _ = handle_one(&d, req);
                        count += 1;
                    }
                    Err(_) => break,
                }
            }
        });
        // Wait until the socket accepts connections.
        let mut ready = false;
        for _ in 0..100 {
            if std::net::TcpStream::connect(addr).is_ok() {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ready, "server did not come up");
        f(&base);
        h.join().unwrap();
    }

    fn get(base: &str, path: &str) -> reqwest::blocking::Response {
        reqwest::blocking::get(format!("{base}{path}")).expect("client")
    }

    #[test]
    fn healthz_ok() {
        let dir = std::env::temp_dir().join(format!("llmedo_serve_h_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let d = dash(&dir.join("latest.json"));
        with_server(d, 1, |base| {
            let r = get(base, "/healthz");
            assert_eq!(r.status(), 200);
            assert_eq!(r.text().unwrap(), "ok");
        });
    }

    #[test]
    fn unknown_path_404() {
        let dir = std::env::temp_dir().join(format!("llmedo_serve_404_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let d = dash(&dir.join("latest.json"));
        with_server(d, 1, |base| {
            let r = get(base, "/definitely/not/here");
            assert_eq!(r.status(), 404);
            let v: serde_json::Value = r.json().unwrap();
            assert_eq!(v["error"].as_str(), Some("not found"));
        });
    }

    #[test]
    fn home_serves_html() {
        let dir = std::env::temp_dir().join(format!("llmedo_serve_home_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let d = dash(&dir.join("latest.json"));
        with_server(d, 1, |base| {
            let r = get(base, "/");
            assert_eq!(r.status(), 200);
            let html = r.text().unwrap();
            assert!(html.contains("<html"));
            assert!(html.contains("llmedomed"));
        });
    }

    #[test]
    fn api_state_503_when_missing() {
        let dir = std::env::temp_dir().join(format!("llmedo_serve_503_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // latest.json intentionally absent.
        let d = dash(&dir.join("latest.json"));
        with_server(d, 1, |base| {
            let r = get(base, "/api/state");
            assert_eq!(r.status(), 503);
            let v: serde_json::Value = r.json().unwrap();
            assert_eq!(v["error"].as_str(), Some("state file unavailable"));
        });
    }

    #[test]
    fn api_state_serves_fresh_file() {
        let dir = std::env::temp_dir().join(format!("llmedo_serve_ok_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let state_path = dir.join("latest.json");
        // A minimal valid StateFile.
        std::fs::write(
            &state_path,
            r#"{"generated_at":"2026-09-16T00:00:00Z","providers":[],
                "headline":null,"degraded":0,"active":["anthropic"],"active_window_secs":15.0}"#,
        )
        .unwrap();
        let d = dash(&state_path);
        with_server(d, 1, |base| {
            let r = get(base, "/api/state");
            assert_eq!(r.status(), 200);
            let v: serde_json::Value = r.json().unwrap();
            assert!(v["providers"].is_array());
            assert_eq!(v["active"][0].as_str(), Some("anthropic"));
            assert_eq!(v["active_window_secs"].as_f64(), Some(15.0));
        });
    }

    #[test]
    fn api_state_503_when_corrupt() {
        let dir = std::env::temp_dir().join(format!("llmedo_serve_corrupt_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let state_path = dir.join("latest.json");
        std::fs::write(&state_path, "{ this is not json").unwrap();
        let d = dash(&state_path);
        with_server(d, 1, |base| {
            let r = get(base, "/api/state");
            assert_eq!(r.status(), 503);
            let v: serde_json::Value = r.json().unwrap();
            assert_eq!(v["error"].as_str(), Some("state file corrupt"));
        });
    }
}
