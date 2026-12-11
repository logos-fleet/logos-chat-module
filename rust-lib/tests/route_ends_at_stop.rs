//! [G1035] The route's end at a stop (Fable's ruling on a route `subscribe` with no time limit):
//! a `subscribe` to `delivery_module` that fails once the stop has begun is the bridge's end. It
//! asks for no route again, subscribes to nothing more and calls nothing; it releases the route
//! it holds, and `_destroy` returns once the `subscribe` has.

mod support;

use logos_sdk::abi::{LogosErrorCode, LOGOS_ERR_NOT_READY, LOGOS_ERR_TRANSPORT};
use std::path::Path;
use std::time::{Duration, Instant};
use support::{
    answer_subscribes, end_route, inside, init, late, refusing_registry, requests, route_ops,
    serial, serve_routes, until, Init, Module, DESTROY_BOUND,
};

/// `_init` with a route served, returned once the bridge is inside its first `subscribe`.
fn subscribing(dir: &Path) -> Module {
    serve_routes();
    let module = match init(dir, &refusing_registry()) {
        Init::Live(module) => module,
        Init::Refused(code, why) => panic!("_init refused ({code:?}): {why}"),
    };
    until("a subscribe on the route", Duration::from_secs(5), || {
        route_ops().iter().any(|op| op.starts_with("subscribe("))
    });
    module
}

/// The route was asked for once, made, observed, subscribed on once and released, and after
/// `_destroy` nothing reached the binding or the route.
fn ended_after_one_subscribe() {
    // Past the bridge's first wait before it asks again (2 s).
    std::thread::sleep(Duration::from_secs(3));
    let ops = route_ops();
    assert_eq!(ops.len(), 5, "{ops:?}");
    assert!(ops[0].starts_with("materialize_route("), "{ops:?}");
    assert_eq!(ops[1..3], ["observe_end", "observe_subscription_end"], "{ops:?}");
    assert!(ops[3].starts_with("subscribe("), "{ops:?}");
    assert_eq!(ops[4], "release", "{ops:?}");
    assert_eq!(requests().len(), 1, "a route asked for again");
    assert_eq!(late(), 0, "a call into the binding or the route after _destroy");
    assert_eq!(inside(), 0);
}

/// `_destroy` begins the stop while the bridge is inside `subscribe`, which then fails with
/// `code`.
fn fails_once_the_stop_began(code: LogosErrorCode) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let module = subscribing(dir.path());

    let destroying = std::thread::spawn(move || module.destroy());
    std::thread::sleep(Duration::from_millis(500));
    assert!(!destroying.is_finished(), "_destroy returned with the bridge inside subscribe");

    let failed = Instant::now();
    answer_subscribes(code);
    destroying.join().unwrap();
    let after = failed.elapsed();
    assert!(after < DESTROY_BOUND, "_destroy returned {after:?} after the subscribe failed");
    ended_after_one_subscribe();
}

#[test]
fn a_subscribe_failing_not_ready_once_the_stop_began_ends_the_bridge() {
    fails_once_the_stop_began(LOGOS_ERR_NOT_READY);
}

#[test]
fn a_subscribe_failing_otherwise_once_the_stop_began_ends_the_bridge() {
    fails_once_the_stop_began(LOGOS_ERR_TRANSPORT);
}

/// A Runtime stop's order: the route ends, failing the `subscribe` inside it with `NOT_READY`,
/// and `_destroy` comes next. The bridge waits before it asks for a route again, so `_destroy`
/// finds it waiting, and no route is asked for.
#[test]
fn a_route_ended_just_before_destroy_is_not_asked_for_again() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let module = subscribing(dir.path());

    end_route(LOGOS_ERR_NOT_READY);
    answer_subscribes(LOGOS_ERR_NOT_READY);
    until("the route's release", Duration::from_secs(2), || {
        route_ops().last().is_some_and(|op| op == "release")
    });
    let took = module.destroy();
    assert!(took < DESTROY_BOUND, "_destroy took {took:?}");
    ended_after_one_subscribe();
}
