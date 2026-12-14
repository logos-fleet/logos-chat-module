//! Business operations. Each is a single semantic operation that owns its
//! locking: operations that call into libchat take the client lock ([`module`])
//! for the call; the read methods and the recording of results take the display
//! lock ([`with_display`]). A mutation takes the client lock then the display
//! lock — never the reverse — so the two can't deadlock.
//!
//! All `services.publish(...)` event emissions happen strictly AFTER releasing
//! any held mutex.
//!
//! [`start`] is what `_init` runs, and [`stop`] what `_destroy` runs [G1035].
//! `start` waits on nothing outside the machine [Fable C5]: it opens `chat.db`
//! and the account kept there, and leaves the contact registry and
//! `delivery_module` to threads. Until libchat's client is built, the reads
//! answer from `chat.db` and the methods that need libchat answer
//! [`CoreError::NotStarted`].

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use account_log::{
    AccountAddr, AccountEntry, AccountLog, AccountLogDraft, AccountLogError, Ed25519SigningKey,
    EntryData,
};
use components::{CachedAuth, HttpAuthClient};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use logos_account::{
    Account, AccountError, AccountProvider, AccountPublisher, AccountResolver, ChatRead, ChatWrite,
    ProfileRead, ProfileWrite,
};
use logos_generic_chat::{
    AuthService, ChatClient, ChatClientBuilder, ClientError, ContactRegistry, ConversationStore,
    DebugData, DeliveryReport, Event, GroupMetadata, InboundPayload, Installation,
    RegistrationService, RegistryPublishMode, SqliteStore, StorageConfig,
    Transport,
};
use logos_sdk::cbor::SizeSink;
use logos_sdk::typed::{BoundedText, Encode};
use logos_sdk::wipe::zero_bytes;
use message_store::{Direction, StoredMessage};

use crate::delivery::{DeliveryClientHandle, SdkDelivery, SdkPublisher, SendOutcomes, Subscribes};
use crate::display_name::DisplayNameError;
use crate::generated::chat_module_types::chat as t;
use crate::inbound::BootstrapCmd;
use crate::logos_module::{
    bounded_text_or_empty, bounded_text_truncate, map_delivery_state, truncate_utf8,
};
use crate::module::{
    module, now_ms, short_label, with_display, with_display_mut, Client, DeliveryState,
    DeliveryStateKind, Display, ModuleState, LIBCHAT_PERSISTENCE_ENABLED,
};
use crate::names::Names;
use crate::persistence::{self, ChatSession, ConversationKind};

/// The devnet registry: DirectV1 publishes this installation's key package there
/// and fetches a peer's, and every account's log lives there too. Used unless
/// `chat.configuration.contact_registry_url` names another one, which is the
/// only other source [G1035].
pub(crate) const DEFAULT_REGISTRY_URL: &str = "https://devnet.chat-kc.logos.co";

/// How long a held account log confirms a peer's signer before re-fetching,
/// and so how long a revoked signer can still pass.
const AUTH_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

/// The first and the longest wait between two tries to start libchat [IMPL].
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LONGEST_RETRY: Duration = Duration::from_secs(60);

/// [G1035; Fable C1] A page's limit when the request names none, and the most
/// it may name.
const DEFAULT_PAGE: usize = 64;
const MAX_PAGE: usize = 256;

/// [G1035; Fable C1] The most an encoded page may take: the module stops adding
/// items when the next would pass it, and one item always fits.
pub(crate) const PAGE_BYTES: usize = 8 * 1024 * 1024;

/// What a page's response map takes besides its items, at most: the map head,
/// the keys, the array head and `older` or `next` [IMPL].
const PAGE_OVERHEAD: usize = 64;

/// Failure modes for the steady-state methods.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CoreError {
    /// [G1035; Fable C5] libchat's client is built after `_init` returns, once
    /// the contact registry has endorsed this launch's installation.
    #[error(
        "chat has not started yet: the contact registry has not endorsed this launch's \
         installation (retried until it does)"
    )]
    NotStarted,
    #[error("chat_module is stopping")]
    Closed,
    #[error("conversation not found")]
    NotFound,
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    Internal(String),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("conversation is from a previous session and kept for its history only")]
    HistoryOnly,
    #[error("chat.db: {0}")]
    Store(#[from] rusqlite::Error),
    #[error(transparent)]
    DisplayName(#[from] DisplayNameError),
    #[error("publishing the account's log failed: {0}")]
    Account(#[from] AccountError),
}

/// Failure modes for [`start`], and for one try to start libchat.
#[derive(Debug, thiserror::Error)]
pub(crate) enum InitError {
    /// [G1035; Fable M1, M3] The chat's state is process-wide.
    #[error("{ONE_INSTANCE}; another instance is live")]
    AlreadyRunning,
    /// [G1035; Fable M2] A stop that has not ended: what it stops may still
    /// hold `chat.db`.
    #[error("{ONE_INSTANCE}; the previous instance has not finished stopping")]
    Stopping,
    #[error("{0}")]
    Internal(String),
}

/// Character cap for a conversation-list preview. Mirrored on the UI so live and
/// rehydrated previews agree.
const PREVIEW_MAX_CHARS: usize = 160;

// ── Lifecycle ────────────────────────────────────────────────────────────────

/// What `_init` passes [`start`]: the checked configuration and the host's
/// state directory.
pub(crate) struct Settings {
    pub state_dir: String,
    pub registry_url: String,
}

/// The threads and channels of a start, which [`stop`] ends.
struct Running {
    instance: u64,
    stop: Arc<AtomicBool>,
    /// Dropped by [`stop`], which ends the starter's wait between two tries.
    starter_wake: Option<Sender<()>>,
    bootstrap_tx: Sender<BootstrapCmd>,
    delivery_handle: DeliveryClientHandle,
    subscribes: Subscribes,
    bridge: Option<JoinHandle<()>>,
    starter: Option<JoinHandle<()>>,
    names: Option<JoinHandle<()>>,
}

/// [G1035; Fable M1, M3] The rule a second `_init` is refused by, in its
/// message.
pub(crate) const ONE_INSTANCE: &str = "chat_module runs one instance per process at a time";

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// [G1035; Fable M2] Set, under `RUNNING`'s lock, from when a stop takes the
/// running chat until everything it stops has ended. A start waits for that:
/// it refuses while this is set. A stop that panicked leaves it set.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// [G1035; Fable M2] The last start's token, which each of its threads holds
/// until it ends: a start refuses while one of an earlier start's runs.
static THREADS: Mutex<Weak<()>> = Mutex::new(Weak::new());

/// Whether a thread of the last start still runs.
pub(crate) fn threads_alive() -> bool {
    THREADS.lock().unwrap_or_else(|e| e.into_inner()).strong_count() > 0
}

/// Spawns one of a start's threads, which holds `alive` until it ends.
pub(crate) fn spawn_held(
    name: &str,
    alive: &Arc<()>,
    run: impl FnOnce() + Send + 'static,
) -> JoinHandle<()> {
    let alive = Arc::clone(alive);
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _alive = alive;
            run();
        })
        .unwrap_or_else(|e| panic!("failed to spawn the {name} thread: {e}"))
}

/// Starts chat [G1035]: opens `chat.db` (the owner's only) and the account kept
/// there, makes the account when there is none, and seeds what the read methods
/// answer from. Then starts the delivery bridge, the display-name reader and
/// the starter, which builds libchat's client, and returns without waiting for
/// any of them [Fable C5]. Fails only on what is on this machine: a state
/// directory that cannot be made, or a `chat.db` that does not open.
pub(crate) fn start(settings: Settings) -> Result<(), InitError> {
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    if running.is_some() {
        return Err(InitError::AlreadyRunning);
    }
    if STOPPING.load(Ordering::SeqCst) || threads_alive() {
        return Err(InitError::Stopping);
    }
    // [G1035; Fable's ruling on `_destroy`'s disk waits, L4] The run log's file, ended by
    // the last stop, takes this instance's lines.
    crate::logging::resume_file();

    let state_dir = settings.state_dir;
    fs::create_dir_all(&state_dir)
        .map_err(|e| InitError::Internal(format!("cannot create state directory: {e}")))?;

    // Static key derived from the state directory, for `chat.db` (and
    // `identity.db` were libchat's own state kept). Not secret; satisfies
    // SQLCipher's keying requirement. The file's mode is what protects it.
    let key = format!("rust-chat-{}", state_dir.replace('/', "_"));
    let chat_db = persistence::open(&PathBuf::from(&state_dir).join("chat.db"), &key)
        .map_err(|e| InitError::Internal(format!("open chat.db failed: {e}")))?;
    let signing_key = account_key(&chat_db)?;
    let address = AccountAddr::from(&signing_key.verifying_key()).to_string();
    let mut state = persistence::load_state(&chat_db)
        .map_err(|e| InitError::Internal(format!("read chat.db failed: {e}")))?;
    // No client holds a conversation yet; the starter clears this for each one
    // libchat holds once it runs.
    for session in state.chats.values_mut() {
        session.history_only = true;
    }

    let (inbound_tx, inbound_rx) = crossbeam_channel::unbounded();
    let (subscribe_tx, subscribe_rx) = crossbeam_channel::unbounded();
    let (reports_tx, reports_rx) = crossbeam_channel::unbounded();
    let (bootstrap_tx, bootstrap_rx) = crossbeam_channel::unbounded();
    let (wake_tx, wake_rx) = crossbeam_channel::bounded(0);
    let delivery_handle = DeliveryClientHandle::default();
    let subscribes = Subscribes::new(delivery_handle.clone());
    let outcomes = SendOutcomes::default();
    let stop = Arc::new(AtomicBool::new(false));
    let instance = NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed);
    let alive = Arc::new(());
    *THREADS.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&alive);

    let (name_reads, names_thread) =
        crate::names::spawn(HttpAuthClient::new(&settings.registry_url), &alive);
    with_display_mut(|d| {
        *d = Display {
            instance,
            state,
            chat_db: Some(chat_db),
            delivery_state: DeliveryState::initialising(),
            address,
            own_name: String::new(),
            names: Names::new(name_reads),
        }
    });

    let bridge = crate::inbound::spawn_bridge(
        &alive,
        stop.clone(),
        bootstrap_rx,
        inbound_tx,
        subscribe_rx,
        subscribes.clone(),
        delivery_handle.clone(),
        outcomes.clone(),
        reports_tx.clone(),
    );
    let _ = bootstrap_tx.send(BootstrapCmd::Connect);

    tracing::info!("contact registry: {}", settings.registry_url);
    let starter = spawn_starter(Starter {
        instance,
        signing_key,
        registry_url: settings.registry_url,
        state_dir,
        key,
        stop: stop.clone(),
        wake: wake_rx,
        inbound_rx,
        reports_rx,
        publisher: SdkPublisher::new(
            subscribe_tx,
            subscribes.clone(),
            delivery_handle.clone(),
            outcomes,
            reports_tx,
        ),
        subscribes: subscribes.clone(),
        alive: Arc::clone(&alive),
    });

    *running = Some(Running {
        instance,
        stop,
        starter_wake: Some(wake_tx),
        bootstrap_tx,
        delivery_handle,
        subscribes,
        bridge: Some(bridge),
        starter: Some(starter),
        names: Some(names_thread),
    });
    tracing::info!("chat_module started; libchat starts once the contact registry answers");
    Ok(())
}

/// Stops what [`start`] started [G1035]: what `chat.shutdown` did. Signals the
/// bridge, the starter and the event consumer, and detaches `delivery_module`'s
/// client, which cancels the calls in flight to it and lets none begin. Then
/// joins the threads, drops libchat's client and closes `chat.db`, on a thread
/// of its own, and waits for that thread [Fable M2]: when this returns, nothing
/// of the module runs. Each wait between two tries is woken, closing `chat.db`
/// syncs nothing, and the stop's lines go to stderr only, so with nothing hung
/// the module waits on none of its own files. What is hung is waited for to its
/// own bound: a request to the contact registry for libchat's HTTP timeout
/// (10 s), a subscription to `delivery_module` for its answer [IMPL].
pub(crate) fn stop() {
    let Some(mut running) = ({
        let mut slot = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        let running = slot.take();
        if running.is_some() {
            STOPPING.store(true, Ordering::SeqCst);
            // [G1035; Fable's ruling, L1] Before the stop's first line: from here to the
            // next start, the lines of every thread go to stderr and not to the run log.
            crate::logging::end_file_for_stop();
        }
        running
    }) else {
        return;
    };
    running.delivery_handle.close();
    running.stop.store(true, Ordering::SeqCst);
    running.starter_wake.take();
    let _ = running.bootstrap_tx.send(BootstrapCmd::Stop);
    running.subscribes.close();

    // The stopping thread takes it; were that thread not to start, this one
    // does the stopping.
    let slot = Arc::new(Mutex::new(Some(running)));
    let taken = Arc::clone(&slot);
    let stopping = thread::Builder::new()
        .name("rust-chat-stop".into())
        .spawn(move || {
            if let Some(running) = taken.lock().unwrap_or_else(|e| e.into_inner()).take() {
                teardown(running);
            }
        });
    let ended = match stopping {
        Ok(stopping) => stopping.join().is_ok(),
        Err(e) => {
            tracing::error!("stop: cannot start the stopping thread, stopping on this one: {e}");
            let running = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            running.map(teardown).is_some()
        }
    };
    if ended {
        STOPPING.store(false, Ordering::SeqCst);
        // On stderr only: the run log's file ended when the stop began [L1].
        tracing::info!("chat_module stopped");
    } else {
        // [G1035; Fable's ruling, L3] A stop that did not end has no bound left to keep,
        // and this is the line a reader looks for.
        crate::logging::resume_file();
        tracing::error!(
            "chat_module did not finish stopping; a new instance is refused in this process"
        );
    }
}

fn teardown(mut running: Running) {
    if let Some(bridge) = running.bridge.take() {
        let _ = bridge.join();
    }
    if let Some(starter) = running.starter.take() {
        let _ = starter.join();
    }
    if let Some(mut started) = module().take(running.instance) {
        // Ends libchat's worker, and with it the event stream the consumer reads.
        drop(started.client);
        if let Some(events) = started.event_thread.take() {
            let _ = events.join();
        }
    }
    // Closes chat.db, and drops the display-name reader's channel, which ends it.
    with_display_mut(|d| {
        if d.instance == running.instance {
            *d = Display::default();
        }
    });
    if let Some(names) = running.names.take() {
        let _ = names.join();
    }
}

/// The account kept in `chat.db`, made and kept there when there is none.
fn account_key(chat_db: &rusqlite::Connection) -> Result<Ed25519SigningKey, InitError> {
    let seed = persistence::account_seed(chat_db)
        .map_err(|e| InitError::Internal(format!("read account from chat.db failed: {e}")))?;
    Ok(match seed {
        Some(mut seed) => {
            let key = Ed25519SigningKey::from_seed(&seed);
            zero_bytes(&mut seed);
            key
        }
        None => {
            let signing_key = Ed25519SigningKey::generate();
            persistence::save_account_seed(chat_db, &signing_key.seed())
                .map_err(|e| InitError::Internal(format!("keep account in chat.db failed: {e}")))?;
            signing_key
        }
    })
}

/// What the starter tries until it succeeds: endorse a new installation in the
/// account's log and build libchat's client on it.
struct Starter {
    instance: u64,
    signing_key: Ed25519SigningKey,
    registry_url: String,
    state_dir: String,
    key: String,
    stop: Arc<AtomicBool>,
    wake: Receiver<()>,
    // Kept here, and cloned into each try's transport, so a failed try loses
    // nothing the bridge already queued.
    inbound_rx: Receiver<InboundPayload>,
    reports_rx: Receiver<DeliveryReport>,
    publisher: SdkPublisher,
    subscribes: Subscribes,
    /// The start's token, for the event consumer this spawns.
    alive: Arc<()>,
}

struct Started {
    client: Client,
    events: Receiver<Event>,
    account: Account<HttpAuthClient>,
    name: String,
}

fn spawn_starter(starter: Starter) -> JoinHandle<()> {
    let alive = Arc::clone(&starter.alive);
    spawn_held("rust-chat-starter", &alive, move || starter.run())
}

impl Starter {
    /// [G1035; Fable C5] Tries until libchat runs or the module stops, waiting
    /// longer after each failure [IMPL].
    fn run(self) {
        let mut wait = FIRST_RETRY;
        // This launch's installation, once the account's log endorses it: kept
        // across tries, so a try that fails after the endorsement publishes
        // nothing again [G1035].
        let mut endorsed = None;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            match self.attempt(&mut endorsed) {
                Ok(started) => {
                    self.install(started);
                    return;
                }
                Err(e) => tracing::warn!(
                    "chat has not started, trying again in {} s: {e}",
                    wait.as_secs()
                ),
            }
            match self.wake.recv_timeout(wait) {
                Err(RecvTimeoutError::Timeout) => {}
                _ => return,
            }
            wait = (wait * 2).min(LONGEST_RETRY);
        }
    }

    fn attempt(
        &self,
        endorsed: &mut Option<Start<HttpAuthClient>>,
    ) -> Result<Started, InitError> {
        let auth = HttpAuthClient::new(&self.registry_url);
        let installation = endorsed_start(endorsed, &self.signing_key, auth.clone())?.installation();
        if self.stop.load(Ordering::SeqCst) {
            return Err(InitError::Internal("stopped".into()));
        }
        let transport = SdkDelivery::new(
            self.inbound_rx.clone(),
            self.reports_rx.clone(),
            self.publisher.clone(),
        );
        // Submit over the registry's HTTP API, which acknowledges each bundle.
        let registry = ContactRegistry::new(
            transport.publisher(),
            &self.registry_url,
            RegistryPublishMode::Http,
        );
        let (client, events) = ChatClientBuilder::new(installation)
            .transport(transport)
            .registration(registry)
            .auth(CachedAuth::new(auth, AUTH_CACHE_TTL))
            .storage(self.storage()?)
            .build()
            .map_err(|e| InitError::Internal(format!("client build failed: {e}")))?;
        let start = endorsed.take().expect("endorsed above");
        Ok(Started {
            client,
            events,
            account: start.account,
            name: start.name,
        })
    }

    fn storage(&self) -> Result<SqliteStore, InitError> {
        if !LIBCHAT_PERSISTENCE_ENABLED {
            return Ok(SqliteStore::in_memory());
        }
        SqliteStore::new(StorageConfig::Encrypted {
            path: format!("{}/identity.db", self.state_dir),
            key: self.key.clone(),
        })
        .map_err(|e| InitError::Internal(format!("open store failed: {e}")))
    }

    /// Hands the client to the methods, unless the module stopped meanwhile,
    /// and makes live each conversation libchat holds.
    fn install(&self, started: Started) {
        let Started {
            client,
            events,
            account,
            name,
        } = started;
        let live: Vec<(String, Option<String>)> = client
            .list_all_conversations()
            .unwrap_or_else(|e| {
                tracing::warn!("list_all_conversations failed: {e}");
                Vec::new()
            })
            .into_iter()
            .map(|id| {
                let protocol = client.convo_type(&id).ok().map(str::to_owned);
                (id, protocol)
            })
            .collect();
        let event_thread =
            crate::inbound::spawn_events(&self.alive, events, self.subscribes.clone());
        let state = ModuleState {
            instance: self.instance,
            client,
            account,
            event_thread: Some(event_thread),
        };
        // `stop` joins this thread before it takes the client, so a client
        // installed here is one it takes.
        if self.stop.load(Ordering::SeqCst) {
            discard(state);
            return;
        }
        if let Err(state) = module().install(state) {
            tracing::error!("a client is installed already; dropping this one");
            discard(state);
            return;
        }

        let (flipped, address) = with_display_mut(|d| {
            if d.instance != self.instance {
                return (Vec::new(), String::new());
            }
            d.own_name = name.clone();
            let mut flipped = Vec::new();
            for (id, protocol) in live {
                if let Some(session) = d.state.chats.get_mut(&id) {
                    if std::mem::take(&mut session.history_only) {
                        session.protocol = protocol;
                        flipped.push(id);
                    }
                }
            }
            (flipped, d.address.clone())
        });
        tracing::info!("chat started: this launch's installation is endorsed and libchat runs");
        for id in flipped {
            crate::emit_conversation_updated(&id);
        }
        if !name.is_empty() && !address.is_empty() {
            crate::emit_display_name_changed(&address, &name);
        }
    }
}

fn discard(mut state: ModuleState) {
    drop(state.client);
    if let Some(events) = state.event_thread.take() {
        let _ = events.join();
    }
}

/// What a launch runs as, once the account's log endorses its installation.
struct Start<P> {
    account: Account<P>,
    /// The installation's own key, which the account endorsed. Kept here, not
    /// in libchat's `PendingInstallation`: a client build takes the
    /// `Installation` and gives nothing back when it fails, and a pending one
    /// shows no key to make another from [G1035].
    installation_key: Ed25519SigningKey,
    name: String,
}

impl<P: AccountProvider + AccountPublisher> Start<P> {
    /// This launch's installation, for one client build.
    fn installation(&self) -> Installation {
        Installation::make(self.installation_key.clone(), self.account.addr())
    }
}

/// [G1035; IMPL] This launch's endorsed installation: the one an earlier try
/// left, while the account's log still endorses it, else a new one. So a try
/// that fails after the endorsement (a client build that cannot reach the
/// registry) publishes nothing again, and the account's log grows only when the
/// registry no longer holds the endorsement. A registry that cannot answer
/// fails the try and keeps what was endorsed.
fn endorsed_start<'a, P>(
    endorsed: &'a mut Option<Start<P>>,
    account_key: &Ed25519SigningKey,
    provider: P,
) -> Result<&'a Start<P>, InitError>
where
    P: AccountProvider + AccountPublisher + Clone,
{
    let kept = match endorsed.as_ref() {
        Some(start) => still_endorsed(start, provider.clone())?,
        None => false,
    };
    if !kept {
        if endorsed.take().is_some() {
            tracing::warn!(
                "the account's log no longer endorses this launch's installation; \
                 endorsing a new one"
            );
        }
        *endorsed = Some(start_installation(account_key.clone(), provider)?);
    }
    Ok(endorsed.as_ref().expect("endorsed above"))
}

/// Whether the account's log, as the registry holds it now, endorses `start`'s
/// installation. Asked before each build on a kept installation, as libchat
/// confirms a minted one: libchat's own check passes an installation it did
/// not mint when the registry cannot answer.
fn still_endorsed<P>(start: &Start<P>, provider: P) -> Result<bool, InitError>
where
    P: AccountProvider + AccountPublisher,
{
    let addr = start.account.addr();
    let signer = start.installation_key.verifying_key();
    let mut resolver = AccountResolver::new(provider);
    match resolver.resolve(&addr) {
        Ok(record) => Ok(record.is_some_and(|r| r.log().chat_signers().contains(&signer))),
        Err(e) => Err(InitError::Internal(format!("read account log failed: {e}"))),
    }
}

fn start_installation<P>(signing_key: Ed25519SigningKey, provider: P) -> Result<Start<P>, InitError>
where
    P: AccountProvider + AccountPublisher + Clone,
{
    let mut account = Account::from_signing_key(signing_key, provider.clone());
    let addr = account.addr();

    let mut resolver = AccountResolver::new(provider);
    let (earlier, name) = match resolver.resolve(&addr) {
        Ok(Some(log)) => (
            chat_signer_entries(log.as_ref())
                .map_err(|e| InitError::Internal(format!("read account log failed: {e}")))?,
            log.display_name().unwrap_or_default().to_owned(),
        ),
        Ok(None) => (Vec::new(), String::new()),
        Err(e) => return Err(InitError::Internal(format!("read account log failed: {e}"))),
    };

    let installation_key = Ed25519SigningKey::generate();
    earlier
        .iter()
        .fold(account.update(), |update, &index| update.revoke(index))
        .endorse_chat_signer(&installation_key.verifying_key())
        .publish()
        .map_err(|e| InitError::Internal(format!("publish account failed: {e}")))?;
    Ok(Start {
        account,
        installation_key,
        name,
    })
}

fn chat_signer_entries(log: &AccountLog) -> Result<Vec<u32>, AccountLogError> {
    let signers: Vec<[u8; 32]> = log.chat_signers().iter().map(|k| k.to_bytes()).collect();
    Ok(AccountLogDraft::from_log(log)?
        .live_entries()
        .into_iter()
        .filter_map(|live| match live.entry {
            AccountEntry::Add {
                data: EntryData::Ed25519Key(key),
                ..
            } if signers.contains(key) => Some(live.index),
            _ => None,
        })
        .collect())
}

fn with_client<R>(f: impl FnOnce(&mut Client) -> R) -> Result<R, CoreError> {
    with_state(|ms| f(&mut ms.client))
}

fn with_state<R>(f: impl FnOnce(&mut ModuleState) -> R) -> Result<R, CoreError> {
    match module().with_state_mut(f) {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err(CoreError::NotStarted),
        Err(_) => Err(CoreError::Internal("module lock poisoned".into())),
    }
}

fn persist_chat(d: &Display, chat_id: &str) -> Result<(), CoreError> {
    let chat_db = d.chat_db.as_ref().ok_or(CoreError::Closed)?;
    let session = d.state.chats.get(chat_id).ok_or(CoreError::NotFound)?;
    persistence::save_chat(chat_db, session)?;
    Ok(())
}

fn non_empty(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn chat_message(
    convo_id: &str,
    direction: Direction,
    timestamp_ms: u64,
    content: &[u8],
) -> message_store::Message {
    message_store::Message {
        chat_id: convo_id.to_owned(),
        convo_id: convo_id.to_owned(),
        direction,
        sender_account: None,
        sender_installation: None,
        message_id: None,
        timestamp_ms: timestamp_ms as i64,
        content: content.to_vec(),
    }
}

/// Records `message` in `chat.db`, with its chat's row when `chat_changed`, and
/// returns its seq.
fn record_message(
    d: &mut Display,
    message: &message_store::Message,
    chat_changed: bool,
) -> Result<u64, CoreError> {
    let Display { state, chat_db, .. } = d;
    let session = state
        .chats
        .get(&message.chat_id)
        .ok_or(CoreError::NotFound)?;
    let chat_db = chat_db.as_mut().ok_or(CoreError::Closed)?;
    Ok(persistence::record_message(
        chat_db,
        chat_changed.then_some(session),
        message,
    )?)
}

fn check_live(convo_id: &str) -> Result<(), CoreError> {
    match with_display(|d| d.state.chats.get(convo_id).map(|s| s.history_only)) {
        None => Err(CoreError::NotFound),
        Some(true) => Err(CoreError::HistoryOnly),
        Some(false) => Ok(()),
    }
}

fn protocol(convo_id: &str) -> Option<String> {
    match with_client(|client| client.convo_type(convo_id)) {
        Ok(Ok(protocol)) => Some(protocol.to_owned()),
        Ok(Err(e)) => {
            tracing::warn!("reading the protocol of {convo_id} failed: {e}");
            None
        }
        Err(e) => {
            tracing::warn!("reading the protocol of {convo_id}: {e}");
            None
        }
    }
}

// ── Identity ─────────────────────────────────────────────────────────────────

pub(crate) fn get_address() -> String {
    with_display(|d| d.address.clone())
}

pub(crate) fn display_name(address: &str) -> String {
    with_display_mut(|d| {
        if address == d.address {
            d.own_name.clone()
        } else {
            d.names.get(address)
        }
    })
}

pub(crate) fn set_display_name(name: &str) -> Result<(), CoreError> {
    let name = crate::display_name::validate(name)?;
    let published = with_state(|ms| -> Result<bool, CoreError> {
        if with_display(|d| d.own_name == name) {
            return Ok(false);
        }
        ms.account.update().set_display_name(name).publish()?;
        with_display_mut(|d| d.own_name = name.to_owned());
        Ok(true)
    })??;
    if published {
        tracing::info!("published a new display name");
        let (address, held) = with_display(|d| (d.address.clone(), d.own_name.clone()));
        crate::emit_display_name_changed(&address, &held);
    }
    Ok(())
}

// ── Conversations ────────────────────────────────────────────────────────────

fn session(chat_id: &str, kind: ConversationKind) -> ChatSession {
    ChatSession {
        chat_id: chat_id.to_owned(),
        nickname: None,
        kind,
        name: None,
        description: None,
        protocol: None,
        peer: None,
        history_only: false,
    }
}

pub(crate) fn create_conversation(peer_address: &str) -> Result<String, CoreError> {
    let chat_id = with_client(|client| client.create_direct_conversation(peer_address))??;

    tracing::info!("created direct conversation {chat_id}");
    let peer_label = short_label(&chat_id).to_owned();
    let protocol = protocol(&chat_id);
    with_display_mut(|d| {
        d.state.chats.insert(
            chat_id.clone(),
            ChatSession {
                protocol,
                peer: Some(peer_address.to_owned()),
                ..session(&chat_id, ConversationKind::Direct)
            },
        );
        persist_chat(d, &chat_id)
    })?;
    crate::emit_conversation_created(&chat_id, true, &peer_label, ConversationKind::Direct.as_str());

    Ok(chat_id)
}

pub(crate) fn create_group_conversation(name: &str, desc: &str) -> Result<String, CoreError> {
    let chat_id = with_client(|client| {
        client.create_group_conversation(&[], GroupMetadata::new(name, desc))
    })??;

    tracing::info!("created group conversation {chat_id}");
    let protocol = protocol(&chat_id);
    record_group_created(&chat_id, name, desc, protocol)?;
    Ok(chat_id)
}

/// Keeps a group this module created, with its name and description, in
/// `chat.db` and publishes `conversation_created_event`, which names neither
/// [G986].
fn record_group_created(
    chat_id: &str,
    name: &str,
    desc: &str,
    protocol: Option<String>,
) -> Result<(), CoreError> {
    with_display_mut(|d| {
        d.state.chats.insert(
            chat_id.to_owned(),
            ChatSession {
                name: non_empty(name),
                description: non_empty(desc),
                protocol,
                ..session(chat_id, ConversationKind::Group)
            },
        );
        persist_chat(d, chat_id)
    })?;
    crate::emit_conversation_created(
        chat_id,
        true,
        short_label(chat_id),
        ConversationKind::Group.as_str(),
    );
    Ok(())
}

pub(crate) fn add_group_members(convo_id: &str, peer_addresses: &[&str]) -> Result<(), CoreError> {
    check_live(convo_id)?;

    with_client(|client| client.add_group_participants(convo_id, peer_addresses))??;
    crate::emit_conversation_updated(convo_id);
    Ok(())
}

pub(crate) fn list_group_members(convo_id: &str) -> Vec<t::GroupMember> {
    if check_live(convo_id).is_err() {
        return Vec::new();
    }
    let roster = with_client(|client| {
        Ok::<_, ClientError>((client.members(convo_id)?, client.pending_members(convo_id)?))
    });
    match roster {
        Ok(Ok((committed, invited))) => committed
            .into_iter()
            .map(|member| (member, false))
            .chain(invited.into_iter().map(|member| (member, true)))
            .filter_map(|(member, pending)| {
                let address = bounded_text_truncate::<1, 256>(&member.account.to_string())?;
                Some(t::GroupMember { address, pending })
            })
            .collect(),
        Ok(Err(e)) => {
            tracing::warn!("list_group_members failed: {e}");
            Vec::new()
        }
        Err(e) => {
            tracing::warn!("list_group_members: {e}");
            Vec::new()
        }
    }
}

pub(crate) fn get_debug_data(convo_id: &str) -> Result<DebugData, CoreError> {
    check_live(convo_id)?;
    Ok(with_client(|client| debug_report(client, convo_id))??)
}

/// What a conversation reports about itself, each member named by account.
fn debug_report<T, R, A, S>(
    client: &ChatClient<T, R, A, S>,
    convo_id: &str,
) -> Result<DebugData, ClientError>
where
    T: Transport + Send + 'static,
    R: RegistrationService + Clone + Send + 'static,
    A: AuthService + Send + 'static,
    S: ConversationStore + Send + 'static,
{
    let mut data = client.debug_data(convo_id)?;
    if data.contains_key("members") {
        let accounts: Vec<(String, String)> = client
            .members(convo_id)?
            .into_iter()
            .map(|member| (member.signer_key.to_string(), member.account.to_string()))
            .collect();
        name_accounts(&mut data, &accounts);
    }
    Ok(data)
}

fn name_accounts(data: &mut DebugData, accounts: &[(String, String)]) {
    let Some(serde_json::Value::Array(members)) = data.get_mut("members") else {
        return;
    };
    for member in members.iter_mut().filter_map(|m| m.as_object_mut()) {
        let signer = member.get("signer").and_then(|s| s.as_str());
        if let Some((_, account)) = accounts
            .iter()
            .find(|(key, _)| Some(key.as_str()) == signer)
        {
            member.insert("account".to_owned(), account.clone().into());
        }
    }
}

/// A page's limit, from the one a request names [G1035; Fable C1].
fn page_limit(limit: Option<u16>) -> Result<usize, CoreError> {
    match limit.map(usize::from) {
        None => Ok(DEFAULT_PAGE),
        Some(n @ 1..=MAX_PAGE) => Ok(n),
        Some(n) => Err(CoreError::InvalidArgument(format!(
            "limit is 1 to {MAX_PAGE}, not {n}"
        ))),
    }
}

/// The size of `item` encoded.
fn encoded_len(item: &impl Encode) -> usize {
    let mut size = SizeSink::default();
    item.encode(&mut size);
    size.0
}

/// `text` as `BoundedText<MIN, MAX>`, cut to `MAX` bytes on a character
/// boundary, the cut bytes zeroed. No copy is made.
fn owned_text<const MIN: u64, const MAX: u64>(text: String) -> Option<BoundedText<MIN, MAX>> {
    let end = truncate_utf8(&text, MAX as usize).len();
    let mut bytes = text.into_bytes();
    zero_bytes(&mut bytes[end..]);
    bytes.truncate(end);
    let text = String::from_utf8(bytes).expect("cut on a character boundary");
    BoundedText::new(text).ok()
}

/// A stored message's content as text, taken out of `stored` (lossy for bytes
/// that are not UTF-8, whose buffer is then zeroed).
fn take_text(stored: &mut StoredMessage) -> String {
    match String::from_utf8(std::mem::take(&mut stored.message.content)) {
        Ok(text) => text,
        Err(e) => {
            let mut bytes = e.into_bytes();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            zero_bytes(&mut bytes);
            text
        }
    }
}

fn message_of(stored: &mut StoredMessage) -> t::Message {
    let content = owned_text::<0, 65536>(take_text(stored))
        .unwrap_or_else(|| bounded_text_or_empty::<65536>(""));
    t::Message {
        seq: stored.seq as u64,
        from_self: stored.message.direction == Direction::Sent,
        content,
        timestamp_ms: stored.message.timestamp_ms as u64,
        sender: stored
            .message
            .sender_account
            .as_deref()
            .and_then(bounded_text_truncate::<1, 256>),
        message_id: stored
            .message
            .message_id
            .as_deref()
            .and_then(bounded_text_truncate::<1, 256>),
        delivered: stored.delivered,
    }
}

fn conversation_of(
    chat_db: &rusqlite::Connection,
    s: &ChatSession,
) -> Result<Option<t::Conversation>, CoreError> {
    let (Some(convo_id), Some(kind)) = (
        bounded_text_truncate::<1, 256>(&s.chat_id),
        bounded_text_truncate::<1, 32>(s.kind.as_str()),
    ) else {
        return Ok(None);
    };
    let total_messages = persistence::count(chat_db, &s.chat_id)? as u64;
    let (preview, last_activity_ms) = match persistence::messages(chat_db, &s.chat_id, None, 1)?
        .pop()
    {
        Some(mut last) => {
            let timestamp = last.message.timestamp_ms as u64;
            let text = take_text(&mut last);
            let preview: String = text.chars().take(PREVIEW_MAX_CHARS).collect();
            zero_bytes(&mut text.into_bytes());
            (owned_text::<0, 640>(preview), timestamp)
        }
        None => (None, 0),
    };
    Ok(Some(t::Conversation {
        convo_id,
        nickname: s.nickname.as_deref().map(bounded_text_or_empty::<256>),
        total_messages,
        last_activity_ms,
        kind,
        protocol: s
            .protocol
            .as_deref()
            .and_then(bounded_text_truncate::<1, 64>),
        peer: s.peer.as_deref().and_then(bounded_text_truncate::<1, 256>),
        name: s.name.as_deref().map(bounded_text_or_empty::<256>),
        description: s.description.as_deref().map(bounded_text_or_empty::<1024>),
        preview,
        history_only: s.history_only,
    }))
}

/// [G1035; Fable C1] A page of conversations past `after`, and the cursor of
/// the next page when more follow.
pub(crate) fn list_conversations(
    after: Option<u64>,
    limit: Option<u16>,
) -> Result<(Vec<t::Conversation>, Option<u64>), CoreError> {
    conversations_within(after, limit, PAGE_BYTES)
}

fn conversations_within(
    after: Option<u64>,
    limit: Option<u16>,
    budget: usize,
) -> Result<(Vec<t::Conversation>, Option<u64>), CoreError> {
    let limit = page_limit(limit)?;
    with_display(|d| {
        let chat_db = d.chat_db.as_ref().ok_or(CoreError::Closed)?;
        let rows = persistence::conversation_page(chat_db, after, limit + 1)?;
        let more = rows.len() > limit;
        let (mut page, mut used, mut cursor, mut cut) = (Vec::new(), PAGE_OVERHEAD, None, false);
        for (row, chat_id) in rows.into_iter().take(limit) {
            let Some(session) = d.state.chats.get(&chat_id) else {
                cursor = Some(row);
                continue;
            };
            let Some(conversation) = conversation_of(chat_db, session)? else {
                cursor = Some(row);
                continue;
            };
            let size = encoded_len(&conversation);
            if !page.is_empty() && used + size > budget {
                cut = true;
                break;
            }
            used += size;
            page.push(conversation);
            cursor = Some(row);
        }
        Ok((page, if cut || more { cursor } else { None }))
    })
}

/// [IMPL; G1035; Fable C1] A page of a conversation's messages, oldest first,
/// below `before`, and whether the conversation holds messages before it.
pub(crate) fn get_messages(
    convo_id: &str,
    before: Option<u64>,
    limit: Option<u16>,
) -> Result<(Vec<t::Message>, bool), CoreError> {
    messages_within(convo_id, before, limit, PAGE_BYTES)
}

fn messages_within(
    convo_id: &str,
    before: Option<u64>,
    limit: Option<u16>,
    budget: usize,
) -> Result<(Vec<t::Message>, bool), CoreError> {
    let limit = page_limit(limit)?;
    with_display(|d| {
        if !d.state.chats.contains_key(convo_id) {
            return Err(CoreError::NotFound);
        }
        let chat_db = d.chat_db.as_ref().ok_or(CoreError::Closed)?;
        let mut stored = persistence::messages(chat_db, convo_id, before, limit)?;
        let (mut page, mut used, mut cut) = (Vec::with_capacity(stored.len()), PAGE_OVERHEAD, false);
        // Newest first, so a page the bytes cut keeps the newest.
        for m in stored.iter_mut().rev() {
            let mut message = message_of(m);
            let size = encoded_len(&message);
            if !page.is_empty() && used + size > budget {
                logos_sdk::wipe::Wipe::wipe(&mut message);
                cut = true;
                break;
            }
            used += size;
            page.push(message);
        }
        for m in &mut stored {
            zero_bytes(&mut m.message.content);
        }
        page.reverse();
        let older = match page.first() {
            Some(first) => cut || persistence::has_before(chat_db, convo_id, first.seq)?,
            None => false,
        };
        Ok((page, older))
    })
}

/// The message `seq` of `convo_id`, which an event named.
pub(crate) fn get_message(convo_id: &str, seq: u64) -> Result<t::Message, CoreError> {
    with_display(|d| {
        if !d.state.chats.contains_key(convo_id) {
            return Err(CoreError::NotFound);
        }
        let chat_db = d.chat_db.as_ref().ok_or(CoreError::Closed)?;
        let mut stored = persistence::message_at(chat_db, convo_id, seq)?.ok_or(CoreError::NotFound)?;
        Ok(message_of(&mut stored))
    })
}

/// Sends `content` and returns the seq `chat.db` keeps it under.
pub(crate) fn send_message(convo_id: &str, content: &str) -> Result<u64, CoreError> {
    check_live(convo_id)?;

    let message_id = with_client(|client| client.send_message(convo_id, content.as_bytes()))??;

    // Not even the length of what a person wrote [G1035].
    tracing::info!("sent a message to {convo_id}");
    record_sent(convo_id, content.as_bytes(), &message_id)
}

/// Keeps a message this installation sent and publishes
/// `message_sent_event`, which names it by seq [G986].
fn record_sent(convo_id: &str, content: &[u8], message_id: &str) -> Result<u64, CoreError> {
    let ts = now_ms();
    let mut message = message_store::Message {
        message_id: Some(message_id.to_owned()),
        ..chat_message(convo_id, Direction::Sent, ts, content)
    };
    let seq = with_display_mut(|d| record_message(d, &message, false));
    zero_bytes(&mut message.content);
    let seq = seq?;
    crate::emit_message_sent(convo_id, seq, ts);
    Ok(seq)
}

pub(crate) fn set_conversation_nickname(convo_id: &str, nickname: &str) -> Result<(), CoreError> {
    with_display_mut(|d| {
        let session = d.state.chats.get_mut(convo_id).ok_or(CoreError::NotFound)?;
        session.nickname = non_empty(nickname);
        persist_chat(d, convo_id)
    })?;
    crate::emit_conversation_updated(convo_id);
    Ok(())
}

pub(crate) fn delete_conversation(convo_id: &str) -> Result<(), CoreError> {
    with_display_mut(|d| {
        if !d.state.chats.contains_key(convo_id) {
            return Err(CoreError::NotFound);
        }
        let chat_db = d.chat_db.as_mut().ok_or(CoreError::Closed)?;
        persistence::delete_chat(chat_db, convo_id)?;
        d.state.chats.remove(convo_id);
        d.state.deleted.insert(convo_id.to_owned());
        Ok(())
    })?;
    crate::emit_conversation_deleted(convo_id);
    Ok(())
}

// ── Status ───────────────────────────────────────────────────────────────────

pub(crate) fn status() -> t::StatusResponse {
    with_display(|d| t::StatusResponse {
        total_conversations: d.state.chats.len() as u64,
        delivery_state: map_delivery_state(d.delivery_state.state),
        detail: bounded_text_or_empty::<1024>(&d.delivery_state.detail),
    })
}

// ── Inbound-side helpers (called by inbound.rs worker) ───────────────────────

struct PendingDeliveryStateEvent {
    state: DeliveryStateKind,
    detail: String,
}

fn emit_delivery_state_if_changed(ev: Option<PendingDeliveryStateEvent>) {
    if let Some(ev) = ev {
        crate::emit_delivery_state_changed(ev.state, &ev.detail);
    }
}

/// Update `d.delivery_state` while the display lock is held, returning the
/// event payload to publish AFTER the lock is dropped.
fn set_delivery_state_locked(
    d: &mut Display,
    state: DeliveryStateKind,
    detail: &str,
) -> Option<PendingDeliveryStateEvent> {
    if d.delivery_state.state == state && d.delivery_state.detail == detail {
        return None;
    }
    d.delivery_state.state = state;
    d.delivery_state.detail = detail.to_owned();
    match (state, detail) {
        (DeliveryStateKind::Error, _) => tracing::error!("delivery failed: {detail}"),
        (_, "") => tracing::info!("delivery is {}", state.as_str()),
        _ => tracing::info!("delivery is {}: {detail}", state.as_str()),
    }
    Some(PendingDeliveryStateEvent {
        state,
        detail: detail.to_owned(),
    })
}

pub(crate) fn update_delivery_state(state: DeliveryStateKind, detail: &str) {
    let ev = with_display_mut(|d| set_delivery_state_locked(d, state, detail));
    emit_delivery_state_if_changed(ev);
}

pub(crate) fn record_delivery_starting() {
    let ev = with_display_mut(|d| set_delivery_state_locked(d, DeliveryStateKind::Initialising, ""));
    emit_delivery_state_if_changed(ev);
}

pub(crate) fn record_delivery_running(initial_state: DeliveryStateKind) {
    let ev = with_display_mut(|d| {
        d.delivery_state.started = true;
        set_delivery_state_locked(d, initial_state, "")
    });
    emit_delivery_state_if_changed(ev);
}

pub(crate) fn record_delivery_error(detail: &str) {
    let ev = with_display_mut(|d| set_delivery_state_locked(d, DeliveryStateKind::Error, detail));
    emit_delivery_state_if_changed(ev);
}

pub(crate) fn record_delivery_node_stopped() {
    let ev = with_display_mut(|d| {
        d.delivery_state.started = false;
        set_delivery_state_locked(d, DeliveryStateKind::Stopped, "")
    });
    emit_delivery_state_if_changed(ev);
}

enum PendingConvoStartedEvent {
    Updated(String),
    Created {
        convo_id: String,
        peer_label: String,
        kind: &'static str,
    },
}

pub(crate) fn record_conversation_started(convo_id: &str, kind: ConversationKind) {
    let (name, description) = if kind == ConversationKind::Group {
        match with_client(|client| client.group_metadata(convo_id)) {
            Ok(Ok(meta)) => (non_empty(&meta.name), non_empty(&meta.desc)),
            Ok(Err(e)) => {
                tracing::warn!("group_metadata failed: {e}");
                (None, None)
            }
            Err(e) => {
                tracing::warn!("group_metadata: {e}");
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    let protocol = protocol(convo_id);

    let pending = with_display_mut(|d| {
        if d.state.deleted.contains(convo_id) {
            return None;
        }
        if let Some(session) = d.state.chats.get_mut(convo_id) {
            if std::mem::take(&mut session.history_only) {
                session.protocol = protocol;
                if let Err(e) = persist_chat(d, convo_id) {
                    tracing::error!("saving a conversation failed after an invite back: {e}");
                }
                return Some(PendingConvoStartedEvent::Updated(convo_id.to_owned()));
            }
            return None;
        }
        d.state.chats.insert(
            convo_id.to_owned(),
            ChatSession {
                name,
                description,
                protocol,
                ..session(convo_id, kind)
            },
        );
        if let Err(e) = persist_chat(d, convo_id) {
            tracing::error!("saving a conversation failed after it started: {e}");
        }
        Some(PendingConvoStartedEvent::Created {
            convo_id: convo_id.to_owned(),
            peer_label: short_label(convo_id).to_owned(),
            kind: kind.as_str(),
        })
    });

    match pending {
        Some(PendingConvoStartedEvent::Updated(id)) => {
            crate::emit_conversation_updated(&id);
        }
        Some(PendingConvoStartedEvent::Created {
            convo_id,
            peer_label,
            kind,
        }) => {
            crate::emit_conversation_created(&convo_id, false, &peer_label, kind);
        }
        None => {}
    }
}

/// Keeps a message libchat received and publishes `message_received_event`,
/// which names it by seq [G986].
pub(crate) fn record_message_received(
    convo_id: &str,
    content: &[u8],
    account: &str,
    installation: &str,
) {
    let pending = with_display_mut(|d| {
        if d.state.deleted.contains(convo_id) {
            return None;
        }
        // Not even the length of what a person wrote [G1035].
        tracing::info!(
            "received a message in {convo_id} from {}",
            short_label(account)
        );
        let ts = now_ms();
        let mut chat_changed = !d.state.chats.contains_key(convo_id);
        let session = d
            .state
            .chats
            .entry(convo_id.to_owned())
            .or_insert_with(|| session(convo_id, ConversationKind::default()));
        let peer_learned = session.kind == ConversationKind::Direct && session.peer.is_none();
        if peer_learned {
            session.peer = Some(account.to_owned());
            chat_changed = true;
        }
        let mut message = message_store::Message {
            sender_account: Some(account.to_owned()),
            sender_installation: Some(installation.to_owned()),
            ..chat_message(convo_id, Direction::Received, ts, content)
        };
        let recorded = record_message(d, &message, chat_changed);
        zero_bytes(&mut message.content);
        match recorded {
            Ok(seq) => Some((seq, ts, peer_learned)),
            Err(e) => {
                tracing::error!("recording an inbound message failed: {e}");
                None
            }
        }
    });

    if let Some((seq, ts, peer_learned)) = pending {
        crate::emit_message_received(convo_id, seq, ts, account);
        if peer_learned {
            crate::emit_conversation_updated(convo_id);
        }
    }
}

pub(crate) fn record_members_changed(convo_id: &str) {
    let should_emit = with_display(|d| {
        !d.state.deleted.contains(convo_id) && d.state.chats.contains_key(convo_id)
    });
    if should_emit {
        crate::emit_members_changed(convo_id);
    }
}

/// Marks a sent message delivered and publishes `message_delivered_event`,
/// which names it by seq [G986].
pub(crate) fn record_message_delivered(convo_id: &str, message_id: &str) {
    let seq = with_display(|d| {
        if d.state.deleted.contains(convo_id) {
            return None;
        }
        let chat_db = d.chat_db.as_ref()?;
        persistence::mark_delivered(chat_db, convo_id, message_id)
            .inspect_err(|e| tracing::error!("marking a message delivered failed: {e}"))
            .ok()
            .flatten()
    });
    if let Some(seq) = seq {
        crate::emit_message_delivered(convo_id, seq);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::TcpListener;
    use std::time::Instant;

    use account_log::SignedAccountLog;
    use logos_account::Ed25519VerifyingKey;
    use logos_generic_chat::{EphemeralRegistry, InProcessDelivery, MessageBus};
    use logos_sdk::cbor::{decode, DecodeOptions, Value};

    use super::*;
    use crate::module::global_test_lock;

    const KEY: &str = "rust-chat-test";

    /// A word planted in a group's name and description and a message's
    /// content, which must leave in no event and no debug report [Fable C3].
    const PLANTED: &str = "plantedzebrafish";

    #[derive(Clone, Debug, Default)]
    struct Registry(Arc<Mutex<HashMap<AccountAddr, SignedAccountLog>>>);

    impl AccountProvider for Registry {
        type Error = String;
        fn fetch(&self, addr: &AccountAddr) -> Result<Option<SignedAccountLog>, String> {
            Ok(self.0.lock().unwrap().get(addr).cloned())
        }
    }

    impl AccountPublisher for Registry {
        type Error = String;
        fn publish(&mut self, addr: &AccountAddr, log: &SignedAccountLog) -> Result<(), String> {
            log.verify(addr).map_err(|e| e.to_string())?;
            self.0.lock().unwrap().insert(addr.clone(), log.clone());
            Ok(())
        }
    }

    #[derive(Clone)]
    struct Unreachable;

    impl AccountProvider for Unreachable {
        type Error = String;
        fn fetch(&self, _: &AccountAddr) -> Result<Option<SignedAccountLog>, String> {
            Err("unreachable".into())
        }
    }

    impl AccountPublisher for Unreachable {
        type Error = String;
        fn publish(&mut self, _: &AccountAddr, _: &SignedAccountLog) -> Result<(), String> {
            Err("unreachable".into())
        }
    }

    fn chat_signers(
        registry: &Registry,
        addr: &AccountAddr,
    ) -> (Vec<Ed25519VerifyingKey>, Vec<Ed25519VerifyingKey>) {
        let log = registry.fetch(addr).unwrap().unwrap().verify(addr).unwrap();
        (log.chat_signers(), log.revoked_chat_signers())
    }

    fn launch<P>(chat_db: &rusqlite::Connection, provider: P) -> Result<Start<P>, InitError>
    where
        P: AccountProvider + AccountPublisher + Clone,
    {
        start_installation(account_key(chat_db)?, provider)
    }

    #[test]
    fn a_restart_keeps_the_account_and_replaces_its_installation() {
        let dir = tempfile::tempdir().unwrap();
        let chat_db = persistence::open(&dir.path().join("chat.db"), KEY).unwrap();
        let registry = Registry::default();

        let mut first = launch(&chat_db, registry.clone()).unwrap();
        let addr = first.account.addr();
        first
            .account
            .update()
            .set_display_name("Saro")
            .publish()
            .unwrap();
        let (endorsed, revoked) = chat_signers(&registry, &addr);
        assert_eq!((endorsed.len(), revoked.len()), (1, 0));

        let second = launch(&chat_db, registry.clone()).unwrap();

        assert_eq!(second.account.addr(), addr);
        assert_eq!(second.installation().account(), &addr);
        assert_eq!(second.name, "Saro");
        let (now_endorsed, now_revoked) = chat_signers(&registry, &addr);
        assert_eq!(now_revoked, endorsed);
        assert_eq!(now_endorsed.len(), 1);
        assert_ne!(now_endorsed, endorsed);

        launch(&chat_db, registry.clone()).unwrap();
        let (last_endorsed, last_revoked) = chat_signers(&registry, &addr);
        assert_eq!(last_revoked, [endorsed, now_endorsed].concat());
        assert_eq!(last_endorsed.len(), 1);
        assert!(!last_revoked.contains(&last_endorsed[0]));
    }

    /// A registry that can be taken down, and can lose what it holds.
    #[derive(Clone, Debug, Default)]
    struct Outage {
        registry: Registry,
        down: Arc<AtomicBool>,
    }

    impl AccountProvider for Outage {
        type Error = String;
        fn fetch(&self, addr: &AccountAddr) -> Result<Option<SignedAccountLog>, String> {
            if self.down.load(Ordering::SeqCst) {
                return Err("unreachable".into());
            }
            self.registry.fetch(addr)
        }
    }

    impl AccountPublisher for Outage {
        type Error = String;
        fn publish(&mut self, addr: &AccountAddr, log: &SignedAccountLog) -> Result<(), String> {
            if self.down.load(Ordering::SeqCst) {
                return Err("unreachable".into());
            }
            self.registry.publish(addr, log)
        }
    }

    #[test]
    fn a_try_after_a_failed_build_endorses_nothing_again() {
        let dir = tempfile::tempdir().unwrap();
        let chat_db = persistence::open(&dir.path().join("chat.db"), KEY).unwrap();
        let account_key = account_key(&chat_db).unwrap();
        let addr = AccountAddr::from(&account_key.verifying_key());
        let registry = Outage::default();
        let mut endorsed = None;

        let first = endorsed_start(&mut endorsed, &account_key, registry.clone())
            .unwrap()
            .installation_key
            .verifying_key();
        assert_eq!(chat_signers(&registry.registry, &addr), (vec![first.clone()], vec![]));

        // The client build failed; the next try builds on the same installation
        // and publishes nothing.
        let again = endorsed_start(&mut endorsed, &account_key, registry.clone())
            .unwrap()
            .installation_key
            .verifying_key();
        assert_eq!(again, first);
        assert_eq!(chat_signers(&registry.registry, &addr), (vec![first.clone()], vec![]));

        // A registry that cannot answer fails the try and keeps the installation.
        registry.down.store(true, Ordering::SeqCst);
        assert!(endorsed_start(&mut endorsed, &account_key, registry.clone()).is_err());
        registry.down.store(false, Ordering::SeqCst);
        let kept = endorsed.as_ref().unwrap().installation_key.verifying_key();
        assert_eq!(kept, first);

        // A registry that lost the endorsement gets a new one.
        registry.registry.0.lock().unwrap().clear();
        let fresh = endorsed_start(&mut endorsed, &account_key, registry.clone())
            .unwrap()
            .installation_key
            .verifying_key();
        assert_ne!(fresh, first);
        assert_eq!(chat_signers(&registry.registry, &addr), (vec![fresh], vec![]));
    }

    #[test]
    fn a_launch_that_cannot_publish_keeps_the_account_it_made() {
        let dir = tempfile::tempdir().unwrap();
        let chat_db = persistence::open(&dir.path().join("chat.db"), KEY).unwrap();

        assert!(launch(&chat_db, Unreachable).is_err());
        let seed = persistence::account_seed(&chat_db).unwrap().expect("kept");

        let start = launch(&chat_db, Registry::default()).unwrap();
        let kept = AccountAddr::from(&Ed25519SigningKey::from_seed(&seed).verifying_key());
        assert_eq!(start.account.addr(), kept);
    }

    #[test]
    fn debug_data_names_the_account_of_each_known_signer() {
        let mut data: DebugData = serde_json::from_str(
            r#"{"epoch": 4, "members": [{"signer": "aa", "sync": "synced"}, {"signer": "bb", "sync": "unconfirmed"}]}"#,
        )
        .unwrap();
        name_accounts(&mut data, &[("aa".into(), "raya".into())]);
        assert_eq!(
            serde_json::Value::Object(data),
            serde_json::json!({"epoch": 4, "members": [
                {"signer": "aa", "sync": "synced", "account": "raya"},
                {"signer": "bb", "sync": "unconfirmed"},
            ]})
        );
    }

    /// The display a test runs on: a `chat.db` of its own, and nothing else.
    /// Holds the global test lock, and resets the display when dropped.
    struct TestDisplay {
        _dir: tempfile::TempDir,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for TestDisplay {
        fn drop(&mut self) {
            with_display_mut(|d| *d = Display::default());
        }
    }

    fn test_display() -> TestDisplay {
        let guard = global_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let chat_db = persistence::open(&dir.path().join("chat.db"), KEY).unwrap();
        with_display_mut(|d| {
            *d = Display {
                instance: u64::MAX,
                chat_db: Some(chat_db),
                ..Display::default()
            }
        });
        TestDisplay {
            _dir: dir,
            _guard: guard,
        }
    }

    fn add_chat(chat_id: &str, kind: ConversationKind) {
        with_display_mut(|d| {
            d.state.chats.insert(chat_id.into(), session(chat_id, kind));
            persist_chat(d, chat_id).unwrap();
        });
    }

    fn received(convo_id: &str, content: &[u8]) -> u64 {
        record_message_received(convo_id, content, "raya-account", "raya-device");
        with_display(|d| {
            persistence::messages(d.chat_db.as_ref().unwrap(), convo_id, None, 1).unwrap()[0].seq
                as u64
        })
    }

    #[test]
    fn recorded_messages_read_back_in_pages_after_a_restart() {
        let _display = test_display();
        add_chat("convo-1", ConversationKind::Direct);
        let sent = record_sent("convo-1", b"hi raya", "msg-1").unwrap();
        let got = received("convo-1", b"hi saro");

        let (page, older) = get_messages("convo-1", None, None).unwrap();

        let read_back: Vec<_> = page
            .iter()
            .map(|m| {
                (
                    m.seq,
                    m.from_self,
                    m.content.as_str(),
                    m.sender.as_ref().map(|s| s.as_str()),
                )
            })
            .collect();
        assert_eq!(
            read_back,
            [
                (sent, true, "hi raya", None),
                (got, false, "hi saro", Some("raya-account")),
            ]
        );
        assert!(!older);
    }

    #[test]
    fn a_sent_message_is_marked_delivered_once_by_its_seq() {
        let _display = test_display();
        add_chat("convo-1", ConversationKind::Direct);
        let seq = record_sent("convo-1", b"hi raya", "msg-1").unwrap();

        let delivered_seq =
            |id| with_display(|d| persistence::mark_delivered(d.chat_db.as_ref().unwrap(), "convo-1", id))
                .unwrap();
        assert_eq!(delivered_seq("a-commit"), None);
        assert_eq!(delivered_seq("msg-1"), Some(seq));
        assert_eq!(delivered_seq("msg-1"), None);
        assert!(get_message("convo-1", seq).unwrap().delivered);
    }

    #[test]
    fn get_message_answers_an_events_seq_and_not_another_conversations() {
        let _display = test_display();
        add_chat("convo-a", ConversationKind::Direct);
        add_chat("convo-b", ConversationKind::Direct);
        logos_module_events();
        let a = received("convo-a", b"for a");
        let b = received("convo-b", b"for b");

        let named: Vec<u64> = logos_module_events()
            .iter()
            .filter(|(name, _)| name == "chat.message_received_event")
            .map(|(_, ev)| ev.get("seq").and_then(Value::as_u64).unwrap())
            .collect();
        assert_eq!(named, [a, b]);
        assert_eq!(get_message("convo-a", a).unwrap().content.as_str(), "for a");
        assert!(matches!(get_message("convo-b", a), Err(CoreError::NotFound)));
        assert!(matches!(get_message("convo-a", b), Err(CoreError::NotFound)));
        assert!(matches!(get_message("convo-a", u64::MAX), Err(CoreError::NotFound)));
        assert!(matches!(get_message("convo-x", a), Err(CoreError::NotFound)));
    }

    #[test]
    fn a_seq_is_not_given_again_after_a_delete() {
        let _display = test_display();
        add_chat("convo-a", ConversationKind::Direct);
        let first = received("convo-a", b"one");
        let second = received("convo-a", b"two");
        delete_conversation("convo-a").unwrap();
        assert!(matches!(get_message("convo-a", second), Err(CoreError::NotFound)));

        add_chat("convo-b", ConversationKind::Direct);
        let third = received("convo-b", b"three");

        assert!(first < second && second < third);
    }

    #[test]
    fn full_size_messages_page_under_the_byte_bound() {
        let _display = test_display();
        add_chat("convo-1", ConversationKind::Direct);
        let content = "x".repeat(65_536);
        with_display_mut(|d| {
            let chat_db = d.chat_db.as_mut().unwrap();
            let tx = chat_db.transaction().unwrap();
            for _ in 0..256 {
                message_store::MessageStore::new(&tx)
                    .record(&chat_message("convo-1", Direction::Sent, 1, content.as_bytes()))
                    .unwrap();
            }
            tx.commit().unwrap();
        });

        let (mut seen, mut before, mut pages) = (Vec::new(), None, 0);
        loop {
            let (page, older) = get_messages("convo-1", before, Some(256)).unwrap();
            pages += 1;
            let response = t::GetMessagesResponse::MapMessagesOlder(
                t::GetMessagesResponse_MapMessagesOlder {
                    messages: page.clone(),
                    older,
                },
            );
            assert!(encoded_len(&response) <= PAGE_BYTES, "page {pages} passes 8 MiB");
            assert!(!page.is_empty());
            assert!(page.iter().all(|m| m.content.as_str() == content));
            let seqs: Vec<u64> = page.iter().map(|m| m.seq).collect();
            assert!(seqs.windows(2).all(|w| w[0] < w[1]), "oldest first");
            before = Some(seqs[0]);
            seen.splice(0..0, seqs);
            if !older {
                break;
            }
            assert!(pages < 10);
        }
        assert!(pages >= 2, "256 full messages do not fit one page");
        assert_eq!(seen.len(), 256);
        assert!(seen.windows(2).all(|w| w[0] < w[1]));
        assert!(matches!(
            get_messages("convo-1", None, Some(0)),
            Err(CoreError::InvalidArgument(_))
        ));
        assert!(matches!(
            get_messages("convo-1", None, Some(257)),
            Err(CoreError::InvalidArgument(_))
        ));
    }

    #[test]
    fn one_message_always_fits_a_page() {
        let _display = test_display();
        add_chat("convo-1", ConversationKind::Direct);
        received("convo-1", b"first");
        let last = received("convo-1", b"second");

        let (page, older) = messages_within("convo-1", None, None, 0).unwrap();

        assert_eq!(page.iter().map(|m| m.seq).collect::<Vec<_>>(), [last]);
        assert!(older);
    }

    #[test]
    fn conversations_page_by_their_cursor() {
        let _display = test_display();
        let ids: Vec<String> = (0..5).map(|i| format!("convo-{i}")).collect();
        for id in &ids {
            add_chat(id, ConversationKind::Direct);
        }
        received("convo-3", b"hello there");

        let (mut listed, mut after) = (Vec::new(), None);
        loop {
            let (page, next) = list_conversations(after, Some(2)).unwrap();
            assert!(page.len() <= 2);
            listed.extend(page.iter().map(|c| c.convo_id.as_str().to_owned()));
            match next {
                Some(cursor) => after = Some(cursor),
                None => break,
            }
        }
        assert_eq!(listed, ids);

        let (all, next) = list_conversations(None, None).unwrap();
        assert_eq!(all.len(), 5);
        assert_eq!(next, None);
        let three = all.iter().find(|c| c.convo_id.as_str() == "convo-3").unwrap();
        assert_eq!(three.total_messages, 1);
        assert_eq!(three.preview.as_ref().map(|p| p.as_str()), Some("hello there"));

        // A budget only one conversation fits still answers one, with a cursor.
        let (one, next) = conversations_within(None, Some(256), 0).unwrap();
        assert_eq!(one.len(), 1);
        let (two, _) = conversations_within(next, Some(256), 0).unwrap();
        assert_eq!(two[0].convo_id.as_str(), "convo-1");

        for bad in [0, 257] {
            assert!(matches!(
                list_conversations(None, Some(bad)),
                Err(CoreError::InvalidArgument(_))
            ));
        }
    }

    /// The events published since the last call, decoded.
    fn logos_module_events() -> Vec<(String, Value)> {
        crate::logos_module::take_published()
            .into_iter()
            .map(|(name, bytes)| {
                (
                    name,
                    decode(&bytes, &DecodeOptions::default()).expect("an event decodes"),
                )
            })
            .collect()
    }

    #[test]
    fn no_event_carries_text_a_person_wrote() {
        let _display = test_display();
        crate::logos_module::take_published();
        let planted = format!("a note about {PLANTED}");

        record_group_created("group-1", &planted, &planted, None).unwrap();
        let sent = record_sent("group-1", planted.as_bytes(), "msg-1").unwrap();
        record_message_received("group-1", planted.as_bytes(), "raya-account", "raya-device");
        record_message_delivered("group-1", "msg-1");
        record_conversation_started("group-2", ConversationKind::Group);
        set_conversation_nickname("group-1", &planted).unwrap();
        record_members_changed("group-1");
        delete_conversation("group-2").unwrap();
        update_delivery_state(DeliveryStateKind::Online, "");

        let raw = crate::logos_module::take_published();
        let names: Vec<&str> = raw.iter().map(|(name, _)| name.as_str()).collect();
        for expected in [
            "chat.conversation_created_event",
            "chat.message_sent_event",
            "chat.message_received_event",
            "chat.message_delivered_event",
            "chat.conversation_updated_event",
            "chat.members_changed_event",
            "chat.conversation_deleted_event",
            "chat.delivery_state_changed_event",
        ] {
            assert!(names.contains(&expected), "{expected} was published");
        }
        for (name, bytes) in &raw {
            assert!(
                !bytes.windows(PLANTED.len()).any(|w| w == PLANTED.as_bytes()),
                "{name} carries the planted word"
            );
            let event = decode(bytes, &DecodeOptions::default()).expect("an event decodes");
            for key in event.as_map().expect("an event is a map").iter().map(|(k, _)| k) {
                let key = key.as_str().expect("a text key");
                assert!(
                    !["content", "name", "desc", "description", "nickname", "preview", "message_id"]
                        .contains(&key),
                    "{name} has {key}"
                );
            }
            if name == "chat.message_sent_event" || name == "chat.message_delivered_event" {
                assert_eq!(event.get("seq").and_then(Value::as_u64), Some(sent));
            }
        }
        // The marked responses still carry it, for the person.
        let (page, _) = get_messages("group-1", None, None).unwrap();
        assert!(page.iter().all(|m| m.content.as_str() == planted));
        let (conversations, _) = list_conversations(None, None).unwrap();
        assert_eq!(
            conversations[0].name.as_ref().map(|n| n.as_str()),
            Some(planted.as_str())
        );
    }

    /// Words planted in a group's name and description and in a message, which
    /// no log line may hold [G1035]. Not [`PLANTED`]: the subscriber this test
    /// installs is the process's, and other tests write that word meanwhile.
    const LOGGED_NAME: &str = "plantedheron";
    const LOGGED_DESC: &str = "plantedmarten";
    const LOGGED_TEXT: &str = "plantedwren";

    /// The forms a word takes in a log line: as text, and in a buffer printed
    /// `{:?}`, `{:x?}` or as hex, which is how a library prints one. openmls
    /// prints a group's context the `{:?}` way.
    fn forms(word: &str) -> [String; 5] {
        let bytes = word.as_bytes();
        let listed =
            |each: fn(&u8) -> String| bytes.iter().map(each).collect::<Vec<_>>().join(", ");
        [
            word.to_owned(),
            listed(|byte| byte.to_string()),
            listed(|byte| format!("{byte:x}")),
            bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
            bytes.iter().map(|byte| format!("{byte:02X}")).collect(),
        ]
    }

    /// Each planted word `lines` holds, in any of its [`forms`], with the
    /// first line that holds it.
    fn planted_in(lines: &str) -> Vec<(&'static str, String)> {
        [LOGGED_NAME, LOGGED_DESC, LOGGED_TEXT]
            .into_iter()
            .filter_map(|word| {
                let forms = forms(word);
                lines
                    .lines()
                    .find(|line| forms.iter().any(|form| line.contains(form.as_str())))
                    .map(|line| (word, line.chars().take(400).collect()))
            })
            .collect()
    }

    /// Makes a group and sends a message as `create_group_conversation` and
    /// `send_message` do, with libchat's calls on an in-process client, and
    /// returns once that client's threads have stopped and logged all they will.
    fn make_a_group_and_send() {
        let registry = Registry::default();
        let start = start_installation(Ed25519SigningKey::generate(), registry.clone()).unwrap();
        let (mut client, events) = ChatClientBuilder::new(start.installation())
            .transport(InProcessDelivery::new(MessageBus::default()))
            .registration(EphemeralRegistry::new())
            .auth(CachedAuth::new(registry, AUTH_CACHE_TTL))
            .storage(SqliteStore::in_memory())
            .build()
            .unwrap();
        let name = format!("the {LOGGED_NAME} group");
        let desc = format!("about the {LOGGED_DESC}");
        let text = format!("a note about {LOGGED_TEXT}");

        let convo = client
            .create_group_conversation(&[], GroupMetadata::new(&name, &desc))
            .unwrap();
        record_group_created(&convo, &name, &desc, None).unwrap();
        let message_id = client.send_message(&convo, text.as_bytes()).unwrap();
        record_sent(&convo, text.as_bytes(), &message_id).unwrap();

        // What the bus hands back goes through the client's worker.
        while events.recv_timeout(Duration::from_millis(500)).is_ok() {}
        // Joins the worker.
        drop(client);
    }

    /// At `trace`, through the module's own filter and line formats, a group
    /// made and a message sent leave none of their text in any line, on either
    /// destination [G1035].
    ///
    /// The control is the same run with openmls let through at `trace`, by a
    /// filter only this test holds: it finds the group's name, so what this
    /// test reads would show a leak. The subscriber is the process's, as the
    /// module's is, so the client's own threads are read too.
    #[test]
    fn no_log_line_holds_text_a_person_wrote() {
        use tracing_subscriber::util::SubscriberInitExt;
        use tracing_subscriber::{reload, EnvFilter};

        use crate::logging::tests::Captured;

        let _display = test_display();
        let (stderr, file) = (Captured::default(), Captured::default());
        let (filter, handle) = reload::Layer::new(crate::logging::filter("trace"));
        crate::logging::subscriber(filter, stderr.clone(), file.clone())
            .try_init()
            .expect("no other test installs the process's subscriber");

        make_a_group_and_send();
        let logged = format!("{}{}", stderr.take(), file.take());
        let leaks = planted_in(&logged);

        let control = format!("{},openmls=trace", crate::logging::filter("trace"));
        handle.reload(EnvFilter::new(control)).unwrap();
        make_a_group_and_send();
        let opened = format!("{}{}", stderr.take(), file.take());
        let seen = planted_in(&opened);

        // Quiet for the tests that run on.
        handle.reload(EnvFilter::new("off")).unwrap();
        crate::logos_module::take_published();

        assert!(leaks.is_empty(), "logged at trace: {leaks:?}");
        assert!(
            seen.iter().any(|(word, _)| *word == LOGGED_NAME),
            "the control finds no group name, so the test cannot see one: {seen:?}"
        );
    }

    #[test]
    fn a_debug_report_holds_no_text_a_person_wrote() {
        let registry = Registry::default();
        let start = start_installation(Ed25519SigningKey::generate(), registry.clone()).unwrap();
        let (mut client, _events) = ChatClientBuilder::new(start.installation())
            .transport(InProcessDelivery::new(MessageBus::default()))
            .registration(EphemeralRegistry::new())
            .auth(CachedAuth::new(registry, AUTH_CACHE_TTL))
            .storage(SqliteStore::in_memory())
            .build()
            .unwrap();
        let planted = format!("a note about {PLANTED}");
        let convo = client
            .create_group_conversation(&[], GroupMetadata::new(&planted, &planted))
            .unwrap();
        client.send_message(&convo, planted.as_bytes()).unwrap();

        let report = serde_json::Value::Object(debug_report(&client, &convo).unwrap()).to_string();

        assert!(!report.is_empty());
        assert!(!report.contains(PLANTED), "the report holds the planted word: {report}");
    }

    #[test]
    fn a_history_only_group_invited_back_is_live() {
        const CONVO: &str = "history-only-group";
        let _display = test_display();
        with_display_mut(|d| {
            d.state.chats.insert(
                CONVO.into(),
                ChatSession {
                    history_only: true,
                    ..session(CONVO, ConversationKind::Group)
                },
            )
        });

        record_conversation_started(CONVO, ConversationKind::Group);

        assert_eq!(
            with_display(|d| d.state.chats.get(CONVO).map(|s| s.history_only)),
            Some(false)
        );
    }

    #[test]
    fn a_direct_conversation_reports_the_peer_its_first_message_came_from() {
        const CONVO: &str = "incoming-direct";
        let _display = test_display();
        add_chat(CONVO, ConversationKind::Direct);

        record_message_received(CONVO, b"hi saro", "raya-account", "raya-device");

        let (page, _) = list_conversations(None, None).unwrap();
        let peer = page
            .into_iter()
            .find(|c| c.convo_id.as_str() == CONVO)
            .and_then(|c| c.peer)
            .map(|p| p.into_string());
        assert_eq!(peer.as_deref(), Some("raya-account"));
    }

    #[test]
    fn delivery_running_and_stopped_transitions_update_status() {
        let _display = test_display();
        record_delivery_starting();
        assert_eq!(status().delivery_state, t::DeliveryState::Initialising);

        record_delivery_running(DeliveryStateKind::Offline);
        assert_eq!(status().delivery_state, t::DeliveryState::Offline);
        assert!(with_display(|d| d.delivery_state.started));

        update_delivery_state(DeliveryStateKind::Online, "");
        assert_eq!(status().delivery_state, t::DeliveryState::Online);

        record_delivery_node_stopped();
        assert_eq!(status().delivery_state, t::DeliveryState::Stopped);
        assert!(!with_display(|d| d.delivery_state.started));
    }

    /// A registry that takes connections and never answers: a network that hangs.
    fn hung_registry() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        (listener, url)
    }

    /// A registry that refuses every connection at once.
    fn refusing_registry() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    fn settings_in(dir: &tempfile::TempDir, registry_url: &str) -> Settings {
        Settings {
            state_dir: dir.path().to_string_lossy().into_owned(),
            registry_url: registry_url.to_owned(),
        }
    }

    /// [Fable M2] What `stop` leaves: nothing of the chat runs.
    fn assert_all_stopped() {
        assert!(!threads_alive(), "a thread of the start still runs");
        assert!(!STOPPING.load(Ordering::SeqCst));
        assert!(RUNNING.lock().unwrap().is_none());
        assert_eq!(with_display(|d| d.instance), 0, "the display was reset");
    }

    #[test]
    fn start_waits_on_nothing_outside_the_machine() {
        let _guard = global_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let (listener, registry_url) = hung_registry();

        let began = Instant::now();
        start(settings_in(&dir, &registry_url)).unwrap();
        let took = began.elapsed();

        assert!(took < Duration::from_secs(2), "start took {took:?}");
        let address = get_address();
        assert!(!address.is_empty());
        let kept = with_display(|d| persistence::account_seed(d.chat_db.as_ref().unwrap()))
            .unwrap()
            .expect("the account is kept before start returns");
        assert_eq!(
            AccountAddr::from(&Ed25519SigningKey::from_seed(&kept).verifying_key()).to_string(),
            address
        );
        assert_eq!(list_conversations(None, None).unwrap().0.len(), 0);
        assert!(matches!(set_display_name("Saro"), Err(CoreError::NotStarted)));
        assert!(matches!(create_conversation(&address), Err(CoreError::NotStarted)));
        assert!(matches!(
            start(settings_in(&dir, DEFAULT_REGISTRY_URL)),
            Err(InitError::AlreadyRunning)
        ));

        drop(listener);
        stop();
        assert_all_stopped();
    }

    /// [G1035; Fable M2] The waits between two tries are woken, not slept out.
    #[test]
    fn stop_while_waiting_to_try_again_returns_at_once() {
        let _guard = global_test_lock();
        let dir = tempfile::tempdir().unwrap();
        start(settings_in(&dir, &refusing_registry())).unwrap();
        // The starter's first try fails at once; it then waits 1 s, then 2 s.
        thread::sleep(Duration::from_millis(1500));

        let began = Instant::now();
        stop();
        let took = began.elapsed();

        assert!(took < Duration::from_millis(500), "stop took {took:?}");
        assert_all_stopped();
    }

    /// [G1035; Fable's ruling on `_destroy`'s disk waits, L5] A stop leaves the
    /// run log's file as it found it, and "chat_module stopped" reaches stderr.
    /// The next start writes to the file again [L4].
    #[test]
    fn a_stop_logs_to_stderr_and_leaves_the_run_log_as_it_was() {
        use crate::logging::tests::{process_run_log, Captured};

        let _guard = global_test_lock();
        let (dir, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (file, path) = process_run_log(logs.path());
        let stderr = Captured::default();
        let subscriber = crate::logging::subscriber(crate::logging::filter("info"), stderr.clone(), file);
        let length = || fs::metadata(&path).unwrap().len();
        let registry_url = refusing_registry();

        tracing::subscriber::with_default(subscriber, || {
            start(settings_in(&dir, &registry_url)).unwrap();
            let started = length();
            assert!(started > 0, "the start's lines reach the file");
            stderr.take();

            stop();
            assert_eq!(length(), started, "a stop wrote to the run log");
            let logged = stderr.take();
            assert!(
                logged.contains("INFO: chat_module::actions: chat_module stopped"),
                "{logged}"
            );

            start(settings_in(&dir, &registry_url)).unwrap();
            assert!(length() > started, "the next start writes to the file again");
            stop();
        });
        assert_all_stopped();
    }

    /// [G1035; Fable M2] A stop waits for a hung call to its own bound, and
    /// refuses a start meanwhile. When it returns nothing of the chat runs,
    /// and a new start works at once.
    #[test]
    fn stop_waits_for_a_hung_call_then_nothing_runs() {
        let _guard = global_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let registry_url = refusing_registry();
        start(settings_in(&dir, &registry_url)).unwrap();
        // A libchat call stuck in its transport, holding the client lock: the
        // stop waits for it to take the client.
        let held = Duration::from_secs(2);
        let hung = thread::spawn(move || module().hold_for(held));
        thread::sleep(Duration::from_millis(50));

        let began = Instant::now();
        let stopping = thread::spawn(stop);
        thread::sleep(Duration::from_millis(300));
        let meanwhile = start(settings_in(&dir, &registry_url));
        stopping.join().unwrap();
        let took = began.elapsed();

        let refused = meanwhile.unwrap_err();
        assert!(matches!(refused, InitError::Stopping));
        assert!(refused.to_string().starts_with(ONE_INSTANCE), "{refused}");
        assert!(took >= held - Duration::from_millis(250), "stop took {took:?}");
        assert!(took < held + Duration::from_secs(1), "stop took {took:?}");
        assert_all_stopped();
        hung.join().unwrap();

        start(settings_in(&dir, &registry_url)).unwrap();
        stop();
        assert_all_stopped();
    }

    /// [G1035; Fable M2] A request to a registry that never answers is waited
    /// for to libchat's HTTP timeout (10 s), and no longer.
    #[test]
    fn stop_waits_for_a_hung_registry_to_its_timeout() {
        let _guard = global_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let (listener, registry_url) = hung_registry();
        let began = Instant::now();
        start(settings_in(&dir, &registry_url)).unwrap();
        thread::sleep(Duration::from_millis(100));

        stop();
        let took = began.elapsed();

        assert!(took < Duration::from_secs(13), "stop took {took:?}");
        assert_all_stopped();
        drop(listener);
    }

    #[test]
    fn a_state_directory_that_cannot_be_made_fails_start() {
        let _guard = global_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        fs::write(&file, b"").unwrap();

        let started = start(Settings {
            state_dir: file.join("state").to_string_lossy().into_owned(),
            registry_url: DEFAULT_REGISTRY_URL.into(),
        });

        assert!(matches!(started, Err(InitError::Internal(_))));
        assert!(RUNNING.lock().unwrap().is_none());
    }
}
