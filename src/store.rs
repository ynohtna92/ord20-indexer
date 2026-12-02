use crate::normalized::{self, Reader, Writer, OWNERS, OWNER_IDS};
use crate::state_hash::{HashContext, HashReport, HashView, PluginDigest};
use crate::storage_codec::Format;
use crate::{
    config::{Chain, ChainParams, Network},
    plugins::{PluginInfo, PluginSetup, Registry},
    types::{Anchor, BlockRef, BlockStats},
};
use anyhow::{ensure, Context, Result};
use bitcoin::hashes::{sha256, Hash};
use redb::{Database, ReadableTable, ReadableTableMetadata, Table, TableDefinition, TableHandle};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
};

pub(crate) const STATE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("state");
pub(crate) const BLOCKS: TableDefinition<u32, &[u8]> = TableDefinition::new("blocks");
pub(crate) const UNDO: TableDefinition<u32, &[u8]> = TableDefinition::new("undo");
pub(crate) const META: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata");
pub const RULESET: &str = "litecoin-ord-cf15b1ca/sparse-v2";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub start_height: u32,
    pub network: Network,
    pub ruleset: String,
    pub plugins: Vec<PluginInfo>,
    pub chain: Chain,
    pub plugin_setup: Vec<PluginSetup>,
}

// Exact v0.1.0 bincode layout. Migration changes only the manifest metadata;
// state, block checkpoints and the entire undo history keep their byte layout.
#[derive(Serialize, Deserialize)]
struct LegacyManifest {
    schema: u32,
    start_height: u32,
    network: Network,
    ruleset: String,
    plugins: Vec<PluginInfo>,
}
#[derive(Serialize, Deserialize)]
struct ManifestV3 {
    schema: u32,
    start_height: u32,
    network: Network,
    ruleset: String,
    plugins: Vec<PluginInfo>,
    chain: Chain,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexIdentity {
    pub created_by: String,
    pub created_with_version: String,
    pub provenance: String,
    pub opened_with_versions: Vec<String>,
}
impl Manifest {
    pub fn new(network: Network, registry: &Registry) -> Self {
        Self {
            schema: 4,
            start_height: registry.chain().params(network).first_inscription(),
            network,
            ruleset: match registry.chain() {
                Chain::Litecoin => RULESET,
                Chain::Bitcoin => "bitcoin-ord/sparse-v1",
                Chain::Dogecoin => "doginals-script-sig/sparse-v1",
            }
            .into(),
            plugins: registry.info(),
            chain: registry.chain(),
            plugin_setup: registry.setup(),
        }
    }
    pub fn params(&self) -> ChainParams {
        self.chain.params(self.network)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredBlock {
    pub block: BlockRef,
    pub stats: BlockStats,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Status {
    pub manifest: Manifest,
    pub identity: IndexIdentity,
    pub indexed_tip: Option<BlockRef>,
    pub anchor: Option<Anchor>,
    pub anchor_kind: String,
    pub indexed_block_timestamp: Option<u32>,
    pub indexed_block_time: Option<String>,
    pub undo_blocks: u64,
    pub undo_bytes: u64,
    pub undo_start_height: Option<u32>,
    pub undo_retention_blocks: Option<u32>,
    pub database_bytes: u64,
    /// Counts from the same committed snapshot as indexed_tip; no record scan.
    #[serde(default)]
    pub database_rows: DatabaseRows,
    pub storage_format: String,
    pub activity: Option<serde_json::Value>,
    #[serde(default)]
    pub initial_sync: Option<crate::sync_time::InitialSync>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DatabaseRows {
    pub state: u64,
    pub blocks: u64,
    pub undo: u64,
    pub metadata: u64,
    pub owners: u64,
    pub owner_ids: u64,
    pub activity_events: u64,
    pub activity_lookups: u64,
    pub total: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub indexed_tip: Option<BlockRef>,
    pub data: serde_json::Value,
    pub next_cursor: Option<String>,
}

pub struct Store {
    pub(crate) db: Database,
    path: PathBuf,
    pub manifest: Manifest,
    undo_retention_blocks: Option<u32>,
    pub(crate) format: Format,
    pub(crate) sync_session: Mutex<Option<crate::sync_time::Session>>,
    minimum_free_bytes: AtomicU64,
    protocol_cache: Mutex<ProtocolCache>,
    catchup: AtomicBool,
    commit_interval: AtomicU64,
}

impl Store {
    /// Runtime tuning only: no persistent schema or protocol identity changes.
    pub fn configure_catchup(&self, commit_blocks: u32, cache_mib: u32) -> Result<()> {
        ensure!(
            (1..=10).contains(&commit_blocks),
            "commit interval must be 1..10"
        );
        ensure!(cache_mib <= 4096, "protocol cache must be at most 4096 MiB");
        ensure!(
            self.undo_retention_blocks
                .is_none_or(|n| n >= commit_blocks),
            "undo retention must cover the commit interval"
        );
        self.commit_interval
            .store(u64::from(commit_blocks), Ordering::Relaxed);
        let mut cache = self
            .protocol_cache
            .lock()
            .map_err(|_| anyhow::anyhow!("protocol cache poisoned"))?;
        *cache = ProtocolCache::new(cache_mib as usize * 1024 * 1024);
        Ok(())
    }
    pub fn set_catchup(&self, catchup: bool) {
        self.catchup.store(catchup, Ordering::Relaxed);
    }
    pub fn commit_boundary(&self, height: u32) -> bool {
        !self.catchup.load(Ordering::Relaxed)
            || u64::from(height) % self.commit_interval.load(Ordering::Relaxed) == 0
    }
    pub fn batching(&self) -> bool {
        self.catchup.load(Ordering::Relaxed) && self.commit_interval.load(Ordering::Relaxed) > 1
    }
    /// An immediate commit also makes preceding non-durable transactions durable.
    pub fn flush(&self) -> Result<()> {
        let mut tx = self.db.begin_write()?;
        tx.set_quick_repair(true);
        tx.commit()?;
        Ok(())
    }
    pub fn set_minimum_free_bytes(&self, bytes: u64) -> Result<()> {
        self.minimum_free_bytes.store(bytes, Ordering::Relaxed);
        self.check_free_space()
    }
    pub fn check_free_space(&self) -> Result<()> {
        let minimum = self.minimum_free_bytes.load(Ordering::Relaxed);
        if minimum == 0 {
            return Ok(());
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = std::ffi::CString::new(
                self.path
                    .parent()
                    .context("missing database directory")?
                    .as_os_str()
                    .as_bytes(),
            )?;
            let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            // SAFETY: valid NUL-terminated path and writable statvfs allocation.
            ensure!(
                unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } == 0,
                "cannot inspect recovery free disk space"
            );
            // SAFETY: successful statvfs initialized the structure above.
            let stats = unsafe { stats.assume_init() };
            let available = u128::from(stats.f_bavail) * u128::from(stats.f_frsize);
            ensure!(
                available >= u128::from(minimum),
                "recovery paused: free disk space below configured floor"
            );
            Ok(())
        }
        #[cfg(not(unix))]
        {
            anyhow::bail!("recovery disk-space guard requires a Unix host")
        }
    }
    /// External execution recovery intent, separate from protocol state/undo.
    pub fn external_metadata<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        ensure!(
            key.starts_with("brc20_engine_"),
            "invalid external metadata namespace"
        );
        let tx = self.db.begin_read()?;
        let meta = tx.open_table(META)?;
        meta.get(key)?
            .map(|v| serde_json::from_slice(v.value()).map_err(Into::into))
            .transpose()
    }
    pub fn set_external_metadata<T: Serialize>(&self, key: &str, value: Option<&T>) -> Result<()> {
        ensure!(
            key.starts_with("brc20_engine_"),
            "invalid external metadata namespace"
        );
        let mut tx = self.db.begin_write()?;
        tx.set_quick_repair(true);
        {
            let mut meta = tx.open_table(META)?;
            match value {
                Some(value) => {
                    meta.insert(key, serde_json::to_vec(value)?.as_slice())?;
                }
                None => {
                    meta.remove(key)?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }
    /// All protocol reads, including long ledger hashes, use one committed snapshot.
    pub(crate) fn state_read<F>(&self, read: F) -> Result<(Option<BlockRef>, serde_json::Value)>
    where
        F: FnOnce(&dyn HashView, Option<&BlockRef>) -> Result<serde_json::Value>,
    {
        self.namespace_read(String::new(), read)
    }

    /// All protocol reads, including long ledger hashes, use one committed snapshot.
    pub fn protocol_read<F>(
        &self,
        plugin: &str,
        read: F,
    ) -> Result<(Option<BlockRef>, serde_json::Value)>
    where
        F: FnOnce(&dyn HashView, Option<&BlockRef>) -> Result<serde_json::Value>,
    {
        self.namespace_read(format!("opi/{plugin}/"), read)
    }

    /// Read native plugin records and their checkpoint in the same snapshot.
    pub fn plugin_read<F>(
        &self,
        plugin: &str,
        read: F,
    ) -> Result<(Option<BlockRef>, serde_json::Value)>
    where
        F: FnOnce(&dyn HashView, Option<&BlockRef>) -> Result<serde_json::Value>,
    {
        self.namespace_read(format!("plugin/{plugin}/"), read)
    }

    fn namespace_read<F>(
        &self,
        prefix: String,
        read: F,
    ) -> Result<(Option<BlockRef>, serde_json::Value)>
    where
        F: FnOnce(&dyn HashView, Option<&BlockRef>) -> Result<serde_json::Value>,
    {
        let transaction = self.db.begin_read()?;
        let checkpoint = transaction
            .open_table(BLOCKS)?
            .last()?
            .map(|(_, v)| bincode::deserialize::<StoredBlock>(v.value()).map(|b| b.block))
            .transpose()?;
        let table = transaction.open_table(STATE)?;
        let value = read(
            &ReadView {
                table: &table,
                prefix: prefix.into_bytes(),
                format: self.format,
                reader: Reader::open(&transaction, self.format, self.manifest.params())?,
            },
            checkpoint.as_ref(),
        )?;
        Ok((checkpoint, value))
    }
    /// All roots and the reported checkpoint use one MVCC read transaction.
    /// Ledger scans stream one record at a time and never modify index state.
    pub fn state_hashes(
        &self,
        registry: &Registry,
        plugin: Option<&str>,
        expected_height: Option<u32>,
        expected_hash: Option<&str>,
    ) -> Result<HashReport> {
        ensure!(
            registry.chain() == self.manifest.chain
                && registry.info() == self.manifest.plugins
                && registry.setup() == self.manifest.plugin_setup,
            "hash registry does not match index configuration"
        );
        if let Some(id) = plugin {
            ensure!(registry.plugin(id).is_some(), "plugin is not enabled");
        }
        let transaction = self.db.begin_read()?;
        let blocks = transaction.open_table(BLOCKS)?;
        let checkpoint = blocks
            .last()?
            .map(|(_, v)| bincode::deserialize::<StoredBlock>(v.value()).map(|b| b.block))
            .transpose()?;
        ensure!(
            expected_height.is_none_or(|h| checkpoint.as_ref().is_some_and(|p| p.height == h))
                && expected_hash.is_none_or(|h| checkpoint.as_ref().is_some_and(|p| p.hash == h)),
            "checkpoint changed; request hashes again at a matching height and block hash"
        );
        let context = HashContext {
            chain: self.manifest.chain,
            network: self.manifest.network,
            start_height: self.manifest.start_height,
        };
        let table = transaction.open_table(STATE)?;
        let engine = if plugin.is_none() {
            let metadata = transaction.open_table(META)?;
            let anchor = if self.manifest.start_height == 0 {
                Some(Anchor {
                    height: 0,
                    hash: self.manifest.params().genesis(),
                })
            } else {
                metadata
                    .get("anchor")?
                    .map(|v| bincode::deserialize::<Anchor>(v.value()))
                    .transpose()?
            };
            Some(crate::state_hash::engine_for_profile(
                &ReadView {
                    table: &table,
                    prefix: Vec::new(),
                    format: self.format,
                    reader: Reader::open(&transaction, self.format, self.manifest.params())?,
                },
                &context,
                serde_json::to_value(anchor)?,
                registry.iter().any(|plugin| plugin.standard()),
            )?)
        } else {
            None
        };
        let mut plugins = Vec::new();
        for implementation in registry
            .iter()
            .filter(|p| plugin.is_none_or(|id| p.info().id == id))
        {
            let info = implementation.info();
            let view = ReadView {
                table: &table,
                prefix: format!("plugin/{}/", info.id).into_bytes(),
                format: self.format,
                reader: Reader::open(&transaction, self.format, self.manifest.params())?,
            };
            plugins.push(PluginDigest {
                id: info.id,
                version: info.version,
                parameters: implementation.parameters(),
                digest: implementation.state_hash(&context, &view)?,
            });
        }
        crate::state_hash::combine(
            &context,
            &self.manifest.ruleset,
            checkpoint,
            engine,
            plugins,
        )
    }
    pub fn open(path: &Path, manifest: Manifest) -> Result<Self> {
        Self::open_with_cache(path, manifest, None, 128)
    }
    pub fn open_retained(path: &Path, manifest: Manifest, blocks: u32) -> Result<Self> {
        ensure!(blocks > 0, "undo retention must be positive");
        Self::open_with_cache(path, manifest, Some(blocks), 128)
    }
    pub fn open_with_cache(
        path: &Path,
        manifest: Manifest,
        retention: Option<u32>,
        cache_mib: u32,
    ) -> Result<Self> {
        Self::open_options(path, manifest, retention, cache_mib, Format::Raw)
    }
    /// New command-line indexes use packed storage. Existing layouts require an
    /// explicit migration and are never silently rewritten while opening.
    pub fn open_packed(
        path: &Path,
        manifest: Manifest,
        retention: Option<u32>,
        cache_mib: u32,
    ) -> Result<Self> {
        Self::open_options(path, manifest, retention, cache_mib, Format::Normalized)
    }
    fn open_options(
        path: &Path,
        mut manifest: Manifest,
        retention: Option<u32>,
        cache_mib: u32,
        new_format: Format,
    ) -> Result<Self> {
        ensure!(retention != Some(0), "undo retention must be positive");
        ensure!(
            (16..=65536).contains(&cache_mib),
            "database cache must be 16..65536 MiB"
        );
        let cache_bytes = usize::try_from(u64::from(cache_mib) * 1024 * 1024)
            .context("database cache exceeds this platform's address space")?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut builder = Database::builder();
        builder.set_cache_size(cache_bytes);
        let db = builder
            .create(path)
            .context("open embedded database (only one indexer process may own it)")?;
        let mut transaction = db.begin_write()?;
        transaction.set_quick_repair(true);
        let undo_retention_blocks;
        let format;
        {
            let mut metadata = transaction.open_table(META)?;
            ensure!(
                metadata.get("storage_migration_incomplete")?.is_none(),
                "storage migration is incomplete; use the original database"
            );
            ensure!(
                metadata.get("consolidation_incomplete")?.is_none(),
                "database consolidation is incomplete; use the preserved source databases"
            );
            let stored_format = metadata.get("storage_format")?;
            let parsed_format = Format::parse(stored_format.as_ref().map(|v| v.value()))?;
            format = if stored_format.is_none() && metadata.get("manifest")?.is_none() {
                new_format
            } else {
                parsed_format
            };
            drop(stored_format);
            if manifest.schema == 5 || manifest.schema == 6 {
                manifest.schema = 4;
            }
            let saved = metadata
                .get("undo_retention_blocks")?
                .map(|v| bincode::deserialize::<Option<u32>>(v.value()))
                .transpose()?
                .flatten();
            undo_retention_blocks = retention.or(saved);
            metadata.insert(
                "undo_retention_blocks",
                bincode::serialize(&undo_retention_blocks)?.as_slice(),
            )?;
            let previous = metadata
                .get("manifest")?
                .map(|value| value.value().to_vec());
            let existing_index = previous.is_some();
            if let Some(previous) = previous {
                let schema = u32::from_le_bytes(
                    previous
                        .get(..4)
                        .context("truncated database manifest")?
                        .try_into()?,
                );
                ensure!(
                    (format == Format::Packed && schema == 5)
                        || (format == Format::Normalized && schema == 6)
                        || (format == Format::Raw && schema <= 4),
                    "storage format and schema differ"
                );
                let mut previous: Manifest = if schema == 2 {
                    let old: LegacyManifest = decode_manifest(&previous)?;
                    ensure!(
                        manifest.chain == Chain::Litecoin,
                        "v0.1 database belongs to Litecoin"
                    );
                    Manifest {
                        schema: 4,
                        start_height: old.start_height,
                        network: old.network,
                        ruleset: old.ruleset,
                        plugins: old.plugins.clone(),
                        chain: Chain::Litecoin,
                        plugin_setup: if old.plugins.is_empty() {
                            Vec::new()
                        } else {
                            Registry::for_chain(
                                Chain::Litecoin,
                                &old.plugins.iter().map(|p| p.id.clone()).collect::<Vec<_>>(),
                            )?
                            .setup()
                        },
                    }
                } else if schema == 3 {
                    let old: ManifestV3 = decode_manifest(&previous)?;
                    let setup = if old.plugins.is_empty() {
                        Vec::new()
                    } else {
                        Registry::for_chain(
                            old.chain,
                            &old.plugins.iter().map(|p| p.id.clone()).collect::<Vec<_>>(),
                        )?
                        .setup()
                    };
                    Manifest {
                        schema: 4,
                        start_height: old.start_height,
                        network: old.network,
                        ruleset: old.ruleset,
                        plugins: old.plugins,
                        chain: old.chain,
                        plugin_setup: setup,
                    }
                } else {
                    decode_manifest(&previous).context("unsupported database manifest")?
                };
                if schema == 5 || schema == 6 {
                    previous.schema = 4;
                }
                ensure!(previous==manifest,"database chain, network, plugins, parameters or ruleset differ; rebuild into a new data directory");
                manifest.schema = format.schema();
                metadata.insert("manifest", bincode::serialize(&manifest)?.as_slice())?;
                if metadata.get("identity")?.is_none() {
                    ensure!(
                        schema == 2 || schema == 3,
                        "missing index creation identity"
                    );
                    let identity = IndexIdentity {
                        created_by: if schema == 2 {
                            "ord20-indexer"
                        } else {
                            "unknown"
                        }
                        .into(),
                        created_with_version: if schema == 2 { "0.1.0" } else { "unknown" }.into(),
                        provenance: format!("inferred_from_schema_{schema}"),
                        opened_with_versions: vec![env!("CARGO_PKG_VERSION").into()],
                    };
                    metadata.insert("identity", serde_json::to_vec(&identity)?.as_slice())?;
                }
            } else {
                if format != Format::Raw {
                    manifest.schema = format.schema();
                    metadata.insert("storage_format", format.name().as_bytes())?;
                }
                metadata.insert("manifest", bincode::serialize(&manifest)?.as_slice())?;
                metadata.insert("undo_bytes", 0u64.to_le_bytes().as_slice())?;
                let identity = IndexIdentity {
                    created_by: env!("CARGO_PKG_NAME").into(),
                    created_with_version: env!("CARGO_PKG_VERSION").into(),
                    provenance: "recorded_on_create".into(),
                    opened_with_versions: vec![env!("CARGO_PKG_VERSION").into()],
                };
                metadata.insert("identity", serde_json::to_vec(&identity)?.as_slice())?;
            }
            let mut identity: IndexIdentity = serde_json::from_slice(
                metadata
                    .get("identity")?
                    .context("missing index identity")?
                    .value(),
            )?;
            if !identity
                .opened_with_versions
                .iter()
                .any(|v| v == env!("CARGO_PKG_VERSION"))
            {
                identity
                    .opened_with_versions
                    .push(env!("CARGO_PKG_VERSION").into());
                metadata.insert("identity", serde_json::to_vec(&identity)?.as_slice())?;
            }
            transaction.open_table(STATE)?;
            let blocks = transaction.open_table(BLOCKS)?;
            if let Some((height, first)) = blocks.first()? {
                let first: StoredBlock = bincode::deserialize(first.value())?;
                ensure!(
                    height.value() == manifest.start_height && first.block.height == height.value(),
                    "missing or inconsistent first indexed block"
                );
                if manifest.start_height > 0 {
                    let expected = Anchor {
                        height: manifest.start_height - 1,
                        hash: first.block.previous_hash,
                    };
                    if let Some(anchor) = metadata.get("anchor")? {
                        let anchor: Anchor = bincode::deserialize(anchor.value())?;
                        ensure!(
                            anchor == expected,
                            "start anchor does not match first indexed block"
                        );
                    }
                    metadata.insert("anchor", bincode::serialize(&expected)?.as_slice())?;
                }
            }
            transaction.open_table(UNDO)?;
            if format == Format::Normalized {
                // A stored normalized index must already have both dictionaries.
                // Fresh indexes initialize them in the same creation transaction.
                if existing_index {
                    ensure!(
                        transaction.list_tables()?.any(|t| t.name() == "owners")
                            && transaction.list_tables()?.any(|t| t.name() == "owner_ids"),
                        "missing normalized owner dictionary"
                    );
                    ensure!(
                        metadata
                            .get("normalization_dictionary")?
                            .is_some_and(|v| v.value() == normalized::fingerprint().as_bytes()),
                        "normalization dictionary differs; refusing incompatible encoding"
                    );
                } else {
                    metadata.insert(
                        "normalization_dictionary",
                        normalized::fingerprint().as_bytes(),
                    )?;
                }
                transaction.open_table(OWNERS)?;
                transaction.open_table(OWNER_IDS)?;
            }
        }
        transaction.commit()?;
        Ok(Self {
            db,
            path: path.to_path_buf(),
            manifest,
            undo_retention_blocks,
            format,
            sync_session: Mutex::new(None),
            minimum_free_bytes: AtomicU64::new(0),
            protocol_cache: Mutex::new(ProtocolCache::new(256 * 1024 * 1024)),
            catchup: AtomicBool::new(false),
            commit_interval: AtomicU64::new(1),
        })
    }

    pub fn tip(&self) -> Result<Option<BlockRef>> {
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(BLOCKS)?;
        let tip = table
            .last()?
            .map(|(_, value)| Ok(bincode::deserialize::<StoredBlock>(value.value())?.block))
            .transpose();
        tip
    }

    pub fn anchor(&self) -> Result<Option<Anchor>> {
        let read = self.db.begin_read()?;
        let metadata = read.open_table(META)?;
        metadata
            .get("anchor")?
            .map(|value| Ok(bincode::deserialize(value.value())?))
            .transpose()
    }

    /// Only an empty, fully undone index may establish or replace its anchor.
    pub fn set_anchor(&self, anchor: Option<Anchor>) -> Result<()> {
        if let Some(anchor) = &anchor {
            ensure!(
                self.manifest.start_height > 0 && anchor.height == self.manifest.start_height - 1,
                "invalid start anchor height"
            );
        }
        let mut write = self.db.begin_write()?;
        write.set_quick_repair(true);
        {
            ensure!(
                write.open_table(BLOCKS)?.is_empty()?
                    && write.open_table(STATE)?.is_empty()?
                    && write.open_table(UNDO)?.is_empty()?,
                "cannot replace anchor while indexed state exists"
            );
            let mut metadata = write.open_table(META)?;
            if let Some(anchor) = anchor {
                metadata.insert("anchor", bincode::serialize(&anchor)?.as_slice())?;
            } else {
                metadata.remove("anchor")?;
            }
        }
        write.commit()?;
        Ok(())
    }

    pub fn read_bytes_many(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(STATE)?;
        let reader = Reader::open(&read, self.format, self.manifest.params())?;
        keys.iter()
            .map(|key| {
                table
                    .get(self.format.key(key).as_ref())?
                    .map(|value| {
                        reader
                            .value(&table, key, value.value())
                            .map(|v| v.into_owned())
                    })
                    .transpose()
            })
            .collect()
    }

    /// Planning needs amounts only; avoid reconstructing every inscription mark.
    pub fn read_native_values(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<u64>>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(STATE)?;
        keys.iter()
            .map(|key| {
                table
                    .get(self.format.key(key).as_ref())?
                    .map(|v| self.format.native_value(key, v.value()))
                    .transpose()
            })
            .collect()
    }

    pub fn block(&self, height: u32) -> Result<Option<StoredBlock>> {
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(BLOCKS)?;
        table
            .get(height)?
            .map(|value| Ok(bincode::deserialize(value.value())?))
            .transpose()
    }

    pub fn status(&self) -> Result<Status> {
        let transaction = self.db.begin_read()?;
        let blocks = transaction.open_table(BLOCKS)?;
        let indexed_tip = blocks
            .last()?
            .map(|(_, value)| {
                bincode::deserialize::<StoredBlock>(value.value()).map(|stored| stored.block)
            })
            .transpose()?;
        let metadata = transaction.open_table(META)?;
        let undo_bytes = read_u64(
            metadata
                .get("undo_bytes")?
                .context("missing journal size")?
                .value(),
        )?;
        let timestamp = indexed_tip.as_ref().map(|tip| tip.timestamp);
        let stored_anchor = metadata
            .get("anchor")?
            .map(|value| Ok::<_, anyhow::Error>(bincode::deserialize(value.value())?))
            .transpose()?;
        let anchor = if self.manifest.start_height == 0 {
            Some(Anchor {
                height: 0,
                hash: self.manifest.params().genesis(),
            })
        } else {
            stored_anchor
        };
        ensure!(
            indexed_tip.is_none() || anchor.is_some(),
            "indexed database is missing its anchor"
        );
        let undo = transaction.open_table(UNDO)?;
        let activity_enabled = crate::activity::status(&metadata)?.is_some();
        let mut database_rows = DatabaseRows {
            state: transaction.open_table(STATE)?.len()?,
            blocks: blocks.len()?,
            undo: undo.len()?,
            metadata: metadata.len()?,
            owners: if self.format == Format::Normalized || activity_enabled {
                transaction.open_table(OWNERS)?.len()?
            } else {
                0
            },
            owner_ids: if self.format == Format::Normalized || activity_enabled {
                transaction.open_table(OWNER_IDS)?.len()?
            } else {
                0
            },
            activity_events: if activity_enabled {
                transaction.open_table(crate::activity::EVENTS)?.len()?
            } else {
                0
            },
            activity_lookups: if activity_enabled {
                transaction.open_table(crate::activity::LOOKUPS)?.len()?
            } else {
                0
            },
            total: 0,
        };
        database_rows.total = database_rows.state
            + database_rows.blocks
            + database_rows.undo
            + database_rows.metadata;
        database_rows.total += database_rows.owners + database_rows.owner_ids;
        database_rows.total += database_rows.activity_events + database_rows.activity_lookups;
        let undo_start_height = undo.first()?.map(|(height, _)| height.value());
        Ok(Status {
            manifest: self.manifest.clone(),
            identity: serde_json::from_slice(
                metadata
                    .get("identity")?
                    .context("missing index identity")?
                    .value(),
            )?,
            indexed_tip,
            anchor,
            anchor_kind: if self.manifest.start_height == 0 {
                "genesis"
            } else {
                "predecessor"
            }
            .into(),
            indexed_block_timestamp: timestamp,
            indexed_block_time: timestamp.map(crate::progress::block_time),
            undo_blocks: database_rows.undo,
            undo_bytes,
            undo_start_height,
            undo_retention_blocks: self.undo_retention_blocks,
            database_bytes: std::fs::metadata(&self.path)?.len(),
            database_rows,
            storage_format: self.format.name().into(),
            activity: crate::activity::status(&metadata)?,
            initial_sync: self.initial_sync_from_metadata(&metadata)?,
        })
    }

    pub fn commit<F>(&self, block: BlockRef, apply: F) -> Result<BlockStats>
    where
        F: FnOnce(&mut State<'_>) -> Result<BlockStats>,
    {
        self.check_free_space()?;
        // Serialize cache ownership with writes. An error leaves it empty, so
        // values from an aborted transaction can never escape into the next one.
        let mut shared_cache = self
            .protocol_cache
            .lock()
            .map_err(|_| anyhow::anyhow!("protocol cache poisoned"))?;
        let limit = shared_cache.limit;
        let mut cache = std::mem::replace(&mut *shared_cache, ProtocolCache::new(limit));
        if cache
            .height
            .is_none_or(|h| h.checked_add(1) != Some(block.height))
            || cache.blocks >= 1000
        {
            cache.clear();
        }
        let mut transaction = self.db.begin_write()?;
        if !self.commit_boundary(block.height) {
            transaction.set_durability(redb::Durability::None);
        }
        transaction.set_quick_repair(true);
        let stats;
        let next_cache;
        {
            let mut blocks = transaction.open_table(BLOCKS)?;
            if let Some((_, previous)) = blocks.last()? {
                let previous: StoredBlock = bincode::deserialize(previous.value())?;
                ensure!(
                    block.height == previous.block.height + 1
                        && block.previous_hash == previous.block.hash,
                    "block does not extend the committed tip"
                );
            } else {
                ensure!(
                    block.height == self.manifest.start_height,
                    "block does not begin at the configured inscription start height"
                );
                if block.height == 0 {
                    ensure!(
                        block.hash == self.manifest.params().genesis(),
                        "unexpected genesis"
                    );
                } else {
                    let metadata = transaction.open_table(META)?;
                    let anchor = metadata.get("anchor")?.context("missing start anchor")?;
                    let anchor: Anchor = bincode::deserialize(anchor.value())?;
                    ensure!(
                        anchor.height + 1 == block.height && anchor.hash == block.previous_hash,
                        "first indexed block does not extend its anchor"
                    );
                }
            }
            let activity = crate::activity::ActivityWriter::open(&transaction)?;
            let dictionary_format = if activity.is_some() {
                Format::Normalized
            } else {
                self.format
            };
            let mut state = State {
                table: transaction.open_table(STATE)?,
                before: BTreeMap::new(),
                height: block.height,
                protocol_events: BTreeMap::new(),
                protocol_cache: RefCell::new(cache),
                pending: BTreeMap::new(),
                pending_bytes: 0,
                format: self.format,
                dictionary: Writer::open(&transaction, dictionary_format, self.manifest.params())?,
                params: self.manifest.params(),
                activity,
            };
            stats = apply(&mut state)?;
            for plugin in &self.manifest.plugin_setup {
                let parameters: serde_json::Value = serde_json::from_str(&plugin.parameters)?;
                if parameters["profile"] != crate::event_hash::PROFILE
                    && parameters["profile"] != crate::plugins::brc20::execution::PROFILE
                    && parameters["profile"] != crate::plugins::sns::PROFILE
                {
                    continue;
                }
                let stream = state.protocol_events.remove(&plugin.id).unwrap_or_default();
                let event_count = stream.records;
                let block_event_hash =
                    if parameters["profile"] == crate::plugins::brc20::execution::PROFILE {
                        stream.finish_trimmed()
                    } else {
                        stream.finish()
                    };
                let previous = if block.height == self.manifest.start_height {
                    None
                } else {
                    let key = format!("opi/{}/hash/{:010}", plugin.id, block.height - 1);
                    let previous: crate::event_hash::BlockHashes = serde_json::from_slice(
                        &state
                            .bytes(key.as_bytes())?
                            .context("missing preceding activity hash; replay required")?,
                    )?;
                    Some(previous.cumulative_event_hash)
                };
                let hashes = crate::event_hash::BlockHashes {
                    block_height: block.height,
                    block_hash: block.hash.clone(),
                    cumulative_event_hash: crate::event_hash::cumulative(
                        previous.as_deref(),
                        &block_event_hash,
                    ),
                    block_event_hash,
                    event_count,
                };
                state.put_bytes(
                    format!("opi/{}/hash/{:010}", plugin.id, block.height).as_bytes(),
                    &serde_json::to_vec(&hashes)?,
                )?;
            }
            state.flush_pending()?;
            let undo = encode_undo(state.before)?;
            let mut cache = state.protocol_cache.into_inner();
            cache.height = Some(block.height);
            cache.blocks += 1;
            next_cache = cache;
            drop(state.table);
            drop(state.dictionary);
            drop(state.activity);
            let mut journal = transaction.open_table(UNDO)?;
            journal.insert(block.height, undo.as_slice())?;
            let mut pruned_bytes = 0u64;
            if let Some(retain) = self.undo_retention_blocks {
                while journal.len()? > u64::from(retain) {
                    let (height, length) = journal
                        .first()?
                        .map(|(height, value)| (height.value(), value.value().len() as u64))
                        .context("missing oldest undo record")?;
                    journal.remove(height)?;
                    pruned_bytes = pruned_bytes
                        .checked_add(length)
                        .context("undo size overflow")?;
                }
            }
            let mut metadata = transaction.open_table(META)?;
            let previous = read_u64(
                metadata
                    .get("undo_bytes")?
                    .context("missing journal size")?
                    .value(),
            )?;
            metadata.insert(
                "undo_bytes",
                previous
                    .checked_add(undo.len() as u64)
                    .and_then(|n| n.checked_sub(pruned_bytes))
                    .context("undo accounting overflow")?
                    .to_le_bytes()
                    .as_slice(),
            )?;
            blocks.insert(
                block.height,
                bincode::serialize(&StoredBlock {
                    block,
                    stats: stats.clone(),
                })?
                .as_slice(),
            )?;
            self.checkpoint_initial_sync(&mut metadata)?;
        }
        crate::activity::tokens::checkpoint(&transaction)?;
        transaction.commit()?;
        *shared_cache = next_cache;
        Ok(stats)
    }

    pub fn rollback_tip(&self) -> Result<Option<BlockRef>> {
        let mut cache = self
            .protocol_cache
            .lock()
            .map_err(|_| anyhow::anyhow!("protocol cache poisoned"))?;
        cache.clear();
        let mut transaction = self.db.begin_write()?;
        transaction.set_quick_repair(true);
        let reverted;
        {
            let mut blocks = transaction.open_table(BLOCKS)?;
            let tip = blocks
                .last()?
                .map(|(height, value)| {
                    Ok::<_, anyhow::Error>((
                        height.value(),
                        bincode::deserialize::<StoredBlock>(value.value())?,
                    ))
                })
                .transpose()?;
            let Some((height, stored)) = tip else {
                return Ok(None);
            };
            let mut journal = transaction.open_table(UNDO)?;
            let bytes = journal
                .get(height)?
                .context("missing undo record; refusing partial recovery")?
                .value()
                .to_vec();
            let entries = decode_undo(&bytes)?;
            crate::activity::rollback(&transaction, height)?;
            let mut state = transaction.open_table(STATE)?;
            let mut dictionary = Writer::open(&transaction, self.format, self.manifest.params())?;
            for (key, previous) in entries {
                match previous {
                    Some(value) => {
                        let value =
                            dictionary.encode(self.format, self.manifest.params(), &key, &value)?;
                        state.insert(self.format.key(&key).as_ref(), value.as_slice())?;
                    }
                    None => {
                        state.remove(self.format.key(&key).as_ref())?;
                    }
                }
            }
            journal.remove(height)?;
            blocks.remove(height)?;
            let mut metadata = transaction.open_table(META)?;
            let previous = read_u64(
                metadata
                    .get("undo_bytes")?
                    .context("missing journal size")?
                    .value(),
            )?;
            metadata.insert(
                "undo_bytes",
                previous
                    .checked_sub(bytes.len() as u64)
                    .context("invalid journal accounting")?
                    .to_le_bytes()
                    .as_slice(),
            )?;
            reverted = stored.block;
        }
        crate::activity::tokens::checkpoint(&transaction)?;
        transaction.commit()?;
        Ok(Some(reverted))
    }

    /// Validate the full suffix before a reorg changes any committed state.
    pub fn ensure_rollback_to(&self, ancestor: Option<u32>) -> Result<()> {
        let transaction = self.db.begin_read()?;
        let first = transaction
            .open_table(UNDO)?
            .first()?
            .map(|(height, _)| height.value());
        let target = ancestor
            .map(|n| n.saturating_add(1))
            .unwrap_or(self.manifest.start_height);
        ensure!(
            first.is_some_and(|first| target >= first),
            "reorg exceeds retained undo window; state preserved, fresh replay required"
        );
        Ok(())
    }

    pub fn query_json(&self, key: &[u8]) -> Result<Option<serde_json::Value>> {
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(STATE)?;
        let reader = Reader::open(&transaction, self.format, self.manifest.params())?;
        table
            .get(self.format.key(key).as_ref())?
            .map(|value| {
                Ok(serde_json::from_slice(&reader.value(
                    &table,
                    key,
                    value.value(),
                )?)?)
            })
            .transpose()
    }

    pub fn query_snapshot(&self, key: &[u8]) -> Result<Snapshot> {
        let transaction = self.db.begin_read()?;
        let blocks = transaction.open_table(BLOCKS)?;
        let indexed_tip = blocks
            .last()?
            .map(|(_, value)| {
                bincode::deserialize::<StoredBlock>(value.value()).map(|stored| stored.block)
            })
            .transpose()?;
        let state = transaction.open_table(STATE)?;
        let reader = Reader::open(&transaction, self.format, self.manifest.params())?;
        let data = state
            .get(self.format.key(key).as_ref())?
            .map(|value| -> Result<_> {
                Ok(serde_json::from_slice(&reader.value(
                    &state,
                    key,
                    value.value(),
                )?)?)
            })
            .transpose()?
            .unwrap_or(serde_json::Value::Null);
        Ok(Snapshot {
            indexed_tip,
            data,
            next_cursor: None,
        })
    }

    pub fn snapshot_hash(&self) -> Result<String> {
        use bitcoin::hashes::HashEngine;
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(STATE)?;
        let reader = Reader::open(&transaction, self.format, self.manifest.params())?;
        let mut engine = sha256::Hash::engine();
        for item in table.iter()? {
            let (key, value) = item?;
            let key = self.format.logical_key(key.value())?;
            engine.input(&(key.len() as u64).to_le_bytes());
            engine.input(&key);
            let value = reader.value(&table, &key, value.value())?;
            engine.input(&(value.len() as u64).to_le_bytes());
            engine.input(&value);
        }
        Ok(sha256::Hash::from_engine(engine).to_string())
    }
}

fn decode_manifest<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let mut reader = std::io::Cursor::new(bytes);
    let value = bincode::deserialize_from(&mut reader)?;
    ensure!(
        reader.position() == bytes.len() as u64,
        "unsupported trailing database manifest fields"
    );
    Ok(value)
}

struct ReadView<'a> {
    table: &'a redb::ReadOnlyTable<&'static [u8], &'static [u8]>,
    prefix: Vec<u8>,
    format: Format,
    reader: Reader,
}
impl HashView for ReadView<'_> {
    fn scan_range(
        &self,
        start: &[u8],
        end: &[u8],
        key_len: Option<usize>,
        visit: &mut crate::state_hash::RangeVisitor<'_>,
    ) -> Result<()> {
        ensure!(start <= end, "invalid search range");
        let mut lower = self
            .format
            .key(&[self.prefix.as_slice(), start].concat())
            .into_owned();
        let upper = self
            .format
            .key(&[self.prefix.as_slice(), end].concat())
            .into_owned();
        while lower < upper {
            let mut seek = None;
            for row in self.table.range(lower.as_slice()..upper.as_slice())? {
                let (key, value) = row?;
                let key = self.format.logical_key(key.value())?;
                let relative = key
                    .strip_prefix(self.prefix.as_slice())
                    .context("search escaped namespace")?;
                if let Some(len) = key_len {
                    if relative.len() > len {
                        // Decimal keys have variable widths. Skip the entire
                        // descendant interval instead of reading longer numbers.
                        let mut next = key[..self.prefix.len() + len].to_vec();
                        next.push(0xff);
                        seek = Some(self.format.key(&next).into_owned());
                        break;
                    }
                    if relative.len() < len {
                        continue;
                    }
                }
                if !visit(
                    relative,
                    &self.reader.value(self.table, &key, value.value())?,
                )? {
                    return Ok(());
                }
            }
            match seek {
                Some(next) => {
                    ensure!(next > lower, "search cursor did not advance");
                    lower = next;
                }
                None => break,
            }
        }
        Ok(())
    }
    fn last_before(&self, prefix: &[u8], exclusive: &[u8]) -> Result<Option<Vec<u8>>> {
        let start = [self.prefix.as_slice(), prefix].concat();
        let end = [self.prefix.as_slice(), exclusive].concat();
        ensure!(start <= end, "invalid history range");
        self.table
            .range(self.format.key(&start).as_ref()..self.format.key(&end).as_ref())?
            .next_back()
            .map(|row| {
                let (key, value) = row?;
                let key = self.format.logical_key(key.value())?;
                self.reader
                    .value(self.table, &key, value.value())
                    .map(|v| v.into_owned())
            })
            .transpose()
    }
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let full = [self.prefix.as_slice(), key].concat();
        self.table
            .get(self.format.key(&full).as_ref())?
            .map(|v| {
                self.reader
                    .value(self.table, &full, v.value())
                    .map(|v| v.into_owned())
            })
            .transpose()
    }
    fn scan(&self, prefix: &[u8], visit: &mut crate::state_hash::RecordVisitor<'_>) -> Result<()> {
        let start = [self.prefix.as_slice(), prefix].concat();
        for row in self.table.range(self.format.key(&start).as_ref()..)? {
            let (key, value) = row?;
            let key = self.format.logical_key(key.value())?;
            if !key.starts_with(&start) {
                break;
            }
            visit(
                &key[self.prefix.len()..],
                &self.reader.value(self.table, &key, value.value())?,
            )?;
        }
        Ok(())
    }
    fn inscription(&self, id: &str) -> Result<crate::types::Inscription> {
        let key = crate::types::inscription_key(id);
        let value = self
            .table
            .get(self.format.key(&key).as_ref())?
            .context("missing inscription for active token reservation")?;
        Ok(bincode::deserialize(&self.reader.value(
            self.table,
            &key,
            value.value(),
        )?)?)
    }
}

pub struct State<'a> {
    table: Table<'a, &'static [u8], &'static [u8]>,
    before: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    pub(crate) height: u32,
    protocol_events: BTreeMap<String, crate::event_hash::Stream>,
    protocol_cache: RefCell<ProtocolCache>,
    pending: BTreeMap<Vec<u8>, PendingValue>,
    pending_bytes: usize,
    format: Format,
    pub(crate) dictionary: Writer<'a>,
    pub(crate) activity: Option<crate::activity::ActivityWriter<'a>>,
    params: ChainParams,
}

struct PendingValue {
    logical: Option<Vec<u8>>,
    encoded: Option<Vec<u8>>,
}

/// Normalization-decoded token records, retained for at most 1000 blocks and
/// bounded in bytes/entries. Published only after a successful transaction.
struct ProtocolCache {
    limit: usize,
    height: Option<u32>,
    blocks: u32,
    entries: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    bytes: usize,
    hits: u64,
    misses: u64,
}
impl ProtocolCache {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            height: None,
            blocks: 0,
            entries: BTreeMap::new(),
            bytes: 0,
            hits: 0,
            misses: 0,
        }
    }
    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
        self.height = None;
        self.blocks = 0;
        self.hits = 0;
        self.misses = 0;
    }
    fn accepts(&self, key: &[u8]) -> bool {
        self.limit > 0
            && [
                b"plugin/brc20/".as_slice(),
                b"plugin/ltc20/",
                b"plugin/drc20/",
                b"opi/brc20/",
                b"opi/ltc20/",
                b"opi/drc20/",
            ]
            .iter()
            .find_map(|prefix| key.strip_prefix(*prefix))
            .is_some_and(|key| {
                [
                    b"token/".as_slice(),
                    b"balance/",
                    b"transfer/",
                    b"predeploy/",
                    b"program/",
                    b"withdraw/",
                    b"original/",
                    b"event/",
                ]
                .iter()
                .any(|prefix| key.starts_with(prefix))
            })
    }
    fn get(&mut self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        if !self.accepts(key) {
            return None;
        }
        if let Some(value) = self.entries.get(key) {
            self.hits += 1;
            Some(value.clone())
        } else {
            self.misses += 1;
            None
        }
    }
    fn put(&mut self, key: &[u8], value: Option<&[u8]>) {
        if !self.accepts(key) {
            return;
        }
        if let Some(previous) = self.entries.remove(key) {
            self.bytes -= key.len() + previous.as_ref().map_or(0, Vec::len) + 128;
        }
        let bytes = key.len() + value.map_or(0, <[u8]>::len) + 128;
        if bytes > self.limit {
            return;
        }
        // Include a conservative allowance for allocation/tree overhead.
        if self.entries.len() >= self.limit / 256 || self.bytes + bytes > self.limit {
            self.entries.clear();
            self.bytes = 0;
        }
        self.entries.insert(key.to_vec(), value.map(<[u8]>::to_vec));
        self.bytes += bytes;
    }
}

impl State<'_> {
    fn raw(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(value) = self.pending.get(key) {
            return Ok(value.encoded.clone());
        }
        Ok(self
            .table
            .get(self.format.key(key).as_ref())?
            .map(|v| v.value().to_vec()))
    }
    fn flush_pending(&mut self) -> Result<()> {
        for (key, value) in std::mem::take(&mut self.pending) {
            let key = self.format.key(&key);
            match value.encoded {
                Some(value) => {
                    self.table.insert(key.as_ref(), value.as_slice())?;
                }
                None => {
                    self.table.remove(key.as_ref())?;
                }
            }
        }
        self.pending_bytes = 0;
        Ok(())
    }
    fn stage(
        &mut self,
        key: &[u8],
        logical: Option<&[u8]>,
        encoded: Option<Vec<u8>>,
    ) -> Result<()> {
        if let Some(old) = self.pending.remove(key) {
            self.pending_bytes -= key.len()
                + old.logical.as_ref().map_or(0, Vec::len)
                + old.encoded.as_ref().map_or(0, Vec::len)
                + 128;
        }
        self.pending_bytes +=
            key.len() + logical.map_or(0, <[u8]>::len) + encoded.as_ref().map_or(0, Vec::len) + 128;
        self.pending.insert(
            key.to_vec(),
            PendingValue {
                logical: logical.map(<[u8]>::to_vec),
                encoded,
            },
        );
        // Bound memory even for unusually large blocks; subsequent writes can
        // continue to coalesce after this partial flush.
        if self.pending_bytes >= 16 * 1024 * 1024 {
            self.flush_pending()?;
        }
        Ok(())
    }
    /// Hits/misses for the bounded decoded-token cache, not all database IO.
    pub fn protocol_cache_stats(&self) -> (u64, u64, usize) {
        let cache = self.protocol_cache.borrow();
        (cache.hits, cache.misses, cache.bytes)
    }
    pub fn logical_keys(&self, prefix: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut keys = Vec::new();
        for row in self.table.range(self.format.key(prefix).as_ref()..)? {
            let (key, _) = row?;
            let key = self.format.logical_key(key.value())?;
            if !key.starts_with(prefix) {
                break;
            }
            keys.push(key.into_owned());
        }
        let mut keys: std::collections::BTreeSet<_> = keys.into_iter().collect();
        for (key, value) in self.pending.range(prefix.to_vec()..) {
            if !key.starts_with(prefix) {
                break;
            }
            if value.logical.is_some() {
                keys.insert(key.clone());
            } else {
                keys.remove(key);
            }
        }
        Ok(keys.into_iter().collect())
    }
    pub(crate) fn coin(&self, key: &[u8]) -> Result<Option<crate::types::Coin>> {
        self.raw(key)?
            .map(|value| self.format.coin(key, &value))
            .transpose()
    }
    pub(crate) fn latest_protocol_event_index(&self, plugin: &str) -> Result<u64> {
        self.protocol_events
            .get(plugin)
            .and_then(|stream| stream.records.checked_sub(1))
            .context("token history has no preceding protocol event")
    }
    pub fn protocol_event(
        &mut self,
        plugin: &str,
        row: &str,
        data: serde_json::Value,
    ) -> Result<()> {
        let stream = self.protocol_events.entry(plugin.into()).or_default();
        let index = stream.records;
        stream.push(row.as_bytes());
        let value = serde_json::to_vec(&data)?;
        self.put_bytes(
            format!("opi/{plugin}/activity/{:010}/{index:010}", self.height).as_bytes(),
            &value,
        )?;
        if let Some(id) = data["inscription_id"].as_str() {
            self.put_bytes(
                format!("opi/{plugin}/event/{id}/{:010}/{index:010}", self.height).as_bytes(),
                &value,
            )?;
        }
        Ok(())
    }
    pub fn bytes(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(value) = self.protocol_cache.borrow_mut().get(key) {
            return Ok(value);
        }
        if let Some(value) = self.pending.get(key) {
            return Ok(value.logical.clone());
        }
        let value = self
            .raw(key)?
            .map(|value| {
                normalized::decode(
                    self.format,
                    self.params,
                    key,
                    &value,
                    &mut |id| self.dictionary.owner(id),
                    &mut |target| self.raw(target),
                )
                .map(|v| v.into_owned())
            })
            .transpose()?;
        self.protocol_cache.borrow_mut().put(key, value.as_deref());
        Ok(value)
    }
    pub fn get<T: DeserializeOwned>(&self, key: &[u8]) -> Result<Option<T>> {
        self.bytes(key)?
            .map(|value| Ok(bincode::deserialize(&value)?))
            .transpose()
    }
    pub fn put<T: Serialize>(&mut self, key: &[u8], value: &T) -> Result<()> {
        self.put_bytes(key, &bincode::serialize(value)?)
    }
    pub fn put_bytes(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.remember(key)?;
        let logical_value = value;
        let alias = if self.format == Format::Normalized {
            if let Some(target) = normalized::alias_target(key, value) {
                if self.bytes(&target)?.as_deref() == Some(value) {
                    Some(normalized::alias(key, &target)?)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let value = if let Some(v) = alias {
            v
        } else {
            self.dictionary
                .encode(self.format, self.params, key, value)?
        };
        let stored_bytes = value.len();
        self.stage(key, Some(logical_value), Some(value))?;
        self.protocol_cache
            .borrow_mut()
            .put(key, Some(logical_value));
        log::debug!(
            "Block {}: staged put key={:?} stored_bytes={}",
            self.height,
            std::str::from_utf8(key)
                .map(std::borrow::Cow::Borrowed)
                .unwrap_or_else(|_| std::borrow::Cow::Owned(hex::encode(key))),
            stored_bytes
        );
        Ok(())
    }
    pub fn remove(&mut self, key: &[u8]) -> Result<()> {
        self.remember(key)?;
        self.stage(key, None, None)?;
        self.protocol_cache.borrow_mut().put(key, None);
        log::debug!(
            "Block {}: staged remove key={:?}",
            self.height,
            std::str::from_utf8(key)
                .map(std::borrow::Cow::Borrowed)
                .unwrap_or_else(|_| std::borrow::Cow::Owned(hex::encode(key)))
        );
        Ok(())
    }
    fn remember(&mut self, key: &[u8]) -> Result<()> {
        if !self.before.contains_key(key) {
            let previous = self.bytes(key)?;
            self.before.insert(key.to_vec(), previous);
        }
        Ok(())
    }
}

pub(crate) type BeforeImages = BTreeMap<Vec<u8>, Option<Vec<u8>>>;
pub(crate) fn encode_undo(entries: BeforeImages) -> Result<Vec<u8>> {
    let data = bincode::serialize(&entries)?;
    ensure!(
        data.len() <= 256 * 1024 * 1024,
        "block undo record exceeds 256 MiB; refusing an unrecoverable commit"
    );
    let mut result = sha256::Hash::hash(&data).to_byte_array().to_vec();
    result.extend(zstd::stream::encode_all(data.as_slice(), 3)?);
    Ok(result)
}
pub(crate) fn decode_undo(bytes: &[u8]) -> Result<BeforeImages> {
    ensure!(bytes.len() > 32, "truncated undo record");
    let mut data = Vec::new();
    zstd::stream::read::Decoder::new(&bytes[32..])?
        .take(256 * 1024 * 1024 + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() <= 256 * 1024 * 1024,
        "undo record exceeds size limit"
    );
    ensure!(
        sha256::Hash::hash(&data).as_byte_array().as_slice() == &bytes[..32],
        "undo checksum mismatch"
    );
    Ok(bincode::deserialize(&data)?)
}
fn read_u64(bytes: &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(
        bytes.try_into().context("invalid u64 metadata")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn corrupt_or_truncated_undo_is_rejected() {
        let mut entries = BeforeImages::new();
        entries.insert(b"key".to_vec(), Some(b"previous".to_vec()));
        let bytes = encode_undo(entries.clone()).unwrap();
        assert_eq!(decode_undo(&bytes).unwrap(), entries);
        assert!(decode_undo(&bytes[..20]).is_err());
        let mut corrupted = bytes;
        corrupted[0] ^= 1;
        assert!(decode_undo(&corrupted).is_err());
    }
}
