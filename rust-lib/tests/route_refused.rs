//! [G1035] chat_module while the Runtime refuses its route to delivery_module: the checks of
//! conform's route refusal row (Fable's ruling, §4), under `NOT_READY` and `NOT_AUTHORISED`.

mod support;

use logos_sdk::abi::{LogosErrorCode, LOGOS_ERR_NOT_AUTHORISED, LOGOS_ERR_NOT_READY};
use std::time::{Duration, Instant};
use support::chat_module_types::chat::*;
use support::{
    events, inside, init, late, malformed, refuse_with, refusing_registry, requests, serial, t,
    until, Init, Module, DESTROY_BOUND, INIT_DEADLINE,
};

/// Every declared method, with a valid request, answers OK, in time, with its declared response.
fn every_method_answers(module: &Module) {
    let me = module.call("get_address", &GetAddressRequest {});
    let me = me.declared::<GetAddressResponse>("get_address", false).address;
    let convo = || t::<1, 256>("not-a-conversation");

    macro_rules! check {
        ($method:literal, $request:expr, $response:ty, $marked:expr) => {
            module.call($method, &$request).declared::<$response>($method, $marked)
        };
    }
    check!("get_log_path", GetLogPathRequest {}, GetLogPathResponse, false);
    check!("health", HealthRequest {}, HealthResponse, false);
    check!("get_display_name", GetDisplayNameRequest { address: me.clone() }, GetDisplayNameResponse, false);
    check!("set_display_name", SetDisplayNameRequest { display_name: t("Saro") }, SetDisplayNameResponse, false);
    check!(
        "create_conversation",
        CreateConversationRequest { peer_address: t(me.as_str()) },
        CreateConversationResponse,
        false
    );
    check!(
        "create_group_conversation",
        CreateGroupConversationRequest { name: t("a group"), desc: t("") },
        CreateGroupConversationResponse,
        false
    );
    check!(
        "add_group_members",
        AddGroupMembersRequest { convo_id: convo(), peer_addresses: vec![t(me.as_str())] },
        AddGroupMembersResponse,
        false
    );
    check!(
        "list_conversations",
        ListConversationsRequest { after: None, limit: Some(8) },
        ListConversationsResponse,
        true
    );
    check!("list_group_members", ListGroupMembersRequest { convo_id: convo() }, ListGroupMembersResponse, false);
    check!("get_debug_data", GetDebugDataRequest { convo_id: convo() }, GetDebugDataResponse, false);
    check!(
        "set_conversation_nickname",
        SetConversationNicknameRequest { convo_id: convo(), nickname: t("") },
        SetConversationNicknameResponse,
        false
    );
    check!("delete_conversation", DeleteConversationRequest { convo_id: convo() }, DeleteConversationResponse, false);
    check!(
        "send_message",
        SendMessageRequest { convo_id: convo(), content: t("hello") },
        SendMessageResponse,
        false
    );
    check!("get_message", GetMessageRequest { convo_id: convo(), seq: 1 }, GetMessageResponse, true);
    check!(
        "get_messages",
        GetMessagesRequest { convo_id: convo(), before: None, limit: None },
        GetMessagesResponse,
        true
    );

    // The module says why it waits: delivery is in error while the route is refused.
    let status = check!("status", StatusRequest {}, StatusResponse, false);
    assert!(matches!(status.delivery_state, DeliveryState::Error), "{}", status.detail.as_str());
}

fn refused(code: LogosErrorCode) {
    let _serial = serial();
    refuse_with(code);
    let dir = tempfile::tempdir().unwrap();

    // 1. `_init` returns OK, in time, while the route is refused.
    let began = Instant::now();
    let module = match init(dir.path(), &refusing_registry()) {
        Init::Live(module) => module,
        Init::Refused(code, why) => panic!("_init refused ({code:?}): {why}"),
    };
    let took = began.elapsed();
    assert!(took < INIT_DEADLINE, "_init took {took:?}");
    until("a route request", Duration::from_secs(5), || !requests().is_empty());
    until("delivery_state_changed_event", Duration::from_secs(5), || {
        events().iter().any(|e| e.ends_with("delivery_state_changed_event"))
    });

    // 2 and 3. Each method answers OK with its declared response while it waits.
    every_method_answers(&module);

    // 5. It asks again backed off: 2 s, then 4 s, after the first.
    until("a third route request", Duration::from_secs(10), || requests().len() >= 3);
    let at = requests();
    let (first, second) = (at[1] - at[0], at[2] - at[1]);
    assert!(first >= Duration::from_millis(1800), "asked again after {first:?}");
    assert!(second >= first + Duration::from_millis(1500), "then after {second:?}");

    // 4. `_destroy` returns within the bound while the module waits to ask again: the wait is
    // woken, not slept out. Then nothing of the module is inside the binding.
    std::thread::sleep(Duration::from_millis(300));
    let took = module.destroy();
    assert!(took < DESTROY_BOUND, "_destroy took {took:?}");

    // 5. And no request after it: the next would have come 8 s after the third. A thread
    // asking later than this wait is not caught here (the row's limit); the crate's own tests
    // check that the threads have ended.
    let asked = requests().len();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(late(), 0, "a call into the binding or an event after _destroy");
    assert_eq!(requests().len(), asked);
    assert_eq!(inside(), 0);
    assert_eq!(malformed(), 0, "a route request that is not one");
}

#[test]
fn refused_as_not_ready() {
    refused(LOGOS_ERR_NOT_READY);
}

#[test]
fn refused_as_not_authorised() {
    refused(LOGOS_ERR_NOT_AUTHORISED);
}
