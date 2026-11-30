# API and event hashes

The standard protocol API implements OPI-style token, SNS and map queries and
hash formats. Compatibility coverage and remaining gaps are listed below. Reference attribution and pinned revisions are in
[THIRD_PARTY.md](../THIRD_PARTY.md).

Use `PROTOCOL_PROFILE=standard` or `--protocol-profile standard` when creating
an index. Rule identifiers, hash schemas and canonical plugin parameters are
pinned in the database manifest.

## Status and state queries

| Route | Result |
| --- | --- |
| `/v1/status` | Height, committed block time, anchor, lag, rates, elapsed time, percentage, ETA, storage and recovery state |
| `/v1/plugins` | Enabled plugins and pinned rule parameters |
| `/v1/state-hashes` | Engine and plugin logical state roots from one checkpoint |
| `/v1/{plugin}/state-hash` | One plugin's logical state root |
| `/v1/bns/{name}`, `/v1/ltc-names/{name}` | Registration and ownership |
| `/v1/{map-plugin}/{height}` | Winning map claim and ownership |
| `/v1/{plugin}/events` | Address activity, with optional token ticker filter |

Queries identify their committed checkpoint. Amount units and pagination are
specified per resource below. A changed checkpoint can expire cursors with 409.
Status remains available during recovery; state queries return 503 until ready.

`indexed_block_timestamp` is the committed header's Unix timestamp;
`indexed_block_time` is UTC ISO 8601. Both also appear under `progress`.
The anchor is the replay floor's predecessor, or genesis on genesis-start
networks. Before Core reaches the replay floor, the anchor can be null.

`index.initial_sync` and `progress.initial_sync` report the initial catch-up
timer: start/completion timestamps, active `elapsed_seconds`, completion
checkpoint and `full_history`. Timing persists across restarts, excludes time
the application is stopped, includes activity preparation and freezes at the
first verified Core tip. Existing databases have `full_history=false` and an
`observed_from_height`; their unrecorded historical sync time is not inferred.
The timer is operational metadata and does not enter protocol hashes.

## Address and token activity

```sh
curl -fsSG http://127.0.0.1:8080/v1/brc20/events --data-urlencode address=ADDRESS --data-urlencode ticker=ordi
curl -fsSG http://127.0.0.1:8080/v1/bns/events --data-urlencode address=ADDRESS
curl -fsSG http://127.0.0.1:8080/v1/bitmaps/events --data-urlencode address=ADDRESS
curl -fsSG http://127.0.0.1:8080/v1/brc20/events --data-urlencode ticker=ordi
```

Use the selected chain's plugin IDs. Supply `address` or hexadecimal `pkscript`;
`ticker` is optional for tokens and can also be searched without an address.
Omitting both filters lists the protocol's accepted activity. Tickers are case
insensitive. `from_height` and `to_height` are inclusive; `order=asc` (default)
or `desc`, `limit=1..200` (default 50), and `cursor` control pagination. Repeat
the same filters and order when passing `next_cursor`; the page size may change.
Activity data is bounded to 8 MiB per response; reduce the limit after a 413.

Each response contains `indexed_tip`, a fixed export `checkpoint`, `coverage`,
`data` and `next_cursor`. New blocks do not expire activity cursors. A reorg
replacing their checkpoint returns 409; restart the export. Every page uses
one committed snapshot and no long-lived database transaction between requests.

Events include a deterministic ID, protocol, height/hash/time, transaction and
inscription IDs, action, participants and source data. Tokens additionally expose
ticker, amount and decimals. Amounts and signed available/reserved deltas are
integer strings in that token's native precision. Transfer inscriptions reserve
funds; settlement debits the sender's reservation and credits the recipient.
Self-transfers combine participant roles, and fee refunds credit the originator.
Only accepted operations are included; rejected inscription attempts are outside
this audit history. Name/map events include registrations and ownership moves;
SNS namespace registrations identify their creator.

Startup automatically backfills token activity from stored accepted events in
resumable batches before indexing continues. No Core block replay is needed
when those source records are complete. Missing or inconsistent token records
stop preparation rather than report complete coverage. Address activity queries
return 503 until preparation finishes. Names/maps record activity from enablement;
committed balance and hash queries remain available during preparation.
`coverage.from_height` and `complete_for_requested_range` explicitly identify
the available history. Activity indexes do not change protocol or state hashes.

## Protocol endpoints

Use `/v1/<plugin>/` followed by an action below. Bitcoin aliases `sns` and
`bitmap` resolve to `bns` and `bitmaps`; native plugin IDs work on each chain.

| Family | Actions |
| --- | --- |
| All | `block_height`, `get_hash_of_all_activity?block_height=N` |
| Tokens | `get_hash_of_all_current_balances`, `get_current_balance_of_wallet?ticker=T&pkscript=S`, `balance_on_block?block_height=N&ticker=T&pkscript=S`, `activity_on_block?block_height=N`, `event?inscription_id=ID`, `get_valid_tx_notes_of_wallet?pkscript=S`, `get_valid_tx_notes_of_ticker?ticker=T`, `holders?ticker=T`, `extras_block_height`, `event_hash_version` |
| Names | `get_hash_of_all_registered_names`, `get_info_of_sns?name=N`, `get_inscriptions_of_domain?domain=D`, `get_registered_namespaces` |
| Maps | `get_hash_of_all_bitmaps`, `get_inscription_id_of_bitmap?bitmap_number=N` |

Wallet queries also accept `address=A` instead of `pkscript=S`. Responses use
`{"error":null,"result":...}`; errors include `result:null`. Height and hash
version actions return scalar text. `indexer_version` identifies this app and
its version. Disabled plugins return 404; profiles without protocol API support
return 409 for these endpoints. The native Bitcoin BRC-20 `db_version` action returns scalar text `7`, the
OPI wire compatibility version; the embedded storage schema is reported separately
in `/v1/status`. Profiles without this native contract return 501 rather than
claiming that version. `/v1/{plugin}/ip` returns the requesting peer's IP address.
Programmable RPC replay routes are outside this API. In particular, the upstream OPI light-client provider
endpoint `bitcoin_rpc_results_on_block` is not implemented, so this API is not
a complete replacement for an OPI event/RPC replay provider. Outbound OPI hash
reporting works independently of these provider endpoints. Bitcoin Core
JSON-RPC remains the source used by the indexer.

`balance_on_block` means the balance at the start of that height.
Activity's `using_tx_id` uses `height:transfer_index`, including gaps for other
text/JSON inscriptions and early fee transfers. This diagnostic identifier does
not enter event hashes.

## Event hash contract

Hash accepted UTF-8 event strings joined with `|`, without a final separator
or delimiter escaping, using SHA-256 and lowercase hex. Empty blocks hash the
empty string. The initial cumulative hash equals the initial block event hash.
Later cumulative hashes are SHA-256 of the concatenated previous cumulative
hex string and current block event hex string, rather than raw digest bytes.

Hash chains begin at the inscription replay floor, including empty blocks before
token activation. Event amounts retain exactly the token's declared decimal
places. Protocol API balance amounts are integer strings scaled to 18 places.
Token event rows retain original ticker casing and lowercase lookup tickers.

| Current-state family | Row text | Order |
| --- | --- | --- |
| Tokens | `pkscript;tick;overall_balance;available_balance` | Script then ticker in UTF-16 order; omit zero overall balances |
| Maps | `map_number;inscription_id` | Numeric map number |
| Names | `name;domain;inscription_id;inscription_number` | Inscription number; excludes namespace registrations |

Tokens emit deployment, mint, transfer inscription and first-spend events.
Names emit `register`/`ns_register`; maps emit `inscribe`. Invalid operations,
duplicate claims and subsequent name/map movements do not enter these hashes.
Ownership still updates. Fee spends release token reservations before later
operations in the spending block.

State, activity, balance history, hashes and undo commit atomically. Rollback
removes the reverted suffix; replay computes the replacement branch.
[Logical state hashes](state-hashing.md) are separate, broader commitments.

## Snapshot and resource limits

Historical activity hashes persist at every committed height. Current ledger
hashes exist only at the indexed tip. Compare chain block hashes as well as
protocol hashes. Optional `block_height=N&block_hash=HASH` guards on current
hashes return 409 if the checkpoint differs; activity hashes accept `block_hash`.

Each query uses one committed snapshot. One snapshot query runs at a time;
concurrent requests receive 429. Hashing streams rows with bounded memory and
runs only on demand. Protocol lists exceeding 10000 rows return 413. Hash queries
fetch no blocks and upload no reports.

## Scope

[`--bitcoin-native`](operations.md) selects the complete native Bitcoin
mainnet manifest: corrected BRC-20 including predeploy and programmable
execution, corrected SNS and bitmap. It derives inscriptions and state from
Core and uses the pinned local execution engine for BRC2 transactions. All
three protocols share one committed redb snapshot. BRC-20 also exposes block
and cumulative trace hashes.

The generic `standard` profile without `--bitcoin-native` retains classic
semantics for compatibility. It cannot reproduce current programmable BRC-20
history. The manifest prevents opening classic state under native semantics;
existing history requires a fresh native replay into a separate data directory.
Historical repair/import and read-proxy interfaces have been removed.

Names are served through `bns` and SNS endpoints, including `.btc` and `.sats`.
Litecoin names retain their `.ltc` scope. Maps use the chain's singular suffix
and canonical unsigned heights no greater than inscription height.

The consolidated production index matched published OPI block and cumulative
activity hashes for BRC-20, SNS and bitmap at Bitcoin mainnet height 977747
on 27 November 2026, including both BRC-20 trace hashes. This is a checkpoint
comparison, not a guarantee of future parity or compatibility on other chains.
Compare Bitcoin block hashes along with protocol hashes.

[Validation](development.md) describes reference vectors and tested behavior.

## OPI compatibility

The protocol hash, event, balance and inscription-lookup methods follow the
official Rust OPI API at
[revision 6f3679d](https://github.com/bestinslot-xyz/OPI/tree/6f3679d9426840a23c22b501aaf36494cac6ec43/crates/opi-api/src/routes).
Published OPI methods, including its `get_*` names, remain available. The
application-facing resources use `address`: `/address/balances` replaces OPI's
`/wallet/balances` spelling and has no wallet alias. Its response shape and
native/programmable balance merging follow OPI.

Historical RPC playback and holder snapshot exports are not implemented.
OPI's ticker/address event feeds and balance-history cursor formats are also
not implemented; `/events` supplies this indexer's address/ticker history and
its own pagination/coverage contract. This is not a full light-client playback
provider. Resource limits can additionally return 429, 413 or 503.

## Token current-state queries

The shared token resources below use the same OPI response contract on every
chain. Replace `{plugin}` with `brc20`, `ltc20` or `drc20`; the selected plugin
must be enabled with standard protocol rules. Existing databases need no schema
change or historical replay. All queries are read-only.

| Route | Parameters | Response list/record |
| --- | --- | --- |
| `/v1/{plugin}/ticker` | `ticker` | One token |
| `/v1/{plugin}/tickers` | `search`, `sort`, `order`, `offset`, `limit` | `tickers` |
| `/v1/{plugin}/ticker/holders` | `ticker`, `offset`, `limit` | `holders` |
| `/v1/{plugin}/address/balances` | `address`, `offset`, `limit` | `balances` |

All four return `{"error":null,"result":...}` on success; failures return
`{"error":"reason","result":null}`. These resources use `offset`/`limit`,
not the native statistics extensions' `page`/`limit` envelope. The balance
fields are raw integer strings scaled to 18 fractional digits. Reserved native
transfers equal `balance - available_balance`; `balance` includes available and
reserved funds, and `total_balance` adds `prog_balance`. Clients should format
these integers for display rather than treating them as decimal token strings.

Clients migrating from the former LTC-20 decimal response must read
`result.balances` or `result.holders`, convert numbered pages with
`offset=(page-1)*limit`, and use `has_more` instead of `total`. Divide amount
strings by `10^18` only for display. Statistics and transfer resources below
retain their explicitly documented native contracts.

Native addresses use the selected chain's prefixes and witness rules. LTC-20
and DRC-20 have `prog_balance="0"`, `prog_holders=0`, and null programmable
contract/EVM fields for native holdings. Only Bitcoin BRC-20 has programmable
execution: `/ticker/by_contract` and `/explorer/*` are Bitcoin-specific and
return 404 on other chains. Corrected Bitcoin programmable state requires the
native profile. Its explorer routes follow OPI as described below.

Ticker amounts, including burned supply, are raw integer strings at 18 fractional
digits. `ticker_decimals` retains the deploy precision; `original_tick` retains
its spelling. Holder counts exclude the module's Bitcoin script on the classic
side and count positive EVM wallets on the programmable side. A holder holding
both kinds through a mapped Bitcoin/EVM address has one merged row. Unmapped
EVM contracts remain separate rows with null Bitcoin address and script.

`/tickers` accepts `search` as a literal ticker prefix, `sort=holders` (default),
`prog_holders`, `max_supply`, `mint_progress` or `deploy_height`, and `order=desc`
(default) or `asc`. Ticker is the final ascending tie-breaker. Mint progress is
compared exactly, without floating point. List routes accept `offset=0..1000000000`
and `limit=1..500` (default 100), and return `has_more`. Holder ranking retains
only the requested page prefix plus one row; an offset requiring more than
100000 retained rows returns 503 to bound query memory. Separate requests can
observe different committed tips.

`/address/balances?address=` accepts the selected chain's native addresses. On
Bitcoin it also accepts lowercase/uppercase EVM
hex digits after `0x`. Each balance has `balance`, `available_balance`,
`prog_balance` and `total_balance`. Unknown Bitcoin addresses have no mapped EVM
address; unmapped EVM addresses keep their EVM identity with a null Bitcoin
address. The result includes the committed height and pagination fields.

Explorer responses intentionally have **no** `error`/`result` wrapper on success,
as in OPI. `btc_address` returns `{btc_address}`; `balances` returns Bitcoin-side
`external_token_name`, `external_value` and `external_decimals` items; counters
include the positive Bitcoin token count and OPI's zero-valued placeholder
counters. Explorer tokens page 50 at a time with `q`, `items_count` and `order`;
`q` follows OPI's SQL LIKE wildcard behavior, unlike the literal ticker prefix.
Its holder count includes the module, as OPI's explorer does.

The Bitcoin programmable read model is disposable memory. Its first request starts a
background read of the bundled engine's retained logs; current-state routes
return 503 with a preparation message until complete. This does not fetch or
reindex Bitcoin blocks, import OPI state, or write the consensus database.
Engine scans respect its six-block default range cap. Subsequent requests read
only newer logs. Hash checks pin the EVM and redb views to the same canonical
Bitcoin checkpoint, and forks discard/rebuild the programmable view. Preparation
cancels when the HTTP router is dropped. It repeats after a process restart.

Bitcoin/EVM mappings use the last 20 bytes of Keccak-256 over each raw pkScript,
matching OPI. The initial map reads current owner keys (seeking past historical
balance descendants), deployments, predeployments and retained program/withdraw
notes; later queries add event
parties since the preceding checkpoint. Each response uses one redb read snapshot,
and engine-backed responses verify its block hash before returning. The existing
snapshot gate protects indexing; busy queries return 429.

## SNS and bitmap search

Bitcoin name and bitmap indexes expose these OPI-compatible routes (the native
aliases `bns` and `bitmaps` also work). Litecoin exposes equivalent native
`ltc_names` / `ltc-names` and `litemaps` routes using its existing chain rules:

```sh
curl -fsS 'http://127.0.0.1:8080/v1/sns/search?prefix=sat&namespace=sats&limit=25'
curl -fsS 'http://127.0.0.1:8080/v1/bitmap/search?prefix=12&limit=25'
curl -fsS 'http://127.0.0.1:8082/v1/ltc_names/search?prefix=al&namespace=ltc&limit=25'
curl -fsS 'http://127.0.0.1:8082/v1/litemaps/search?prefix=12&limit=25'
```

Both require a nonempty `prefix` and accept `limit` (default 100, maximum 500)
and an exclusive `after` cursor. Responses use the normal `error`/`result`
envelope. The result includes `prefix`, `limit`, `has_more`, `next_after`, and
`names` or `bitmaps`. `next_after` is null on the last page. A client passes it
as `after` for the next page. Each page uses one committed snapshot; separate
pages can observe a newer block or a reorg.

SNS results sort by UTF-8 name order. Optional `namespace` filters the suffix.
Bitcoin SNS prefix and namespace use the pinned Unicode 17 lowercase tables, including the
context-sensitive Greek sigma forms; the cursor is compared as supplied.
Percent, underscore and backslash are literal prefix characters. Each name row
contains `inscription_id`, `inscription_number`, `name`, `namespace` and the
original registration `block_height`. The result also includes the normalized
`namespace` (null when absent). Text parameters allow at most 2048 UTF-8 bytes
without NUL. Repeated or bracketed search parameters are rejected.

Bitmap prefixes contain 1..10 ASCII decimal digits. Results sort numerically:
`1` finds 1, 10..19, 100..199, and so on. Prefix `0` only finds 0; longer prefixes
with a leading zero match nothing. `after` is an integer in 0..2147483647, and
`next_after` is numeric. Rows contain `inscription_id`, `inscription_number`,
`bitmap_number` and the registration `block_height`. Litecoin map search uses
`litemaps` for the result array and `litemap_number` for each number; Litecoin
lookup-by-inscription uses `litemap_number` as well. Litecoin name search uses
the committed Unicode 16 lowercase rules pinned in its database manifest, without adopting Bitcoin SNS
repair semantics.

Search reads the existing native name/claim B-tree keys; it creates no tables
and requires no migration or historical backfill. Name pages seek directly to
the prefix/cursor. Bitmap pages use ordered digit-length ranges and skip longer
numeric subtrees; ranges are capped at the indexed block height. Pages fetch
only the extra matching row needed to determine `has_more`. A restrictive SNS
namespace can require examining additional names in the requested prefix.

To protect indexing, search shares the snapshot query gate (429 while busy),
uses at most 100000 candidate records and has a two-second work budget. A query
that exceeds the budget returns 503 with `result:null`, never a silently partial
successful page. Narrow the prefix if that happens. Invalid inputs return 400.
The production listener remains private.

## Token statistics and transfers

All resource paths below start with `/v1/{token-plugin}`. These are native query
views rather than additional consensus rules. They share the committed state
and derived event counters; no separate token database or historical replay is
required.

| Route | Parameters | Result |
| --- | --- | --- |
| `/ticker/statistics` | `ticker` | Supply, precision, holder/action counts and first/last mint references |
| `/tickers/statistics` | `sort=id\|holders\|transactions`, `page`, `limit` | Ordered statistics for a collection of tokens |
| `/address/transfers` | `address`, `ticker`, `page`, `limit` | Valid, unspent transfer inscriptions in creation order |
| `/inscription/transaction` | `transaction` (64 hex characters) | Creation inscription ID, or null |

`/ticker` identifies one token; `/tickers` lists tokens. The statistics views
add accepted-action counts and mint-range references from the derived event
index. Keeping singular and plural resources avoids conflating an individual
record with a collection.

An unspent transfer inscription reserves a token amount until its first spend.
`/address/transfers` lists those currently spendable reservations, with amount,
inscription identity/number, creation height/time and validity fields. It is not
the event log. `/events` lists historical actions, including transfer creation
and settlement, and can be filtered by address and ticker.

These native views use decimal token strings and return `indexed_tip`, `data`,
`total`, `page`, `limit` and `next_cursor` (null for numbered pages). Defaults
are page 1 and limit 24; limit is 1..200 and page is 1..100000. Token amounts
are never floating point. Inscription IDs remain available when optional
deployment/mint inscription-number fields are null.

Statistics sort by deployment order, holder count or accepted-action count,
with ticker as the final tie-breaker. Accepted-action counts are not unique
transaction counts. First/last mint references follow chain order. Only the
requested token page is enriched.

The small counter table commits and rolls back atomically with activity.
Counters must match the committed tip; incomplete preparation returns 503.
Queries run off the async executor with a four-job limit. Invalid inputs return
400, disabled plugins 404, busy capacity 429 and unavailable state 503. Responses
are bounded to 8 MiB. Separate pages may observe different tips.

The generic raw token/balance/history HTTP wrappers and application compatibility
aliases have been removed. Use the named resources above, `/ticker/holders`,
`/address/balances` and `/events`. The native data tables, protocol manifests,
hashes and undo history are unchanged.
