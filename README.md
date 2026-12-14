# logos-chat-module

A Rust [Logos Module](https://github.com/logos-co/logos-liblogos) that wraps
[libchat](https://github.com/logos-messaging/logos-chat) and exposes
e2e-encrypted chat over the Logos IPC bus. Loaded as a `cdylib` module by
`liblogos_core`; depends on `delivery_module` at runtime (declared in
`metadata.json`).

A companion QML UI App lives in
[`logos-chat-ui`](https://github.com/logos-co/logos-chat-ui).

## Build

```bash
nix build .#chat_module    # the full Qt plugin
```

`nix build` is the entry point and needs no manual hash bookkeeping:
`logos-module-builder` runs `logos-lidl-gen` to emit the module-impl scaffold,
fetches the Cargo deps recorded in `rust-lib/Cargo.lock`, and compiles the
staticlib. It resolves delivery's contract from the pinned flake input, so
the generated client matches the delivery module at build time. Bumping the
`libchat` pin is just `cargo metadata` (or `cargo update
-p`) to refresh `rust-lib/Cargo.lock`; the next `nix build` picks it up.

For a bare `cargo build`, first run `nix run .#generate`. It materialises the two
gitignored inputs `rust-lib/` references into the working tree: the SDK source
tree (`logos-rust-sdk-src/`) and the generated scaffold (`rust-lib/generated/`),
both from the rev the builder pins. Then cargo works in `rust-lib/` directly:

```bash
nix run .#generate                                          # stage SDK source + scaffold
cargo build --release --manifest-path rust-lib/Cargo.toml   # Rust staticlib only
```

`cargo` requires `pkg-config`, `perl`, and a C toolchain — `libchat`'s
storage/crypto stack pulls in `openssl-src`, which compiles OpenSSL from source.

## API

The contract consumers call is
[`rust-lib/chat_module.lidl`](rust-lib/chat_module.lidl) (`interface: cdylib`) —
the single source of truth. It declares the records the module exchanges, the
methods it answers and the events it emits, and every client is generated from
it: `metadata.json#codegen` drives `logos-lidl-gen` to produce this module's own
implementation scaffold, and a consumer runs the same generator over the same
file to get a typed caller.

The published **[API reference](https://logos-co.github.io/logos-chat-module/latest/pages/api_reference.html)**
is rendered from that contract, so it cannot drift from it, and alongside it are
the internal docs: how the module is put together, and what it logs. For a
walk-through of the calls in order, with working code, see
[building a module that uses the Chat module API](https://docs.logos.co/messaging/chat-module/build-logos-module-that-uses-chat-module-api).
See [Documentation](#documentation) below to build the site locally.

## Runtime

End-to-end chat needs a `delivery_module` available to the host at runtime; the
flake pins [`logos-delivery-module`](https://github.com/logos-co/logos-delivery-module)
master, which runs logos-delivery master after v0.41.0-rc.2. `delivery_module`
requires `rln_module`, which brings `rln_lez_module` and
`membership_allocation_client_module`, so all three must be installed beside it
on every network; the flake re-exports them as `.#rln_module-lgx`,
`.#rln_lez_module-lgx` and `.#membership_allocation_client_module-lgx`.
`logos.test` runs relay RLN, so sending there also needs an RLN membership (see
delivery's
[RLN guide](https://github.com/logos-co/logos-delivery-module/blob/master/docs/pages/rln.md)).
`logos.dev` runs without RLN. The RLN chain has no Windows build, so the shipped
`delivery_module` does not load on Windows yet; `chat_module`'s Windows CI runs
against an RLN-optional test build of `delivery_module`.
Load `chat_module` via `logoscore` or Basecamp.

- **Placement:** in a Module Host process (`process`). One instance per process
  at a time: the module's state is process-wide. An `_init` while another
  instance is live, or while the last one is still stopping, fails with a
  message that says so; once that instance's `_destroy` has returned, a new
  `_init` works.

### Start-up and configuration

There are no lifecycle methods. The Runtime starts the module with its
configuration ([`contracts/chat_module_configuration.cddl`](contracts/chat_module_configuration.cddl)),
whose every field is optional:

| Field | Meaning |
|---|---|
| `contact_registry_url` | The contact registry the account's log and key packages are published to and read from: an `http` or `https` URL. Absent means `https://devnet.chat-kc.logos.co`. |
| `log_level` | `error`, `warn`, `info`, `debug` or `trace`. Absent means `info`. |

A value that does not check fails the start. The configuration is the only
source of both: the module reads no environment variable for them, `RUST_LOG`
included.

The start opens `chat.db` in the instance's state directory and, on the first
start, makes the module's account and keeps its key there. It waits on nothing
outside the machine: `get_address`, the conversation list and the messages
answer at once, offline. Endorsing this launch's installation in the account's
log at the contact registry, and starting libchat on it, happen after the start
returns, and are retried until they succeed. Until then the methods that need
libchat (creating conversations and groups, adding members, `set_display_name`,
`get_debug_data`) answer `account-error`.
`delivery_state_changed_event` and `status` say when delivery is online.

`_destroy` returns once everything the module runs has stopped, and nothing of
it runs after. The waits between two tries are woken, the module's calls to
`delivery_module` are asynchronous and cancelled, closing `chat.db` syncs
nothing, and the stop writes to none of the module's own files: the run log's
file ends where the stop begins, and the stop's lines, "chat_module stopped"
included, go to stderr only. The next `_init` writes to the file again, and a
stop that does not end writes its error there. So unless a request is still out,
`_destroy` waits on none of the module's files, though a host may send its
stderr to one. A request to the contact registry ends within libchat's HTTP
timeout (10 s). At a Runtime stop the module's routes end before `_destroy` is
called. A subscription to one of `delivery_module`'s events that is still
waiting fails then, and the module waits before it asks for a route again, a
wait `_destroy` ends; a call still waiting is cut before the stop's deadline
(G260). Once `_destroy` has begun, a failed subscription is the end: nothing is
asked again. Only a `_destroy` outside a Runtime stop, while the routes stay
open, can be slow: it waits for `delivery_module` to answer a subscription, and
a new `_init` is refused until that thread ends.

After a stop the database is `chat.db` with `chat.db-wal` and `chat.db-shm`
beside it: a copy of `chat.db` alone can miss the latest messages.

Text a person wrote (a message's content, a group's name and description, a
nickname) travels in marked payloads only. Events name a message by its `seq`,
which `get_message` reads; `get_messages` and `list_conversations` answer a page
at a time.

### The delivery network

`chat_module` does not choose the network. It uses the deployment's
`delivery_module`, and the network is set in `delivery_module`'s own
configuration, in the deployment: its `preset` field (`logos.dev`,
`logos.test`, `status.prod` or `status.staging`), or, for a network of your
own, `cluster_id`, `num_shards`, `static_nodes` or `bootstrap_enrs`, and
`store_node`. The schema is `logos_module/delivery_module_configuration.cddl`
on logos-delivery's `logos-core-module` branch
([dlipicar/logos-delivery](https://github.com/dlipicar/logos-delivery/tree/logos-core-module)). Two
people reach each other when their delivery nodes are on the same network.
`delivery_module` v1 does not report which network it is on, so `chat_module`
cannot say either.

## Limits

- **Missed group messages.** A group message missed while offline, and not in
  what the Store node replays, is not recovered: `delivery_module` v1 has no
  store query, so libchat's request for the messages it misses fails. A
  `delivery_module` v2 query is the real fix.
- **Events are metadata.** No event carries text a person wrote, but the
  events still say who wrote to whom, and when.
- **Value commitments.** Under a policy that retains value commitments, every
  call with a marked payload is refused, so chat does not work.
- **Remote routes.** A remote route is prohibited for the marked methods
  unless the implementations support the sensitivity requirements.
- **The key at rest.** `chat.db`'s SQLCipher key is derived from its path, so
  it is not a secret: the account's signing key kept there is protected by the
  file's permissions only (the owner's only, mode `0600`).
- **History after a restart.** libchat's own state is not kept, so after a
  restart the earlier conversations can be read but not written to.
- **openmls's logs.** openmls 0.8.1 prints a group's GroupContext (its name
  and description) at trace and key material ("private key") at debug
  (`treesync/diff.rs:847`). chat_module never enables openmls's logs; it is
  wrapped as it is, not patched.
- **Send publishes before recording.** `send_message` publishes over delivery
  before committing the row to `chat.db`. Under heavy disk load the commit can
  complete after a caller gives up, or fail (`internal`) after the message has
  already gone out without appearing in local history.
- **Conversation listing cursor.** `list_conversations` pages by SQLite's
  implicit `rowid`; deleting the cursor conversation and every newer one
  followed by creating a new conversation between two pages can reuse a rowid.
  The contract promises stability only while the cursor conversation exists.

## Doc-tests

The specs under [`doctests/`](doctests/) are executable usage tutorials: each
loads `chat_module` into headless
[`logoscore`](https://github.com/logos-co/logos-logoscore-cli) daemons and
drives a real, end-to-end-encrypted exchange between them over the live
delivery network, documenting the module's API by example.
[`chat-module-exchange.test.yaml`](doctests/chat-module-exchange.test.yaml) is
the two-instance 1:1 round-trip;
[`chat-module-group.test.yaml`](doctests/chat-module-group.test.yaml) runs a
three-instance group conversation (create, grow member by member, fan-out
messages with sender attribution). They run on every PR via
[`.github/workflows/doctests.yml`](.github/workflows/doctests.yml) (the
[shared doctest CLI](https://github.com/logos-co/logos-doctest) builds the
commit under test), which also makes them an integration check. Run one locally
against latest master (add `--release-for logos-chat-module=<branch-or-sha>` to
pin it to a pushed commit instead):

```bash
nix run github:logos-co/logos-doctest -- run doctests/chat-module-exchange.test.yaml
```

CI runs them on a local delivery fleet rather than logos.dev, so a pull request
does not depend on a public fleet being up: [`doctests/fleet/`](doctests/fleet/)
starts a boot node and a Store node in docker. The network is each daemon's
`delivery_module` configuration (see [The delivery network](#the-delivery-network)):
for the local fleet, its `cluster_id`, `num_shards`, `static_nodes` and
`store_node`, the values in `doctests/fleet/delivery.json`. A
nightly run on master joins logos.dev. Every run uses the devnet contact
registry.

The specs are not yet brought up to the module's current start-up: they still
call `init`, which is gone, and do not set `delivery_module`'s configuration.

## Documentation

The module's documentation is published at
**<https://logos-co.github.io/logos-chat-module/>** — the API reference
generated from the contract, and the internal docs.

### Building the documentation

The site is `docs/lidl2rst.py` (API extraction from the `.lidl` contract) →
Sphinx (rendering), with the Markdown guides in `docs/pages/` pulled in via
myst-parser. Everything it needs is Python:

```bash
python3 -m venv .venv && source .venv/bin/activate
pip install -r docs/requirements-dev.txt

make docs            # build into docs/_build/html
make docs-preview    # rebuild and reload the browser as you edit
```

Publishing is automatic: `.github/workflows/docs.yml` deploys to the `gh-pages`
branch when a release is published, under `latest/` and the release tag. Pushing
to a branch builds the site and uploads it as a `docs-preview` artifact instead,
so a docs change can be previewed before it ships. Adding a new release to the
version dropdown means editing
[`docs/_root/switcher.json`](docs/_root/switcher.json).
