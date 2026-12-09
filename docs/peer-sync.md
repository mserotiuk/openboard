# Syncing one person's devices

Each installation opens its own SQLite store and can work offline. On the Mac, turn on **Settings › Sync**, choose **Show New Pairing Code**, then enter the displayed address and code on the other device. **Project › Sync Devices Now** (⇧⌘S) requests an exchange. Removing a peer revokes its key on this device. Existing copies of the user's data stay on each device.

## What travels

| Replicated | Kept on each device |
| --- | --- |
| Projects, themes, project notes, archive state, lanes, cycles, modules, labels, tasks, Markdown notes, individual label memberships, pins and task history | Store identity, logical clock, outgoing sequence, receive cursors, local task-number reservations |
| GitHub repo links and default selection, task creation authority, bindings, issue numbers, last observed fields, uncertain POST payload, ignored issues, edit timestamps, missing state and cached comments | GitHub pull cursor, errors and credentials, peer settings, address book, reachability and pairing keys |

Start a new device with a fresh store and pair it. A byte copy of a database also copies the device identity. The protocol rejects exchanges between identical identities. Independently activating two copies of a pre-peer database can give both copies authority over the same legacy pending issue. Upgrade one copy and seed other devices through peer sync. Migration 10 stamps existing rows, assigns existing tasks to that store and preserves old history order. JSON export version 11 carries stable history IDs and each task's original device ID. Version 12 also preserves each GitHub field’s revision ID so a restore can recognize the same edit. Versions 1–11 remain importable. Import preserves established POST ownership. A legacy pending task without an owner waits until you select its repo again on one designated device. If two disconnected devices select a repo for the same ownerless legacy task, both can create an issue. Choose repos for imported legacy tasks on one device and sync that choice before editing their bindings elsewhere.

## Order and recovery

SQLite triggers capture local changes from every writer, including CLI, import and GitHub, in the same transaction as the edit. The winning cell for each table, row key and field carries a hybrid logical clock and writer UUID. The clock uses wall milliseconds times 1,000 or the previous tick plus one, whichever is greater. Receiving a newer clock advances the next local tick. The larger (tick, UUID) tuple wins. Each winning update receives a new local sequence so it can also reach a third device through a relay.

Inserts and deletes stamp a separate existence field. Updates never change it. A delayed notes edit cannot revive a deleted task. An explicit import can insert it again. Each task-label pair has its own existence field. Task history events have stable IDs. Quick typing can coalesce a private draft history entry until the store first includes it in an outgoing batch. Later edits append new entries. Import Merge preserves events already present by ID. Replace deliberately replaces the data set.

The receiver projects the winners in parent-before-child order in one SQLite transaction. It retains cells for a missing parent. A task whose lane was concurrently removed goes to a surviving lane of the same status, or the first remaining lane. Deleted modules and cycles clear the corresponding optional reference. Status follows the lane. Pin duplicates resolve by pin ID, competing default repos by the timestamp of the selection and repo name, project key collisions by project ID and a free suffix. GitHub binding state is keyed by task and repo so an old issue's snapshot cannot move to another repo.

The project origin keeps its ordinary task number sequence. Other devices use a range derived from their device UUID, above 2⁵², with a durable local counter. The longer numbers keep concurrent offline creations addressable before either device can contact the other. The 30-bit range prefix can collide. Duplicate numbers from legacy data or a range collision resolve deterministically by task UUID. The task UUID always remains stable.

## Core API for the iPhone

Use the generated Swift methods on a background worker. The existing JSON C dispatch exports the matching snake-case peer methods.

1. Open a separate database on each device and call `peerDeviceId()`.
2. Authenticate the other device. Obtain the receiver's `peerCursor(source: senderID)` or zero for a fresh pairing.
3. On the sender, call `peerChangesSince(cursor:)`. Forward the returned UTF-8 JSON string unchanged.
4. On the receiver, call `peerApply(source: authenticatedSenderID, batch:)`. It commits fields, tombstones and the contiguous receive cursor together. A gap can contribute field winners but cannot advance the acknowledged cursor. Retry from the last committed cursor after any error.
5. Exchange roles. `peerRevision()` detects local writes that warrant another exchange. Relayed cells retain the original writer and clock. Replaying a batch leaves the revision unchanged.

The version 1 document has `version`, `source`, `from`, `through` and `cells`. Each cell has `table`, ordered string-array `key`, `field`, JSON scalar `value`, integer `tick` and UUID `writer`. Sequence numbers belong to the sender's store. Its feed retains only the winning value of each field and the tombstones, so losing packets cost another delta, not another database export. Logical clocks and cursors require 64-bit integer decoding.

The Foundation/Network/CryptoKit client lives in `Sources/OpenBoard/Peer`. Reuse `PeerWire`, `PeerKeys` and `PeerService` on iOS. Configure it with `listen: false`, run `tick()` while foregrounded and disable it on backgrounding. Pair with `connect(host:peer:code:)`. Subsequent connections use the paired ID and a nil code. The receiver can wake a foreground phone on its existing outbound connection. Launch, the three-minute retry, a manual sync and a debounced edit all use the same exchange.

For GitHub on iOS, implement generated `GitHubHttp.request(method:endpoint:body:paginate:)` and return a `GitHubReply(status:body:)`. Send relative endpoints to the GitHub API using the user's Keychain token. The callback runs synchronously on the calling worker. For a paginated REST request, follow Link headers and return a JSON array of pages. For a paginated GraphQL request, repeat with the returned end cursor and return an array of response objects. Return a single JSON response when pagination is false. Use `linkGithubRepoHttp` and `syncGithubHttp` to run the same mapper and merger as the Mac's gh transport.

## GitHub issue creation

The device recorded on a task owns its issue POST. All devices may pull and PATCH an existing issue. Remote-native issues use a deterministic project/repo/number UUID. New GitHub labels and milestones use deterministic IDs within the project. Independent imports of the same issue start at the upstream timestamp so observing it later cannot overwrite a subsequent offline change. The project origin owns tasks created by a remote-native import.

The creator persists the intended POST fields, attempted bit and a local reservation keyed by task and repo before sending. The reservation survives Replace imports and binding resets. A hidden task marker recovers the binding after a lost response. A peer with a pending binding waits for its creator’s receipt. A fresh store imports an unfamiliar marked issue, reusing the marker UUID when available so later peer data joins the same task. The core never issues another POST for an unresolved attempt, even if the inventory temporarily omits it. A crash between reserving the POST and sending it can leave an attempt awaiting manual investigation. GitHub supplies no idempotency key to distinguish this from an accepted request with an invisible result. An offline creator also defers first publication until it returns. Existing issues can sync from either device.

The GitHub engine merges each field against the last observed snapshot. For changed upstream fields it uses the latest title, state, label or milestone event, or the body edit time. A successful lookup uses the issue creation time for a field with no edit event. A failed lookup uses the issue update time. It orders each pulled field by that revision, advancing at least one tick past the field it replaces. The observed predecessor follows the field through peer sync so a competing local edit and a GitHub pull leave one conflict entry in History. Peer apply and a GitHub run on the same store share a nonblocking file lock. A busy peer exchange can retry with the previous cursor. Different devices can contact GitHub concurrently. Its public API has no transactional compare-and-swap on an issue PATCH. A third party's same-field edit between the final read and PATCH is outside the core's ordering guarantee.

Field-time lookups run serially, one request per issue that needs them.

## Listener and credentials

The listener requires a concrete local IPv4 address in 100.64.0.0/10 reported by the Tailscale CLI and present on an active interface and binds TCP port 47821 to it. Incoming connections also need an IPv4 peer in that range. The client accepts numeric tailnet IPv4 addresses. Without a local address the Mac shows the connection error and retries. The loopback override is compiled only with `./build.sh --test-tools` and requires an explicit temporary-store test configuration.

The pairing offer is 128 random bits encoded as eight groups of four hex digits. It stays in memory, expires after five minutes and is consumed after the first successful proof. Each side derives a pair key using HKDF-SHA256 with both device identities. A reconnect uses the per-peer generic-password Keychain entry with this-device-only accessibility. The high-entropy code and resulting key never cross the socket. Device names, IDs and random challenges do. Session keys bind both raw hello messages and fresh nonces. ChaCha20-Poly1305 authenticates and encrypts the server proof, request, response and wake notification with distinct associated data for each direction and message type. The client verifies the server proof before sending user data. Replay on a new connection fails with the new session key.

Requests and responses use ordered, independently authenticated chunks of at most 1 MiB of payload. A sealed end flag marks the final chunk. Each frame has a 60-second deadline. The receiver applies the complete message atomically. An interrupted stream leaves its cursor available for retry. The core currently assembles the JSON delta in memory and rebuilds the relational projection when a batch contributes winners. Tombstones are retained indefinitely so an arbitrarily old offline device can reconnect.

## Reproduce the checks

From `core/`, run `cargo test`, `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`. From the repository root on macOS, run `./build.sh`, `python3 tools/test-peer.py` and `tools/snap.sh`. The two-process probe uses temporary databases, the loopback override and a volatile credential vault. The Settings snapshots use fixture device names and a consumed pairing code.

History identifies a pulled GitHub edit by its field transition and predecessor. If devices observe different parts of an upstream sequence while peer sync is paused (A→B on one device; B→A→B upstream, seen only as the final B on the other), History can show one A→B entry where two edits happened. Field values still converge; only the History count is affected.
