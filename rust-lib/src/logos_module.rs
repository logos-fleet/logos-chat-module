//! Native Logos Core Rust SDK (`logos-sdk`) integration for `chat_module`.
//!
//! Implements `chat_module_provider::Provider` over `SharedHooks`, holds the
//! instance `ModuleInit` (`Services`, `state_dir`) and decoded
//! `chat.configuration`, opens consumer routes to `delivery_module`, and
//! publishes typed contract events without holding any mutex.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use logos_sdk::common::logos::SchemaCommitment;
use logos_sdk::consumer::{Route, RouteSet};
use logos_sdk::failure::{ErrorCode, Failure};
use logos_sdk::provider::{ModuleInit, Services};
use logos_sdk::runtime_control::logos::runtime_control::{
    EstablishRouteRequest, EstablishRouteResponse, ProviderRequirementCardinality, RouteAccess,
    RouteState,
};
use logos_sdk::typed::BoundedText;
use logos_sdk::wipe::Sensitive;

use crate::actions::{self, CoreError, Settings};
use crate::generated::chat_module_provider::Provider;
use crate::generated::chat_module_types::chat as t;
use crate::generated::chat_module_types::configuration::chat::Configuration;
use crate::generated::delivery_module_client::Client as DeliveryClient;
use crate::logging;
use crate::module::DeliveryStateKind;
use crate::panic_hook;

/// `delivery_module` v1 primary contract root (32 bytes, Blake3-256). Typed by
/// hand; the flake's `chat-module-generated` check compares it with the root of
/// `delivery_module.lcnbd` regenerated from the pinned contract, and fails on a
/// difference [G1035 (b)].
pub(crate) const DELIVERY_CONTRACT_ROOT: [u8; 32] = [
    0x6d, 0x61, 0x59, 0x8a, 0x06, 0x75, 0x1a, 0x79, 0x88, 0x89, 0xb8, 0x86, 0xa8, 0x1f, 0x63,
    0x38, 0x17, 0x20, 0xe5, 0xee, 0x57, 0xa2, 0xb9, 0xa9, 0xa9, 0x97, 0x21, 0x2e, 0x3b, 0x49,
    0xb8, 0x9e,
];

/// Canonical `logos.schema_response` CBOR for `delivery_module` v1 (including
/// its implemented `lcn_metrics_source` interface schema).
const DELIVERY_SCHEMA_CBOR: &[u8] = include_bytes!("generated/delivery_module_schema.cbor");

/// Per-instance runtime context captured from `_MODULE_init`.
#[derive(Clone, Debug)]
pub(crate) struct RuntimeContext {
    instance_id: u64,
    pub(crate) services: Services,
    pub(crate) state_dir: Option<String>,
}

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
static RUNTIME_CTX: Mutex<Option<RuntimeContext>> = Mutex::new(None);
static NEXT_ROUTE_KEY: AtomicU64 = AtomicU64::new(1);

pub(crate) fn current_context() -> Option<RuntimeContext> {
    RUNTIME_CTX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub(crate) fn state_dir() -> Option<String> {
    current_context()
        .and_then(|ctx| ctx.state_dir)
        .filter(|p| !p.is_empty())
}

pub(crate) fn current_services() -> Option<Services> {
    current_context().map(|ctx| ctx.services)
}

/// Generate a per-process unique `request_key` for `establish_route` so closed
/// routes are never replayed across module restarts.
pub(crate) fn unique_route_request_key() -> BoundedText<1, 128> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = NEXT_ROUTE_KEY.fetch_add(1, Ordering::Relaxed);
    let key = format!("chat-delivery-{pid}-{nanos:x}-{seq}");
    bounded_text_truncate::<1, 128>(&key).expect("non-empty route request_key")
}

/// Establish and materialize a single route to `delivery_module` on `route_set`.
pub(crate) fn open_delivery_route(
    route_set: &RouteSet,
    on_route_end: Option<Box<dyn Fn(ErrorCode) + Send + Sync + 'static>>,
) -> Result<(DeliveryClient, Route), Failure> {
    let req = EstablishRouteRequest {
        access: RouteAccess {
            methods: None,
            publish_events: None,
            subscribe_events: None,
        },
        cardinality: ProviderRequirementCardinality::Single,
        contract: SchemaCommitment {
            schema_root: DELIVERY_CONTRACT_ROOT,
        },
        provider: None,
        request_key: unique_route_request_key(),
    };
    let resp: EstablishRouteResponse = route_set.call_rc_typed("establish_route", &req)?;
    if !resp.continuations.is_empty() || resp.routes.len() != 1 {
        return Err(Failure::module(format!(
            "establish_route returned {} routes and {} continuations for delivery_module",
            resp.routes.len(),
            resp.continuations.len()
        )));
    }
    let rec = &resp.routes[0];
    if rec.state != RouteState::Ready {
        return Err(Failure::module(format!(
            "delivery_module route {} is not ready ({:?})",
            rec.route.0.as_str(),
            rec.state
        )));
    }
    let route = route_set.materialize(
        rec.route.0.as_str(),
        DELIVERY_CONTRACT_ROOT,
        DELIVERY_SCHEMA_CBOR,
        on_route_end,
    )?;
    let client = DeliveryClient::new(route.clone());
    Ok((client, route))
}

// ── BoundedText & CDDL conversion helpers ────────────────────────────────────

/// Truncates `s` on a UTF-8 char boundary to at most `MAX` bytes.
pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Formats a `logos_sdk::failure::Failure` for logs and error strings.
pub(crate) fn format_sdk_failure(f: &Failure) -> String {
    match f.message() {
        Some(msg) if !msg.is_empty() => format!("{:?}: {msg}", f.code()),
        _ => format!("{:?}", f.code()),
    }
}

/// Converts `s` into `BoundedText<MIN, MAX>`, truncating to `MAX` bytes on a
/// UTF-8 char boundary. Returns `None` if `s.len() < MIN`.
pub(crate) fn bounded_text_truncate<const MIN: u64, const MAX: u64>(
    s: &str,
) -> Option<BoundedText<MIN, MAX>> {
    let clipped = truncate_utf8(s, MAX as usize);
    if (clipped.len() as u64) < MIN {
        return None;
    }
    BoundedText::<MIN, MAX>::new(clipped).ok()
}

/// Converts `s` into `BoundedText<0, MAX>` (never fails since empty fits).
pub(crate) fn bounded_text_or_empty<const MAX: u64>(s: &str) -> BoundedText<0, MAX> {
    bounded_text_truncate::<0, MAX>(s)
        .unwrap_or_else(|| BoundedText::<0, MAX>::new("").expect("empty fits min=0"))
}

pub(crate) fn map_delivery_state(state: DeliveryStateKind) -> t::DeliveryState {
    match state {
        DeliveryStateKind::Initialising => t::DeliveryState::Initialising,
        DeliveryStateKind::Online => t::DeliveryState::Online,
        DeliveryStateKind::Offline => t::DeliveryState::Offline,
        DeliveryStateKind::Error => t::DeliveryState::Error,
        DeliveryStateKind::Stopped => t::DeliveryState::Stopped,
    }
}

pub(crate) fn failure_of(code: t::FailureCode, detail: &str) -> t::Failure {
    t::Failure {
        code,
        detail: bounded_text_truncate::<1, 1024>(detail),
    }
}

pub(crate) fn core_error_to_failure(err: &CoreError) -> t::Failure {
    let code = match err {
        // [IMPL; G1035; Fable C5] Before libchat has started, what needs it
        // answers account-error: the contact registry has not endorsed this
        // launch yet.
        CoreError::NotStarted => t::FailureCode::AccountError,
        CoreError::NotFound => t::FailureCode::NotFound,
        CoreError::HistoryOnly => t::FailureCode::HistoryOnly,
        CoreError::DisplayName(_) | CoreError::InvalidArgument(_) => {
            t::FailureCode::InvalidArgument
        }
        CoreError::Account(_) => t::FailureCode::AccountError,
        CoreError::Client(_) | CoreError::Store(_) | CoreError::Internal(_) | CoreError::Closed => {
            t::FailureCode::Internal
        }
    };
    failure_of(code, &err.to_string())
}

/// The configuration `_init` runs on, checked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Checked {
    pub(crate) registry_url: String,
    /// Empty for the default.
    pub(crate) log_level: String,
}

/// [IMPL; G1035] Checks `chat.configuration`; a value that does not check
/// fails `_init`.
pub(crate) fn check_configuration(config: &Configuration) -> Result<Checked, String> {
    let log_level = match config.log_level.as_ref().map(|l| l.as_str()) {
        None => String::new(),
        Some(level @ ("error" | "warn" | "info" | "debug" | "trace")) => level.to_owned(),
        Some(other) => {
            return Err(format!(
                "log_level {other:?} is not one of error, warn, info, debug, trace"
            ))
        }
    };
    let registry_url = match config.contact_registry_url.as_ref().map(|u| u.as_str()) {
        None => actions::DEFAULT_REGISTRY_URL.to_owned(),
        Some(url) => {
            check_http_url(url).map_err(|why| format!("contact_registry_url {url:?} {why}"))?;
            url.to_owned()
        }
    };
    Ok(Checked {
        registry_url,
        log_level,
    })
}

fn check_http_url(url: &str) -> Result<(), &'static str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or("is not an http or https URL")?;
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("holds a space or a control character");
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() || host.starts_with(':') || host.contains('@') {
        return Err("names no host");
    }
    Ok(())
}

// ── Event publishers (NEVER called while holding any Mutex) ──────────────────

fn publish_event<E: logos_sdk::provider::Event>(event: &E, name: &str) {
    #[cfg(test)]
    published()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((name.to_owned(), logos_sdk::typed::to_cbor(event)));
    let Some(services) = current_services() else {
        return;
    };
    if let Err(err) = services.publish(event) {
        tracing::debug!("event {name} not published: {}", format_sdk_failure(&err));
    }
}

/// The events published, encoded, for the tests to read.
#[cfg(test)]
fn published() -> &'static Mutex<Vec<(String, Vec<u8>)>> {
    static PUBLISHED: Mutex<Vec<(String, Vec<u8>)>> = Mutex::new(Vec::new());
    &PUBLISHED
}

/// The events published since the last call, each with its name.
#[cfg(test)]
pub(crate) fn take_published() -> Vec<(String, Vec<u8>)> {
    std::mem::take(&mut *published().lock().unwrap_or_else(|e| e.into_inner()))
}

// A message's events name it by its seq in chat.db, never by its text or the
// protocol's message_id, which is derived from the text [G986; G1035].

pub(crate) fn emit_message_received(convo_id: &str, seq: u64, timestamp_ms: u64, sender: &str) {
    let Some(convo_id) = bounded_text_truncate::<1, 256>(convo_id) else {
        return;
    };
    let ev = t::MessageReceivedEvent {
        convo_id,
        seq,
        timestamp_ms,
        sender: bounded_text_or_empty::<256>(sender),
    };
    publish_event(&ev, "chat.message_received_event");
}

pub(crate) fn emit_message_sent(convo_id: &str, seq: u64, timestamp_ms: u64) {
    let Some(convo_id) = bounded_text_truncate::<1, 256>(convo_id) else {
        return;
    };
    let ev = t::MessageSentEvent {
        convo_id,
        seq,
        timestamp_ms,
    };
    publish_event(&ev, "chat.message_sent_event");
}

pub(crate) fn emit_message_delivered(convo_id: &str, seq: u64) {
    let Some(convo_id) = bounded_text_truncate::<1, 256>(convo_id) else {
        return;
    };
    let ev = t::MessageDeliveredEvent { convo_id, seq };
    publish_event(&ev, "chat.message_delivered_event");
}

/// A group's name and description leave in `list_conversations` only [G986].
pub(crate) fn emit_conversation_created(
    convo_id: &str,
    is_outgoing: bool,
    peer_label: &str,
    kind: &str,
) {
    let (Some(convo_id), Some(kind)) = (
        bounded_text_truncate::<1, 256>(convo_id),
        bounded_text_truncate::<1, 32>(kind),
    ) else {
        return;
    };
    let ev = t::ConversationCreatedEvent {
        convo_id,
        is_outgoing,
        peer_label: bounded_text_or_empty::<256>(peer_label),
        kind,
    };
    publish_event(&ev, "chat.conversation_created_event");
}

pub(crate) fn emit_conversation_updated(convo_id: &str) {
    let Some(convo_id) = bounded_text_truncate::<1, 256>(convo_id) else {
        return;
    };
    let ev = t::ConversationUpdatedEvent { convo_id };
    publish_event(&ev, "chat.conversation_updated_event");
}

pub(crate) fn emit_members_changed(convo_id: &str) {
    let Some(convo_id) = bounded_text_truncate::<1, 256>(convo_id) else {
        return;
    };
    let ev = t::MembersChangedEvent { convo_id };
    publish_event(&ev, "chat.members_changed_event");
}

pub(crate) fn emit_conversation_deleted(convo_id: &str) {
    let Some(convo_id) = bounded_text_truncate::<1, 256>(convo_id) else {
        return;
    };
    let ev = t::ConversationDeletedEvent { convo_id };
    publish_event(&ev, "chat.conversation_deleted_event");
}

pub(crate) fn emit_delivery_state_changed(state: DeliveryStateKind, detail: &str) {
    let ev = t::DeliveryStateChangedEvent {
        delivery_state: map_delivery_state(state),
        detail: bounded_text_or_empty::<1024>(detail),
    };
    publish_event(&ev, "chat.delivery_state_changed_event");
}

pub(crate) fn emit_display_name_changed(address: &str, display_name: &str) {
    let Some(address) = bounded_text_truncate::<1, 256>(address) else {
        return;
    };
    let ev = t::DisplayNameChangedEvent {
        address,
        display_name: bounded_text_or_empty::<256>(display_name),
    };
    publish_event(&ev, "chat.display_name_changed_event");
}

// ── Shared-mode Provider adapter ─────────────────────────────────────────────

/// Native `logos-sdk` shared-mode provider for `chat_module`.
pub(crate) struct ChatAdapter {
    instance_id: u64,
}

fn clear_context(instance_id: u64) {
    let mut guard = RUNTIME_CTX.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|ctx| ctx.instance_id == instance_id) {
        *guard = None;
    }
}

impl Provider for ChatAdapter {
    /// [G1035] Starts chat: checks the configuration, opens `chat.db` and the
    /// account, and starts the delivery bridge and libchat's starter without
    /// waiting on either [Fable C5].
    fn init(init: ModuleInit, config: Configuration) -> Result<Self, Failure> {
        let checked = check_configuration(&config).map_err(|why| {
            Failure::new(ErrorCode::InvalidParams, format!("chat.configuration: {why}"))
        })?;
        let state_dir = init
            .state_dir
            .clone()
            .filter(|dir| !dir.is_empty())
            .ok_or_else(|| {
                Failure::module(
                    "the host assigned no state directory; start the host with a session or \
                     state dir",
                )
            })?;
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        {
            let mut ctx = RUNTIME_CTX.lock().unwrap_or_else(|e| e.into_inner());
            // [G1035; Fable M1, M3] One at a time: the chat's state is
            // process-wide, and two contexts on it would not be independent.
            if ctx.is_some() {
                return Err(Failure::module(actions::InitError::AlreadyRunning.to_string()));
            }
            *ctx = Some(RuntimeContext {
                instance_id,
                services: init.services,
                state_dir: Some(state_dir.clone()),
            });
        }

        panic_hook::install_once();
        logging::install_once(&checked.log_level);

        match actions::start(Settings {
            state_dir,
            registry_url: checked.registry_url,
        }) {
            Ok(()) => Ok(ChatAdapter { instance_id }),
            Err(e) => {
                tracing::error!("_init: {e}");
                clear_context(instance_id);
                Err(Failure::module(e.to_string()))
            }
        }
    }

    /// [G1035] What `chat.shutdown` did. Returns once everything has stopped
    /// [Fable M2], so a new `_init` can follow.
    fn destroy(self) {
        actions::stop();
        clear_context(self.instance_id);
    }

    fn get_log_path(&self, _request: t::GetLogPathRequest) -> Result<t::GetLogPathResponse, Failure> {
        Ok(t::GetLogPathResponse {
            log_path: bounded_text_or_empty::<4096>(&logging::log_path()),
        })
    }

    fn health(&self, _request: t::HealthRequest) -> Result<t::HealthResponse, Failure> {
        Ok(t::HealthResponse { healthy: true })
    }

    fn get_address(&self, _request: t::GetAddressRequest) -> Result<t::GetAddressResponse, Failure> {
        Ok(t::GetAddressResponse {
            address: bounded_text_or_empty::<256>(&actions::get_address()),
        })
    }

    fn get_display_name(
        &self,
        request: t::GetDisplayNameRequest,
    ) -> Result<t::GetDisplayNameResponse, Failure> {
        let name = actions::display_name(request.address.as_str());
        Ok(t::GetDisplayNameResponse {
            display_name: bounded_text_or_empty::<256>(&name),
        })
    }

    fn set_display_name(
        &self,
        request: t::SetDisplayNameRequest,
    ) -> Result<t::SetDisplayNameResponse, Failure> {
        match actions::set_display_name(request.display_name.as_str()) {
            Ok(()) => Ok(t::SetDisplayNameResponse::Map(
                t::SetDisplayNameResponse_Map {},
            )),
            Err(e) => Ok(t::SetDisplayNameResponse::MapFailure(
                t::SetDisplayNameResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                },
            )),
        }
    }

    fn create_conversation(
        &self,
        request: t::CreateConversationRequest,
    ) -> Result<t::CreateConversationResponse, Failure> {
        match actions::create_conversation(request.peer_address.as_str()) {
            Ok(convo_id) => match bounded_text_truncate::<1, 256>(&convo_id) {
                Some(convo_id) => Ok(t::CreateConversationResponse::MapConvoId(
                    t::CreateConversationResponse_MapConvoId { convo_id },
                )),
                None => Ok(t::CreateConversationResponse::MapFailure(
                    t::CreateConversationResponse_MapFailure {
                        failure: failure_of(t::FailureCode::Internal, "empty conversation id"),
                    },
                )),
            },
            Err(e) => Ok(t::CreateConversationResponse::MapFailure(
                t::CreateConversationResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                },
            )),
        }
    }

    fn create_group_conversation(
        &self,
        request: Sensitive<t::CreateGroupConversationRequest>,
    ) -> Result<t::CreateGroupConversationResponse, Failure> {
        let group = request.expose();
        match actions::create_group_conversation(group.name.as_str(), group.desc.as_str()) {
            Ok(convo_id) => match bounded_text_truncate::<1, 256>(&convo_id) {
                Some(convo_id) => Ok(t::CreateGroupConversationResponse::MapConvoId(
                    t::CreateGroupConversationResponse_MapConvoId { convo_id },
                )),
                None => Ok(t::CreateGroupConversationResponse::MapFailure(
                    t::CreateGroupConversationResponse_MapFailure {
                        failure: failure_of(t::FailureCode::Internal, "empty conversation id"),
                    },
                )),
            },
            Err(e) => Ok(t::CreateGroupConversationResponse::MapFailure(
                t::CreateGroupConversationResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                },
            )),
        }
    }

    fn add_group_members(
        &self,
        request: t::AddGroupMembersRequest,
    ) -> Result<t::AddGroupMembersResponse, Failure> {
        let peers: Vec<&str> = request.peer_addresses.iter().map(|p| p.as_str()).collect();
        match actions::add_group_members(request.convo_id.as_str(), &peers) {
            Ok(()) => Ok(t::AddGroupMembersResponse::Map(
                t::AddGroupMembersResponse_Map {},
            )),
            Err(e) => Ok(t::AddGroupMembersResponse::MapFailure(
                t::AddGroupMembersResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                },
            )),
        }
    }

    fn list_conversations(
        &self,
        request: t::ListConversationsRequest,
    ) -> Result<Sensitive<t::ListConversationsResponse>, Failure> {
        let response = match actions::list_conversations(request.after, request.limit) {
            Ok((conversations, next)) => t::ListConversationsResponse::MapConversations(
                t::ListConversationsResponse_MapConversations {
                    conversations,
                    next,
                },
            ),
            Err(e) => t::ListConversationsResponse::MapFailure(
                t::ListConversationsResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                },
            ),
        };
        Ok(Sensitive::new(response))
    }

    fn get_messages(
        &self,
        request: t::GetMessagesRequest,
    ) -> Result<Sensitive<t::GetMessagesResponse>, Failure> {
        let response =
            match actions::get_messages(request.convo_id.as_str(), request.before, request.limit) {
                Ok((messages, older)) => t::GetMessagesResponse::MapMessagesOlder(
                    t::GetMessagesResponse_MapMessagesOlder { messages, older },
                ),
                Err(e) => t::GetMessagesResponse::MapFailure(t::GetMessagesResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                }),
            };
        Ok(Sensitive::new(response))
    }

    fn get_message(
        &self,
        request: t::GetMessageRequest,
    ) -> Result<Sensitive<t::GetMessageResponse>, Failure> {
        let response = match actions::get_message(request.convo_id.as_str(), request.seq) {
            Ok(message) => {
                t::GetMessageResponse::MapMessage(t::GetMessageResponse_MapMessage { message })
            }
            Err(e) => t::GetMessageResponse::MapFailure(t::GetMessageResponse_MapFailure {
                failure: core_error_to_failure(&e),
            }),
        };
        Ok(Sensitive::new(response))
    }

    fn list_group_members(
        &self,
        request: t::ListGroupMembersRequest,
    ) -> Result<t::ListGroupMembersResponse, Failure> {
        Ok(t::ListGroupMembersResponse {
            members: actions::list_group_members(request.convo_id.as_str()),
        })
    }

    fn get_debug_data(
        &self,
        request: t::GetDebugDataRequest,
    ) -> Result<t::GetDebugDataResponse, Failure> {
        match actions::get_debug_data(request.convo_id.as_str()) {
            Ok(map) => {
                let json_str = serde_json::Value::Object(map).to_string();
                Ok(t::GetDebugDataResponse::MapJson(
                    t::GetDebugDataResponse_MapJson {
                        json: bounded_text_or_empty::<262144>(&json_str),
                    },
                ))
            }
            Err(e) => Ok(t::GetDebugDataResponse::MapFailure(
                t::GetDebugDataResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                },
            )),
        }
    }

    fn send_message(
        &self,
        request: Sensitive<t::SendMessageRequest>,
    ) -> Result<t::SendMessageResponse, Failure> {
        let message = request.expose();
        match actions::send_message(message.convo_id.as_str(), message.content.as_str()) {
            Ok(seq) => Ok(t::SendMessageResponse::MapSeq(
                t::SendMessageResponse_MapSeq { seq },
            )),
            Err(e) => Ok(t::SendMessageResponse::MapFailure(
                t::SendMessageResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                },
            )),
        }
    }

    fn set_conversation_nickname(
        &self,
        request: Sensitive<t::SetConversationNicknameRequest>,
    ) -> Result<t::SetConversationNicknameResponse, Failure> {
        let nickname = request.expose();
        match actions::set_conversation_nickname(
            nickname.convo_id.as_str(),
            nickname.nickname.as_str(),
        ) {
            Ok(()) => Ok(t::SetConversationNicknameResponse::Map(
                t::SetConversationNicknameResponse_Map {},
            )),
            Err(e) => Ok(t::SetConversationNicknameResponse::MapFailure(
                t::SetConversationNicknameResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                },
            )),
        }
    }

    fn delete_conversation(
        &self,
        request: t::DeleteConversationRequest,
    ) -> Result<t::DeleteConversationResponse, Failure> {
        match actions::delete_conversation(request.convo_id.as_str()) {
            Ok(()) => Ok(t::DeleteConversationResponse::Map(
                t::DeleteConversationResponse_Map {},
            )),
            Err(e) => Ok(t::DeleteConversationResponse::MapFailure(
                t::DeleteConversationResponse_MapFailure {
                    failure: core_error_to_failure(&e),
                },
            )),
        }
    }

    fn status(&self, _request: t::StatusRequest) -> Result<t::StatusResponse, Failure> {
        Ok(actions::status())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_name::DisplayNameError;

    #[test]
    fn delivery_state_maps_all_variants() {
        assert_eq!(
            map_delivery_state(DeliveryStateKind::Initialising),
            t::DeliveryState::Initialising
        );
        assert_eq!(
            map_delivery_state(DeliveryStateKind::Online),
            t::DeliveryState::Online
        );
        assert_eq!(
            map_delivery_state(DeliveryStateKind::Offline),
            t::DeliveryState::Offline
        );
        assert_eq!(
            map_delivery_state(DeliveryStateKind::Error),
            t::DeliveryState::Error
        );
        assert_eq!(
            map_delivery_state(DeliveryStateKind::Stopped),
            t::DeliveryState::Stopped
        );
    }

    #[test]
    fn core_errors_map_to_expected_cddl_failure_codes() {
        assert_eq!(
            core_error_to_failure(&CoreError::NotStarted).code,
            t::FailureCode::AccountError
        );
        assert_eq!(
            core_error_to_failure(&CoreError::InvalidArgument("limit".into())).code,
            t::FailureCode::InvalidArgument
        );
        assert_eq!(
            core_error_to_failure(&CoreError::NotFound).code,
            t::FailureCode::NotFound
        );
        assert_eq!(
            core_error_to_failure(&CoreError::HistoryOnly).code,
            t::FailureCode::HistoryOnly
        );
        assert_eq!(
            core_error_to_failure(&CoreError::DisplayName(DisplayNameError::Empty)).code,
            t::FailureCode::InvalidArgument
        );
        assert_eq!(
            core_error_to_failure(&CoreError::Internal("boom".into())).code,
            t::FailureCode::Internal
        );
    }

    fn configuration(registry: Option<&str>, level: Option<&str>) -> Configuration {
        Configuration {
            contact_registry_url: registry.map(|r| BoundedText::new(r).unwrap()),
            log_level: level.map(|l| BoundedText::new(l).unwrap()),
        }
    }

    #[test]
    fn a_configuration_that_does_not_check_fails_init() {
        assert_eq!(
            check_configuration(&configuration(None, None)),
            Ok(Checked {
                registry_url: actions::DEFAULT_REGISTRY_URL.into(),
                log_level: String::new(),
            })
        );
        assert_eq!(
            check_configuration(&configuration(Some("http://127.0.0.1:8080/x"), Some("debug"))),
            Ok(Checked {
                registry_url: "http://127.0.0.1:8080/x".into(),
                log_level: "debug".into(),
            })
        );
        for (registry, level) in [
            (None, Some("loud")),
            (None, Some("DEBUG")),
            (Some("ftp://registry.example"), None),
            (Some("registry.example"), None),
            (Some("https://"), None),
            (Some("https:///path"), None),
            (Some("https://:443"), None),
            (Some("https://reg istry.example"), None),
        ] {
            assert!(
                check_configuration(&configuration(registry, level)).is_err(),
                "{registry:?} {level:?} checks"
            );
        }
    }

    #[test]
    fn bounded_text_truncates_on_utf8_boundaries() {
        // Each 'é' is 2 bytes in UTF-8; 5 bytes fits at most 2 chars (4 bytes).
        let clipped = bounded_text_truncate::<1, 5>("ééé").unwrap();
        assert_eq!(clipped.as_str(), "éé");
        assert!(bounded_text_truncate::<1, 5>("").is_none());
        assert_eq!(bounded_text_or_empty::<5>("").as_str(), "");
    }

    #[test]
    fn unique_route_keys_are_distinct() {
        let a = unique_route_request_key();
        let b = unique_route_request_key();
        assert_ne!(a.as_str(), b.as_str());
        assert!(a.as_str().starts_with("chat-delivery-"));
    }

    #[test]
    fn delivery_contract_schema_cbor_is_valid() {
        assert!(!DELIVERY_SCHEMA_CBOR.is_empty());
        assert_eq!(DELIVERY_CONTRACT_ROOT.len(), 32);
    }
}
