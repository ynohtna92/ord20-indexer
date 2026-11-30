//! Offline, copy-and-verify migration. The source is never replaced or deleted here.
use crate::{
    normalized::{self, Reader, Writer, OWNERS, OWNER_IDS},
    storage_codec::Format,
    store::{Manifest, Store, BLOCKS, META, STATE, UNDO},
};
use anyhow::{ensure, Context, Result};
use bitcoin::hashes::{sha256, Hash, HashEngine};
use redb::{Database, ReadableTable, ReadableTableMetadata, TableHandle};
use serde::Serialize;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::OpenOptions,
    ops::Bound,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex,
    },
    time::Instant,
};

const BATCH_BYTES: usize = 32 * 1024 * 1024;
const BATCH_ROWS: usize = 100_000;

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct TableDigest {
    pub rows: u64,
    pub logical_bytes: u64,
    pub sha256: String,
}
#[derive(Serialize)]
pub struct MigrationReport {
    pub source_bytes: u64,
    pub destination_bytes: u64,
    pub storage_format: String,
    pub tables: BTreeMap<String, TableDigest>,
    pub checkpoint: Option<crate::types::BlockRef>,
    pub state_groups: BTreeMap<String, GroupSize>,
    pub owner_rows: u64,
    pub owner_payload_bytes: u64,
}
#[derive(Default, Serialize)]
pub struct GroupSize {
    pub rows: u64,
    pub key_bytes: u64,
    pub logical_value_bytes: u64,
    pub previous_value_bytes: u64,
    pub packed_value_bytes: u64,
    pub largest_logical_value: u64,
}
fn group(key: &[u8]) -> &[u8] {
    if key.len() == 37 && key.first() == Some(&b'u') {
        return b"engine/coins";
    }
    let parts = if key.starts_with(b"opi/") || key.starts_with(b"plugin/") {
        3
    } else {
        1
    };
    let end = key
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .nth(parts - 1)
        .map(|(i, _)| i)
        .unwrap_or(key.len());
    &key[..end]
}
#[derive(Default)]
struct Digest {
    engine: Option<sha256::HashEngine>,
    rows: u64,
    bytes: u64,
}

type Batch = Vec<(Vec<u8>, Vec<u8>)>;
type KeyRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);

fn split_ranges(
    table: &redb::ReadOnlyTable<&[u8], &[u8]>,
    range: KeyRange,
    depth: usize,
    out: &mut Vec<KeyRange>,
) -> Result<()> {
    let bounds = (
        range.0.as_ref().map(Vec::as_slice),
        range.1.as_ref().map(Vec::as_slice),
    );
    let mut rows = table.range::<&[u8]>(bounds)?;
    let Some(first) = rows.next().transpose()? else {
        return Ok(());
    };
    let a = first.0.value();
    let Some(last) = rows.next_back().transpose()? else {
        out.push(range);
        return Ok(());
    };
    let b = last.0.value();
    if depth == 0 {
        out.push(range);
        return Ok(());
    }
    let common = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let mut pivot = a[..common].to_vec();
    if common == a.len() {
        pivot.push(b[common] / 2);
    } else {
        let lo = a[common];
        let hi = b[common];
        pivot.push(if hi - lo == 1 { hi } else { lo + (hi - lo) / 2 });
    }
    ensure!(
        pivot.as_slice() > a && pivot.as_slice() <= b,
        "invalid migration key partition"
    );
    split_ranges(
        table,
        (range.0, Bound::Excluded(pivot.clone())),
        depth - 1,
        out,
    )?;
    split_ranges(table, (Bound::Included(pivot), range.1), depth - 1, out)?;
    Ok(())
}

/// Parallel reads with bounded queues, consumed in lexical order. No secondary
/// database owner or lock bypass is involved; all readers share this Database.
pub fn scan_state(
    read: &redb::ReadTransaction,
    visit: impl FnMut(Batch) -> Result<()>,
) -> Result<()> {
    scan_state_inner(read, visit, || {})
}

fn scan_state_inner(
    read: &redb::ReadTransaction,
    mut visit: impl FnMut(Batch) -> Result<()>,
    partition_started: impl Fn() + Sync,
) -> Result<()> {
    let table = read.open_table(STATE)?;
    // Fine partitions keep a dense protocol/height prefix from serializing
    // otherwise independent disk reads. Only eight partitions run at once.
    let mut ranges = Vec::new();
    split_ranges(
        &table,
        (Bound::Unbounded, Bound::Unbounded),
        12,
        &mut ranges,
    )?;
    let mut receivers = Vec::new();
    let mut jobs = VecDeque::new();
    for range in ranges {
        let (tx, rx) = mpsc::sync_channel(1);
        jobs.push_back((range, tx));
        receivers.push(rx);
    }
    let jobs = Mutex::new(jobs);
    let canceled = AtomicBool::new(false);
    let width = std::thread::available_parallelism()?.get().clamp(1, 8);
    // A ticket covers the entire partition until the ordered consumer drains
    // it, including completed partitions. Per-channel capacity alone is not a
    // global bound: workers could otherwise queue every small partition.
    let (tickets, ticket_receiver) = mpsc::sync_channel(width);
    for _ in 0..width {
        tickets.send(())?;
    }
    let ticket_receiver = Mutex::new(ticket_receiver);
    std::thread::scope(|scope| -> Result<()> {
        let mut workers = Vec::new();
        for _ in 0..width {
            workers.push(scope.spawn(|| -> Result<()> {
                while !canceled.load(Ordering::Relaxed) {
                    if ticket_receiver.lock().unwrap().recv().is_err()
                        || canceled.load(Ordering::Relaxed)
                    {
                        break;
                    }
                    let Some((range, tx)) = jobs.lock().unwrap().pop_front() else {
                        break;
                    };
                    partition_started();
                    let outcome =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                            let table = read.open_table(STATE)?;
                            let bounds = (
                                range.0.as_ref().map(Vec::as_slice),
                                range.1.as_ref().map(Vec::as_slice),
                            );
                            let mut rows = table.range::<&[u8]>(bounds)?;
                            loop {
                                let mut batch = Batch::new();
                                let mut bytes = 0;
                                while batch.len() < BATCH_ROWS
                                    && bytes < BATCH_BYTES
                                    && !canceled.load(Ordering::Relaxed)
                                {
                                    let Some(row) = rows.next() else { break };
                                    let (key, value) = row?;
                                    bytes += key.value().len() + value.value().len();
                                    batch.push((key.value().to_vec(), value.value().to_vec()));
                                }
                                if batch.is_empty() || tx.send(Ok(batch)).is_err() {
                                    break;
                                }
                            }
                            Ok(())
                        }));
                    let error = match outcome {
                        Ok(Ok(())) => None,
                        Ok(Err(error)) => Some(error),
                        Err(_) => Some(anyhow::anyhow!("storage reader panicked")),
                    };
                    if let Some(error) = error {
                        let _ = tx.send(Err(error));
                        break;
                    }
                }
                Ok(())
            }));
        }
        let result = (|| -> Result<()> {
            for receiver in receivers {
                for batch in receiver {
                    visit(batch?)?;
                }
                tickets.send(())?;
            }
            Ok(())
        })();
        canceled.store(true, Ordering::Relaxed);
        drop(tickets);
        for worker in workers {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("storage reader panicked"))??;
        }
        result
    })
}
impl Digest {
    fn row(&mut self, key: &[u8], value: &[u8]) {
        let engine = self.engine.get_or_insert_with(sha256::Hash::engine);
        engine.input(&(key.len() as u64).to_le_bytes());
        engine.input(key);
        engine.input(&(value.len() as u64).to_le_bytes());
        engine.input(value);
        self.rows += 1;
        self.bytes += (key.len() + value.len()) as u64;
    }
    fn finish(self) -> TableDigest {
        TableDigest {
            rows: self.rows,
            logical_bytes: self.bytes,
            sha256: sha256::Hash::from_engine(self.engine.unwrap_or_else(sha256::Hash::engine))
                .to_string(),
        }
    }
}

pub fn migrate(source: &Store, destination: &Path, cache_mib: u32) -> Result<MigrationReport> {
    migrate_cancelable(source, destination, cache_mib, &AtomicBool::new(false))
}

pub fn migrate_cancelable(
    source: &Store,
    destination: &Path,
    cache_mib: u32,
    cancel: &AtomicBool,
) -> Result<MigrationReport> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "storage migration cancelled"
    );
    ensure!(
        (16..=65536).contains(&cache_mib),
        "database cache must be 16..65536 MiB"
    );
    let source_status = source.status()?;
    let read = source.db.begin_read()?;
    let checkpoint = read
        .open_table(BLOCKS)?
        .last()?
        .map(|(_, v)| bincode::deserialize::<crate::store::StoredBlock>(v.value()).map(|b| b.block))
        .transpose()?;
    let names = read
        .list_tables()?
        .map(|t| t.name().to_string())
        .collect::<std::collections::BTreeSet<_>>();
    let mut expected_names: std::collections::BTreeSet<String> =
        ["state", "blocks", "undo", "metadata"]
            .into_iter()
            .map(String::from)
            .collect();
    if source.format == Format::Normalized {
        expected_names.extend(["owners".to_string(), "owner_ids".to_string()]);
    }
    ensure!(
        names == expected_names,
        "unknown tables; refusing an incomplete migration"
    );
    ensure!(
        read.list_multimap_tables()?.next().is_none(),
        "unknown multimap tables"
    );
    // create_new prevents overwriting the source, a previous output or a symlink.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(destination)
        .context("migration requires a new output file")?;
    let mut builder = Database::builder();
    builder.set_cache_size(usize::try_from(u64::from(cache_mib) * 1024 * 1024)?);
    let mut output = builder.create_file(file)?;
    let started = Instant::now();
    let write = output.begin_write()?;
    write
        .open_table(META)?
        .insert("storage_migration_incomplete", b"1".as_slice())?;
    write.commit()?;
    let mut expected = BTreeMap::new();
    let mut digest = Digest::default();
    let mut state_groups: BTreeMap<Vec<u8>, GroupSize> = BTreeMap::new();
    let input = read.open_table(STATE)?;
    let source_reader = Reader::open(&read, source.format, source.manifest.params())?;
    let total = input.len()?;
    scan_state(&read, |mut batch| {
        ensure!(
            !cancel.load(Ordering::Relaxed),
            "storage migration cancelled"
        );
        let mut sizes = Vec::with_capacity(batch.len());
        for (key, value) in &mut batch {
            let previous_len = value.len();
            *key = source.format.logical_key(key)?.into_owned();
            let logical = source_reader.value(&input, key, value)?;
            sizes.push((previous_len, logical.len()));
            digest.row(key, &logical);
            *value = logical.into_owned();
        }
        let prepared: Vec<_> = batch
            .iter()
            .map(|(k, v)| normalized::prepare(k, v))
            .collect();
        let mut scripts = std::collections::BTreeSet::new();
        for json in prepared.iter().flatten() {
            normalized::scripts(json, &mut scripts);
        }
        let write = output.begin_write()?;
        let mut dictionary = Writer::open(&write, Format::Normalized, source.manifest.params())?;
        let mut owner_ids = BTreeMap::new();
        for script in scripts {
            let id = dictionary.intern(&script)?;
            owner_ids.insert(script, id);
        }
        let owners: BTreeMap<_, _> = owner_ids
            .values()
            .map(|id| Ok((*id, dictionary.owner(*id)?)))
            .collect::<Result<_>>()?;
        let workers = std::thread::available_parallelism()?.get().min(6);
        let chunk = batch.len().div_ceil(workers).max(1);
        std::thread::scope(|scope| -> Result<()> {
            let jobs: Vec<_> = batch
                .chunks_mut(chunk)
                .zip(prepared.chunks(chunk))
                .map(|(part, prepared)| {
                    let owner_ids = &owner_ids;
                    let owners = &owners;
                    let input = &input;
                    let source_reader = &source_reader;
                    scope.spawn(move || -> Result<()> {
                        for ((key, value), json) in part.iter_mut().zip(prepared) {
                            // Aliases are verified against the complete destination
                            // snapshot below, including forward registration links.
                            let target = normalized::alias_target(key, value);
                            let matched = if let Some(target) = target.as_ref() {
                                input
                                    .get(source.format.key(target).as_ref())?
                                    .map(|v| {
                                        source_reader
                                            .value(input, target, v.value())
                                            .map(|v| v.as_ref() == value.as_slice())
                                    })
                                    .transpose()?
                                    .unwrap_or(false)
                            } else {
                                false
                            };
                            let encoded = if matched {
                                normalized::alias(key, target.as_ref().unwrap())?
                            } else if let Some(json) = json {
                                normalized::encode_json(
                                    key,
                                    value,
                                    json,
                                    source.manifest.params(),
                                    &mut |s| {
                                        let id =
                                            *owner_ids.get(s).context("missing prepared owner")?;
                                        Ok((id, owners[&id].address.clone()))
                                    },
                                )?
                            } else {
                                Format::Packed.encode(key, value)?.into_owned()
                            };
                            if !matched {
                                let logical = normalized::decode(
                                    Format::Normalized,
                                    source.manifest.params(),
                                    key,
                                    &encoded,
                                    &mut |id| {
                                        Ok(owners
                                            .get(&id)
                                            .context("missing prepared owner ID")?
                                            .clone())
                                    },
                                    &mut |_| Ok(None),
                                )?;
                                ensure!(
                                    logical.as_ref() == value.as_slice(),
                                    "value codec failed roundtrip verification"
                                );
                            }
                            *value = encoded;
                        }
                        Ok(())
                    })
                })
                .collect();
            for job in jobs {
                job.join()
                    .map_err(|_| anyhow::anyhow!("storage encoder panicked"))??;
            }
            Ok(())
        })?;
        {
            let mut table = write.open_table(STATE)?;
            for ((key, value), (previous, logical)) in batch.iter().zip(sizes) {
                table.insert(Format::Normalized.key(key).as_ref(), value.as_slice())?;
                let name = group(key);
                if !state_groups.contains_key(name) {
                    state_groups.insert(name.to_vec(), GroupSize::default());
                }
                let stats = state_groups.get_mut(name).expect("inserted storage group");
                stats.rows += 1;
                stats.key_bytes += key.len() as u64;
                stats.logical_value_bytes += logical as u64;
                stats.previous_value_bytes += previous as u64;
                stats.packed_value_bytes += value.len() as u64;
                stats.largest_logical_value = stats.largest_logical_value.max(logical as u64);
            }
        }
        drop(dictionary);
        write.commit()?;
        eprintln!(
            "Storage migration: state {}/{total} rows ({:.1}%), {:.0}s",
            digest.rows,
            100. * digest.rows as f64 / total.max(1) as f64,
            started.elapsed().as_secs_f64()
        );
        Ok(())
    })?;
    // Empty indexes still need the state table.
    let write = output.begin_write()?;
    write.open_table(STATE)?;
    write.open_table(OWNERS)?;
    write.open_table(OWNER_IDS)?;
    write.commit()?;
    ensure!(digest.rows == total, "source state scan omitted records");
    expected.insert("state".into(), digest.finish());
    for definition in [BLOCKS, UNDO] {
        let input = read.open_table(definition)?;
        let mut rows = input.iter()?;
        let mut digest = Digest::default();
        loop {
            ensure!(
                !cancel.load(Ordering::Relaxed),
                "storage migration cancelled"
            );
            let write = output.begin_write()?;
            let mut bytes = 0;
            let mut count = 0;
            {
                let mut table = write.open_table(definition)?;
                while count < BATCH_ROWS && bytes < BATCH_BYTES {
                    let Some(row) = rows.next() else { break };
                    let (key, value) = row?;
                    digest.row(&key.value().to_be_bytes(), value.value());
                    table.insert(key.value(), value.value())?;
                    count += 1;
                    bytes += value.value().len() + 4;
                }
            }
            write.commit()?;
            if count == 0 {
                break;
            }
            eprintln!(
                "Storage migration: {} {}/{} rows",
                definition.name(),
                digest.rows,
                input.len()?
            );
        }
        expected.insert(definition.name().into(), digest.finish());
    }
    {
        let write = output.begin_write()?;
        let mut meta = write.open_table(META)?;
        for row in read.open_table(META)?.iter()? {
            let (key, value) = row?;
            if matches!(
                key.value(),
                "storage_format" | "storage_migration_incomplete" | "normalization_dictionary"
            ) {
                continue;
            }
            if key.value() == "manifest" {
                let mut manifest: Manifest = bincode::deserialize(value.value())?;
                manifest.schema = 6;
                meta.insert("manifest", bincode::serialize(&manifest)?.as_slice())?;
            } else {
                meta.insert(key.value(), value.value())?;
            }
        }
        meta.insert("storage_format", Format::Normalized.name().as_bytes())?;
        meta.insert(
            "normalization_dictionary",
            normalized::fingerprint().as_bytes(),
        )?;
        drop(meta);
        write.commit()?;
    }
    expected.insert("metadata".into(), metadata_digest(&read)?);
    eprintln!("Storage migration: verifying every destination record");
    let (owner_rows, owner_payload_bytes);
    {
        let verify = output.begin_read()?;
        let input = verify.open_table(STATE)?;
        let reader = Reader::open(&verify, Format::Normalized, source.manifest.params())?;
        let mut digest = Digest::default();
        scan_state(&verify, |batch| {
            ensure!(
                !cancel.load(Ordering::Relaxed),
                "storage migration cancelled"
            );
            for (key, value) in batch {
                let key = Format::Normalized.logical_key(&key)?;
                digest.row(&key, &reader.value(&input, &key, &value)?);
            }
            eprintln!("Storage verification: {}/{total} state rows", digest.rows);
            Ok(())
        })?;
        ensure!(
            digest.finish() == expected["state"],
            "state migration digest mismatch"
        );
        for definition in [BLOCKS, UNDO] {
            let mut digest = Digest::default();
            for row in verify.open_table(definition)?.iter()? {
                let (key, value) = row?;
                digest.row(&key.value().to_be_bytes(), value.value());
            }
            ensure!(
                digest.finish() == expected[definition.name()],
                "{} migration digest mismatch",
                definition.name()
            );
        }
        ensure!(
            metadata_digest(&verify)? == expected["metadata"],
            "metadata migration digest mismatch"
        );
        let owners = verify.open_table(OWNERS)?;
        let ids = verify.open_table(OWNER_IDS)?;
        ensure!(
            owners.len()? == ids.len()?,
            "owner dictionary count mismatch"
        );
        let mut bytes = 0u64;
        for row in owners.iter()? {
            let (id, record) = row?;
            let owner = normalized::OwnerRecord::parse(record.value())?;
            ensure!(
                ids.get(owner.script.as_slice())?
                    .is_some_and(|x| x.value() == id.value()),
                "owner dictionary reverse lookup mismatch"
            );
            bytes += 16 + record.value().len() as u64 + owner.script.len() as u64;
        }
        owner_rows = owners.len()?;
        owner_payload_bytes = bytes;
    }
    // Repack reusable pages after the streaming copy, without changing rows.
    eprintln!("Storage migration: compacting verified output");
    output.compact()?;
    let mut write = output.begin_write()?;
    write.set_quick_repair(true);
    write
        .open_table(META)?
        .remove("storage_migration_incomplete")?;
    write.commit()?;
    drop(output);
    let destination_bytes = std::fs::metadata(destination)?.len();
    Ok(MigrationReport {
        source_bytes: source_status.database_bytes,
        destination_bytes,
        storage_format: Format::Normalized.name().into(),
        tables: expected,
        checkpoint,
        state_groups: state_groups
            .into_iter()
            .map(|(key, value)| (String::from_utf8_lossy(&key).into_owned(), value))
            .collect(),
        owner_rows,
        owner_payload_bytes,
    })
}

fn metadata_digest(read: &redb::ReadTransaction) -> Result<TableDigest> {
    let mut digest = Digest::default();
    for row in read.open_table(META)?.iter()? {
        let (key, value) = row?;
        if matches!(
            key.value(),
            "storage_format" | "storage_migration_incomplete" | "normalization_dictionary"
        ) {
            continue;
        }
        if key.value() == "manifest" {
            let mut manifest: Manifest = bincode::deserialize(value.value())?;
            if manifest.schema == 5 || manifest.schema == 6 {
                manifest.schema = 4;
            }
            digest.row(key.value().as_bytes(), &bincode::serialize(&manifest)?);
        } else {
            digest.row(key.value().as_bytes(), value.value());
        }
    }
    Ok(digest.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    #[test]
    fn completed_partitions_cannot_run_ahead_of_a_paused_consumer() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::create(directory.path().join("window.redb")).unwrap();
        let write = db.begin_write().unwrap();
        {
            let mut table = write.open_table(STATE).unwrap();
            for n in 0u32..10_000 {
                table
                    .insert(n.to_be_bytes().as_slice(), b"value".as_slice())
                    .unwrap();
            }
        }
        write.commit().unwrap();
        let read = db.begin_read().unwrap();
        let started = AtomicUsize::new(0);
        let width = std::thread::available_parallelism()
            .unwrap()
            .get()
            .clamp(1, 8);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (continue_tx, continue_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let read = &read;
            let started = &started;
            let worker = scope.spawn(move || {
                let mut first = true;
                scan_state_inner(
                    read,
                    |_| {
                        if first {
                            first = false;
                            ready_tx.send(())?;
                            continue_rx.recv()?;
                        }
                        Ok(())
                    },
                    || {
                        started.fetch_add(1, Ordering::Relaxed);
                    },
                )
                .unwrap();
            });
            ready_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            let count = started.load(Ordering::Relaxed);
            continue_tx.send(()).unwrap();
            worker.join().unwrap();
            assert!(
                count <= width,
                "{count} partitions queued with only {width} global tickets"
            );
        });
    }
}
