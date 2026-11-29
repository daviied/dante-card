//! Talks to the native agent over its Unix socket (bind-mounted into the container).

use std::time::Duration;

use anyhow::{anyhow, Result};
use dc_proto::agent::Request;
use serde_json::Value;

/// Socket path; `DANTE_CARD_AGENT` overrides it.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn socket() -> String {
    std::env::var("DANTE_CARD_AGENT").unwrap_or_else(|_| dc_proto::agent::AGENT_SOCKET.to_owned())
}

#[cfg(unix)]
pub fn call(req: &Request) -> Result<Value> {
    let r = dc_proto::agent::call(&socket(), req, Duration::from_secs(8))
        .map_err(|e| anyhow!("the Dante Card agent does not answer ({e}); is dante-card-agent running and {} mounted?", socket()))?;
    if r.ok {
        Ok(r.data)
    } else {
        Err(anyhow!(r.error.unwrap_or_else(|| "failed".into())))
    }
}

#[cfg(not(unix))]
pub fn call(_req: &Request) -> Result<Value> {
    let _ = Duration::ZERO;
    Err(anyhow!("the agent socket needs Linux"))
}
