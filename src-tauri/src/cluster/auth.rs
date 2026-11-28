//! 零外部重依赖的 RFC 2104 HMAC-SHA256 集群信标与 RPC 鉴权签名器（基于 `sha2`）。

use super::types::{HDR_NONCE, HDR_ORIGIN_NODE, HDR_SIGNATURE, HDR_TIMESTAMP};
use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use uuid::Uuid;

const BLOCK_SIZE: usize = 64;
pub const MAX_CLOCK_SKEW_SECS: i64 = 60;

/// 计算标准 RFC 2104 `HMAC-SHA256(key, message)`，返回 32 字节摘要。
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
  let mut normalized_key = [0u8; BLOCK_SIZE];
  if key.len() > BLOCK_SIZE {
    let hashed = Sha256::digest(key);
    normalized_key[..32].copy_from_slice(&hashed);
  } else {
    normalized_key[..key.len()].copy_from_slice(key);
  }

  let mut ipad = [0x36u8; BLOCK_SIZE];
  let mut opad = [0x5cu8; BLOCK_SIZE];
  for i in 0..BLOCK_SIZE {
    ipad[i] ^= normalized_key[i];
    opad[i] ^= normalized_key[i];
  }

  let mut inner = Sha256::new();
  inner.update(ipad);
  inner.update(message);
  let inner_hash = inner.finalize();

  let mut outer = Sha256::new();
  outer.update(opad);
  outer.update(inner_hash);
  outer.finalize().into()
}

pub fn hex_encode(bytes: &[u8]) -> String {
  const HEX: &[u8; 16] = b"0123456789abcdef";
  let mut out = String::with_capacity(bytes.len() * 2);
  for &b in bytes {
    out.push(HEX[(b >> 4) as usize] as char);
    out.push(HEX[(b & 0x0f) as usize] as char);
  }
  out
}

/// 常量时间比对，防止计时侧信道攻击。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
  if a.len() != b.len() {
    return false;
  }
  let mut diff = 0u8;
  for (&x, &y) in a.iter().zip(b.iter()) {
    diff |= x ^ y;
  }
  diff == 0
}

pub fn sign_message(secret: &str, timestamp_secs: i64, scope: &str, context: &str) -> String {
  let canonical = format!("ALEXPDF-V1|{}|{}|{}", timestamp_secs, scope, context);
  let mac = hmac_sha256(secret.as_bytes(), canonical.as_bytes());
  hex_encode(&mac)
}

pub fn verify_signature(
  expected_secret: Option<&str>,
  now_secs: i64,
  timestamp_secs: Option<i64>,
  provided_sig: Option<&str>,
  scope: &str,
  context: &str,
) -> bool {
  let Some(secret) = expected_secret.map(str::trim).filter(|s| !s.is_empty()) else {
    // 未配置集群口令时采用同网段开放互通模式。
    return true;
  };
  let (Some(ts), Some(sig)) = (timestamp_secs, provided_sig) else {
    return false;
  };
  if now_secs.abs_diff(ts) > MAX_CLOCK_SKEW_SECS as u64 {
    return false;
  }
  let expected = sign_message(secret, ts, scope, context);
  constant_time_eq(expected.as_bytes(), sig.trim().as_bytes())
}

/// A signed message is valid through timestamp + skew, including future-dated messages.
#[derive(Default)]
pub(crate) struct ReplayCache(Mutex<HashMap<Uuid, i64>>);

impl ReplayCache {
  pub fn accept(&self, nonce: Uuid, timestamp: i64, now: i64) -> bool {
    let mut seen = self.0.lock();
    seen.retain(|_, expires| *expires >= now);
    if seen.contains_key(&nonce) {
      return false;
    }
    seen.insert(nonce, timestamp.saturating_add(MAX_CLOCK_SKEW_SECS));
    true
  }
}

#[derive(Clone)]
pub(crate) struct Challenge {
  pub origin: String,
  pub nonce: Uuid,
  pub timestamp: i64,
  pub scope: String,
}

impl Challenge {
  pub fn new(origin: String, scope: &str) -> Self {
    Self {
      origin,
      scope: scope.to_owned(),
      nonce: Uuid::new_v4(),
      timestamp: chrono::Utc::now().timestamp(),
    }
  }

  fn context(&self) -> String {
    format!("{}|{}", self.nonce, self.origin)
  }

  pub fn authorize(
    &self,
    req: reqwest::RequestBuilder,
    secret: Option<&str>,
  ) -> reqwest::RequestBuilder {
    let req = req
      .header(HDR_ORIGIN_NODE, &self.origin)
      .header(HDR_NONCE, self.nonce.to_string())
      .header(HDR_TIMESTAMP, self.timestamp.to_string());
    match secret {
      Some(key) => req.header(
        HDR_SIGNATURE,
        sign_message(key, self.timestamp, &self.scope, &self.context()),
      ),
      None => req,
    }
  }

  pub fn verify(&self, key: &str, sig: Option<&str>, now: i64, seen: &ReplayCache) -> bool {
    verify_signature(
      Some(key),
      now,
      Some(self.timestamp),
      sig,
      &self.scope,
      &self.context(),
    ) && seen.accept(self.nonce, self.timestamp, now)
  }

  fn response_mac(&self, key: &str, bytes: &[u8]) -> String {
    let context = format!("{}|{}", self.context(), hex_encode(&Sha256::digest(bytes)));
    sign_message(key, self.timestamp, &format!("RESPONSE:{}", self.scope), &context)
  }

  pub async fn read_json<T: DeserializeOwned>(
    &self,
    response: reqwest::Response,
    key: Option<&str>,
  ) -> anyhow::Result<T> {
    let signature = response
      .headers()
      .get(HDR_SIGNATURE)
      .and_then(|v| v.to_str().ok())
      .map(str::to_owned);
    let bytes = response.bytes().await?;
    if let Some(key) = key {
      anyhow::ensure!(
        signature
          .is_some_and(|s| constant_time_eq(s.as_bytes(), self.response_mac(key, &bytes).as_bytes())),
        "节点响应未通过集群口令验证"
      );
    }
    Ok(serde_json::from_slice(&bytes)?)
  }
}

pub(crate) fn signed_json<T: Serialize>(
  status: axum::http::StatusCode,
  body: T,
  auth: Option<&(Challenge, String)>,
) -> axum::response::Response {
  use axum::response::IntoResponse;
  let bytes = match serde_json::to_vec(&body) {
    Ok(bytes) => bytes,
    Err(_) => return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
  };
  let sig = auth.map(|(challenge, key)| challenge.response_mac(key, &bytes));
  let mut response = (
    status,
    [(axum::http::header::CONTENT_TYPE, "application/json")],
    bytes,
  )
    .into_response();
  if let Some(sig) = sig {
    response
      .headers_mut()
      .insert(HDR_SIGNATURE, sig.parse().expect("hex signature"));
  }
  response
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn accepts_each_authenticated_nonce_once_and_binds_response_to_its_request() {
    let seen = ReplayCache::default();
    let request = Challenge::new("node-a".into(), "POST:/peer/v1/admit");
    let key = "test-cluster";
    let mac = sign_message(key, request.timestamp, &request.scope, &request.context());
    assert!(request.verify(key, Some(&mac), request.timestamp, &seen));
    assert!(!request.verify(key, Some(&mac), request.timestamp + 1, &seen));
    let other = Challenge::new(request.origin.clone(), &request.scope);
    assert_ne!(request.response_mac(key, b"one"), other.response_mac(key, b"one"));
    assert_ne!(
      request.response_mac(key, b"one"),
      request.response_mac(key, b"two")
    );
  }

  #[test]
  fn matches_rfc_4231_test_case_2() {
    let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
      hex_encode(&mac),
      "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
  }

  #[test]
  fn enforces_secret_and_replay_window() {
    let now = 1_700_000_000;
    let sig = sign_message("team-secret", now, "POST:/peer/v1/admit", "node-a");
    assert!(verify_signature(
      Some("team-secret"),
      now + 5,
      Some(now),
      Some(&sig),
      "POST:/peer/v1/admit",
      "node-a"
    ));
    // Wrong secret rejected
    assert!(!verify_signature(
      Some("wrong-secret"),
      now,
      Some(now),
      Some(&sig),
      "POST:/peer/v1/admit",
      "node-a"
    ));
    // Replay beyond 60s skew rejected
    assert!(!verify_signature(
      Some("team-secret"),
      now + 120,
      Some(now),
      Some(&sig),
      "POST:/peer/v1/admit",
      "node-a"
    ));
  }
}
