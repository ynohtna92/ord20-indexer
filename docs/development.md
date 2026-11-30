# Development

HTTP handlers live in `src/api/routes`: `sns` and `bitmap` own their protocol
methods. `tokens` shares token protocol methods and OPI ticker, holder and address-balance
contracts across BRC-20, LTC-20 and DRC-20. Its `query`, `tickers` and `addresses`
modules select the enabled plugin and chain's address rules. `brc20_program`
adds Bitcoin's optional programmable balance/mapping view from read-only engine
logs; `brc20_explorer` implements Bitcoin's EVM explorer contracts. Those
programmable routes are unavailable on other chains. `hashes`, `metadata`,
`search` and `inscriptions` share resource handlers. `protocol` owns alias
resolution, snapshot gating and response helpers.
Application extensions have separate `status`, `state_hashes`,
`token_queries`, `claims` and `events` modules. Derived token-query data lives
in `src/activity/tokens.rs`; its persisted identifiers remain unchanged.
[API coverage](api.md#opi-compatibility) describes protocol interoperability and query resources.

Release validation runs in a Linux build container with pinned Rust 1.94.1.
Live Core checks run on authorized indexing hosts. Live tests use existing
Core RPC access without changing its configuration, wallets or chain state.

Linux release validation checks formatting, Clippy with warnings denied,
automated tests and a release build. Golden comparisons verify manifests,
logical hashes and stored state for all three chains.
CLI default coverage verifies Bitcoin's RPC port, replay floor and plugin set;
Litecoin-specific fixtures select their chain explicitly.

The bundled-engine integration test can also use an existing release executable
when execution code and vendored dependencies have not changed. Set
`BRC20_EXECUTION_TEST_BINARY` to that executable and run
`cargo test --locked --no-default-features --test brc20_programmable pinned_engine_executes_native_six_byte_deposit_withdrawal_and_reorg -- --ignored`.
The REST adapter is compiled from the current checkout; the supplied executable
only hosts the execution service. The test uses synthetic local Core RPC and
temporary databases. With no override, the full Linux suite tests the execution
binary built from the same checkout.

```sh
cargo fmt --package ord-metaprotocols -- --check
cargo clippy --locked --all-targets --no-deps -- -D warnings
cargo test --locked --all-targets
cargo build --release --locked
# Optional read-only live Core tests, with RPC configuration supplied:
cargo test --release --locked --lib tests::node -- --ignored --nocapture --test-threads=1
```

The automated suite covers:

- Atomic commits, interrupted recovery, exact reorg rollback, retained undo
  boundaries, deep-fork refusal and restart/replay equivalence. Chain-specific
  retention defaults, positive overrides and lowering retention on restart
  preserve protocol state and prune only on a successful block commit.
- Sparse prevout lookup, bounded caches, inscription occupancy, same-block and
  fee transfers, native Litecoin framing/MWEB exclusion, and Doginals multipart
  assembly with AuxPoW framing.
- Token conservation, malformed fields, five-byte self-mint parents, name and
  namespace parsing, map claims, plugin isolation and manifest rejection.
- Stable logical hashes, event/cumulative hashes, historical balances, API
  response shapes, snapshot guards, pagination and recovery errors.
- Address and ticker activity, resumable token backfill on all chains, explicit
  name/map coverage, ownership moves, fee/self-transfers, atomic rollback and
  checkpoint pagination that survives new blocks and rejects changed forks.
- Progress rates, timestamps, anchors, moving-tip ETA and remote monitoring.
- Runtime-only CLI commands; committed block summaries at INFO, transaction and
  entry changes at DEBUG, and identical logical roots at every log level.
- Snapshot-consistent row counts after failed commits, retained undo pruning,
  rollback and restart, without scanning records.
- Background block fetching with ordered delivery, a bounded download/apply
  window, cancellation, canonical hash rejection, contiguous checkpoints on
  failure, and identical serial/parallel replay with cross-block inscriptions.
- Batched input lookup on all chains, exact numeric Core amounts, arbitrary
  reply order, corrupt/duplicate/unknown IDs, sparse-block avoidance, Bitcoin
  capability checks, missing-undo fallback and identical state/hash rollback
  across individual, batched and block-level lookups.
- Packed storage with full logical record verification, frozen codec
  vectors, exact hashes and API responses for all chains, retained rollback,
  restart/new writes, incomplete/unknown format rejection, cancellation and
  prevention of output overwrites.
- Normalized token/name/map records, shared scripts and persisted address text,
  compact balance ledgers, event/registration aliases, ordered key compression,
  incompatible dictionary rejection and identical hashes after owner ID changes.
  Offline storage copies preserve APIs, active transfers, full logical snapshots,
  rollback and restart for Bitcoin, Litecoin and Dogecoin.

`tests/protocol_parsing.rs` checks literal expected token values, precision limits
and malformed fields across all 19 precisions and both zero-amount policies.
The 75 SNS cases in `tests/fixtures/sns-parsing.json` retain previously captured
behavioral outputs (Python json5 0.9.25). The suite does not compile or execute
an upstream implementation. `tests/fixtures/event-hashes.json` pins independent
event/hash vectors and fixed manifest/state commitments.
See [attribution](../THIRD_PARTY.md) for provenance.

Live Litecoin coverage checks transparent decoding against Core across ordinary,
extension and Jubilee blocks, sparse replay and rollback/replay agreement, and
identical serial/parallel RPC results over a fixed 16-block range after warming
Core's cache and reversing run order.
The live sparse test also verifies a storage copy before rollback and replay;
`LIVE_REPLAY_BLOCKS` can select a bounded range (default 1000, minimum 11).
The opt-in `tests/rpc_profile.rs` checks input values against a live Core node and
compares replay paths on an explicitly marked offline database copy. Bitcoin
validation replayed 16 existing-state blocks with a cache warm-up and reversed
method order, matching all three per-protocol activity hashes on every pass.
Input batching was also checked against live Litecoin and a temporary wallet-free
Dogecoin Core 1.14.9 regtest node. Those RPC checks alone do not establish protocol parity. Native Bitcoin validation
additionally covers programmable execution, engine trace verification, corrected SNS,
consolidation, future ownership spends and the complete retained undo window.
The production consolidated database matched OPI for all three protocols at
height 977747 on 27 November 2026, including cumulative BRC-20 trace hashes.
See the [API scope](api.md).

The indexer and BRC-20 execution component share Rust 1.94.1. Source preparation
checks that the pinned execution Docker image matches `rust-toolchain.toml`.
Classic profiles keep explicit Unicode 16 rules; native Bitcoin keeps Unicode 17.
`tests/classic_unicode.rs` checks every scalar and final-sigma context against a
digest captured after exhaustive comparison with Rust 1.90's Unicode 16 behavior.
The Litecoin production-manifest fixture also verifies upgrade compatibility.
Compiler upgrades must pass these checks without changing protocol fingerprints.

## Source layout and bundled execution

`src/plugins/brc20/` groups Bitcoin-native execution coordination, server startup,
predeploy rules, programmable operations and their frozen Unicode 17 rules.
The registered `TokenProtocol` remains shared by BRC-20, LTC-20 and DRC-20 in
`src/plugins/tokens.rs`. `src/api/` owns all
HTTP routing and handlers; `src/activity/` owns committed query data and counters.
Activity is a shared derived index for address/ticker history, settlement lookup
and accepted-action/mint counters. It commits and rolls back with the corresponding
block, without entering consensus or protocol/state hashes. These views supply statistics, address history and settlement checks. Generic token/name/map plugins remain
under `src/plugins/`.

The Linux default feature `brc20-execution` links the pinned `vendor/brc20-prog`
library into the application. No source download or executable extraction occurs
at startup or during Cargo builds. The upstream source, license, notice, original
lockfile and per-file checksums are retained. Its ignored release-profile stanza
is removed from the dependency manifest; the root owns compilation profiles. `tools/verify-vendor.py` verifies
that tree. Cargo uses the root lockfile for the combined application.

`cargo build --no-default-features` omits the execution server for lightweight
Core-based indexing. macOS/Windows builds do not include the Linux execution
component. Format the application package rather than rewriting the frozen
upstream dependency. The Docker `validation` target runs the full default suite.
The real execution test starts this binary's subcommand against synthetic local
Core RPC and verifies execution, authentication and reorg behavior.

Retired merge/cutover/isolated repair interfaces are absent. A private test-only
storage-copy fixture supports format-equivalence tests; it is not compiled into
production. Automatic schema compatibility, interrupted-write reconciliation,
reorg undo and native execution-state recovery remain supported.
