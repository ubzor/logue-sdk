//! wtefit-server — the native fitter as an HTTP sidecar.
//!
//! The browser sim (:8000) POSTs the raw .wav bytes to `POST /fit` and
//! receives the FitOutput JSON (the exact contract of the retired wasm
//! module — the UI's validateFitJson / .fit.json files keep working). The
//! fit runs natively with the full intra-fit thread pool (WTEFIT_THREADS,
//! default 4), and each request gets its own OS thread, so several
//! simultaneous fits run in parallel.
//!
//! Endpoints (CORS open — the sim lives on another origin/port):
//!   GET  /health — { ok, version, threads }
//!   POST /fit    — body = .wav bytes; optional header x-fit-seed (u64,
//!                  default 12345 — the same default as the old wasm fit_wav)
//!   OPTIONS *    — preflight
//!
//! Zero external dependencies: std::net + a minimal HTTP/1.1 reader.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Instant;

use wte_fit::fit::{self, Budget};

const MAX_BODY: usize = 8 * 1024 * 1024; // a 16k-sample wav is < 33 KB

fn main() {
    let port: u16 = std::env::var("WTEFIT_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8001);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("wtefit-server: cannot bind 127.0.0.1:{port}: {e}"));
    eprintln!(
        "wtefit-server: http://127.0.0.1:{port}  (fit threads: {})",
        fit::fit_threads()
    );
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                thread::spawn(move || handle(s));
            }
            Err(e) => eprintln!("wtefit-server: accept: {e}"),
        }
    }
}

/// Minimal HTTP/1.1 request: header block + Content-Length body.
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Request, (u16, String)> {
    // Read until the end of the header block (or the byte cap — the header
    // of a normal request is < 1 KB).
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut one = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        if buf.len() > MAX_BODY {
            return Err((431, "header too large".into()));
        }
        let n = stream.read(&mut one).map_err(|e| (400, e.to_string()))?;
        if n == 0 {
            return Err((400, "connection closed".into()));
        }
        buf.extend_from_slice(&one[..n]);
    }
    let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut headers = Vec::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let content_length = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .map(|(_, v)| v.parse::<usize>().unwrap_or(0));
    let mut body = buf[head_end..].to_vec();
    if let Some(cl) = content_length {
        if cl > MAX_BODY {
            return Err((413, "body too large (max 8 MiB)".into()));
        }
        while body.len() < cl {
            let n = stream.read(&mut one).map_err(|e| (400, e.to_string()))?;
            if n == 0 {
                return Err((400, "short body".into()));
            }
            body.extend_from_slice(&one[..n.min(cl - body.len())]);
        }
        body.truncate(cl);
    }
    Ok(Request { method, path, headers, body })
}

fn header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn respond(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &[u8]) {
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    out.push_str(std::str::from_utf8(body).unwrap_or("{}"));
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

fn json_err(msg: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "error": msg })).unwrap_or_else(|_| b"{}".to_vec())
}

fn handle(mut stream: TcpStream) {
    let t0 = Instant::now();
    let req = match read_request(&mut stream) {
        Ok(r) => r,
        Err((status, msg)) => {
            respond(&mut stream, status, "Error", "application/json", &json_err(&msg));
            return;
        }
    };
    let log = |status: u16| {
        eprintln!(
            "wtefit-server: {} {} -> {} ({:.1} ms, {} B)",
            req.method,
            req.path,
            status,
            t0.elapsed().as_secs_f64() * 1000.0,
            req.body.len()
        );
    };

    // CORS preflight (the sim's browser sends it for the cross-origin POST).
    if req.method == "OPTIONS" {
        let out = "HTTP/1.1 204 No Content\r\n\
            Access-Control-Allow-Origin: *\r\n\
            Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
            Access-Control-Allow-Headers: content-type, x-fit-seed\r\n\
            Access-Control-Max-Age: 86400\r\n\
            Content-Length: 0\r\n\
            Connection: close\r\n\r\n"
            .to_string();
        let _ = stream.write_all(out.as_bytes());
        log(204);
        return;
    }

    if req.method == "GET" && req.path == "/health" {
        let body = serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "threads": wte_fit::fit::fit_threads(),
        }))
        .unwrap_or_default();
        respond(&mut stream, 200, "OK", "application/json", &body);
        log(200);
        return;
    }

    if req.method == "POST" && req.path == "/fit" {
        // Seed: optional header, same default (12345) as the retired wasm
        // fit_wav. Source name: None — the contract's `source` field stays
        // null exactly as the wasm path produced.
        let seed = header(&req, "x-fit-seed")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(12345);
        match fit::fit_bytes(&req.body, None, Budget, seed) {
            Ok(out) => {
                let body = serde_json::to_vec(&out).unwrap_or_default();
                respond(&mut stream, 200, "OK", "application/json", &body);
                log(200);
            }
            Err(e) => {
                respond(
                    &mut stream,
                    400,
                    "Bad Request",
                    "application/json",
                    &json_err(&e.to_string()),
                );
                log(400);
            }
        }
        return;
    }

    respond(
        &mut stream,
        404,
        "Not Found",
        "application/json",
        &json_err("unknown route (GET /health, POST /fit)"),
    );
    log(404);
}
