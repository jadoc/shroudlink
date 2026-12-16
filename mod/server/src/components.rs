//! Component types by name. The world keeps one 0x100-byte descriptor per component type
//! in an array indexed by type index; a descriptor starts with the type's `qualifiedHash`
//! (as in the reflection data) and holds the index itself at +0x92. The component handles
//! a game context carries (e.g. ctx[3], InventorySetup) point at that index field, so the
//! array is found from any context: `handle - index * 0x100 - 0x92`.

use std::collections::HashMap;
use std::sync::RwLock;

use crate::game::{Ctx, EntityRecord, MAX_COMPONENT_TYPES};

/// Stride of each ECS component descriptor in the world's descriptor array.
const DESCRIPTOR_SIZE: usize = 0x100;
/// Offset from `qualifiedHash` to the `u16` type index within a descriptor.
const INDEX_FIELD: usize = 0x92;
/// ctx word holding the InventorySetup handle (any handle works).
const HANDLE_WORD: usize = 3;

/// `qualifiedHash` of component types the core uses (from the reflection data).
pub mod hash {
    pub const CURRENT_TRANSFORM: u32 = 0x027a_c564;
    pub const LAST_TRANSFORM: u32 = 0x4b6a_bcf9;
    pub const TELEPORT_COUNT: u32 = 0xbffe_34ef;
}

type IndexCache = RwLock<Option<(usize, HashMap<u32, u16>)>>;

/// Cached `(cookie, qualifiedHash -> type index)` map.
/// Rebuilt whenever the cookie changes, such as a change in the component table address after a
/// world reload.
static CACHE: IndexCache = RwLock::new(None);

/// Computes a pointer to descriptor 0's `qualifiedHash` from any handle in `ctx`
/// (`handle - index * DESCRIPTOR_SIZE - INDEX_FIELD`), so stepping by `DESCRIPTOR_SIZE` reaches
/// each descriptor's `qualifiedHash` with its type index at `+INDEX_FIELD`.
unsafe fn table(ctx: *mut Ctx) -> Option<*const u8> {
    let handle = *(ctx as *const usize).add(HANDLE_WORD);
    if handle == 0 {
        return None;
    }
    let index = *(handle as *const u16) as usize;
    Some((handle - index * DESCRIPTOR_SIZE - INDEX_FIELD) as *const u8)
}

/// Scans contiguous descriptor slots (`0..MAX_COMPONENT_TYPES`) into a `qualifiedHash -> type index`
/// map, stopping at the first slot whose `INDEX_FIELD` value differs from `i` and skipping zero
/// hashes while keeping the lowest index on duplicates.
unsafe fn scan_table(table: *const u8) -> HashMap<u32, u16> {
    let mut map = HashMap::with_capacity(MAX_COMPONENT_TYPES as usize);
    for i in 0..MAX_COMPONENT_TYPES {
        let descriptor = table.add(i as usize * DESCRIPTOR_SIZE);
        if std::ptr::read_unaligned(descriptor.add(INDEX_FIELD) as *const u16) != i {
            break;
        }
        let hash = std::ptr::read_unaligned(descriptor as *const u32);
        if hash != 0 {
            map.entry(hash).or_insert(i);
        }
    }
    map
}

/// Looks up `type_hash` in `cache`, calling `scan` whenever the cache is empty or `cookie` has changed.
fn lookup_cached(
    cache: &IndexCache,
    cookie: usize,
    type_hash: u32,
    scan: impl FnOnce() -> HashMap<u32, u16>,
) -> Option<u16> {
    if type_hash == 0 {
        return None;
    }
    {
        let guard = cache.read().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_cookie, ref map)) = *guard {
            if cached_cookie == cookie {
                return map.get(&type_hash).copied();
            }
        }
    }
    let map = scan();
    let result = map.get(&type_hash).copied();
    let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
    *guard = Some((cookie, map));
    result
}

/// Type index of the component type with this `qualifiedHash`.
pub unsafe fn index_of(ctx: *mut Ctx, type_hash: u32) -> Option<u16> {
    let table = table(ctx)?;
    // Wrap `scan_table` in a closure so `lookup_cached` doesn't need to be `unsafe`.
    lookup_cached(&CACHE, table as usize, type_hash, || scan_table(table))
}

/// Address and size of an entity's component of this type, if it has one.
pub unsafe fn of(ctx: *mut Ctx, record: &EntityRecord, type_hash: u32) -> Option<(*mut u8, u16)> {
    let index = index_of(ctx, type_hash)?;
    record.component(index).map(|(addr, size)| (addr as *mut u8, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockTable {
        slots: Vec<[u8; DESCRIPTOR_SIZE]>,
    }

    impl MockTable {
        fn new() -> Self {
            Self { slots: vec![[0u8; DESCRIPTOR_SIZE]; MAX_COMPONENT_TYPES as usize] }
        }

        fn with_dense_len(len: u16) -> Self {
            let mut table = Self::new();
            for i in 0..len {
                table.set_entry(i, 0, i);
            }
            table
        }

        fn as_ptr(&self) -> *const u8 {
            self.slots.as_ptr() as *const u8
        }

        fn set_entry(&mut self, slot: u16, hash: u32, stored_index: u16) {
            let entry = &mut self.slots[slot as usize];
            entry[..4].copy_from_slice(&hash.to_le_bytes());
            entry[INDEX_FIELD..INDEX_FIELD + 2].copy_from_slice(&stored_index.to_le_bytes());
        }

        fn handle_for(&self, slot: u16) -> usize {
            self.slots[slot as usize].as_ptr() as usize + INDEX_FIELD
        }
    }

    #[test]
    fn present_and_absent_hashes() {
        let mut table = MockTable::with_dense_len(MAX_COMPONENT_TYPES);
        let last = MAX_COMPONENT_TYPES - 1;
        table.set_entry(0, 0x1000_0001, 0);
        table.set_entry(42, 0x2000_0042, 42);
        table.set_entry(last, 0x3000_041f, last);

        let cache: IndexCache = RwLock::new(None);
        let addr = table.as_ptr() as usize;
        let scan = || unsafe { scan_table(table.as_ptr()) };
        assert_eq!(lookup_cached(&cache, addr, 0x1000_0001, scan), Some(0));
        assert_eq!(lookup_cached(&cache, addr, 0x2000_0042, || panic!("should not rescan")), Some(42));
        assert_eq!(lookup_cached(&cache, addr, 0x3000_041f, || panic!("should not rescan")), Some(last));
        assert_eq!(lookup_cached(&cache, addr, 0xdead_beef, || panic!("should not rescan")), None);
    }

    #[test]
    fn zero_hash_is_rejected() {
        let table = MockTable::new();
        let cache: IndexCache = RwLock::new(None);
        unsafe {
            assert!(!scan_table(table.as_ptr()).contains_key(&0));
        }
        assert_eq!(lookup_cached(&cache, 0x1000, 0, || panic!("should not scan")), None);
    }

    #[test]
    fn stops_at_first_mismatched_index_field() {
        let mut table = MockTable::with_dense_len(5);
        table.set_entry(4, 0x1111_0004, 4);
        table.set_entry(5, 0x2222_0005, 99);
        table.set_entry(6, 0x3333_0006, 6);

        let cache: IndexCache = RwLock::new(None);
        let addr = table.as_ptr() as usize;
        let scan = || unsafe { scan_table(table.as_ptr()) };
        assert_eq!(lookup_cached(&cache, addr, 0x1111_0004, scan), Some(4));
        assert_eq!(lookup_cached(&cache, addr, 0x2222_0005, || panic!("should not rescan")), None);
        assert_eq!(lookup_cached(&cache, addr, 0x3333_0006, || panic!("should not rescan")), None);
    }

    #[test]
    fn duplicate_hash_keeps_lowest_index() {
        let mut table = MockTable::with_dense_len(21);
        table.set_entry(8, 0x4444_4444, 8);
        table.set_entry(20, 0x4444_4444, 20);

        let cache: IndexCache = RwLock::new(None);
        let addr = table.as_ptr() as usize;
        assert_eq!(lookup_cached(&cache, addr, 0x4444_4444, || unsafe { scan_table(table.as_ptr()) }), Some(8));
    }

    #[test]
    fn cache_hit_does_not_rescan_same_address() {
        let mut table = MockTable::with_dense_len(8);
        table.set_entry(5, 0x5555_0005, 5);

        let cache: IndexCache = RwLock::new(None);
        let addr = table.as_ptr() as usize;
        assert_eq!(lookup_cached(&cache, addr, 0x5555_0005, || unsafe { scan_table(table.as_ptr()) }), Some(5));
        assert_eq!(lookup_cached(&cache, addr, 0x5555_0005, || panic!("should not rescan")), Some(5));
        assert_eq!(lookup_cached(&cache, addr, 0xdead_beef, || panic!("should not rescan")), None);
    }

    #[test]
    fn relocated_table_rebuilds_cache() {
        let mut table1 = MockTable::with_dense_len(4);
        table1.set_entry(1, 0xaaaa_0001, 1);

        let mut table2 = MockTable::with_dense_len(4);
        table2.set_entry(2, 0xbbbb_0002, 2);
        assert_ne!(table1.as_ptr(), table2.as_ptr());

        let cache: IndexCache = RwLock::new(None);
        let addr1 = table1.as_ptr() as usize;
        let addr2 = table2.as_ptr() as usize;
        assert_eq!(lookup_cached(&cache, addr1, 0xaaaa_0001, || unsafe { scan_table(table1.as_ptr()) }), Some(1));
        assert_eq!(lookup_cached(&cache, addr2, 0xbbbb_0002, || unsafe { scan_table(table2.as_ptr()) }), Some(2));
        assert_eq!(lookup_cached(&cache, addr2, 0xaaaa_0001, || panic!("should not rescan")), None);
    }

    #[test]
    fn index_of_resolves_table_from_ctx_handle() {
        let mut table = MockTable::with_dense_len(20);
        table.set_entry(7, hash::CURRENT_TRANSFORM, 7);
        table.set_entry(19, hash::TELEPORT_COUNT, 19);

        let mut words = [0usize; 0x20];
        words[HANDLE_WORD] = table.handle_for(7);
        let ctx = words.as_mut_ptr() as *mut Ctx;

        unsafe {
            assert_eq!(index_of(ctx, hash::CURRENT_TRANSFORM), Some(7));
            assert_eq!(index_of(ctx, hash::TELEPORT_COUNT), Some(19));
            assert_eq!(index_of(ctx, hash::LAST_TRANSFORM), None);
            assert_eq!(index_of(ctx, 0), None);
        }
    }

    #[test]
    fn index_of_null_handle_returns_none() {
        let mut words = [0usize; 0x20];
        let ctx = words.as_mut_ptr() as *mut Ctx;

        unsafe {
            assert_eq!(index_of(ctx, hash::CURRENT_TRANSFORM), None);
        }
    }
}
