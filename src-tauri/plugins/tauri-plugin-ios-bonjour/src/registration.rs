//! One Bonjour registration: the platform-neutral half of the plugin.
//!
//! The engine's publish loop (`sync::discovery::publish`) asks for an advert
//! to go up, be replaced, or come down. This module keeps the ONE slot and
//! what this side believes is in it, and leaves the actual DNS-SD call to a
//! [`Registrar`] — the Swift plugin on iOS, a fake in the tests.
//!
//! # Rules
//!
//! - **One registration.** `publish` replaces; the slot never holds two.
//! - **Idempotent withdrawal.** `withdraw` on an empty slot is `Ok` without
//!   a plugin call. A withdraw that fails is remembered as "may still be up",
//!   so the next withdraw calls the plugin again instead of assuming.
//! - **Nothing is believed until the plugin confirms it.** A call that fails,
//!   times out, or is abandoned (its future dropped) leaves the slot
//!   [`Slot::Unknown`], never [`Slot::Live`].
//! - **Every error reaches the caller**, which retries with backoff.
//!
//! No socket is bound here or in the plugin: iroh already owns the UDP port,
//! and the advert only has to name it.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use crate::error::{Error, Result};
use crate::models::Service;

/// Boxed future, so [`Registrar`] stays object-safe without a macro crate
/// (same shape as `sync::discovery::publish::BoxFut`).
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How long a registration may take. The first one can wait on the Local
/// Network permission prompt, so this is generous; provisional until the
/// permission-recovery cases run on a device.
pub const REGISTER_TIMEOUT: Duration = Duration::from_secs(30);
/// `stop()` is a local call, so a withdrawal that takes this long is stuck.
pub const DEREGISTER_TIMEOUT: Duration = Duration::from_secs(5);

/// What actually registers a service with the system's DNS-SD daemon. On iOS
/// this is the Swift plugin; the tests use a fake.
pub trait Registrar: Send + Sync + 'static {
    /// Register `service`, replacing whatever this registrar had before.
    /// `Ok` only once the daemon accepted the registration.
    fn register<'a>(&'a self, service: &'a Service) -> BoxFut<'a, Result<()>>;
    /// Take the registration down. `Ok` also when nothing is registered.
    fn deregister(&self) -> BoxFut<'_, Result<()>>;
}

/// What this side believes is registered.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum Slot {
    /// Nothing is up, as far as this side knows.
    #[default]
    Empty,
    /// The plugin confirmed this service.
    Live(Service),
    /// The last call failed or timed out, so an advert may still be up.
    Unknown,
}

/// The single registration slot. Cheap to share behind an `Arc`.
pub struct Registration {
    registrar: Arc<dyn Registrar>,
    slot: Mutex<Slot>,
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration").finish_non_exhaustive()
    }
}

impl Registration {
    pub fn new(registrar: Arc<dyn Registrar>) -> Self {
        Self {
            registrar,
            slot: Mutex::new(Slot::Empty),
        }
    }

    /// What is believed to be up right now. No plugin call.
    pub async fn current(&self) -> Slot {
        self.slot.lock().await.clone()
    }

    /// Register `service`, replacing whatever was up. The slot is held across
    /// the call, so two publishes cannot interleave at the plugin.
    pub async fn publish(&self, service: Service) -> Result<()> {
        let mut slot = self.slot.lock().await;
        let mut call = Call::on(&mut slot);
        match bounded(
            REGISTER_TIMEOUT,
            "register",
            self.registrar.register(&service),
        )
        .await
        {
            Ok(()) => {
                call.settle(Slot::Live(service));
                Ok(())
            }
            Err(e) => {
                // The replaced advert may or may not have been taken down.
                call.settle(Slot::Unknown);
                Err(e)
            }
        }
    }

    /// Take the registration down. `Ok` when nothing is up; a second
    /// withdraw after a success makes no plugin call.
    pub async fn withdraw(&self) -> Result<()> {
        let mut slot = self.slot.lock().await;
        if *slot == Slot::Empty {
            return Ok(());
        }
        let mut call = Call::on(&mut slot);
        match bounded(
            DEREGISTER_TIMEOUT,
            "deregister",
            self.registrar.deregister(),
        )
        .await
        {
            Ok(()) => {
                call.settle(Slot::Empty);
                Ok(())
            }
            Err(e) => {
                // Not withdrawn: the advert may still be up, so stay in a
                // state that calls the plugin again.
                call.settle(Slot::Unknown);
                Err(e)
            }
        }
    }
}

/// A plugin call in progress. If the caller's future is dropped before the
/// call settles — the publish loop is aborted on every refresh and on stop —
/// the plugin may still complete it, so the slot must not keep believing the
/// state from before: it becomes [`Slot::Unknown`], and the next withdraw
/// reaches the plugin.
struct Call<'a> {
    slot: &'a mut Slot,
    settled: bool,
}

impl<'a> Call<'a> {
    fn on(slot: &'a mut Slot) -> Self {
        Self {
            slot,
            settled: false,
        }
    }

    fn settle(&mut self, slot: Slot) {
        *self.slot = slot;
        self.settled = true;
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        if !self.settled {
            *self.slot = Slot::Unknown;
        }
    }
}

/// Run a plugin call under a bound. The call's own result passes through;
/// only the bound turns into [`Error::Timeout`].
async fn bounded<T>(
    limit: Duration,
    op: &'static str,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(limit, fut).await {
        Ok(inner) => inner,
        Err(_) => Err(Error::Timeout(op)),
    }
}
