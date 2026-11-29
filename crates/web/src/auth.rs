//! Password login with long-lived session cookies, so an installed app stays logged in.
//! Sessions survive restarts (kept in the data directory). Failed logins are slowed down and
//! limited, since the app may sit behind a public reverse proxy.

use log::warn;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const COOKIE: &str = "dc_session";
const SESSION_DAYS: u64 = 365;
const MAX_SESSIONS: usize = 200;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
const MAX_FAILURES: usize = 10;

pub struct Auth {
  password: String,
  sessions: Mutex<VecDeque<String>>,
  failures: Mutex<VecDeque<Instant>>,
  file: PathBuf,
}

pub enum LoginError {
  Wrong,
  TooMany,
}

impl Auth {
  pub fn new(password: String, data_dir: &Path) -> Self {
    let file = data_dir.join("sessions.json");
    let sessions = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    Self { password, sessions: Mutex::new(sessions), failures: Mutex::new(VecDeque::new()), file }
  }

  fn save(&self, sessions: &VecDeque<String>) {
    let json = serde_json::to_vec(sessions).expect("serializable");
    if let Err(e) = crate::write_private(&self.file, &json) {
      warn!("could not save {}: {e}", self.file.display());
    }
  }

  pub fn session_valid(&self, cookie_header: Option<&str>) -> bool {
    match session_token(cookie_header) {
      Some(t) => self.sessions.lock().unwrap().iter().any(|s| constant_time_eq(s.as_bytes(), t.as_bytes())),
      None => false,
    }
  }

  /// Checks the password; on success returns a new session token.
  pub fn login(&self, attempt: &str) -> Result<String, LoginError> {
    {
      let mut failures = self.failures.lock().unwrap();
      while failures.front().is_some_and(|t| t.elapsed() > FAILURE_WINDOW) {
        failures.pop_front();
      }
      if failures.len() >= MAX_FAILURES {
        return Err(LoginError::TooMany);
      }
    }
    if !constant_time_eq(attempt.as_bytes(), self.password.as_bytes()) {
      self.failures.lock().unwrap().push_back(Instant::now());
      std::thread::sleep(Duration::from_secs(1));
      return Err(LoginError::Wrong);
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("system random source");
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut sessions = self.sessions.lock().unwrap();
    sessions.push_back(token.clone());
    while sessions.len() > MAX_SESSIONS {
      sessions.pop_front();
    }
    self.save(&sessions);
    Ok(token)
  }

  pub fn logout(&self, cookie_header: Option<&str>) {
    if let Some(t) = session_token(cookie_header) {
      let mut sessions = self.sessions.lock().unwrap();
      sessions.retain(|s| s != t);
      self.save(&sessions);
    }
  }

  pub fn set_cookie(token: &str, secure: bool) -> String {
    format!(
      "{COOKIE}={token}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax{}",
      SESSION_DAYS * 86400,
      if secure { "; Secure" } else { "" }
    )
  }

  pub fn clear_cookie(secure: bool) -> String {
    format!("{COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax{}", if secure { "; Secure" } else { "" })
  }
}

fn session_token(cookie_header: Option<&str>) -> Option<&str> {
  cookie_header?
    .split(';')
    .filter_map(|kv| kv.trim().split_once('='))
    .find(|(k, _)| *k == COOKIE)
    .map(|(_, v)| v)
    .filter(|v| !v.is_empty())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
  let mut diff = (a.len() ^ b.len()) as u8 | ((a.len() ^ b.len()) >> 8) as u8;
  for i in 0..a.len().max(b.len()) {
    diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0xff);
  }
  diff == 0
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn compares() {
    assert!(constant_time_eq(b"secret", b"secret"));
    assert!(!constant_time_eq(b"secret", b"secreT"));
    assert!(!constant_time_eq(b"secret", b"secret1"));
    assert!(!constant_time_eq(b"", b"x"));
  }

  #[test]
  fn reads_cookie() {
    assert_eq!(session_token(Some("a=1; dc_session=abc; b=2")), Some("abc"));
    assert_eq!(session_token(Some("dc_session=")), None);
    assert_eq!(session_token(None), None);
  }
}
