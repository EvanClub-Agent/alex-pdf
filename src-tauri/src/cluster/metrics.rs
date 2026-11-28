//! 无锁原子负载遥测、RAII 计数守卫、CAS 准入租约表与节点熔断器。

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::wps_com::types::{DocumentKind, Engine};
use dashmap::DashMap;
use uuid::Uuid;

use super::types::{CIRCUIT_FAILURE_THRESHOLD, CIRCUIT_OPEN_SECS, LEASE_TTL_SECS};

const INITIAL_EWMA_LATENCY_MS: u64 = 1_800;

/// 本机实时负载与吞吐计数（全部采用无锁原子操作，热路径零互斥锁）。
pub struct LocalLoadMetrics {
  occupied: AtomicU32,
  pub in_flight: AtomicU32,
  pub queued_tasks: AtomicU32,
  pub reserved_leases: AtomicU32,
  pub ewma_latency_ms: AtomicU64,
  pub total_handled_local: AtomicU64,
  pub total_handled_peer: AtomicU64,
  pub total_failures: AtomicU64,
  pub consecutive_com_failures: AtomicU32,
}

impl Default for LocalLoadMetrics {
  fn default() -> Self {
    Self::new()
  }
}

impl LocalLoadMetrics {
  pub fn new() -> Self {
    Self {
      in_flight: AtomicU32::new(0),
      queued_tasks: AtomicU32::new(0),
      occupied: AtomicU32::new(0),
      reserved_leases: AtomicU32::new(0),
      ewma_latency_ms: AtomicU64::new(INITIAL_EWMA_LATENCY_MS),
      total_handled_local: AtomicU64::new(0),
      total_handled_peer: AtomicU64::new(0),
      total_failures: AtomicU64::new(0),
      consecutive_com_failures: AtomicU32::new(0),
    }
  }

  pub fn enter_queue(self: &Arc<Self>) -> QueueGuard {
    self.occupied.fetch_add(1, Ordering::AcqRel);
    self.queue_for_owned_slot()
  }

  fn reserve(&self, cap: u32) -> bool {
    self
      .occupied
      .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
        if n < cap {
          Some(n + 1)
        } else {
          None
        }
      })
      .is_ok()
  }

  pub fn try_enter_queue(self: &Arc<Self>, cap: u32) -> Option<QueueGuard> {
    self.reserve(cap).then(|| self.queue_for_owned_slot())
  }

  fn queue_for_owned_slot(self: &Arc<Self>) -> QueueGuard {
    self.queued_tasks.fetch_add(1, Ordering::AcqRel);
    QueueGuard {
      metrics: self.clone(),
      active: true,
    }
  }

  /// 使用无锁 CAS 更新指数移动平均耗时：`0.7 * old + 0.3 * sample`。
  pub fn record_latency_sample(&self, sample_ms: u64) {
    let clamped = sample_ms.clamp(20, 600_000);
    let _ = self
      .ewma_latency_ms
      .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
        let next = (old.saturating_mul(7) + clamped.saturating_mul(3)) / 10;
        Some(next.max(20))
      });
  }

  pub fn seed_latency_ms(&self, sample_ms: u64) {
    self
      .ewma_latency_ms
      .store(sample_ms.clamp(20, 600_000), Ordering::Release);
  }

  pub fn record_success(&self, from_peer: bool, duration_ms: u64) {
    self.consecutive_com_failures.store(0, Ordering::Release);
    self.record_latency_sample(duration_ms);
    if from_peer {
      self.total_handled_peer.fetch_add(1, Ordering::Relaxed);
    } else {
      self.total_handled_local.fetch_add(1, Ordering::Relaxed);
    }
  }

  pub fn record_failure(&self, is_com_fault: bool) -> u32 {
    self.total_failures.fetch_add(1, Ordering::Relaxed);
    if is_com_fault {
      self.consecutive_com_failures.fetch_add(1, Ordering::AcqRel) + 1
    } else {
      self.consecutive_com_failures.load(Ordering::Acquire)
    }
  }
}

/// RAII 排队计数守卫：任务拿到并发许可进入执行或提前取消时自动递减 `queued_tasks`。
pub struct QueueGuard {
  metrics: Arc<LocalLoadMetrics>,
  active: bool,
}

impl QueueGuard {
  /// 当任务拿到 `Semaphore` 许可正式转入 `InFlightGuard` 时显式释放排队位。
  pub fn promote_to_in_flight(mut self) -> InFlightGuard {
    if self.active {
      self.active = false;
      self.metrics.queued_tasks.fetch_sub(1, Ordering::AcqRel);
    }
    self.metrics.in_flight.fetch_add(1, Ordering::AcqRel);
    InFlightGuard {
      metrics: self.metrics.clone(),
    }
  }
}

impl Drop for QueueGuard {
  fn drop(&mut self) {
    if self.active {
      self.metrics.occupied.fetch_sub(1, Ordering::AcqRel);
      self.metrics.queued_tasks.fetch_sub(1, Ordering::AcqRel);
    }
  }
}

/// RAII 执行中计数守卫：无论转换成功、报错、超时还是客户端断连，离开作用域自动递减 `in_flight`。
pub struct InFlightGuard {
  metrics: Arc<LocalLoadMetrics>,
}

impl Drop for InFlightGuard {
  fn drop(&mut self) {
    self.metrics.occupied.fetch_sub(1, Ordering::AcqRel);
    self.metrics.in_flight.fetch_sub(1, Ordering::AcqRel);
  }
}

/// 两阶段准入控制租约池：防止多台设备同时向同一空闲节点并发倾倒大文件造成惊群过载。
#[derive(Clone)]
pub struct LeaseTerms {
  pub origin: String,
  pub kind: DocumentKind,
  pub engine: Option<Engine>,
  pub size: u64,
}

pub struct LeaseTable {
  leases: DashMap<Uuid, (Instant, LeaseTerms)>,
  ttl: Duration,
}

impl Default for LeaseTable {
  fn default() -> Self {
    Self::new(Duration::from_secs(LEASE_TTL_SECS))
  }
}

impl LeaseTable {
  pub fn new(ttl: Duration) -> Self {
    Self {
      leases: DashMap::new(),
      ttl,
    }
  }

  pub fn sweep_expired(&self, metrics: &LocalLoadMetrics) {
    let now = Instant::now();
    let mut expired = Vec::new();
    for entry in self.leases.iter() {
      if now.duration_since(entry.value().0) >= self.ttl {
        expired.push(*entry.key());
      }
    }
    for id in expired {
      if self.leases.remove(&id).is_some() {
        metrics.reserved_leases.fetch_sub(1, Ordering::AcqRel);
        metrics.occupied.fetch_sub(1, Ordering::AcqRel);
      }
    }
  }

  /// 原子校验容量并占用 1 个临时租约槽位。
  pub fn try_acquire(
    &self,
    metrics: &LocalLoadMetrics,
    max_shared_queue: u32,
    terms: LeaseTerms,
  ) -> Option<Uuid> {
    self.sweep_expired(metrics);
    if !metrics.reserve(max_shared_queue) {
      return None;
    }
    let id = Uuid::new_v4();
    metrics.reserved_leases.fetch_add(1, Ordering::AcqRel);
    self.leases.insert(id, (Instant::now(), terms));
    Some(id)
  }

  pub fn consume(
    &self,
    metrics: &Arc<LocalLoadMetrics>,
    id: Uuid,
    origin: &str,
  ) -> Option<(QueueGuard, LeaseTerms)> {
    self.sweep_expired(metrics);
    let (_, (_, terms)) = self
      .leases
      .remove_if(&id, |_, (_, terms)| terms.origin == origin)?;
    let queue = metrics.queue_for_owned_slot();
    metrics.reserved_leases.fetch_sub(1, Ordering::AcqRel);
    Some((queue, terms))
  }
}

/// 唯一的半开探测令牌属于实际派发请求。取消、429、文档错误都能通过守卫释放它。
pub struct PeerCircuitBreaker {
  state: parking_lot::Mutex<CircuitState>,
  cooldown: Duration,
}

#[derive(Default)]
struct CircuitState {
  failures: u32,
  opened: Option<Instant>,
  probe: Option<Uuid>,
}

impl Default for PeerCircuitBreaker {
  fn default() -> Self {
    Self::new(Duration::from_secs(CIRCUIT_OPEN_SECS))
  }
}

impl PeerCircuitBreaker {
  pub fn new(cooldown: Duration) -> Self {
    Self {
      state: Default::default(),
      cooldown,
    }
  }

  pub fn state_label(&self) -> &'static str {
    match self.state.lock().opened {
      None => "closed",
      Some(t) if t.elapsed() < self.cooldown => "open",
      Some(_) => "half_open",
    }
  }

  pub fn is_eligible(&self) -> bool {
    let state = self.state.lock();
    state.probe.is_none() && state.opened.is_none_or(|t| t.elapsed() >= self.cooldown)
  }

  pub fn begin_request(&self) -> Option<CircuitPermit> {
    let mut state = self.state.lock();
    if let Some(t) = state.opened {
      if t.elapsed() < self.cooldown || state.probe.is_some() {
        return None;
      }
      let id = Uuid::new_v4();
      state.probe = Some(id);
      return Some(CircuitPermit(Some(id)));
    }
    Some(CircuitPermit(None))
  }

  pub fn release(&self, permit: &CircuitPermit) {
    if let Some(id) = permit.0 {
      let mut state = self.state.lock();
      if state.probe == Some(id) {
        state.probe = None;
      }
    }
  }

  pub fn on_success(&self) {
    *self.state.lock() = CircuitState::default();
  }

  pub fn on_failure(&self) {
    let mut state = self.state.lock();
    state.failures = state.failures.saturating_add(1);
    if state.failures >= CIRCUIT_FAILURE_THRESHOLD {
      state.opened = Some(Instant::now());
      state.probe = None;
    }
  }

  pub fn trip_open(&self) {
    *self.state.lock() = CircuitState {
      failures: CIRCUIT_FAILURE_THRESHOLD,
      opened: Some(Instant::now()),
      probe: None,
    };
  }
}

pub struct CircuitPermit(Option<Uuid>);

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn lease_table_enforces_capacity_and_sweeps_expired() {
    let metrics = Arc::new(LocalLoadMetrics::new());
    let table = LeaseTable::new(Duration::from_millis(15));

    let terms = LeaseTerms {
      origin: "node".into(),
      kind: DocumentKind::Word,
      engine: None,
      size: 1,
    };
    let l1 = table.try_acquire(&metrics, 2, terms.clone()).expect("slot 1");
    let _l2 = table.try_acquire(&metrics, 2, terms.clone()).expect("slot 2");
    assert!(table.try_acquire(&metrics, 2, terms.clone()).is_none());

    assert!(table.consume(&metrics, l1, "other").is_none());
    let (upload, _) = table.consume(&metrics, l1, "node").unwrap();
    assert!(table.try_acquire(&metrics, 2, terms.clone()).is_none());
    let running = upload.promote_to_in_flight();
    assert!(table.try_acquire(&metrics, 2, terms.clone()).is_none());
    drop(running);
    assert_eq!(metrics.reserved_leases.load(Ordering::Acquire), 1);

    std::thread::sleep(Duration::from_millis(25));
    table.sweep_expired(&metrics);
    assert_eq!(metrics.reserved_leases.load(Ordering::Acquire), 0);
  }

  #[test]
  fn circuit_breaker_opens_and_recovers_via_half_open_probe() {
    let cb = PeerCircuitBreaker::new(Duration::from_millis(20));
    assert_eq!(cb.state_label(), "closed");
    assert!(cb.begin_request().is_some());

    cb.on_failure();
    assert_eq!(cb.state_label(), "closed");
    cb.on_failure();
    assert_eq!(cb.state_label(), "open");
    assert!(!cb.begin_request().is_some());

    std::thread::sleep(Duration::from_millis(25));
    assert_eq!(cb.state_label(), "half_open");
    assert!(cb.is_eligible());
    assert!(cb.is_eligible());
    // Only one concurrent probe is allowed in half-open state.
    let first = cb.begin_request().unwrap();
    assert!(cb.begin_request().is_none());
    cb.release(&first);
    let next = cb.begin_request().unwrap();
    cb.release(&first);
    assert!(cb.begin_request().is_none());
    cb.release(&next);

    cb.on_success();
    assert_eq!(cb.state_label(), "closed");
    assert!(cb.begin_request().is_some());
  }
}
