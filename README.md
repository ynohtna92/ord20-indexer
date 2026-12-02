# ord-metaprotocols 0.1.0

Standalone Ordinal meta-protocols indexer for Bitcoin, Litecoin and Dogecoin.
Reads directly from Core, follows the tip and runs token, name and map plugins.
No ord server, PostgreSQL or wallet required.

| Chain | Plugins | Names and maps |
| --- | --- | --- |
| Bitcoin | `brc20`, `bns`, `bitmaps` | SNS including `.btc` and `.sats`; `.bitmap` |
| Litecoin | `ltc20`, `ltc_names`, `litemaps` | `.ltc`; `.litemap` |
| Dogecoin | `drc20`, `dogemaps` | `.dogemap` |

## Install and run

Use an unpruned Core node with a synchronized transaction index (`txindex=1`).
Linux builds include BRC-20 execution in the same executable. Building requires
Rust 1.94.1, a C/C++ compiler, Clang/libclang, CMake and pkg-config.

```sh
cargo build --release --locked
sudo install -d -m 0755 /usr/local/libexec/ord-metaprotocols
sudo install -m 0755 target/release/ord-metaprotocols /usr/local/libexec/ord-metaprotocols/
sudo ln -sfn /usr/local/libexec/ord-metaprotocols/ord-metaprotocols /usr/local/bin/ord-metaprotocols
cp .env.example .env
```

Edit `.env`: set `RPC_URL` and either `RPC_COOKIE_FILE` or
`RPC_USER`/`RPC_PASSWORD`. The example selects Bitcoin mainnet and the standard
protocol profile. Set `CHAIN=litecoin` or `CHAIN=dogecoin` for another chain;
each chain needs its own `DATA_DIR` and HTTP port.

```sh
ord-metaprotocols run
```

## Linux service

From the source checkout or extracted release, install the binary above, then:

```sh
sudo useradd --system --home /var/lib/ord-metaprotocols --shell /usr/sbin/nologin ord-metaprotocols
sudo install -d -m 0750 /etc/ord-metaprotocols
sudo install -m 0600 .env.example /etc/ord-metaprotocols/indexer.env
sudoedit /etc/ord-metaprotocols/indexer.env
sudo install -m 0644 deploy/ord-metaprotocols.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now ord-metaprotocols
```

Configure RPC access before starting. The service uses
`/var/lib/ord-metaprotocols/index.redb`; cookie files must be readable by its
user and outside protected home directories. Release archives contain the
ready-built binary: install `./ord-metaprotocols` instead of building it.

## Monitor and query

```sh
ord-metaprotocols monitor --once
curl -fsS http://127.0.0.1:8080/v1/status
curl -fsS http://127.0.0.1:8080/v1/bns/alice.sats
journalctl -u ord-metaprotocols -f
```

Status shows height, block time, progress, block/data rates, ETA and database
size, plus persisted initial-sync time. Query a running service through HTTP; local database commands require
the indexer to be stopped.
Per-block summaries log at INFO. Use `RUST_LOG=warn,ord_metaprotocols=debug`
for transaction and staged entry-change details.

## Configuration and data

For Bitcoin mainnet, use [native Bitcoin deployment](docs/operations.md).
It runs BRC-20, SNS and bitmap in one database with a pinned local BRC-20
execution component, always embedded in the indexer process using its existing
RocksDB directory. Select `BITCOIN_NATIVE=true` explicitly; `standard` alone
retains the older classic semantics. Existing classic databases require a
separate historical replay and verification before cutover. Changing a flag
cannot upgrade historical protocol state.

See [.env.example](.env.example) for settings and `ord-metaprotocols --help`
for commands. `PLUGINS` selects a subset of the chain's plugins;
`UNDO_RETENTION_BLOCKS` overrides rollback retention (Bitcoin 106, Litecoin 26,
Dogecoin 106). `PREFETCH_BLOCKS` defaults to 4.

The index stores sparse inscription tracking and protocol history, not all UTXOs
or inscription media. Litecoin MWEB is discarded. Node requests are read-only;
external hash reporting is disabled by default. Set `OPI_REPORTING=true` or
`--opi-reporting` to submit native Bitcoin BRC-20, SNS and bitmap hashes to
OPI.network. Each plugin has independent hashes.

[API](docs/api.md) · [Operations](docs/operations.md) ·
[Chains](docs/chain-profiles.md) · [State hashes](docs/state-hashing.md) ·
[Development](docs/development.md)

GNU GPL version 3 only: [license](LICENSE.txt).
Required dependency notices: [THIRD_PARTY.md](THIRD_PARTY.md).
