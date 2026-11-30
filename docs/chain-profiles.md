# Chain profiles

An index belongs to one chain, network and plugin configuration. Select them
before indexing; the database manifest rejects incompatible changes.
Bitcoin mainnet is the default, with `brc20`, `bns` and `bitmaps` enabled.
Set `CHAIN=litecoin` or `CHAIN=dogecoin` explicitly for other chains.
Bitcoin testnet means testnet3; signet and testnet4 are outside this release.

| Chain | Mainnet floor | Testnet floor | Regtest floor | Mainnet RPC |
| --- | ---: | ---: | ---: | ---: |
| Bitcoin | 767430 | 2413343 | 0 | 8332 |
| Litecoin | 2424429 | 2669127 | 0 | 9332 |
| Dogecoin | 4600000 | 4250000 | 0 | 22555 |

Floors and inscription interpretation follow the pinned sources in
[THIRD_PARTY.md](../THIRD_PARTY.md). A floor bounds supported history; it does
not assert that the chain's first inscription occurred in that block.

Startup verifies genesis identity as well as Core's network string. Address
encoding, native subsidy and progress timing follow the selected chain.
Native coin balances before the floor are not assumed to be zero: necessary
input values are resolved from Core's historical transaction index.

## Decoding and storage

Bitcoin and Litecoin use tapscript ordinal envelopes and output offsets.
Litecoin additionally recognizes HogEx framing and discards MWEB payloads.
Dogecoin uses scriptSig Doginals, including multipart assembly, origin IDs and
AuxPoW framing. Completed bodies and proof data are discarded after use.

The app verifies header identity and transparent transaction merkle roots.
Consensus and canonical chain selection remain Core's responsibility.
Sparse storage retains inscription-bearing outputs, partial Doginal text
assemblies and protocol state. A bounded cache avoids repeated input-value
lookups. Partial text has a 128 MiB budget; exceeding it stops the block without
committing partial state.

Bitcoin/Litecoin require a synchronized transaction index reported by
`getindexinfo`. Dogecoin Core 1.14 lacks that RPC, so startup probes an older
non-genesis transaction through `getrawtransaction`. Further lookups verify
transaction IDs and stop atomically on missing data.

## Plugins and rules

For complete current Bitcoin mainnet semantics select
[`BITCOIN_NATIVE=true`](operations.md) with the pinned execution engine.
The following generic `standard` description retains classic rules for
compatibility. Native Bitcoin adds six-byte predeploys, programmable execution,
corrected SNS parsing and frozen Unicode 17 tables under a distinct manifest.


| Chain | Token tag / plugin | Names | Maps |
| --- | --- | --- | --- |
| Bitcoin | `brc-20` / `brc20` | `bns`: SNS, including `.btc` and `.sats` | `bitmaps`: `.bitmap` |
| Litecoin | `ltc-20` / `ltc20` | `ltc_names`: `.ltc` | `litemaps`: `.litemap` |
| Dogecoin | `drc-20` / `drc20` | None built in | `dogemaps`: `.dogemap` |

TokenProtocol owns checked fixed-point arithmetic, deployments, capped mints,
reservations and first-spend settlement. NameProtocol owns registration,
uniqueness and ownership; MapProtocol composes it with a height rule. All writes
share host transactions and undo. Plugins cannot commit independently.

The `standard` profile includes traditional four-byte tokens, five-byte
self-mint tokens, original ticker casing in event rows, validated parents and
the protocol API. Bitcoin mainnet activation heights apply to BRC20.
Bitcoin names cover all SNS domains, including `.btc` and `.sats`, in the same
`bns` plugin. Plain text and SNS JSON registrations share first-write ownership
within each full name; `alice.btc` and `alice.sats` are separate registrations.
Litecoin names retain their suffix scope.
Map heights must be canonical unsigned decimal digits no greater than the
inscription block. First eligible claim wins; burns do not reopen it.

Set `PROTOCOL_PROFILE=standard` as shown in `.env.example`. Profile, network,
Unicode tables and rule fingerprints are pinned in the manifest. See
[API scope and hash formats](api.md) for detailed standard rules and limits.

Each chain needs its own database and HTTP binding. Plugins from another chain
are rejected. Application versions are recorded separately from protocol
fingerprints and do not enter protocol hashes.

## In-place application upgrades

Shared runtime and query/API upgrades can resume an existing database when its
chain, network, rule parameters and fingerprints remain compatible. Opening an
older metadata representation may normalize the manifest version without
replaying protocol history. Preserve checkpoint hashes and the existing database
when upgrading; an application version alone does not determine replay needs.

The current Litecoin standard profile retains `ltc20`, `ltc_names` and `litemaps`
and its Unicode 16 rule fingerprints. New search and lookup routes read the
existing name/map indexes and need no reindex. The Bitcoin-only native BRC-20
engine, SNS repair profiles and OPI.network reporting do not apply to Litecoin.
