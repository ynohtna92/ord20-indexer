# Operations

## Build and install

Use an unpruned Core node with synchronized `txindex=1`. The Linux default build
includes BRC-20 execution in the same executable. No separate execution download,
Python launcher, PostgreSQL or ord server is required.

Build with Rust 1.94.1 and a C/C++ compiler, Clang/libclang, CMake and pkg-config:

```sh
cargo build --release --locked
# Alternatively build the supplied container:
docker build -t ord-metaprotocols .
```

Install the executable from the build or Linux release archive:

```sh
sudo install -d -m 0755 /usr/local/libexec/ord-metaprotocols
sudo install -m 0755 ./ord-metaprotocols /usr/local/libexec/ord-metaprotocols/
sudo ln -sfn /usr/local/libexec/ord-metaprotocols/ord-metaprotocols /usr/local/bin/ord-metaprotocols
sudo install -d -m 0750 /etc/ord-metaprotocols
sudo install -m 0600 .env.example /etc/ord-metaprotocols/indexer.env
sudoedit /etc/ord-metaprotocols/indexer.env
sudo install -m 0644 deploy/ord-metaprotocols.service /etc/systemd/system/
```

Create the `ord-metaprotocols` service account and provision its data directory
before starting. Match the service account/group to the host's Core-cookie
access policy. Existing data volumes retain their current ownership and mount
configuration; do not create an empty replacement directory over a missing disk.

## Chain and protocol selection

Litecoin and Dogecoin use the generic service and their standard chain plugins.
Each chain needs its own data directory and HTTP port. See [profiles](chain-profiles.md).
For Bitcoin mainnet's complete native BRC-20, SNS and bitmap rules, add the settings
from `deploy/bitcoin-native.env.example` to the same `indexer.env` file.
Native execution always opens its existing RocksDB directory in the indexer
process and uses direct Rust calls; no engine mode or private RPC credentials
are needed.

Install the Bitcoin service and ordering drop-in:

```sh
sudo install -d /etc/systemd/system/ord-metaprotocols.service.d
sudo install -m 0644 deploy/bitcoin-native.conf /etc/systemd/system/ord-metaprotocols.service.d/
sudo install -d -o ord-metaprotocols -g ord-metaprotocols -m 0700 /var/lib/ord-metaprotocols/brc20-execution
sudo systemctl daemon-reload
sudo systemctl enable --now ord-metaprotocols.service
```

The existing index and execution databases are reused without migration or
historical reindexing. Stop the indexer and any old
`ord-metaprotocols-brc20-execution.service` before upgrading; disable the old
execution service. Install the updated `bitcoin-native.conf` above, replacing
its previous ordering dependency on the execution service. Keep both data
directories. The combined process needs the previous services' combined memory
budget; adjust the example limits to the host.

Execution remains RocksDB and the index remains redb. Shared checkpoints and
execution traces are verified; embedding does not change protocol rules.

| Purpose | Path |
| --- | --- |
| Executable | `/usr/local/libexec/ord-metaprotocols/ord-metaprotocols` |
| Shared configuration | `/etc/ord-metaprotocols/indexer.env` |
| Index | `/var/lib/ord-metaprotocols/index.redb` |
| BRC-20 execution state | `/var/lib/ord-metaprotocols/brc20-execution/` |

Core uses the common `RPC_URL`, `RPC_COOKIE_FILE` or `RPC_USER`/`RPC_PASSWORD`.
Embedded execution also accepts the upstream `BITCOIN_RPC_*` and
`CORE_RPC_COOKIE_FILE` environment names for compatibility. The runtime pins mainnet chain ID and enables required traces.
Execution listeners must bind to loopback. Public-method RPC remains on port
18545. Indexing calls the engine directly without a private RPC listener.

A classic Bitcoin database cannot acquire the native protocol history by
changing flags. Use a fresh, separate data directory for a native index and
retain the existing database. Retired repair, database-merge and read-cutover
commands are not part of the application.

## Monitor

```sh
ord-metaprotocols monitor --once
curl -fsS http://127.0.0.1:8080/v1/status
journalctl -u ord-metaprotocols.service -f
df -h /var/lib/ord-metaprotocols
```

Use the running API for status and queries. Local database commands require the
indexer to be stopped. INFO block summaries distinguish input-resolution and
apply/commit time, RPC requests and protocol events. Download/decode happens
before that timer. DEBUG adds transaction and staged-change details. Status
includes progress, errors, database rows, retained undo and activity coverage.

## Performance and capacity

`DATABASE_CACHE_MIB` controls redb's cache; it is separate from OS caching and
Core's `dbcache`. Increase it only with enough memory for Core, block decoding,
API requests and execution. `PREFETCH_BLOCKS` bounds download overlap, while
`PREVOUT_BATCH_SIZE` and `PREVOUT_CONCURRENCY` bound historical input requests.
State updates remain ordered and atomic.

### Catch-up

`CATCHUP_COMMIT_BLOCKS=10` defers disk durability between catch-up boundaries;
each block is still an atomic transaction with its own events, hashes and undo.
The last ten blocks before the source tip or `--stop-height` commit individually.
Normal shutdown and successful synchronization flush a partial batch. Set this
option to `1` for per-block durability throughout.

For native BRC-20, a durable batch record coordinates the two databases. Startup
reconciles an interrupted batch by undoing only its recorded tail and replaying
from the shared checkpoint, normally at most nine blocks. Existing one-block
recovery intents remain supported. Undo retention must cover the commit interval.
After a native execution error, restart the indexer before resuming; do not
continue a potentially interrupted engine operation.

State writes are buffered and repeated writes to the same key coalesce, with a
16 MiB buffer limit and partial flushes for large blocks. All unique history
records and original per-block undo values are retained.

`PROTOCOL_CACHE_MIB=256` bounds the separate cache of normalization-decoded token
records, balances and inscription event lookups. It spans at most 1000 blocks,
updates on writes/deletes, and invalidates on failed transactions or rollback.
Set it to `0` to disable. This is separate from `DATABASE_CACHE_MIB` (redb pages)
and the OS file cache; it does not retain 1000 full Bitcoin blocks.

| Observation | Investigate |
| --- | --- |
| Low CPU and many small database reads | Cache pressure and repeated lookups |
| Input resolution dominates | Core txindex, RPC latency, batching and storage |
| Download stalls | Core health, transport and prefetch |
| Apply/commit dominates | Protocol execution and database I/O |
| Memory pressure | Process limits, caches and outstanding work |

`PREVOUT_MODE=transactions` works on all chains. Bitcoin can opt into `auto` or
`block` spent-output lookup; full-block JSON may cost more than batched requests.
Compare identical canonical ranges with warm caches and reversed run order.
Verify protocol hashes after changing an implementation. Tuning does not change
index identity or require a replay.

The database retains protocol history, sparse inscription occupancy, derived
query indexes and undo, rather than every UTXO or inscription body. File length
includes reusable pages and is not a measure of live or reclaimable data.
`normalized-v1` physical schema 6 uses compact records and shared owner IDs;
these IDs do not enter logical hashes. Quick repair and durable commits allow
restart recovery without a full database scan. See [commitments](state-hashing.md).

## Upgrade, restart and recovery

For an executable update, gracefully stop the indexer, replace the binary and
restart it. Stop execution too when replacing its implementation or moving its
state. Preserve matching cold snapshots of both stores when taking backups.
For existing volumes, use mount and existing-file systemd guards to prevent an
absent disk from starting a fresh index.

Before and after an upgrade, compare manifests, explicit-height protocol hashes,
ownership/API results and resumed progress. A release version alone does not
change compatibility. The current native identity strings include
`brc20-native-repair-v1` and `sns-native-repair-v1`; these persisted identifiers
remain unchanged even though the historical repair tools were removed.

Recent rollback retention defaults to 106 blocks for Bitcoin/Dogecoin and 26
for Litecoin. `UNDO_RETENTION_BLOCKS` overrides this. Increasing it cannot restore
undo already pruned. Reorgs beyond available coverage stop before mutation;
protocol hashes and history outlive undo.

The execution component can lose its own state after an unrecoverable write.
Native startup detects a missing/behind execution checkpoint and stops. With
the indexer stopped, execution running, and the native environment loaded:

```sh
ord-metaprotocols --bitcoin-native rebuild-brc20-engine
```

This operational recovery command reconstructs only execution from committed
native history and verifies every trace. It does not rewrite native protocol
rows. Keep it separate from the retired historical repair/import workflows.
Never delete the redb database to repair execution state.

## Optional OPI reporting

Reporting defaults to `OPI_REPORTING=false`. For native Bitcoin `run`, set
`OPI_REPORTING=true` and optionally `OPI_REPORT_NAME`. Every 30 seconds a worker
reports a healthy caught-up checkpoint to `OPI_REPORT_URL` (default
`https://api.opi.network/report_block`). It imports no state and writes no index
metadata. Replacements after reorg are reported again; failures retry without
blocking indexing. Client names use `ord-metaprotocols-<type> v<version>` for
`brc20`, `sns` and `bitmap`. Litecoin/Dogecoin do not use this integration.
