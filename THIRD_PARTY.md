# Third-party licenses and attribution

The application is licensed under GNU GPL version 3 only; see
[LICENSE.txt](LICENSE.txt). The third-party material below retains its own terms.

## HTTP and TLS dependencies

The existing reqwest/rustls stack is retained to keep the standalone build free
of an additional system libcurl/TLS runtime requirement. The locked build uses:

| Component | Version | License | Used through |
| --- | --- | --- | --- |
| sync_wrapper | 1.0.2 | Apache-2.0 | axum, axum-core, tower and reqwest |
| ring | 0.17.14 | Apache-2.0 AND ISC | rustls and rustls-webpki |

These are redistribution obligations for included dependency code. They do not
make the application as a whole Apache licensed. Apache section 4 requires a
license copy with source or binary redistributions, so the
[Apache license text](docs/licenses/Apache-2.0.txt) must remain even if protocol
reference code is removed. sync_wrapper retains Copyright 2020 Actyx AG.
ring's upstream license documents and additional copyright/permission notices
are reproduced in [ring notices](docs/licenses/ring.txt).

The versions/licenses above were checked against the locked crate manifests,
their distributed license files, and `cargo tree --locked -i` for each component.
This is not an exhaustive license inventory of every transitive dependency.

## Protocol compatibility provenance

The HTTP layout, batch lookup contracts and response details were also compared
with `crates/opi-api/src/routes/{brc20,sns,bitmap}.rs`, BRC-20's
`by_inscriptions.rs`, and shared inscription/reply helpers at OPI revision
`6f3679d9426840a23c22b501aaf36494cac6ec43` (30 November 2026), under the same
Apache-2.0 terms. These adapters use existing redb records; unsupported OPI 3
routes are listed in [API coverage](docs/api.md).

The current-state BRC-20 query adapters additionally follow `prog_balances.rs`
and `evm_addresses.rs` in `crates/opi-brc20/src/database` at revision
`c8482c023266624fcae53700faf51869169ad5d5`: controller registration logs, ERC-20
transfer accounting and Bitcoin/EVM address mapping. This application's read
model is disposable memory and does not use the upstream PostgreSQL tables.

OPI event hashing, current-ledger ordering, API shapes and classic protocol rules
are adapted from [bestinslot-xyz/OPI](https://github.com/bestinslot-xyz/OPI), revision
`7933f5d05d978fc226df8126026ed92f8c45d03b`, under Apache-2.0. Sources include
`modules/brc20_index/src/types/events`, the bitmap/SNS indexers, their API modules,
and the ord DB reader. This application implements those interfaces over redb
and Core rather than using upstream's database/runtime. Copyright 2023 Best in
Slot LLC FZ. See the retained [Apache license](docs/licenses/Apache-2.0.txt) and
upstream attribution notice below; implementation changes are documented in
[API and protocol rules](docs/api.md).

The native Bitcoin predeploy/six-byte commitment extension follows
`crates/opi-brc20/src/indexer/brc20_indexer.rs` and
`crates/opi-brc20/src/types/events/predeploy_inscribe.rs` at OPI revision
`c8482c023266624fcae53700faf51869169ad5d5`, under the same Apache-2.0 notice.
Its boundary fixture captures public Bitcoin witness data from the local Core
node and expected event responses from OPI's public provider at block 912680.
The extension has a distinct manifest identity selected by `--bitcoin-native`;
classic databases require historical replay before cutover. See
[native Bitcoin deployment](docs/operations.md).

The native programmable extension additionally adapts validation, event generation,
event processing and swap refund behavior from that pinned revision's
`brc20_indexer.rs`, `event_generator.rs`, `event_processor.rs`,
`brc20_swap_refund.rs` and typed event definitions. The bundled execution library
pins the published Apache-2.0 `brc20-prog` 0.17.0 archive; its source LICENSE and NOTICE (Copyright 2025 Best in Slot LLC FZ) are retained in
`vendor/brc20-prog`; the notice is also included in release archives.
Changes to retention and the native RPC bridge are described in
[the engine instructions](docs/development.md).

The repaired BRC-20 profile's generated Unicode 17.0.0 lowercase mappings and
derived properties come from Unicode, Inc.'s versioned UCD files, checksum-pinned
by `tools/generate-brc20-unicode.py`. They retain
[the Unicode License V3](docs/licenses/Unicode-3.0.txt), Copyright 1991-2026
Unicode, Inc. Classic protocol profiles freeze Unicode 16.0.0 using
`tools/generate-classic-unicode.py`, under the same Unicode license. Their
original normalization and manifest identities are independent of rustc.

The native SNS profile adapts `crates/opi-sns/src/rules.rs` and retains
the pure `json5.rs`, `unicode.rs` and `unicode_tables.rs` modules from OPI
revision `c8482c023266624fcae53700faf51869169ad5d5` (Apache-2.0). Changes to the
retained modules are attribution, local import paths, formatting and an
equivalent nested-if rewrite of a Rust 2024 let-chain for Rust 2021. Source
checksums are recorded in `src/plugins/sns/provenance.json`. Its spec fixture
contains captured Python JSON5 0.12.0 / Unicode 17 oracle outputs. No OPI
database, indexer runtime or external state is used. Unicode data retains the
[Unicode License V3](docs/licenses/Unicode-3.0.txt). The classic SNS profile is
unchanged; the new rules require an isolated replay.

The SNS and bitmap prefix-search contracts follow the API routes at OPI
revision `c8482c023266624fcae53700faf51869169ad5d5` (`opi-api`'s `sns.rs`,
`bitmap.rs` and `paging.rs`), under the same Apache-2.0 notice. The native
adapter uses existing redb ranges and snapshot readers in place of SQL,
retaining numeric pagination and the frozen Unicode prefix semantics.

Upstream NOTICE, reproduced verbatim:

```text
OPI
Copyright 2023 - Best in Slot LLC FZ

This product includes software developed at
Best in Slot LLC FZ (http://bestinslot.xyz/).
```

The copied upstream token test utility and Python source-execution helper have
been removed. Token tests now state literal mathematical expectations across
all precisions. SNS and hash fixtures retain captured outputs and their original
provenance; tests compile and execute no upstream implementation.

Production protocol behavior was developed against the upstream implementation.
Its attribution above is retained: removing copied test helpers does not by
itself establish that all production code has an independent copyright origin.

## Ordinal decoding

The envelope parser and inscription location algorithm are adapted from
[ynohtna92/ord-litecoin](https://github.com/ynohtna92/ord-litecoin), revision
`cf15b1caee2be5cb7cf3e1fd9b8f5347c78bdc92`, dedicated to the public domain under
CC0-1.0. The relevant sources are `src/inscriptions/envelope.rs`,
`src/index/updater/inscription_updater.rs`, and `src/chain.rs`.

To the extent possible under law, the original authors have waived all copyright
and related or neighboring rights to this software. It is provided without any
warranty. See <https://creativecommons.org/publicdomain/zero/1.0/>.

This application does not link ord's wallet, web explorer, or database runtime.
The block decoder uses rust-bitcoin's public consensus types, with explicit
Litecoin framing for transparent HogEx transactions and discarded extension data.
Litecoin Core remains the source of consensus validation and canonical chain
selection. Discarded private extension data is not independently validated.

Doginals framing and multipart semantics were independently implemented against
[apezord/doginals](https://github.com/apezord/doginals#protocol) and the CC0 ord
fork [apezord/ord-dogecoin](https://github.com/apezord/ord-dogecoin), revision
`73b220f3f060d3599375ad97c97ff0e2886b28ce`. Its `src/chain.rs` also supplies the
Dogecoin replay floors and the genesis fixture. AuxPoW framing and chain identity
parameters follow [Dogecoin Core v1.14.9](https://github.com/dogecoin/dogecoin/tree/v1.14.9/src),
which is MIT licensed. No wallet or independent ord database runtime is linked.
