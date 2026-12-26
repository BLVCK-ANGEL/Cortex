use std::{
    alloc::{self, handle_alloc_error},
    cell::Cell,
    num::NonZeroUsize,
    ops::{Deref, DerefMut},
    ptr::{self, NonNull},
    rc::Rc,
};

struct ArenaElement {
    value: *mut u8,
    drop: unsafe fn(*mut u8),
}

impl Drop for ArenaElement {
    #[inline(always)]
    fn drop(&mut self) {
        unsafe { (self.drop)(self.value) };
    }
}

struct Chunk {
    start: *mut u8,
    end: *mut u8,
    offset: *mut u8,
}

impl Drop for Chunk {
    fn drop(&mut self) {
        unsafe {
            let chunk_size = self.size();
            // SAFETY: This succeeded during allocation.
            let layout = alloc::Layout::from_size_align_unchecked(chunk_size, 1);
            alloc::dealloc(self.start, layout);
        }
    }
}

impl Chunk {
    fn size(&self) -> usize {
        unsafe { self.end.offset_from_unsigned(self.start) }
    }

    fn new(chunk_size: NonZeroUsize) -> Self {
        // this only fails if chunk_size is unreasonably huge
        let layout = alloc::Layout::from_size_align(chunk_size.get(), 1).unwrap();
        let start = unsafe { alloc::alloc(layout) };
        if start.is_null() {
            handle_alloc_error(layout);
        }
        let end = unsafe { start.add(chunk_size.get()) };
        Self {
            start,
            end,
            offset: start,
        }
    }

    fn allocate(&mut self, layout: alloc::Layout) -> Option<NonNull<u8>> {
        // Compute the allocation bounds in integer address space so that the
        // bounds check happens before any pointer offsetting. Offsetting a
        // pointer past the end of its allocation is undefined behavior even if
        // the result is never dereferenced (as happens on the chunk-spill
        // path), so `ptr::add` cannot be used until we know the result stays
        // in bounds. `checked_add` also handles the documented case where
        // `align_offset` returns `usize::MAX`.
        let base = self.offset.addr();
        let aligned_addr = base.checked_add(self.offset.align_offset(layout.align()))?;
        let next_addr = aligned_addr.checked_add(layout.size())?;

        if next_addr <= self.end.addr() {
            let aligned = self.offset.with_addr(aligned_addr);
            self.offset = self.offset.with_addr(next_addr);
            NonNull::new(aligned)
        } else {
            None
        }
    }

    fn reset(&mut self) {
        self.offset = self.start;
    }
}

pub struct Arena {
    chunks: Vec<Chunk>,
    elements: Vec<ArenaElement>,
    valid: Rc<Cell<bool>>,
    current_chunk_index: usize,
    chunk_size: NonZeroUsize,
    scope_depth: usize,
}

impl Drop for Arena {
    fn drop(&mut self) {
        self.force_clear();
    }
}

impl Arena {
    pub fn new(chunk_size: usize) -> Self {
        let chunk_size = NonZeroUsize::try_from(chunk_size).unwrap();
        Self {
            chunks: vec![Chunk::new(chunk_size)],
            elements: Vec::new(),
            valid: Rc::new(Cell::new(true)),
            current_chunk_index: 0,
            chunk_size,
            scope_depth: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.chunks.iter().map(Chunk::size).sum()
    }

    /// Marks the start of a scope (e.g. a window draw) whose allocations must stay
    /// live until the scope ends, even if `clear` is called by a nested scope in
    /// the meantime.
    pub fn begin_scope(&mut self) {
        self.scope_depth += 1;
    }

    /// Ends the innermost scope started with `begin_scope`.
    ///
    /// Panics if no scope is active: an unbalanced `end_scope` would let `clear`
    /// run while an enclosing scope still references arena memory, which is
    /// exactly the use-after-free this bookkeeping exists to prevent, so failing
    /// loudly here is preferable.
    pub fn end_scope(&mut self) {
        self.scope_depth = self
            .scope_depth
            .checked_sub(1)
            .expect("Arena::end_scope called without a matching begin_scope");
    }

    /// Drops all allocations and resets the arena, unless a scope is still active.
    ///
    /// When a draw triggers a nested draw (e.g. re-entrant window procedure
    /// invocations on Windows, or opening a window from within a draw), the nested
    /// draw's clear must not free memory the outer draw still references, so it is
    /// deferred: the outer draw's own clear will drop both draws' allocations.
    pub fn clear(&mut self) {
        if self.scope_depth == 0 {
            self.force_clear();
        } else {
            log::debug!(
                "deferring arena clear; {} enclosing scope(s) still active",
                self.scope_depth
            );
        }
    }

    /// Releases all allocated chunks and excess element bookkeeping when no
    /// scope is active and no allocations remain live. Subsequent allocations
    /// lazily allocate a fresh initial chunk.
    pub fn trim(&mut self) {
        if self.scope_depth != 0 || !self.elements.is_empty() {
            return;
        }
        self.chunks.clear();
        self.chunks.shrink_to_fit();
        self.current_chunk_index = 0;
        if self.elements.capacity() > 1024 {
            self.elements.shrink_to_fit();
        }
    }

    fn force_clear(&mut self) {
        self.valid.set(false);
        self.valid = Rc::new(Cell::new(true));
        self.elements.clear();
        if !self.chunks.is_empty() {
            for chunk_index in 0..=self.current_chunk_index {
                self.chunks[chunk_index].reset();
            }
        }
        self.current_chunk_index = 0;
    }

    #[inline(always)]
    pub fn alloc<T>(&mut self, f: impl FnOnce() -> T) -> ArenaBox<T> {
        #[inline(always)]
        unsafe fn inner_writer<T, F>(ptr: *mut T, f: F)
        where
            F: FnOnce() -> T,
        {
            unsafe { ptr::write(ptr, f()) };
        }

        unsafe fn drop<T>(ptr: *mut u8) {
            unsafe { std::ptr::drop_in_place(ptr.cast::<T>()) };
        }

        let layout = alloc::Layout::new::<T>();
        let ptr = if let Some(current_chunk) = self.chunks.get_mut(self.current_chunk_index)
            && let Some(ptr) = current_chunk.allocate(layout)
        {
            ptr.as_ptr()
        } else {
            self.allocate_next_chunk(layout)
        };

        unsafe { inner_writer(ptr.cast(), f) };
        self.elements.push(ArenaElement {
            value: ptr,
            drop: drop::<T>,
        });

        ArenaBox {
            ptr: ptr.cast(),
            valid: self.valid.clone(),
        }
    }

    #[inline(never)]
    fn allocate_next_chunk(&mut self, layout: alloc::Layout) -> *mut u8 {
        if !self.chunks.is_empty() {
            while self.current_chunk_index + 1 < self.chunks.len() {
                self.current_chunk_index += 1;
                if let Some(pointer) = self.chunks[self.current_chunk_index].allocate(layout) {
                    return pointer.as_ptr();
                }
            }
        }
        if layout.size() <= self.chunk_size.get() {
            let mut chunk = Chunk::new(self.chunk_size);
            if let Some(pointer) = chunk.allocate(layout) {
                self.chunks.push(chunk);
                self.current_chunk_index = self.chunks.len() - 1;
                log::trace!(
                    "increased element arena capacity to {}kb",
                    self.capacity() / 1024,
                );
                return pointer.as_ptr();
            }
        }
        // `Chunk::new` allocates with alignment 1, so worst-case alignment padding is `align - 1`.
        let required = layout
            .size()
            .checked_add(layout.align().saturating_sub(1))
            .expect("Arena allocation size overflow")
            .max(self.chunk_size.get());
        let required = NonZeroUsize::new(required).expect("chunk_size is non-zero");
        let mut chunk = Chunk::new(required);
        let pointer = chunk
            .allocate(layout)
            .expect("oversized Arena chunk must fit requested layout");
        self.chunks.push(chunk);
        self.current_chunk_index = self.chunks.len() - 1;
        log::trace!(
            "increased element arena capacity to {}kb",
            self.capacity() / 1024,
        );
        pointer.as_ptr()
    }
}

pub struct ArenaBox<T: ?Sized> {
    ptr: *mut T,
    valid: Rc<Cell<bool>>,
}

impl<T: ?Sized> ArenaBox<T> {
    #[inline(always)]
    pub fn map<U: ?Sized>(mut self, f: impl FnOnce(&mut T) -> &mut U) -> ArenaBox<U> {
        ArenaBox {
            ptr: f(&mut self),
            valid: self.valid,
        }
    }

    #[track_caller]
    fn validate(&self) {
        assert!(
            self.valid.get(),
            "attempted to dereference an ArenaRef after its Arena was cleared"
        );
    }
}

impl<T: ?Sized> Deref for ArenaBox<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.validate();
        unsafe { &*self.ptr }
    }
}

impl<T: ?Sized> DerefMut for ArenaBox<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.validate();
        unsafe { &mut *self.ptr }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use super::*;

    #[test]
    fn test_arena() {
        let mut arena = Arena::new(1024);
        let a = arena.alloc(|| 1u64);
        let b = arena.alloc(|| 2u32);
        let c = arena.alloc(|| 3u16);
        let d = arena.alloc(|| 4u8);
        assert_eq!(*a, 1);
        assert_eq!(*b, 2);
        assert_eq!(*c, 3);
        assert_eq!(*d, 4);

        arena.clear();
        let a = arena.alloc(|| 5u64);
        let b = arena.alloc(|| 6u32);
        let c = arena.alloc(|| 7u16);
        let d = arena.alloc(|| 8u8);
        assert_eq!(*a, 5);
        assert_eq!(*b, 6);
        assert_eq!(*c, 7);
        assert_eq!(*d, 8);

        // Ensure drop gets called.
        let dropped = Rc::new(Cell::new(false));
        struct DropGuard(Rc<Cell<bool>>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        arena.alloc(|| DropGuard(dropped.clone()));
        arena.clear();
        assert!(dropped.get());
    }

    #[test]
    fn test_arena_grow() {
        let mut arena = Arena::new(8);
        arena.alloc(|| 1u64);
        arena.alloc(|| 2u64);

        assert_eq!(arena.capacity(), 16);

        arena.alloc(|| 3u32);
        arena.alloc(|| 4u32);

        assert_eq!(arena.capacity(), 24);
    }

    #[test]
    fn test_arena_alignment() {
        let mut arena = Arena::new(256);
        let x1 = arena.alloc(|| 1u8);
        let x2 = arena.alloc(|| 2u16);
        let x3 = arena.alloc(|| 3u32);
        let x4 = arena.alloc(|| 4u64);
        let x5 = arena.alloc(|| 5u64);

        assert_eq!(*x1, 1);
        assert_eq!(*x2, 2);
        assert_eq!(*x3, 3);
        assert_eq!(*x4, 4);
        assert_eq!(*x5, 5);

        assert_eq!(x1.ptr.align_offset(std::mem::align_of_val(&*x1)), 0);
        assert_eq!(x2.ptr.align_offset(std::mem::align_of_val(&*x2)), 0);
    }

    #[test]
    #[should_panic(expected = "attempted to dereference an ArenaRef after its Arena was cleared")]
    fn test_arena_use_after_clear() {
        let mut arena = Arena::new(16);
        let value = arena.alloc(|| 1u64);

        arena.clear();
        let _read_value = *value;
    }

    #[test]
    fn test_clear_deferred_while_scope_active() {
        struct DropCounter(Rc<Cell<usize>>);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Rc::new(Cell::new(0));
        let mut arena = Arena::new(1024);

        // Outer draw starts and allocates.
        arena.begin_scope();
        let outer = arena.alloc(|| 42u64);
        arena.alloc({
            let drops = drops.clone();
            || DropCounter(drops)
        });

        // Nested draw runs to completion and requests a clear.
        arena.begin_scope();
        let inner = arena.alloc(|| 7u64);
        arena.alloc({
            let drops = drops.clone();
            || DropCounter(drops)
        });
        arena.end_scope();
        arena.clear();

        // The clear must be deferred: the outer draw's allocations are still live.
        assert_eq!(*outer, 42);
        assert_eq!(*inner, 7);
        assert_eq!(drops.get(), 0);

        // Once the outer draw finishes, its clear drops both draws' allocations.
        arena.end_scope();
        arena.clear();
        assert_eq!(drops.get(), 2);
    }

    #[test]
    fn test_clear_without_scope_is_immediate() {
        let mut arena = Arena::new(1024);
        let value = arena.alloc(|| 1u64);
        assert_eq!(*value, 1);
        arena.clear();
        assert!(!value.valid.get());
    }

    #[test]
    #[should_panic(expected = "Arena::end_scope called without a matching begin_scope")]
    fn test_unbalanced_end_scope_panics() {
        let mut arena = Arena::new(1024);
        arena.begin_scope();
        arena.end_scope();
        arena.end_scope();
    }

    #[test]
    fn test_arena_trim_idle_releases_and_reallocates() {
        let mut arena = Arena::new(1024);
        for i in 0..1500u64 {
            arena.alloc(|| i);
        }
        assert!(arena.capacity() > 1024);
        assert!(arena.elements.capacity() > 1024);

        arena.clear();
        arena.trim();
        assert_eq!(arena.capacity(), 0);
        assert_eq!(arena.elements.capacity(), 0);

        // Clearing an already-trimmed empty arena is safe.
        arena.clear();
        assert_eq!(arena.capacity(), 0);

        // Reallocating after trim lazily creates chunk 0 and runs drops normally.
        let dropped = Rc::new(Cell::new(false));
        struct DropGuard(Rc<Cell<bool>>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let val = arena.alloc(|| 99u64);
        arena.alloc(|| DropGuard(dropped.clone()));
        assert_eq!(*val, 99);
        assert_eq!(arena.capacity(), 1024);

        arena.clear();
        assert!(dropped.get());

        // Dropping a trimmed empty arena is safe.
        arena.trim();
        assert_eq!(arena.capacity(), 0);
    }

    #[test]
    fn test_arena_trim_noop_while_scope_active_or_non_empty() {
        let mut arena = Arena::new(64);
        arena.begin_scope();
        arena.trim();
        assert_eq!(arena.capacity(), 64);

        let scoped = arena.alloc(|| 123u64);
        arena.trim();
        assert_eq!(arena.capacity(), 64);
        assert_eq!(*scoped, 123);

        arena.end_scope();
        // Still non-empty: trim must not drop live allocations.
        arena.trim();
        assert_eq!(arena.capacity(), 64);
        assert_eq!(*scoped, 123);

        arena.clear();
        arena.trim();
        assert_eq!(arena.capacity(), 0);
    }

    #[test]
    fn test_arena_oversized_and_overaligned_allocations() {
        #[repr(align(64))]
        struct BigAligned {
            bytes: [u8; 192],
            dropped: Rc<Cell<usize>>,
        }
        impl Drop for BigAligned {
            fn drop(&mut self) {
                self.dropped.set(self.dropped.get() + 1);
            }
        }

        let drops = Rc::new(Cell::new(0));
        let mut arena = Arena::new(64);
        // Fill two default chunks first, then clear so smaller chunks sit ahead of an oversized request.
        arena.alloc(|| [1u8; 48]);
        arena.alloc(|| [2u8; 48]);
        assert_eq!(arena.capacity(), 128);
        arena.clear();

        let big = arena.alloc(|| BigAligned {
            bytes: [0xAB; 192],
            dropped: drops.clone(),
        });
        assert_eq!(big.ptr.align_offset(64), 0);
        assert_eq!(big.bytes[0], 0xAB);
        assert_eq!(big.bytes[191], 0xAB);
        let cap_with_big = arena.capacity();
        assert!(cap_with_big >= 128 + 192);

        arena.clear();
        assert_eq!(drops.get(), 1);

        // Reusing the cleared oversized chunk must not allocate another chunk.
        let big_again = arena.alloc(|| BigAligned {
            bytes: [0xCD; 192],
            dropped: drops.clone(),
        });
        assert_eq!(big_again.bytes[0], 0xCD);
        assert_eq!(arena.capacity(), cap_with_big);

        arena.clear();
        assert_eq!(drops.get(), 2);
        arena.trim();
        assert_eq!(arena.capacity(), 0);

        // Oversized allocation right after trim (empty chunk list) also succeeds.
        let after_trim = arena.alloc(|| [0xEFu8; 256]);
        assert_eq!(after_trim[0], 0xEF);
        assert_eq!(after_trim[255], 0xEF);
        assert!(arena.capacity() >= 256);
        arena.clear();
        arena.trim();
        assert_eq!(arena.capacity(), 0);
    }
}
