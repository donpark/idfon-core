//! `blob.forget`: the person deleted a file's message (or unsent it), so the
//! daemon's copies go too. Nothing else deletes a blob: a sent one may still
//! be on its way to someone, and an agent or the CLI never says it is done
//! with one it fetched.
//!
//! What is to go is marked first, one empty file per blob in the store's
//! `forget/` folder, so a kill leaves nothing behind: the next time that
//! store closes or opens, it goes on. iroh-blobs deletes a blob only through
//! its garbage collector, which a store has from the start or not at all and
//! which takes everything untagged with it. So a purge opens the store on
//! its own, with a collector told to keep every blob but the marked ones.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use futures_util::StreamExt;
use iroh_blobs::{
    api::proto::BlobStatus,
    store::{
        fs::{options::Options, FsStore},
        GcConfig, ProtectOutcome,
    },
    ticket::BlobTicket,
    Hash,
};

use super::{fetch_stores, fetching, providers_with, runtime, served_tag, verified};

const MARKS: &str = "forget";

/// How long a purge may hold a store (and the fetches waiting for it). What
/// is left then stays marked.
const PURGE_LIMIT: Duration = Duration::from_secs(10);

/// How long it may take to close the store after that.
const CLOSE_LIMIT: Duration = Duration::from_secs(5);

fn mark(root: &Path, hash: Hash) -> std::io::Result<()> {
    std::fs::create_dir_all(root.join(MARKS))?;
    std::fs::write(root.join(MARKS).join(hash.to_string()), [])
}

/// The blob is wanted again (a new fetch or put of it).
pub(super) fn unmark(root: &Path, hash: Hash) {
    let _ = std::fs::remove_file(root.join(MARKS).join(hash.to_string()));
}

fn marked(root: &Path) -> HashSet<Hash> {
    std::fs::read_dir(root.join(MARKS))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect()
}

/// Deletes the marked blobs from the store in `root`, which nobody has open:
/// the caller holds the lock its opens go through. A tagged blob (still
/// served) stays, and its mark goes; so does every blob without a mark.
pub(super) async fn purge(root: &Path) {
    purge_within(root, PURGE_LIMIT).await;
}

async fn purge_within(root: &Path, limit: Duration) {
    let mut marks = marked(root);
    {
        let fetching = fetching();
        marks.retain(|hash| !fetching.contains_key(hash));
    }
    if marks.is_empty() {
        return;
    }
    let done = if root.join("blobs.db").exists() {
        purge_store(root, &marks, limit).await
    } else {
        Ok(())
    };
    match done {
        Ok(()) => {
            tracing::info!(target: "idfon.blob", count = marks.len(), "forgotten blobs deleted");
            marks.iter().for_each(|hash| unmark(root, *hash));
        }
        Err(error) => {
            tracing::warn!(target: "idfon.blob", count = marks.len(), error = %error, "forgotten blobs not deleted yet; they stay marked");
        }
    }
}

/// Within `limit`, and the store is closed either way: the caller opens it
/// next, which fails on one that was only dropped (it closes in the
/// background).
async fn purge_store(root: &Path, marks: &HashSet<Hash>, limit: Duration) -> anyhow::Result<()> {
    // What a collection keeps; nothing is collected before it is known.
    let keep: Arc<OnceLock<HashSet<Hash>>> = Arc::default();
    let mut options = Options::new(root);
    options.gc = Some(GcConfig {
        interval: Duration::from_millis(20),
        add_protected: Some(Arc::new({
            let keep = Arc::clone(&keep);
            move |live| {
                let keep = keep.get().cloned();
                Box::pin(async move {
                    match keep {
                        Some(keep) => {
                            live.extend(keep);
                            ProtectOutcome::Continue
                        }
                        None => ProtectOutcome::Abort,
                    }
                })
            }
        })),
    });
    let store = FsStore::load_with_opts(root.join("blobs.db"), options).await?;
    let purged = tokio::time::timeout(limit, async {
        let mut tagged = HashSet::new();
        let mut tags = store.tags().list().await?;
        while let Some(tag) = tags.next().await {
            tagged.insert(tag?.hash);
        }
        let all = store.blobs().list().hashes().await?;
        // The empty blob is in every store and never deleted.
        let gone: Vec<Hash> = marks
            .iter()
            .copied()
            .filter(|hash| !tagged.contains(hash) && *hash != Hash::EMPTY)
            .collect();
        let _ = keep.set(all.into_iter().filter(|hash| !gone.contains(hash)).collect());
        for hash in gone {
            while !matches!(store.blobs().status(hash).await?, BlobStatus::NotFound) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        store.sync_db().await?;
        anyhow::Ok(())
    })
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")));
    tokio::time::timeout(CLOSE_LIMIT, async {
        store.wait_idle().await.ok();
        store.shutdown().await
    })
    .await??;
    purged
}

/// Forgets the downloaded copies of `hash` under the fetch root: the cache
/// file now, the store's copy now or, while a fetch has the store open, when
/// it closes. False, with nothing touched, while that blob itself is being
/// fetched.
async fn forget_fetched(root: &Path, hash: Hash) -> anyhow::Result<bool> {
    if fetching().contains_key(&hash) {
        return Ok(false);
    }
    let file = root.join(format!("{hash}.blob"));
    if root.exists() {
        mark(root, hash)?;
        match std::fs::remove_file(&file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => verified().remove(&file),
        };
    }
    Ok(true)
}

/// Stops serving `ticket`'s blob on the endpoint the ticket names, at once.
/// Its bytes go when the store next opens (it stays open while the daemon
/// runs), unless another endpoint of ours still serves them by then.
async fn forget_served(root: &Path, ticket: &BlobTicket) -> anyhow::Result<()> {
    let providers = providers_with(root).await?;
    let store = &providers.get(root).expect("provider just set").store;
    store.tags().delete(served_tag(ticket.addr().id, ticket.hash())).await?;
    // A blob put again before then is tagged again, and stays.
    mark(root, ticket.hash())?;
    store.sync_db().await?;
    Ok(())
}

/// Forgets each ticket's blob: the downloaded copies, and with `sent` the one
/// we serve. Returns how many went; one being fetched right now stays.
async fn forget(tickets: Vec<BlobTicket>, fetched: PathBuf, served: Option<PathBuf>) -> anyhow::Result<usize> {
    let mut forgotten = 0;
    for ticket in &tickets {
        if !forget_fetched(&fetched, ticket.hash()).await? {
            continue;
        }
        if let Some(served) = &served {
            forget_served(served, ticket).await?;
        }
        forgotten += 1;
    }
    // Held while it runs, so no fetch opens the store meanwhile.
    let stores = fetch_stores().lock().await;
    if !stores.contains_key(&fetched) {
        purge(&fetched).await;
    }
    Ok(forgotten)
}

/// [`forget`] from the daemon's own threads.
pub fn run_forget(tickets: Vec<BlobTicket>, fetched: PathBuf, served: Option<PathBuf>) -> anyhow::Result<usize> {
    std::thread::spawn(move || runtime().block_on(forget(tickets, fetched, served)))
        .join()
        .map_err(|_| anyhow::anyhow!("blob worker panicked"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob::{fetch, fetch_progress, put, run_put, FetchProgress, FetchingGuard, PROVIDERS};
    use idfon_core::transport::IrohTransport;

    fn no_relay() {
        idfon_core::relay::test_without_relay();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("idfon-blob-forget-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The apps tell whether another message shows the same file by the
    /// hash, which they read off the end of the ticket (idfon-ios
    /// `BlobHash`): two tickets for one file differ in their addresses.
    #[test]
    fn a_ticket_ends_with_its_hash() {
        let id = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let hash = Hash::new(b"a file");
        let plain = BlobTicket::new(iroh::EndpointAddr::new(id), hash, iroh_blobs::BlobFormat::Raw).to_string();
        let addr = iroh::EndpointAddr::new(id).with_ip_addr(([127, 0, 0, 1], 9).into());
        for ticket in [
            &plain,
            &BlobTicket::new(addr, hash, iroh_blobs::BlobFormat::Raw).to_string(),
        ] {
            // Base32 (RFC 4648, lowercase, unpadded).
            let (mut bytes, mut buffer, mut bits) = (Vec::new(), 0u32, 0);
            for letter in ticket.strip_prefix("blob").unwrap().bytes() {
                let value = b"abcdefghijklmnopqrstuvwxyz234567".iter().position(|b| *b == letter);
                buffer = (buffer << 5) | value.unwrap() as u32;
                bits += 5;
                if bits >= 8 {
                    bits -= 8;
                    bytes.push((buffer >> bits) as u8);
                    buffer &= (1 << bits) - 1;
                }
            }
            assert_eq!(&bytes[bytes.len() - 32..], hash.as_bytes(), "{ticket}");
        }
    }

    /// What the store in `root`, which nobody has open, holds: the blobs'
    /// states, and the files of the ones too big to be kept in its database.
    async fn holds(root: &Path, hashes: &[Hash]) -> Vec<bool> {
        let store = FsStore::load(root).await.unwrap();
        let mut held = Vec::new();
        for hash in hashes {
            let status = store.blobs().status(*hash).await.unwrap();
            held.push(!matches!(status, BlobStatus::NotFound));
        }
        store.shutdown().await.unwrap();
        for (hash, held) in hashes.iter().zip(&held) {
            let file = root.join("data").join(format!("{hash}.data"));
            assert!(*held || !file.exists(), "its bytes are still on disk");
        }
        held
    }

    /// A purge takes the marked blobs, whole or partly there, and nothing
    /// else: the collector it runs takes everything untagged by itself.
    #[test]
    fn a_purge_takes_only_what_is_marked() {
        runtime().block_on(async {
            let root = temp_dir("purge");
            let data = |byte: u8, len: usize| vec![byte; len];
            let store = FsStore::load(&root).await.unwrap();
            let mut hashes = Vec::new();
            // Forgotten, big and small; still tagged; and never tagged. No
            // other test's file: a purge leaves one that is being fetched,
            // whichever test in this process fetches it.
            for bytes in [
                data(11, 100_000),
                data(2, 10),
                data(3, 100_000),
                data(4, 100_000),
                data(5, 10),
            ] {
                let hash = Hash::new(&bytes);
                store
                    .blobs()
                    .add_slice(&bytes)
                    .with_named_tag(hash.to_string())
                    .await
                    .unwrap();
                hashes.push(hash);
            }
            for hash in [hashes[0], hashes[1], hashes[3], hashes[4]] {
                store.tags().delete(hash.to_string()).await.unwrap();
            }
            store.sync_db().await.unwrap();
            store.shutdown().await.unwrap();
            for hash in &hashes[..3] {
                mark(&root, *hash).unwrap();
            }
            purge(&root).await;
            assert_eq!(holds(&root, &hashes).await, [false, false, true, true, true]);
            assert!(marked(&root).is_empty());
            // Nothing marked: nothing runs.
            purge(&root).await;
            assert_eq!(holds(&root, &hashes[2..]).await, [true, true, true]);
            let _ = std::fs::remove_dir_all(root);
        });
    }

    /// The store opens to serve right after a purge, once per start: one cut
    /// short must have closed it, or nothing sent before is served that run.
    #[test]
    fn a_purge_cut_short_leaves_the_store_closed() {
        runtime().block_on(async {
            let root = temp_dir("cut-short");
            let hash = Hash::new([1; 100_000]);
            let store = FsStore::load(&root).await.unwrap();
            store.blobs().add_slice([1; 100_000]).await.unwrap();
            store.shutdown().await.unwrap();
            for limit in [0, 5, 10, 15] {
                mark(&root, hash).unwrap();
                purge_within(&root, Duration::from_millis(limit)).await;
                let store = FsStore::load(&root).await.expect("the store is free");
                store.shutdown().await.unwrap();
            }
            let _ = std::fs::remove_dir_all(root);
        });
    }

    /// A received file's two copies go, the others' stay; it can be fetched
    /// again; and one being fetched right now is left alone.
    #[test]
    fn forgetting_a_download_drops_both_copies() {
        no_relay();
        let base = temp_dir("fetched");
        let root = base.join("fetched");
        let tickets: Vec<BlobTicket> = (1u8..=2)
            .map(|byte| run_put(base.join("blobs"), vec![byte; 100_000], None).unwrap())
            .collect();
        let hashes: Vec<Hash> = tickets.iter().map(BlobTicket::hash).collect();
        // From another endpoint than the one that serves them, as a phone
        // does: our own tickets are read from our store, not fetched.
        let provider = async {
            let providers = PROVIDERS.get().unwrap().lock().await;
            providers.get(&base.join("blobs")).unwrap().store.clone()
        };
        runtime().block_on(async {
            let served = provider.await;
            let endpoint = idfon_core::relay::endpoint_builder().unwrap().bind().await.unwrap();
            let router = iroh::protocol::Router::builder(endpoint.clone())
                .accept(iroh_blobs::ALPN, iroh_blobs::BlobsProtocol::new(&served, None))
                .spawn();
            let from = |hash| BlobTicket::new(endpoint.addr(), hash, iroh_blobs::BlobFormat::Raw);
            for hash in &hashes {
                fetch(from(*hash).to_string(), root.clone(), None, None).await.unwrap();
            }
            assert_eq!(holds(&root, &hashes).await, [true, true]);

            let first = from(hashes[0]);
            let fetching = FetchingGuard::new(hashes[0]);
            assert_eq!(forget(vec![first.clone()], root.clone(), None).await.unwrap(), 0);
            assert!(root.join(format!("{}.blob", hashes[0])).exists());
            drop(fetching);
            assert_eq!(forget(vec![first.clone()], root.clone(), None).await.unwrap(), 1);
            assert_eq!(fetch_progress(&first.to_string(), &root).unwrap(), FetchProgress::Idle);
            assert_eq!(holds(&root, &hashes).await, [false, true]);
            assert!(root.join(format!("{}.blob", hashes[1])).exists());

            fetch(first.to_string(), root.clone(), None, None).await.unwrap();
            assert_eq!(holds(&root, &hashes).await, [true, true]);

            // While another download has the store open: once that ends.
            let open = super::super::open_fetch_store(&root).await.unwrap();
            assert_eq!(forget(vec![first], root.clone(), None).await.unwrap(), 1);
            assert!(open.blobs().has(hashes[0]).await.unwrap());
            drop(open);
            super::super::close_fetch_store(&root).await;
            assert_eq!(holds(&root, &hashes).await, [false, true]);
            router.shutdown().await.unwrap();
        });
        let _ = std::fs::remove_dir_all(base);
    }

    /// Unsent for everyone: the endpoint that offered the file stops at
    /// once, another of ours that offers the same bytes goes on, and the
    /// bytes go once neither does.
    #[test]
    fn an_unsent_file_is_no_longer_served() {
        no_relay();
        runtime().block_on(async {
            let base = temp_dir("served");
            let root = base.join("blobs");
            let fetched = base.join("fetched");
            let named = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let anonymous = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let data = vec![7u8; 100_000];
            let first = put(root.clone(), data.clone(), Some(named.clone())).await.unwrap();
            let second = put(root.clone(), data, Some(anonymous.clone())).await.unwrap();
            let other = put(root.clone(), vec![8u8; 100_000], Some(named.clone()))
                .await
                .unwrap();
            let store = {
                let providers = PROVIDERS.get().unwrap().lock().await;
                providers.get(&root).unwrap().store.clone()
            };
            let served = |ticket: &BlobTicket| {
                let (store, tag) = (store.clone(), served_tag(ticket.addr().id, ticket.hash()));
                async move { store.tags().get(tag).await.unwrap().is_some() }
            };
            // Deleted only here: it stays, someone may still be fetching it.
            forget(vec![first.clone()], fetched.clone(), None).await.unwrap();
            assert!(served(&first).await);

            forget(vec![first.clone()], fetched.clone(), Some(root.clone()))
                .await
                .unwrap();
            assert!(!served(&first).await);
            assert!(served(&second).await && served(&other).await);

            // The next start, each time: the store opens after the purge.
            let restart = || async {
                let provider = PROVIDERS.get().unwrap().lock().await.remove(&root);
                let provider = provider.unwrap();
                provider.store.shutdown().await.unwrap();
                purge(&root).await;
            };
            restart().await;
            assert_eq!(holds(&root, &[first.hash(), other.hash()]).await, [true, true]);
            forget(vec![second.clone()], fetched.clone(), Some(root.clone()))
                .await
                .unwrap();
            restart().await;
            assert_eq!(holds(&root, &[first.hash(), other.hash()]).await, [false, true]);
            let _ = std::fs::remove_dir_all(base);
        });
    }
}
