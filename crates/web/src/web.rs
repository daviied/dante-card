//! HTTP server: the web app's files and a small JSON API. TLS is the reverse proxy's job.
//!
//! The API needs a login (session cookie). The app's static files are public.
//! Requests are only accepted for IP-address, `.local`, localhost, this machine's or allowed host
//! names (stops DNS rebinding from web pages), and changes need an `X-Dante-Card` header
//! (stops cross-site forms).

use crate::auth::{Auth, LoginError};
use crate::hub::{Hub, Route, RxRef};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::net::IpAddr;
use std::sync::Arc;
use tiny_http::{Header, Method, Request, Response, Server};

pub struct Context {
  pub auth: Auth,
  pub hub: Arc<Hub>,
  pub http_port: u16,
  pub hostname: String,
  pub ips: Vec<IpAddr>,
  pub allowed_hosts: Vec<String>,
}

struct Asset {
  path: &'static str,
  mime: &'static str,
  body: &'static [u8],
}

macro_rules! asset {
  ($path:literal, $file:literal, $mime:literal) => {
    Asset { path: $path, mime: $mime, body: include_bytes!(concat!("../../../web/", $file)) }
  };
}

const ASSETS: &[Asset] = &[
  asset!("/", "index.html", "text/html; charset=utf-8"),
  asset!("/app.js", "app.js", "text/javascript; charset=utf-8"),
  asset!("/card.js", "card.js", "text/javascript; charset=utf-8"),
  asset!("/style.css", "style.css", "text/css; charset=utf-8"),
  asset!("/sw.js", "sw.js", "text/javascript; charset=utf-8"),
  asset!("/manifest.webmanifest", "manifest.webmanifest", "application/manifest+json"),
  asset!("/icon.svg", "icon.svg", "image/svg+xml"),
  asset!("/icon-192.png", "icon-192.png", "image/png"),
  asset!("/icon-512.png", "icon-512.png", "image/png"),
  asset!("/icon-maskable-512.png", "icon-maskable-512.png", "image/png"),
  asset!("/apple-touch-icon.png", "apple-touch-icon.png", "image/png"),
];

pub fn serve(server: Server, ctx: Arc<Context>) {
  for request in server.incoming_requests() {
    let ctx = ctx.clone();
    std::thread::spawn(move || handle(request, &ctx));
  }
}

fn header(name: &str, value: &str) -> Header {
  Header::from_bytes(name.as_bytes().to_vec(), value.as_bytes().to_vec()).expect("valid header")
}

fn json_response(status: u16, value: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
  Response::from_data(serde_json::to_vec(value).unwrap())
    .with_status_code(status)
    .with_header(header("Content-Type", "application/json"))
    .with_header(header("Cache-Control", "no-store"))
}

fn request_header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
  request.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

fn host_allowed(ctx: &Context, host: Option<&str>) -> bool {
  let Some(host) = host else { return true };
  let name = if host.starts_with('[') {
    host.trim_start_matches('[').split(']').next().unwrap_or("")
  } else {
    host.rsplit_once(':').map_or(host, |(h, _)| h)
  }
  .to_ascii_lowercase();
  name.parse::<IpAddr>().is_ok()
    || name == "localhost"
    || name.ends_with(".local")
    || name == ctx.hostname.to_ascii_lowercase()
    || ctx.allowed_hosts.iter().any(|h| h == "*" || h.trim().eq_ignore_ascii_case(&name))
}

fn handle(mut request: Request, ctx: &Context) {
  // Behind a TLS-terminating reverse proxy the cookie must still be marked Secure.
  let secure = request_header(&request, "X-Forwarded-Proto").is_some_and(|p| p.eq_ignore_ascii_case("https"));
  if !host_allowed(ctx, request_header(&request, "Host")) {
    let _ = request.respond(Response::from_string("unknown host name; add it to DANTE_CARD_ALLOW_HOSTS").with_status_code(421));
    return;
  }
  let url = request.url().to_string();
  let (path, query) = url.split_once('?').unwrap_or((&url, ""));
  let path = path.to_string();
  let method = request.method().clone();

  if method == Method::Get {
    if let Some(a) = ASSETS.iter().find(|a| a.path == path || (a.path == "/" && path == "/index.html")) {
      let cache = if a.mime.starts_with("image/") { "public, max-age=86400" } else { "no-cache" };
      let _ = request.respond(
        Response::from_data(a.body).with_header(header("Content-Type", a.mime)).with_header(header("Cache-Control", cache)),
      );
      return;
    }
  }

  let cookie = request_header(&request, "Cookie").map(str::to_string);
  let logged_in = ctx.auth.session_valid(cookie.as_deref());
  let public = matches!(path.as_str(), "/api/session" | "/api/login");
  if !logged_in && !public {
    let _ = request.respond(json_response(401, &json!({"error": "login required"})));
    return;
  }

  let response = match (method, path.as_str()) {
    (Method::Get, "/api/session") => json_response(200, &json!({"logged_in": logged_in})),
    (Method::Post, "/api/login" | "/api/logout") => {
      if request_header(&request, "X-Dante-Card").is_none() {
        json_response(403, &json!({"error": "missing X-Dante-Card header"}))
      } else if path == "/api/logout" {
        ctx.auth.logout(cookie.as_deref());
        json_response(200, &json!({"ok": true})).with_header(header("Set-Cookie", &Auth::clear_cookie(secure)))
      } else {
        #[derive(Deserialize)]
        struct Req {
          password: String,
        }
        let mut body = String::new();
        let _ = request.as_reader().take(4096).read_to_string(&mut body);
        match parse::<Req>(&body).map(|r| ctx.auth.login(&r.password)) {
          Ok(Ok(token)) => json_response(200, &json!({"ok": true}))
            .with_header(header("Set-Cookie", &Auth::set_cookie(&token, secure))),
          Ok(Err(LoginError::Wrong)) => json_response(401, &json!({"error": "wrong password"})),
          Ok(Err(LoginError::TooMany)) => json_response(429, &json!({"error": "too many attempts, wait a minute"})),
          Err(_) => json_response(400, &json!({"error": "bad request"})),
        }
      }
    }
    (Method::Get, "/api/info") => json_response(
      200,
      &json!({
        "hostname": ctx.hostname,
        "ips": ctx.ips,
        "http_port": ctx.http_port,
        "version": env!("CARGO_PKG_VERSION"),
      }),
    ),
    (Method::Get, "/api/state") => {
      let since: Option<u64> = query.split('&').find_map(|kv| kv.strip_prefix("since=")).and_then(|v| v.parse().ok());
      if since.is_some() && since == Some(ctx.hub.version()) {
        json_response(200, &json!({"version": since, "unchanged": true}))
      } else {
        json_response(200, &serde_json::to_value(ctx.hub.snapshot()).unwrap())
      }
    }
    (Method::Get, "/api/presets") => json_response(200, &json!(ctx.hub.presets())),
    (Method::Post, p) if p.starts_with("/api/") => {
      if request_header(&request, "X-Dante-Card").is_none() {
        json_response(403, &json!({"error": "missing X-Dante-Card header"}))
      } else {
        let mut body = String::new();
        let _ = request.as_reader().take(1 << 20).read_to_string(&mut body);
        match post(ctx, p, &body) {
          Ok(v) => json_response(200, &v),
          Err(e) => json_response(400, &json!({"error": format!("{e:#}")})),
        }
      }
    }
    _ => json_response(404, &json!({"error": "not found"})),
  };
  let _ = request.respond(response);
}

fn parse<T: for<'de> Deserialize<'de>>(body: &str) -> anyhow::Result<T> {
  Ok(serde_json::from_str(body)?)
}

fn errors(list: Vec<String>) -> Value {
  json!({"ok": list.is_empty(), "errors": list})
}

fn post(ctx: &Context, path: &str, body: &str) -> anyhow::Result<Value> {
  let hub = &ctx.hub;
  Ok(match path {
    "/api/subscribe" => {
      #[derive(Deserialize)]
      struct Req {
        routes: Vec<Route>,
      }
      errors(hub.subscribe(&parse::<Req>(body)?.routes))
    }
    "/api/unsubscribe" => {
      #[derive(Deserialize)]
      struct Req {
        channels: Vec<RxRef>,
      }
      errors(hub.unsubscribe(&parse::<Req>(body)?.channels))
    }
    "/api/rename" => {
      #[derive(Deserialize)]
      struct Req {
        device: String,
        direction: String,
        channel: u16,
        name: String,
      }
      let r: Req = parse(body)?;
      hub.rename(&r.device, r.direction == "rx", r.channel, r.name.trim())?;
      json!({"ok": true})
    }
    "/api/refresh" => {
      hub.kick();
      json!({"ok": true})
    }
    "/api/devices/add" => {
      #[derive(Deserialize)]
      struct Req {
        address: String,
      }
      let addr = crate::parse_device_addr(&parse::<Req>(body)?.address)?;
      json!({"ok": true, "name": hub.add_manual(addr, true)?})
    }
    "/api/devices/forget" => {
      #[derive(Deserialize)]
      struct Req {
        device: String,
      }
      hub.forget(&parse::<Req>(body)?.device);
      json!({"ok": true})
    }
    "/api/presets/save" => {
      #[derive(Deserialize)]
      struct Req {
        name: String,
        #[serde(default)]
        devices: Vec<String>,
      }
      let r: Req = parse(body)?;
      json!({"ok": true, "preset": hub.save_preset(&r.name, &r.devices)?})
    }
    "/api/presets/apply" | "/api/presets/delete" => {
      #[derive(Deserialize)]
      struct Req {
        name: String,
      }
      let name = parse::<Req>(body)?.name;
      if path.ends_with("apply") {
        errors(hub.apply_preset(&name)?)
      } else {
        hub.delete_preset(&name);
        json!({"ok": true})
      }
    }
    // Everything the native agent does (status, settings, mixer, Bluetooth, Spotify, logs):
    // the body is one agent request, e.g. {"op": "status"}.
    "/api/card" => crate::agent_client::call(&parse::<dc_proto::agent::Request>(body)?)?,
    _ => anyhow::bail!("not found"),
  })
}
