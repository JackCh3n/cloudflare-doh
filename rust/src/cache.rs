use lru::LruCache;
use parking_lot::Mutex;
use std::{
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[derive(Debug)]
pub struct CacheEntry {
    pub body: Vec<u8>,
    pub content_type: String,
    pub fetched_at: Instant,
    pub ttl: u32,
}

struct CacheState {
    entries: LruCache<String, Arc<CacheEntry>>,
    max_entries: usize,
    max_bytes: usize,
    size_bytes: usize,
}

pub struct DnsCache {
    inner: Mutex<CacheState>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl DnsCache {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        let capacity = NonZeroUsize::new(max_entries.max(1)).expect("capacity must be non-zero");

        Self {
            inner: Mutex::new(CacheState {
                entries: LruCache::new(capacity),
                max_entries,
                max_bytes,
                size_bytes: 0,
            }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub fn get(&self, key: &str) -> Option<Arc<CacheEntry>> {
        let mut state = self.inner.lock();

        if let Some(entry) = state.entries.get(key) {
            if !is_expired(entry) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(Arc::clone(entry));
            }
        }

        if let Some(entry) = state.entries.pop(key) {
            state.size_bytes -= entry_size(key, &entry);
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    pub fn put(&self, key: String, entry: CacheEntry) {
        let Some(new_size) = key.len().checked_add(entry.body.len()) else {
            return;
        };
        let mut state = self.inner.lock();

        if let Some(old_entry) = state.entries.pop(&key) {
            state.size_bytes -= entry_size(&key, &old_entry);
        }

        if state.max_entries == 0 || new_size > state.max_bytes {
            return;
        }

        while state.entries.len() >= state.max_entries
            || state.size_bytes > state.max_bytes - new_size
        {
            let Some((old_key, old_entry)) = state.entries.pop_lru() else {
                break;
            };
            state.size_bytes -= entry_size(&old_key, &old_entry);
        }

        state.entries.put(key, Arc::new(entry));
        state.size_bytes += new_size;
    }

    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    pub fn size_bytes(&self) -> usize {
        self.inner.lock().size_bytes
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
}

fn entry_size(key: &str, entry: &CacheEntry) -> usize {
    key.len() + entry.body.len()
}

fn is_expired(entry: &CacheEntry) -> bool {
    entry.ttl == 0 || entry.fetched_at.elapsed() >= Duration::from_secs(u64::from(entry.ttl))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_entry(body: Vec<u8>, ttl: u32) -> CacheEntry {
        CacheEntry {
            body,
            content_type: "application/dns-message".to_owned(),
            fetched_at: Instant::now(),
            ttl,
        }
    }

    #[test]
    fn evicts_least_recently_used_entry() {
        let cache = DnsCache::new(2, 1024);

        cache.put("a".to_owned(), make_entry(b"a".to_vec(), 60));
        cache.put("b".to_owned(), make_entry(b"b".to_vec(), 60));
        assert!(cache.get("a").is_some());

        cache.put("c".to_owned(), make_entry(b"c".to_vec(), 60));

        assert!(cache.get("b").is_none());
        assert!(cache.get("a").is_some());
        assert!(cache.get("c").is_some());
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn enforces_byte_budget_including_keys() {
        let cache = DnsCache::new(10, 8);

        cache.put("a".to_owned(), make_entry(vec![1; 3], 60));
        cache.put("b".to_owned(), make_entry(vec![2; 3], 60));
        assert_eq!(cache.size_bytes(), 8);

        cache.put("c".to_owned(), make_entry(vec![3], 60));

        assert_eq!(cache.len(), 2);
        assert_eq!(cache.size_bytes(), 6);
        assert!(cache.get("a").is_none());
        assert!(cache.get("b").is_some());
        assert!(cache.get("c").is_some());

        let oversized = DnsCache::new(10, 3);
        oversized.put("key".to_owned(), make_entry(vec![0; 3], 60));
        assert_eq!(oversized.len(), 0);
        assert_eq!(oversized.size_bytes(), 0);
    }

    #[test]
    fn replacing_same_key_subtracts_old_size() {
        let cache = DnsCache::new(4, 7);

        cache.put("a".to_owned(), make_entry(vec![1, 2, 3], 60));
        cache.put("b".to_owned(), make_entry(vec![4, 5], 60));
        assert_eq!(cache.size_bytes(), 7);

        cache.put("a".to_owned(), make_entry(vec![9], 60));

        assert_eq!(cache.len(), 2);
        assert_eq!(cache.size_bytes(), 5);
        assert_eq!(cache.get("a").unwrap().body, vec![9]);
        assert_eq!(cache.get("b").unwrap().body, vec![4, 5]);
    }

    #[test]
    fn counts_hits_and_misses() {
        let cache = DnsCache::new(4, 1024);
        cache.put("key".to_owned(), make_entry(vec![1], 60));

        assert_eq!(cache.hits(), 0);
        assert_eq!(cache.misses(), 0);

        assert!(cache.get("key").is_some());
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 0);

        assert!(cache.get("missing").is_none());
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 1);
    }

    #[test]
    fn removes_expired_entries_and_counts_a_miss() {
        let cache = DnsCache::new(4, 1024);
        let mut expired = make_entry(vec![1], 1);
        expired.fetched_at = Instant::now() - Duration::from_secs(2);
        cache.put("expired".to_owned(), expired);
        assert_eq!(cache.len(), 1);

        assert!(cache.get("expired").is_none());

        assert_eq!(cache.len(), 0);
        assert_eq!(cache.size_bytes(), 0);
        assert_eq!(cache.hits(), 0);
        assert_eq!(cache.misses(), 1);
    }
}
