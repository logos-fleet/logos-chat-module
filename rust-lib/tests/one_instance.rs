//! [G1035; Fable M4] One chat_module instance per process at a time.

mod support;

use support::chat_module_types::chat::{
    GetAddressRequest, GetAddressResponse, ListConversationsRequest, ListConversationsResponse,
};
use support::{init, refusing_registry, serial, Init, Module, DESTROY_BOUND};

const ONE_INSTANCE: &str = "chat_module runs one instance per process at a time";

fn live(init: Init) -> Module {
    match init {
        Init::Live(module) => module,
        Init::Refused(code, why) => panic!("_init refused ({code:?}): {why}"),
    }
}

fn address(module: &Module) -> String {
    let answer = module.call("get_address", &GetAddressRequest {});
    let address = answer.declared::<GetAddressResponse>("get_address", false).address;
    address.as_str().to_owned()
}

/// A second `_init` while one runs fails with a null context and says why; the first still
/// answers from its own state; after its `_destroy`, a new `_init` works.
#[test]
fn a_second_instance_waits_for_the_first_to_be_destroyed() {
    let _serial = serial();
    let registry = refusing_registry();
    let (first_dir, second_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());

    let first = live(init(first_dir.path(), &registry));
    let first_address = address(&first);

    match init(second_dir.path(), &registry) {
        Init::Live(_) => panic!("a second instance started while the first runs"),
        Init::Refused(_, why) => {
            assert!(why.contains(ONE_INSTANCE), "{why}");
            assert!(why.contains("another instance is live"), "{why}");
        }
    }

    assert_eq!(address(&first), first_address, "the first answers from its own account");
    let page = first.call("list_conversations", &ListConversationsRequest { after: None, limit: None });
    let page = page.declared::<ListConversationsResponse>("list_conversations", true);
    assert!(matches!(page, ListConversationsResponse::MapConversations(ref p) if p.conversations.is_empty()));

    let took = first.destroy();
    assert!(took < DESTROY_BOUND, "_destroy took {took:?}");

    let second = live(init(second_dir.path(), &registry));
    assert_ne!(address(&second), first_address, "the second has its own state directory");
    second.destroy();

    let again = live(init(first_dir.path(), &registry));
    assert_eq!(address(&again), first_address, "the first's state is kept");
    again.destroy();
}

/// [Fable N1, N3] Of four `_init`s started together, exactly one gets a context.
#[test]
fn of_four_inits_at_once_one_starts() {
    let _serial = serial();
    let registry = refusing_registry();
    let dir = tempfile::tempdir().unwrap();

    let inits: Vec<Init> = std::thread::scope(|scope| {
        let started: Vec<_> =
            (0..4).map(|_| scope.spawn(|| init(dir.path(), &registry))).collect();
        started.into_iter().map(|t| t.join().unwrap()).collect()
    });

    let mut live = Vec::new();
    for init in inits {
        match init {
            Init::Live(module) => live.push(module),
            Init::Refused(_, why) => assert!(why.contains(ONE_INSTANCE), "{why}"),
        }
    }
    assert_eq!(live.len(), 1, "exactly one init succeeds");
    let module = live.pop().unwrap();
    assert!(!address(&module).is_empty());
    module.destroy();
}
