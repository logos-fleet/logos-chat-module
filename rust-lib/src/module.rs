//! Singleton module state plus pure helpers.
//!
//! State is split across two independent locks so the fast read methods never
//! wait on slow libchat work:
//! * [`ModuleHandle`] (the [`module`] singleton) guards the [`Client`], once
//!   it has started (`actions::start` builds it after `_init` returns, as the
//!   contact registry allows). The outbound calls (create/send) take this lock
//!   for the libchat crypto; they return without blocking on the network
//!   (publish is async).
//! * [`with_display`]/[`with_display_mut`] guard the conversations
//!   ([`Display`]): their rows, `chat.db` behind them (which holds the
//!   messages), delivery state, and the address. The read methods
//!   (`get_messages`/`get_message`/`list_conversations`/`status`/`get_address`)
//!   lock only this, so they return promptly even while the client lock is held
//!   for a long send, and they answer before libchat has started.
//!
//! A mutation locks the client (for the libchat call) then the display (to
//! record the result) — never the reverse — so the two locks can't deadlock.
//! Inbound decryption runs inside the client's own worker; the event consumer
//! takes only the display lock to record the result, so it never waits on the
//! client lock either.

use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use components::{CachedAuth, HttpAuthClient};
use logos_account::Account;
use logos_generic_chat::{ChatClient, ContactRegistry, SqliteStore};
use rusqlite::Connection;

use crate::delivery::{SdkDelivery, SdkPublisher};
use crate::names::Names;
use crate::persistence::AppState;

/// The chat client as this module configures it: an installation of the
/// account kept in `chat.db`, the `delivery_module`-backed [`SdkDelivery`]
/// transport, the contact registry and account logs, and an in-memory store.
pub(crate) type Client =
    ChatClient<SdkDelivery, ContactRegistry<SdkPublisher>, CachedAuth<HttpAuthClient>, SqliteStore>;

/// Whether libchat's state persists across restarts. Off: the installation and
/// MLS/crypto state are ephemeral.
pub(crate) const LIBCHAT_PERSISTENCE_ENABLED: bool = false;

// ── Delivery state ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeliveryStateKind {
    Initialising,
    Online,
    Offline,
    Error,
    Stopped,
}

impl DeliveryStateKind {
    /// Lowercase wire form — the `delivery_state` value carried by the
    /// `delivery_state_changed` event and the `Status` record.
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryStateKind::Initialising => "initialising",
            DeliveryStateKind::Online => "online",
            DeliveryStateKind::Offline => "offline",
            DeliveryStateKind::Error => "error",
            DeliveryStateKind::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveryState {
    pub state: DeliveryStateKind,
    pub detail: String,
    /// `delivery_module` is `Running`, so connectivity events drive Online/Offline.
    pub started: bool,
}

impl DeliveryState {
    pub fn initialising() -> Self {
        Self {
            state: DeliveryStateKind::Initialising,
            detail: String::new(),
            started: false,
        }
    }

    pub fn stopped() -> Self {
        Self {
            state: DeliveryStateKind::Stopped,
            detail: String::new(),
            started: false,
        }
    }
}

// ── ModuleState (client lock) ────────────────────────────────────────────────

/// libchat's client, once it has started.
pub(crate) struct ModuleState {
    /// The start (`actions::start`) this client belongs to, so a stop that
    /// outlived its deadline never takes a later start's client.
    pub instance: u64,
    pub client: Client,
    /// The account kept in `chat.db`, which `set_display_name` publishes under.
    pub account: Account<HttpAuthClient>,
    /// Event consumer worker handle.
    pub event_thread: Option<JoinHandle<()>>,
}

/// Unreachable under `panic = "abort"`.
#[derive(Debug)]
pub(crate) struct LockPoisoned;

pub(crate) struct ModuleHandle {
    inner: Mutex<Option<ModuleState>>,
}

impl ModuleHandle {
    const fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    pub(crate) fn with_state_mut<R>(
        &self,
        f: impl FnOnce(&mut ModuleState) -> R,
    ) -> Result<Option<R>, LockPoisoned> {
        let mut guard = self.inner.lock().map_err(|_| LockPoisoned)?;
        Ok(guard.as_mut().map(f))
    }

    /// Installs a started client. Refused, handing it back, when one is
    /// installed already.
    pub(crate) fn install(&self, state: ModuleState) -> Result<(), ModuleState> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return Err(state);
        }
        *guard = Some(state);
        Ok(())
    }

    /// Takes the client `instance` installed, leaving any other start's.
    pub(crate) fn take(&self, instance: u64) -> Option<ModuleState> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|s| s.instance == instance) {
            guard.take()
        } else {
            None
        }
    }

    /// Holds the client lock for `held`, as a libchat call stuck in its
    /// transport would.
    #[cfg(test)]
    pub(crate) fn hold_for(&self, held: std::time::Duration) {
        let _guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::thread::sleep(held);
    }
}

static MODULE: OnceLock<ModuleHandle> = OnceLock::new();

pub(crate) fn module() -> &'static ModuleHandle {
    MODULE.get_or_init(ModuleHandle::new)
}

// ── Display (display lock) ──────────────────────────────────────────────────

pub(crate) struct Display {
    /// The start (`actions::start`) this display belongs to; 0 when stopped.
    pub instance: u64,
    pub state: AppState,
    pub chat_db: Option<Connection>,
    pub delivery_state: DeliveryState,
    pub address: String,
    pub own_name: String,
    pub names: Names,
}

impl Default for Display {
    fn default() -> Self {
        Self {
            instance: 0,
            state: AppState::default(),
            chat_db: None,
            delivery_state: DeliveryState::stopped(),
            address: String::new(),
            own_name: String::new(),
            names: Names::default(),
        }
    }
}

static DISPLAY: OnceLock<Mutex<Display>> = OnceLock::new();

fn display() -> &'static Mutex<Display> {
    DISPLAY.get_or_init(|| Mutex::new(Display::default()))
}

pub(crate) fn with_display<R>(f: impl FnOnce(&Display) -> R) -> R {
    let guard = display().lock().unwrap_or_else(|e| e.into_inner());
    f(&guard)
}

pub(crate) fn with_display_mut<R>(f: impl FnOnce(&mut Display) -> R) -> R {
    let mut guard = display().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

/// Serialises the tests that touch this module's process-wide state (the
/// display, the client, the running start, the published events).
#[cfg(test)]
pub(crate) fn global_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ── Pure helpers ──────────────────────────────────────────────────────────────

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn short_label(chat_id: &str) -> &str {
    let end = chat_id
        .char_indices()
        .nth(8)
        .map_or(chat_id.len(), |(i, _)| i);
    &chat_id[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_state_kind_is_lowercase_on_the_wire() {
        assert_eq!(DeliveryStateKind::Initialising.as_str(), "initialising");
        assert_eq!(DeliveryStateKind::Online.as_str(), "online");
        assert_eq!(DeliveryStateKind::Offline.as_str(), "offline");
        assert_eq!(DeliveryStateKind::Error.as_str(), "error");
        assert_eq!(DeliveryStateKind::Stopped.as_str(), "stopped");
    }
}
