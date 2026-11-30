# Stable state comparison

Protocol block, cumulative and ledger hashes use a separate unframed format;
see the [API and event hash contract](api.md).

`ord-metaprotocols` hashes logical running state using SHA-256 and a frozen
`ord-metaprotocol-state-v1` encoding. It does **not** hash redb files or raw JSON.
The encoding and domain identifiers are fixed so state hashes and checkpoint
commitments remain comparable.
Application versions, database page layout, insertion order, JSON formatting,
history/log formats and rendered addresses cannot change these roots.

Use the same chain, network, replay floor and plugin parameters on both nodes.
Compare at the **same height and block hash**. Different checkpoints, plugin
rules or hash schemas do not establish agreement, even if some ledger roots
happen to match. Matching hashes attest to the fields below; they do not prove
Core consensus or an external marketplace's interpretation.

```sh
# Running service: no database lock, no Core credentials required.
ord-metaprotocols state-hashes --url http://127.0.0.1:8080
ord-metaprotocols state-hashes --url http://127.0.0.1:8080 --plugin brc20
ord-metaprotocols state-hashes --url http://127.0.0.1:8080 --height 800000 --block-hash BLOCK_HASH

curl -fsS http://127.0.0.1:8080/v1/state-hashes
curl -fsS http://127.0.0.1:8080/v1/brc20/state-hash

# Stopped indexer: use its existing database and matching chain/plugin settings.
ord-metaprotocols --chain bitcoin --data-dir data/bitcoin state-hashes
```

An all-state report returns:

- The chain, network, replay floor and committed checkpoint.
- Each plugin's ID, rules version, parameters, hash schema, record count and root.
- An inscription engine root, a combined state root and a checkpoint commitment.

Every enabled plugin has its own logical state root. In the standard profile,
each also has independent block event, cumulative event and current ledger
hashes. Bitcoin's `brc20`, `bns` and `bitmaps` hashes therefore remain separate;
`.btc` and `.sats` belong to the same `bns` stream, rather than separate hashes
per suffix. An empty block may have identical event hashes across plugins
because each hashes the empty string. The combined logical root additionally
commits to all selected plugin roots and the inscription engine.

`height` and `block_hash` guards are optional. A mismatch returns HTTP 409, never
a hash attributed to the requested checkpoint. For a selected plugin, the report
contains only that plugin and omits the engine scan. Hashing does not rewrite or
roll back the running index to answer historical checkpoint requests. If two
running nodes advance between requests, retry when both have the same durable
tip; a stopped index can also be compared with another stopped index.

Every report uses **one redb read transaction** for its checkpoint and every
record. Indexing may continue while that snapshot is scanned. Reorgs and later
commits do not mix records into an earlier report. Protocol hash requests are
unavailable during startup/recovery/error, and only one HTTP scan runs at a time;
another request receives 429 and can retry. Scans stream records with bounded
memory. They cost disk reads and CPU on demand, and a long-lived snapshot can
retain older redb pages until completion. There is no full-ledger scan, hash tree
write amplification, or additional database required for each indexed block.

## Committed fields

| Hash schema | Logical records |
| --- | --- |
| `token-ledger-v1` | Every deployment and its ticker, deployment inscription ID, precision, maximum/limit, minted/burned/unattributed supply and holder count; nonzero available/reserved balances by ticker and owner script; active reservations with ticker, originator script, amount, inscription identity and current location |
| `name-ledger-v1` | Winning normalized name, optional claimed height, full logical inscription identity/location/owner script; the inscription-to-registration mapping used by future moves |
| `map-ledger-v1` | The same records as names, keyed by the canonical claimed block height |
| `inscription-engine-v1` | Replay anchor, blessed/cursed/sequence counters, inscription-bearing output values and all occupancy marks, tracked inscription identities/locations, pending Doginals assembly metadata and text-body digest |

Logical inscription identity includes ID, sequence/number, creation height,
transaction/envelope indexes, cursed/vindicated flags, owner script and location.
An output location contains txid, vout and offset. Burned, lost, unbound and
untrackable are distinct states. Encoded addresses are derived display values and
are excluded; owner scripts are included.

Token balances with both amounts zero are equivalent to missing balances.
Completed transfer reservations are historical ledger entries and are excluded
from the token root. Their retained inscription occupancy is covered by the
engine root. Mint and event history rows and per-block event counters are outside
the **current state** commitment; these hashes are not a promise that historical
API responses are byte-identical. Raw blocks, undo compression and session metrics
are also excluded. State needed for future ownership or settlement is included.

Unsupported custom plugins fail explicitly instead of returning a misleading
empty hash. New compiled plugins implement `ProtocolPlugin::state_hash` and
declare a stable logical schema. The built-in token, name and map implementations
all provide one.

## Frozen byte contract

All lengths and counts below are unsigned 64-bit little-endian. UTF-8 strings
have no Unicode normalization beyond what the plugin's recorded rules already
applied. Ordinal counters, native unit values and token amounts use normalized
decimal strings in their projections. The value encoder uses these tags:

| Tag byte | Encoding after the tag |
| ---: | --- |
| 0 | null, no payload |
| 1 | false, no payload |
| 2 | true, no payload |
| 3 | length + canonical decimal i64/u64 integer bytes; floating point is rejected |
| 4 | length + UTF-8 string bytes |
| 5 | element count + values in array order |
| 6 | field count + fields sorted by UTF-8 key bytes; each field is key length, key bytes, encoded value |

A state stream begins with ASCII `ord-metaprotocol/state/v1` followed by a NUL.
Each frame is byte `1`, key length, UTF-8 key, value length, encoded value. The
first frame is `context`, containing chain (lowercase), Core network name,
replay floor, plugin/engine ID, logical schema and parameters. The context is not
counted as a data record. The stream ends with byte `255` and data-record count.
The root is the lowercase SHA-256 digest of this complete stream.

Record order is frozen, independent of insertion order:

- Tokens: `token/`, `balance/`, then active `transfer/` records; byte-ordered keys
  within each category, omitting zero balances and settled reservations.
- Names/maps: `name/` or `claim/` records, then `asset/` mappings; byte-ordered keys.
- Engine: anchor, counters, output records ordered by internal 32-byte txid then
  big-endian vout, tracked inscriptions by ID, then Doginals partials by outpoint.
  Occupancy marks inside an output are sorted by inscription ID.

The combined root uses the same stream with ID `combined`, schema
`combined-state-v1` and empty parameters. It commits to the engine schema/hash
(if requested), then plugin schema/hash pairs ordered by plugin ID. Plugin and
application release versions are reported alongside roots but are not inputs to
them. The checkpoint commitment hashes the canonical encoded object with domain
`ord-metaprotocol/checkpoint/v1`, state root, checkpoint height and block hash.
It distinguishes equal ledger state at different checkpoints.

The source in `src/state_hash.rs` (in the source checkout) and each plugin's explicit
projection define the complete v1 field names. Tests pin an independently
implemented Python encoding vector, ledger mutations, rollback and concurrent
snapshots. Future storage adapters must reproduce v1 records in exactly this
order. New semantic fields require a new schema. Arbitrarily different
protocol semantics cannot be made equivalent merely by keeping the same label.

## Index identity and startup protection

Manifest schema 4 records chain, network, inscription replay floor, engine rules,
plugin IDs/versions, plugin kinds and canonical parameters. Changing a namespace,
protocol tag, chain/network, enabled plugin set or rules fingerprint is rejected
before indexed state is written. Semantic rule changes require a separate index
and replay.

Separate metadata records the creating application/version and versions that
opened the index. It is never part of state roots. Indexes record the exact
creating version independently of protocol rules and hash schemas.
