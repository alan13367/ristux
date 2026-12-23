use alloc::vec::Vec;
use core::{ops::Range, ptr};

use super::{
    frame_allocator::{self, FRAME_SIZE, Frame},
    paging::{self, PageFlags, PageTable, PagingError},
};

unsafe impl Send for AddressSpace {}

pub struct AddressSpace {
    p4_frame: Frame,
    pub p4: *mut PageTable,
    /// Mapped pages, sorted by address.
    pages: Vec<UserPage>,
    lazy_mappings: Vec<LazyMapping>,
    pub heap_break: usize,
    pub stack_bottom: usize,
    pub stack_top: usize,
    pub mmap_next: usize,
}

pub const USER_MMAP_START: usize = 0x5000_0000;
pub const USER_MMAP_END: usize = 0x7000_0000;
const USER_MAPPING_START: usize = 0x4000_0000;
const USER_MAPPING_END: usize = paging::USER_STACK_TOP;

#[derive(Clone, Copy)]
struct UserPage {
    virt: usize,
    frame: Frame,
    protection: UserProtection,
}

#[derive(Clone, Copy)]
struct LazyMapping {
    start: usize,
    end: usize,
    protection: UserProtection,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum UserProtection {
    None,
    ReadOnly,
    ReadExecute,
    ReadWrite,
}

impl UserProtection {
    pub fn page_flags(self) -> PageFlags {
        match self {
            Self::None => PageFlags::user_no_access(),
            Self::ReadOnly => PageFlags::user_readable(false),
            Self::ReadExecute => PageFlags::user_readable(true),
            Self::ReadWrite => PageFlags::user_writable(),
        }
    }

    pub const fn allows_read(self) -> bool {
        matches!(self, Self::ReadOnly | Self::ReadExecute | Self::ReadWrite)
    }

    pub const fn allows_write(self) -> bool {
        matches!(self, Self::ReadWrite)
    }

    pub const fn allows_execute(self) -> bool {
        matches!(self, Self::ReadExecute)
    }

    pub const fn allows_access(self, access: UserAccess) -> bool {
        match access {
            UserAccess::Read => self.allows_read(),
            UserAccess::Write => self.allows_write(),
            UserAccess::Execute => self.allows_execute(),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum UserAccess {
    Read,
    Write,
    Execute,
}

/// Whether all of a range is in the part of the address space that programs use.
pub fn is_user_range(addr: usize, len: usize) -> bool {
    addr >= USER_MAPPING_START
        && addr
            .checked_add(len)
            .is_some_and(|end| end <= USER_MAPPING_END)
}

fn validate_user_mapping_page(virt: usize) -> Result<(), PagingError> {
    if virt % FRAME_SIZE != 0 {
        return Err(PagingError::NotMapped);
    }
    let end = virt.checked_add(FRAME_SIZE).ok_or(PagingError::NotMapped)?;
    if virt < USER_MAPPING_START || end > USER_MAPPING_END {
        return Err(PagingError::NotMapped);
    }
    Ok(())
}

impl AddressSpace {
    pub fn new_kernel_clone() -> Result<Self, PagingError> {
        let p4_frame = unsafe { paging::create_p4_table()? };
        Ok(Self {
            p4_frame,
            p4: paging::phys_to_virt(p4_frame.start) as *mut PageTable,
            pages: Vec::new(),
            lazy_mappings: Vec::new(),
            heap_break: paging::USER_HEAP_START,
            stack_bottom: paging::USER_STACK_GUARD,
            stack_top: paging::USER_STACK_TOP,
            mmap_next: USER_MMAP_START,
        })
    }

    pub fn p4_phys(&self) -> usize {
        self.p4_frame.start
    }

    pub fn activate(&self) {
        unsafe {
            paging::switch_cr3(self.p4_phys());
        }
    }

    pub unsafe fn map_user_page(
        &mut self,
        virt: usize,
        phys: usize,
        flags: PageFlags,
    ) -> Result<(), PagingError> {
        validate_user_mapping_page(virt)?;
        unsafe { paging::ensure_page_slot_at(self.p4, virt, PageFlags::user_writable())? };
        unsafe { paging::map_page_at(self.p4, virt, phys, flags) }?;
        Ok(())
    }

    fn reserve_user_mapping_entries(&mut self, additional: usize) -> Result<(), PagingError> {
        // Not `try_reserve_exact`: growing by one page at a time would copy the
        // whole list for every page.
        self.pages
            .try_reserve(additional)
            .map_err(|_| PagingError::OutOfFrames)
    }

    fn find_page(&self, virt: usize) -> Option<usize> {
        self.pages
            .binary_search_by_key(&virt, |page| page.virt)
            .ok()
    }

    /// Indexes of the mapped pages in `start..end`.
    fn page_range(&self, start: usize, end: usize) -> Range<usize> {
        let first = self.pages.partition_point(|page| page.virt < start);
        let count = self.pages[first..].partition_point(|page| page.virt < end);
        first..first + count
    }

    /// Records a page that is not in the list. The caller reserved the space.
    fn record_page(&mut self, page: UserPage) {
        let index = self.pages.partition_point(|other| other.virt < page.virt);
        self.pages.insert(index, page);
    }

    pub unsafe fn map_owned_user_page(
        &mut self,
        virt: usize,
        frame: Frame,
        protection: UserProtection,
    ) -> Result<(), PagingError> {
        validate_user_mapping_page(virt)?;
        self.reserve_user_mapping_entries(1)?;
        unsafe { self.map_user_page(virt, frame.start, protection.page_flags())? };
        self.record_page(UserPage {
            virt,
            frame,
            protection,
        });
        Ok(())
    }

    pub fn map_zero_page(&mut self, virt: usize) -> Result<(), PagingError> {
        self.map_zero_page_with_protection(virt, UserProtection::ReadWrite)
    }

    pub fn map_zero_page_with_protection(
        &mut self,
        virt: usize,
        protection: UserProtection,
    ) -> Result<(), PagingError> {
        validate_user_mapping_page(virt)?;
        self.reserve_user_mapping_entries(1)?;
        self.map_zero_page_reserved(virt, protection)
    }

    fn map_zero_page_reserved(
        &mut self,
        virt: usize,
        protection: UserProtection,
    ) -> Result<(), PagingError> {
        let frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
        unsafe {
            ptr::write_bytes(paging::phys_to_virt(frame.start) as *mut u8, 0, FRAME_SIZE);
            if let Err(err) = self.map_user_page(virt, frame.start, protection.page_flags()) {
                frame_allocator::free_frame(frame);
                return Err(err);
            }
        }
        self.record_page(UserPage {
            virt,
            frame,
            protection,
        });
        Ok(())
    }

    pub fn unmap_user_page(&mut self, virt: usize) -> Result<(), PagingError> {
        let phys = unsafe { paging::unmap_page_at(self.p4, virt)? };
        // The PTE is gone and the local TLB has been flushed. Wait for remote
        // CPUs to drop stale user translations before releasing the final
        // frame reference so the frame cannot be reused under an old TLB entry.
        crate::smp::send_tlb_shootdown();
        let frame = match self.find_page(virt) {
            Some(index) => self.pages.remove(index).frame,
            None => Frame { start: phys },
        };
        if frame.start != phys {
            panic!("address space unmap frame mismatch");
        }
        release_frame(frame);
        Ok(())
    }

    pub fn clear_user_pages(&mut self) {
        let pages = core::mem::take(&mut self.pages);
        for page in &pages {
            match unsafe { paging::unmap_page_at(self.p4, page.virt) } {
                Ok(phys) if phys == page.frame.start => {}
                _ => panic!("address space unmap frame mismatch"),
            }
        }
        // One shootdown for all pages, before any frame can be reused.
        crate::smp::send_tlb_shootdown();
        for page in pages {
            release_frame(page.frame);
        }
        self.lazy_mappings.clear();
        self.heap_break = paging::USER_HEAP_START;
        self.stack_bottom = paging::USER_STACK_GUARD;
        self.stack_top = paging::USER_STACK_TOP;
        self.mmap_next = USER_MMAP_START;
    }

    pub fn destroy(mut self) {
        self.clear_user_pages();
        unsafe {
            paging::free_user_page_tables(self.p4);
        }
        frame_allocator::free_frame(self.p4_frame);
    }

    pub fn allows_user(&self, addr: usize, len: usize, access: UserAccess) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = addr.checked_add(len) else {
            return false;
        };
        let mut page = paging::align_down(addr, FRAME_SIZE);
        let Some(end_page) = paging::checked_align_up(end, FRAME_SIZE) else {
            return false;
        };
        while page < end_page {
            if !self.page_allows_user(page, access) {
                return false;
            }
            page += FRAME_SIZE;
        }
        true
    }

    pub fn ensure_user_writable(&mut self, addr: usize, len: usize) -> Result<(), PagingError> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(PagingError::NotMapped)?;
        let mut page = paging::align_down(addr, FRAME_SIZE);
        let end_page = paging::checked_align_up(end, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
        let page_count = (end_page - page) / FRAME_SIZE;
        let writable_pages = self.pages[self.page_range(page, end_page)]
            .iter()
            .filter(|page| page.protection == UserProtection::ReadWrite)
            .count();
        if writable_pages != page_count {
            return Err(PagingError::NotMapped);
        }
        while page < end_page {
            let pte = unsafe { paging::get_pte_mut(self.p4, page).ok_or(PagingError::NotMapped)? };
            if *pte & paging::PRESENT_FLAG == 0 || *pte & paging::USER_FLAG == 0 {
                return Err(PagingError::NotMapped);
            }
            if *pte & paging::WRITABLE_FLAG == 0 {
                if *pte & paging::COW_FLAG == 0 {
                    return Err(PagingError::NotMapped);
                }
                self.break_cow_page(page)?;
            }
            page += FRAME_SIZE;
        }
        Ok(())
    }

    pub fn clone_full_copy(&self) -> Result<Self, PagingError> {
        let mut clone = Self::new_kernel_clone()?;
        if let Err(err) = clone.reserve_user_mapping_entries(self.pages.len()) {
            clone.destroy();
            return Err(err);
        }
        if clone
            .lazy_mappings
            .try_reserve_exact(self.lazy_mappings.len())
            .is_err()
        {
            clone.destroy();
            return Err(PagingError::OutOfFrames);
        }
        let mut parent_cow_pages = Vec::new();
        if parent_cow_pages
            .try_reserve_exact(self.pages.len())
            .is_err()
        {
            clone.destroy();
            return Err(PagingError::OutOfFrames);
        }
        for &page in &self.pages {
            let UserPage { virt, frame, .. } = page;
            unsafe {
                let Some(pte) = paging::get_pte_mut(self.p4, virt) else {
                    return self.abort_clone_with_rollback(
                        clone,
                        &parent_cow_pages,
                        PagingError::NotMapped,
                    );
                };
                let flags = *pte & !paging::ADDR_MASK;
                let mut clone_flags = flags;
                if clone_flags & paging::WRITABLE_FLAG != 0 {
                    clone_flags &= !paging::WRITABLE_FLAG;
                    clone_flags |= paging::COW_FLAG;
                }
                if let Err(err) = super::refcount::try_increment(frame.start) {
                    return self.abort_clone_with_rollback(
                        clone,
                        &parent_cow_pages,
                        map_refcount_error(err),
                    );
                }
                if let Err(err) =
                    clone.map_user_page(virt, frame.start, PageFlags::from_raw(clone_flags))
                {
                    let _ = super::refcount::decrement(frame.start);
                    return self.abort_clone_with_rollback(clone, &parent_cow_pages, err);
                }
                clone.pages.push(page);
                if clone_flags != flags {
                    *pte = (*pte & paging::ADDR_MASK) | clone_flags;
                    parent_cow_pages.push((virt, flags));
                    paging::flush(virt);
                }
            }
        }
        // The child cannot run before this function returns, so one shootdown
        // for all pages is enough.
        if !parent_cow_pages.is_empty() {
            crate::smp::send_tlb_shootdown();
        }
        clone.heap_break = self.heap_break;
        clone.stack_bottom = self.stack_bottom;
        clone.stack_top = self.stack_top;
        clone.mmap_next = self.mmap_next;
        for mapping in &self.lazy_mappings {
            clone.lazy_mappings.push(*mapping);
        }
        Ok(clone)
    }

    fn abort_clone_with_rollback(
        &self,
        clone: Self,
        parent_cow_pages: &[(usize, u64)],
        err: PagingError,
    ) -> Result<Self, PagingError> {
        clone.destroy();
        self.restore_parent_page_flags(parent_cow_pages);
        Err(err)
    }

    fn restore_parent_page_flags(&self, pages: &[(usize, u64)]) {
        let mut restored = false;
        for &(virt, flags) in pages {
            if let Some(pte) = unsafe { paging::get_pte_mut(self.p4, virt) } {
                *pte = (*pte & paging::ADDR_MASK) | flags;
                unsafe {
                    paging::flush(virt);
                }
                restored = true;
            }
        }
        if restored {
            crate::smp::send_tlb_shootdown();
        }
    }

    pub fn map_anonymous(
        &mut self,
        hint: usize,
        len: usize,
        protection: UserProtection,
    ) -> Result<usize, PagingError> {
        let len = paging::checked_align_up(len, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
        let base = self.reserve_mmap_addr(hint, len)?;
        let end = base.checked_add(len).ok_or(PagingError::NotMapped)?;
        self.lazy_mappings
            .try_reserve_exact(1)
            .map_err(|_| PagingError::OutOfFrames)?;
        self.lazy_mappings.push(LazyMapping {
            start: base,
            end,
            protection,
        });
        self.mmap_next = end.min(USER_MMAP_END);
        if self.mmap_next >= USER_MMAP_END {
            self.mmap_next = USER_MMAP_START;
        }
        Ok(base)
    }

    pub fn map_anonymous_eager(
        &mut self,
        hint: usize,
        len: usize,
        protection: UserProtection,
    ) -> Result<usize, PagingError> {
        let len = paging::checked_align_up(len, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
        let base = self.reserve_mmap_addr(hint, len)?;
        let page_count = len / FRAME_SIZE;
        self.reserve_user_mapping_entries(page_count)?;
        let end = base.checked_add(len).ok_or(PagingError::NotMapped)?;
        for page in (base..end).step_by(FRAME_SIZE) {
            if let Err(err) = self.map_zero_page_reserved(page, protection) {
                let mapped_len = page - base;
                if mapped_len > 0 {
                    let _ = self.unmap_user_range(base, mapped_len);
                }
                return Err(err);
            }
        }
        self.mmap_next = end.min(USER_MMAP_END);
        if self.mmap_next >= USER_MMAP_END {
            self.mmap_next = USER_MMAP_START;
        }
        Ok(base)
    }

    pub fn map_fixed(
        &mut self,
        addr: usize,
        len: usize,
        protection: UserProtection,
    ) -> Result<usize, PagingError> {
        let len = paging::checked_align_up(len, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
        if addr % FRAME_SIZE != 0 || len == 0 {
            return Err(PagingError::NotMapped);
        }
        let end = addr.checked_add(len).ok_or(PagingError::NotMapped)?;
        if addr < USER_MMAP_START || end > USER_MMAP_END || addr >= end {
            return Err(PagingError::NotMapped);
        }
        let mut mapped = Vec::new();
        let mut replacement_frames = Vec::new();
        let page_count = len / FRAME_SIZE;
        mapped
            .try_reserve_exact(page_count)
            .map_err(|_| PagingError::OutOfFrames)?;
        replacement_frames
            .try_reserve_exact(page_count)
            .map_err(|_| PagingError::OutOfFrames)?;
        self.reserve_user_mapping_entries(page_count)?;
        for _ in 0..page_count {
            let Some(frame) = frame_allocator::allocate_frame() else {
                for frame in replacement_frames {
                    frame_allocator::free_frame(frame);
                }
                return Err(PagingError::OutOfFrames);
            };
            unsafe {
                ptr::write_bytes(paging::phys_to_virt(frame.start) as *mut u8, 0, FRAME_SIZE);
            }
            replacement_frames.push(frame);
        }
        for page in (addr..end).step_by(FRAME_SIZE) {
            if let Err(err) =
                unsafe { paging::ensure_page_slot_at(self.p4, page, protection.page_flags()) }
            {
                for frame in replacement_frames {
                    frame_allocator::free_frame(frame);
                }
                return Err(err);
            }
        }
        if let Err(err) = self.unmap_user_range(addr, len) {
            for frame in replacement_frames {
                frame_allocator::free_frame(frame);
            }
            return Err(err);
        }
        for (index, page) in (addr..end).step_by(FRAME_SIZE).enumerate() {
            let frame = replacement_frames[index];
            if let Err(err) =
                unsafe { self.map_user_page(page, frame.start, protection.page_flags()) }
            {
                frame_allocator::free_frame(frame);
                for frame in replacement_frames.iter().skip(index + 1).copied() {
                    frame_allocator::free_frame(frame);
                }
                for mapped_page in mapped {
                    let _ = self.unmap_user_page(mapped_page);
                }
                return Err(err);
            }
            self.record_page(UserPage {
                virt: page,
                frame,
                protection,
            });
            mapped.push(page);
        }
        self.mmap_next = end.min(USER_MMAP_END);
        if self.mmap_next >= USER_MMAP_END {
            self.mmap_next = USER_MMAP_START;
        }
        Ok(addr)
    }

    pub fn unmap_user_range(&mut self, addr: usize, len: usize) -> Result<(), PagingError> {
        let start = paging::align_down(addr, FRAME_SIZE);
        let range_end = addr.checked_add(len).ok_or(PagingError::NotMapped)?;
        let end = paging::checked_align_up(range_end, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
        if start < USER_MMAP_START || end > USER_MMAP_END || start >= end {
            return Err(PagingError::NotMapped);
        }

        let mut unmapped_any = false;
        let removed = self.page_range(start, end);
        for page in &self.pages[removed.clone()] {
            let phys = unsafe { paging::unmap_page_at(self.p4, page.virt)? };
            if page.frame.start != phys {
                panic!("address space unmap frame mismatch");
            }
            unmapped_any = true;
        }

        let mut page = start;
        while page < end {
            if unsafe { paging::get_pte_mut(self.p4, page) }
                .is_some_and(|pte| *pte & paging::PRESENT_FLAG != 0)
            {
                unsafe {
                    paging::unmap_page_at(self.p4, page)?;
                }
                unmapped_any = true;
            }
            page += FRAME_SIZE;
        }

        if unmapped_any {
            crate::smp::send_tlb_shootdown();
        }

        self.remove_lazy_range(start, end)?;

        for page in self.pages.drain(removed) {
            release_frame(page.frame);
        }
        Ok(())
    }

    pub fn protect_user_range(
        &mut self,
        addr: usize,
        len: usize,
        protection: UserProtection,
    ) -> Result<(), PagingError> {
        let start = paging::align_down(addr, FRAME_SIZE);
        let range_end = addr.checked_add(len).ok_or(PagingError::NotMapped)?;
        let end = paging::checked_align_up(range_end, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
        if start >= end {
            return Err(PagingError::NotMapped);
        }
        let mut page = start;
        let mut protected_pages = 0usize;
        while page < end {
            let present = unsafe { paging::get_pte_mut(self.p4, page) }
                .is_some_and(|pte| *pte & paging::PRESENT_FLAG != 0);
            if present {
                if self.protection_for_page(page).is_none() {
                    return Err(PagingError::NotMapped);
                }
                protected_pages += 1;
            } else if self.lazy_protection_for_page(page).is_none() {
                return Err(PagingError::NotMapped);
            }
            page += FRAME_SIZE;
        }
        let affected = self.page_range(start, end);
        if protected_pages != affected.len() {
            return Err(PagingError::NotMapped);
        }
        page = start;
        while page < end {
            if unsafe { paging::get_pte_mut(self.p4, page) }
                .is_some_and(|pte| *pte & paging::PRESENT_FLAG != 0)
            {
                unsafe {
                    self.protect_user_page(page, protection)?;
                }
            }
            page += FRAME_SIZE;
        }
        for page in &mut self.pages[affected] {
            page.protection = protection;
        }
        self.protect_lazy_range(start, end, protection)?;
        crate::smp::send_tlb_shootdown();
        Ok(())
    }

    pub fn grow_stack(&mut self, fault_addr: usize) -> Result<(), PagingError> {
        let page = paging::align_down(fault_addr, FRAME_SIZE);
        if !self.can_grow_stack(fault_addr) {
            return Err(PagingError::NotMapped);
        }
        if self.is_user_mapped(page) {
            return Ok(());
        }
        self.map_zero_page(page)?;
        if page < self.stack_bottom {
            self.stack_bottom = page;
        }
        Ok(())
    }

    pub fn materialize_lazy_range(
        &mut self,
        addr: usize,
        len: usize,
        access: UserAccess,
    ) -> Result<(), PagingError> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(PagingError::NotMapped)?;
        let mut page = paging::align_down(addr, FRAME_SIZE);
        let end_page = paging::checked_align_up(end, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
        while page < end_page {
            let present = unsafe { paging::get_pte_mut(self.p4, page) }
                .is_some_and(|pte| *pte & paging::PRESENT_FLAG != 0);
            if !present {
                let protection = self
                    .lazy_protection_for_page(page)
                    .ok_or(PagingError::NotMapped)?;
                if !protection.allows_access(access) {
                    return Err(PagingError::NotMapped);
                }
                self.map_zero_page_with_protection(page, protection)?;
            }
            page += FRAME_SIZE;
        }
        Ok(())
    }

    /// Makes memory usable in one way: adds pages that were not used yet, and gives
    /// this program its own copy of a shared page before it is written.
    pub fn prepare(
        &mut self,
        addr: usize,
        len: usize,
        access: UserAccess,
    ) -> Result<(), PagingError> {
        let end = addr.checked_add(len).ok_or(PagingError::NotMapped)?;
        for page in (paging::align_down(addr, FRAME_SIZE)..end).step_by(FRAME_SIZE) {
            let is_present = unsafe { paging::get_pte_mut(self.p4, page) }
                .is_some_and(|pte| *pte & paging::PRESENT_FLAG != 0);
            if is_present {
                continue;
            }
            if self.can_grow_stack(page) {
                self.grow_stack(page)?;
            } else {
                self.materialize_lazy_range(page, FRAME_SIZE, access)?;
            }
        }
        if access == UserAccess::Write {
            self.ensure_user_writable(addr, len)
        } else if self.allows_user(addr, len, access) {
            Ok(())
        } else {
            Err(PagingError::NotMapped)
        }
    }

    /// Writes to this address space, also when another one is active.
    pub fn write(&mut self, addr: usize, bytes: &[u8]) -> Result<(), PagingError> {
        self.prepare(addr, bytes.len(), UserAccess::Write)?;
        let mut done = 0;
        while done < bytes.len() {
            let (target, len) = self.kernel_address(addr + done)?;
            let len = len.min(bytes.len() - done);
            // SAFETY: the frame belongs to this address space, and `len` ends in it.
            unsafe { ptr::copy_nonoverlapping(bytes[done..].as_ptr(), target, len) };
            done += len;
        }
        Ok(())
    }

    /// Reads from this address space, also when another one is active.
    pub fn read(&mut self, addr: usize, output: &mut [u8]) -> Result<(), PagingError> {
        self.prepare(addr, output.len(), UserAccess::Read)?;
        let mut done = 0;
        while done < output.len() {
            let (source, len) = self.kernel_address(addr + done)?;
            let len = len.min(output.len() - done);
            // SAFETY: as in `write`.
            unsafe { ptr::copy_nonoverlapping(source, output[done..].as_mut_ptr(), len) };
            done += len;
        }
        Ok(())
    }

    /// Where the kernel finds an address of this program, and how many bytes follow
    /// in the same page.
    fn kernel_address(&self, addr: usize) -> Result<(*mut u8, usize), PagingError> {
        let offset = addr % FRAME_SIZE;
        let index = self
            .find_page(addr - offset)
            .ok_or(PagingError::NotMapped)?;
        let base = paging::phys_to_virt(self.pages[index].frame.start);
        Ok(((base + offset) as *mut u8, FRAME_SIZE - offset))
    }

    pub fn can_grow_stack(&self, fault_addr: usize) -> bool {
        let page = paging::align_down(fault_addr, FRAME_SIZE);
        let Some(page_end) = page.checked_add(FRAME_SIZE) else {
            return false;
        };
        page > paging::USER_STACK_GUARD && page_end <= self.stack_top
    }

    pub fn grow_heap(&mut self, new_break: usize) -> Result<(), PagingError> {
        if new_break < paging::USER_HEAP_START {
            return Err(PagingError::NotMapped);
        }
        let aligned =
            paging::checked_align_up(new_break, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
        if aligned > paging::USER_HEAP_END {
            return Err(PagingError::NotMapped);
        }

        let old_aligned =
            paging::checked_align_up(self.heap_break, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
        if aligned < old_aligned {
            let mut page = aligned;
            while page < old_aligned {
                if self.is_user_mapped(page) {
                    self.unmap_user_page(page)?;
                }
                page += FRAME_SIZE;
            }
            self.heap_break = new_break;
            return Ok(());
        }

        let mut page = old_aligned;
        let mut pages_to_map = 0usize;
        while page < aligned {
            if !self.is_user_mapped(page) {
                pages_to_map += 1;
            }
            page += FRAME_SIZE;
        }
        let mut mapped = Vec::new();
        mapped
            .try_reserve_exact(pages_to_map)
            .map_err(|_| PagingError::OutOfFrames)?;
        self.reserve_user_mapping_entries(pages_to_map)?;
        page = old_aligned;
        while page < aligned {
            if !self.is_user_mapped(page) {
                if let Err(err) = self.map_zero_page(page) {
                    for mapped_page in mapped {
                        let _ = self.unmap_user_page(mapped_page);
                    }
                    return Err(err);
                }
                mapped.push(page);
            }
            page += FRAME_SIZE;
        }
        self.heap_break = new_break;
        Ok(())
    }

    fn reserve_mmap_addr(&self, hint: usize, len: usize) -> Result<usize, PagingError> {
        if len == 0 || len > USER_MMAP_END - USER_MMAP_START {
            return Err(PagingError::NotMapped);
        }
        if hint != 0 {
            let candidate = paging::align_down(hint, FRAME_SIZE);
            if self.range_available(candidate, len) {
                return Ok(candidate);
            }
        }
        let start = paging::align_up(self.mmap_next, FRAME_SIZE).max(USER_MMAP_START);
        if let Some(candidate) = self.find_free_range(start, USER_MMAP_END, len) {
            return Ok(candidate);
        }
        self.find_free_range(USER_MMAP_START, start, len)
            .ok_or(PagingError::OutOfFrames)
    }

    fn find_free_range(&self, start: usize, end: usize, len: usize) -> Option<usize> {
        let mut candidate = paging::align_up(start, FRAME_SIZE);
        while candidate.checked_add(len)? <= end {
            match self.last_conflict_end(candidate, candidate + len) {
                Some(conflict_end) => candidate = conflict_end,
                None => return Some(candidate),
            }
        }
        None
    }

    fn range_available(&self, start: usize, len: usize) -> bool {
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        if start < USER_MMAP_START || end > USER_MMAP_END || start >= end {
            return false;
        }
        self.last_conflict_end(start, end).is_none()
    }

    /// Where the last mapping that overlaps `start..end` ends, if there is one.
    fn last_conflict_end(&self, start: usize, end: usize) -> Option<usize> {
        let page_end = self.pages[self.page_range(start, end)]
            .last()
            .map(|page| page.virt + FRAME_SIZE);
        let lazy_end = self
            .lazy_mappings
            .iter()
            .filter(|mapping| start < mapping.end && end > mapping.start)
            .map(|mapping| mapping.end)
            .max();
        page_end.max(lazy_end)
    }

    pub fn is_user_mapped(&self, page: usize) -> bool {
        self.find_page(page).is_some()
    }

    unsafe fn protect_user_page(
        &mut self,
        page: usize,
        protection: UserProtection,
    ) -> Result<(), PagingError> {
        let pte = unsafe { paging::get_pte_mut(self.p4, page).ok_or(PagingError::NotMapped)? };
        let phys = *pte & paging::ADDR_MASK;
        let was_cow = *pte & paging::COW_FLAG != 0;
        let shared = super::refcount::get(phys as usize) > 1;
        let mut flags = paging::PRESENT_FLAG;
        match protection {
            UserProtection::None => {
                if paging::nx_enabled() {
                    flags |= paging::NX_FLAG;
                }
                if was_cow {
                    flags |= paging::COW_FLAG;
                }
            }
            UserProtection::ReadOnly | UserProtection::ReadExecute => {
                flags |= paging::USER_FLAG;
                if !protection.allows_execute() && paging::nx_enabled() {
                    flags |= paging::NX_FLAG;
                }
                if was_cow {
                    flags |= paging::COW_FLAG;
                }
            }
            UserProtection::ReadWrite => {
                flags |= paging::USER_FLAG;
                if paging::nx_enabled() {
                    flags |= paging::NX_FLAG;
                }
                if was_cow || shared {
                    flags |= paging::COW_FLAG;
                } else {
                    flags |= paging::WRITABLE_FLAG;
                }
            }
        }
        *pte = phys | flags;
        unsafe {
            paging::flush(page);
        }
        Ok(())
    }

    fn page_allows_user(&self, page: usize, access: UserAccess) -> bool {
        let Some(protection) = self.protection_for_page(page) else {
            return false;
        };
        match access {
            UserAccess::Read if !protection.allows_read() => return false,
            UserAccess::Write if !protection.allows_write() => return false,
            UserAccess::Execute if !protection.allows_execute() => return false,
            _ => {}
        }

        let Some(pte) = (unsafe { paging::get_pte_mut(self.p4, page) }) else {
            return false;
        };
        if *pte & paging::PRESENT_FLAG == 0 || *pte & paging::USER_FLAG == 0 {
            return false;
        }
        match access {
            UserAccess::Read => true,
            UserAccess::Write => *pte & paging::WRITABLE_FLAG != 0 || *pte & paging::COW_FLAG != 0,
            UserAccess::Execute => !paging::nx_enabled() || *pte & paging::NX_FLAG == 0,
        }
    }

    fn break_cow_page(&mut self, page: usize) -> Result<(), PagingError> {
        let pte = unsafe { paging::get_pte_mut(self.p4, page).ok_or(PagingError::NotMapped)? };
        let old_frame_phys = (*pte & paging::ADDR_MASK) as usize;
        let index = self.find_page(page).ok_or(PagingError::NotMapped)?;
        let ref_count = super::refcount::get(old_frame_phys);
        let mut flags = *pte & !paging::ADDR_MASK;
        flags |= paging::WRITABLE_FLAG;
        flags &= !paging::COW_FLAG;

        if ref_count <= 1 {
            *pte = (*pte & paging::ADDR_MASK) | flags;
            unsafe {
                paging::flush(page);
            }
            crate::smp::send_tlb_shootdown();
            return Ok(());
        }

        let new_frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
        unsafe {
            ptr::copy_nonoverlapping(
                paging::phys_to_virt(old_frame_phys) as *const u8,
                paging::phys_to_virt(new_frame.start) as *mut u8,
                FRAME_SIZE,
            );
        }
        *pte = new_frame.start as u64 | flags;
        unsafe {
            paging::flush(page);
        }
        crate::smp::send_tlb_shootdown();
        // Only now can no thread read the old page any more, which its other user may
        // write from here on.
        super::refcount::decrement(old_frame_phys);

        self.pages[index].frame = new_frame;
        Ok(())
    }

    fn protection_for_page(&self, page: usize) -> Option<UserProtection> {
        self.find_page(page)
            .map(|index| self.pages[index].protection)
    }

    fn lazy_protection_for_page(&self, page: usize) -> Option<UserProtection> {
        self.lazy_mappings
            .iter()
            .find(|mapping| page >= mapping.start && page < mapping.end)
            .map(|mapping| mapping.protection)
    }

    fn remove_lazy_range(&mut self, start: usize, end: usize) -> Result<(), PagingError> {
        let mut index = 0;
        while index < self.lazy_mappings.len() {
            let mapping = self.lazy_mappings[index];
            if start >= mapping.end || end <= mapping.start {
                index += 1;
                continue;
            }

            if start <= mapping.start && end >= mapping.end {
                self.lazy_mappings.swap_remove(index);
                continue;
            }
            if start <= mapping.start {
                self.lazy_mappings[index].start = end.min(mapping.end);
                index += 1;
                continue;
            }
            if end >= mapping.end {
                self.lazy_mappings[index].end = start.max(mapping.start);
                index += 1;
                continue;
            }

            self.lazy_mappings
                .try_reserve_exact(1)
                .map_err(|_| PagingError::OutOfFrames)?;
            self.lazy_mappings[index].end = start;
            self.lazy_mappings.push(LazyMapping {
                start: end,
                end: mapping.end,
                protection: mapping.protection,
            });
            index += 1;
        }
        Ok(())
    }

    fn protect_lazy_range(
        &mut self,
        start: usize,
        end: usize,
        protection: UserProtection,
    ) -> Result<(), PagingError> {
        let mut index = 0;
        while index < self.lazy_mappings.len() {
            let mapping = self.lazy_mappings[index];
            if start >= mapping.end || end <= mapping.start {
                index += 1;
                continue;
            }

            let overlap_start = start.max(mapping.start);
            let overlap_end = end.min(mapping.end);
            if overlap_start == mapping.start && overlap_end == mapping.end {
                self.lazy_mappings[index].protection = protection;
                index += 1;
                continue;
            }

            if overlap_start == mapping.start {
                self.lazy_mappings
                    .try_reserve_exact(1)
                    .map_err(|_| PagingError::OutOfFrames)?;
                self.lazy_mappings[index] = LazyMapping {
                    start: overlap_start,
                    end: overlap_end,
                    protection,
                };
                self.lazy_mappings.push(LazyMapping {
                    start: overlap_end,
                    end: mapping.end,
                    protection: mapping.protection,
                });
                index += 1;
                continue;
            }

            if overlap_end == mapping.end {
                self.lazy_mappings
                    .try_reserve_exact(1)
                    .map_err(|_| PagingError::OutOfFrames)?;
                self.lazy_mappings[index].end = overlap_start;
                self.lazy_mappings.push(LazyMapping {
                    start: overlap_start,
                    end: overlap_end,
                    protection,
                });
                index += 1;
                continue;
            }

            self.lazy_mappings
                .try_reserve_exact(2)
                .map_err(|_| PagingError::OutOfFrames)?;
            self.lazy_mappings[index].end = overlap_start;
            self.lazy_mappings.push(LazyMapping {
                start: overlap_start,
                end: overlap_end,
                protection,
            });
            self.lazy_mappings.push(LazyMapping {
                start: overlap_end,
                end: mapping.end,
                protection: mapping.protection,
            });
            index += 1;
        }
        Ok(())
    }
}

/// Drops one reference to a frame and frees it with the last one.
fn release_frame(frame: Frame) {
    if super::refcount::decrement(frame.start) == 0 {
        frame_allocator::free_frame(frame);
    }
}

fn map_refcount_error(err: super::refcount::RefcountError) -> PagingError {
    match err {
        super::refcount::RefcountError::OutOfMemory
        | super::refcount::RefcountError::UntrackedFrame => PagingError::RefcountUnavailable,
        super::refcount::RefcountError::Overflow => PagingError::RefcountOverflow,
    }
}

pub fn self_test() {
    let mut space_a = AddressSpace::new_kernel_clone().expect("address space A creation failed");
    let mut space_b = AddressSpace::new_kernel_clone().expect("address space B creation failed");

    const VIRT: usize = 0x4010_0000;
    space_a
        .map_zero_page(VIRT)
        .expect("address space A map failed");
    space_b
        .map_zero_page(VIRT)
        .expect("address space B map failed");

    space_a
        .write(VIRT, &0xaaa1_u64.to_le_bytes())
        .expect("address space A write failed");
    space_b
        .write(VIRT, &0xbbb2_u64.to_le_bytes())
        .expect("address space B write failed");
    assert_user_value(&mut space_a, VIRT, 0xaaa1);
    assert_user_page_nx(&space_a, VIRT, true, "writable page");
    space_a
        .protect_user_range(VIRT, FRAME_SIZE, UserProtection::ReadOnly)
        .expect("address space read-only protection failed");
    assert_user_page_nx(&space_a, VIRT, true, "read-only page");
    space_a
        .protect_user_range(VIRT, FRAME_SIZE, UserProtection::ReadExecute)
        .expect("address space executable protection failed");
    assert_user_page_nx(&space_a, VIRT, false, "executable page");
    space_a
        .protect_user_range(VIRT, FRAME_SIZE, UserProtection::ReadWrite)
        .expect("address space writable protection restore failed");
    assert_user_page_nx(&space_a, VIRT, true, "restored writable page");
    assert_cow_refcount_overflow_is_atomic(&space_a, VIRT);
    assert_user_mapping_bounds(&mut space_a);
    assert_native_toolchain_mmap_capacity(&mut space_a);
    assert_parent_cow_restore(&space_a, VIRT);
    assert_mprotect_metadata_failure_is_atomic(&mut space_a);
    assert_mprotect_allows_no_access_mappings(&mut space_a);
    assert_page_list_stays_sorted(&mut space_a);

    assert_user_value(&mut space_b, VIRT, 0xbbb2);

    space_a.destroy();
    space_b.destroy();
    crate::println!("Address space isolation self-test passed.");
}

fn assert_user_value(space: &mut AddressSpace, addr: usize, expected: u64) {
    let mut bytes = [0; 8];
    space
        .read(addr, &mut bytes)
        .expect("address space read failed");
    let value = u64::from_le_bytes(bytes);
    if value != expected {
        panic!(
            "address space isolation failed: {:#x} instead of {:#x}",
            value, expected
        );
    }
}

fn assert_user_page_nx(space: &AddressSpace, page: usize, expected: bool, label: &str) {
    if !paging::nx_enabled() {
        return;
    }
    let pte = unsafe { paging::get_pte_mut(space.p4, page) }
        .unwrap_or_else(|| panic!("address space NX self-test missing {}", label));
    let actual = *pte & paging::NX_FLAG != 0;
    if actual != expected {
        panic!(
            "address space NX self-test {} expected {}, got {}",
            label, expected, actual
        );
    }
}

fn assert_user_mapping_bounds(space: &mut AddressSpace) {
    if space.map_zero_page(USER_MAPPING_START - FRAME_SIZE).is_ok() {
        panic!("address space user mapping lower bound self-test failed");
    }
    if space.map_zero_page(USER_MAPPING_END).is_ok() {
        panic!("address space user mapping upper bound self-test failed");
    }
}

fn assert_native_toolchain_mmap_capacity(space: &mut AddressSpace) {
    // Native rustc maps substantially more than the old 128 MiB arena while
    // loading metadata and growing recursive compiler stacks. Keep this test
    // above that former ceiling so the hosted toolchain cannot regress to an
    // address-space ENOMEM before physical memory is exhausted.
    const NATIVE_TOOLCHAIN_RESERVATION: usize = 256 * 1024 * 1024;
    let base = space
        .map_anonymous(0, NATIVE_TOOLCHAIN_RESERVATION, UserProtection::ReadWrite)
        .expect("address space native toolchain mmap capacity test failed");
    space
        .unmap_user_range(base, NATIVE_TOOLCHAIN_RESERVATION)
        .expect("address space native toolchain mmap capacity cleanup failed");
}

fn assert_cow_refcount_overflow_is_atomic(space: &AddressSpace, page: usize) {
    let frame = space
        .find_page(page)
        .map(|index| space.pages[index].frame)
        .unwrap_or_else(|| panic!("address space COW overflow self-test missing page"));
    let pte = unsafe { paging::get_pte_mut(space.p4, page) }
        .unwrap_or_else(|| panic!("address space COW overflow self-test missing PTE"));
    let original_flags = *pte & !paging::ADDR_MASK;
    let original_refcount = super::refcount::get(frame.start);

    super::refcount::set(frame.start, u16::MAX);
    let result = space.clone_full_copy();
    super::refcount::set(frame.start, original_refcount);

    match result {
        Err(PagingError::RefcountOverflow) => {}
        Err(err) => panic!(
            "address space COW overflow self-test returned unexpected error: {}",
            err
        ),
        Ok(clone) => {
            clone.destroy();
            panic!("address space COW overflow self-test unexpectedly cloned");
        }
    }

    let pte = unsafe { paging::get_pte_mut(space.p4, page) }
        .unwrap_or_else(|| panic!("address space COW overflow self-test lost PTE"));
    if *pte & !paging::ADDR_MASK != original_flags {
        panic!("address space COW overflow self-test changed parent flags");
    }
    assert_user_page_writable(space, page, true, "COW overflow parent page");
}

fn assert_mprotect_metadata_failure_is_atomic(space: &mut AddressSpace) {
    const BASE: usize = 0x4020_0000;
    let second = BASE + FRAME_SIZE;

    space
        .map_zero_page(BASE)
        .expect("address space mprotect atomic test first map failed");
    space
        .map_zero_page(second)
        .expect("address space mprotect atomic test second map failed");

    let Some(index) = space.find_page(second) else {
        panic!("address space mprotect atomic test missing metadata");
    };
    let removed = space.pages.remove(index);

    if space
        .protect_user_range(BASE, FRAME_SIZE * 2, UserProtection::ReadOnly)
        .is_ok()
    {
        panic!("address space mprotect atomic test accepted missing metadata");
    }
    if space.protection_for_page(BASE) != Some(UserProtection::ReadWrite) {
        panic!("address space mprotect atomic test changed first page metadata");
    }
    assert_user_page_writable(space, BASE, true, "mprotect atomic first page");
    assert_user_page_writable(space, second, true, "mprotect atomic second page");
    space.record_page(removed);
}

fn assert_page_list_stays_sorted(space: &mut AddressSpace) {
    const BASE: usize = 0x4030_0000;
    let before = space.pages.len();
    for index in [5, 1, 3, 0, 4] {
        space
            .map_zero_page(BASE + index * FRAME_SIZE)
            .expect("address space page list self-test map failed");
    }
    space
        .unmap_user_page(BASE + 3 * FRAME_SIZE)
        .expect("address space page list self-test unmap failed");
    let mapped = |index: usize| space.is_user_mapped(BASE + index * FRAME_SIZE);
    if !space.pages.is_sorted_by_key(|page| page.virt)
        || space.pages.len() != before + 4
        || [0, 1, 4, 5].into_iter().any(|index| !mapped(index))
        || mapped(2)
        || mapped(3)
        || space
            .page_range(BASE + FRAME_SIZE, BASE + 5 * FRAME_SIZE)
            .len()
            != 2
    {
        panic!("address space page list self-test failed");
    }

    // A new mapping goes after everything that is in its way.
    let taken = space
        .map_anonymous(USER_MMAP_START, 4 * FRAME_SIZE, UserProtection::ReadWrite)
        .expect("address space free range self-test map failed");
    let free = space.find_free_range(taken, USER_MMAP_END, FRAME_SIZE);
    if free != Some(taken + 4 * FRAME_SIZE) {
        panic!("address space free range self-test failed");
    }
    space
        .unmap_user_range(taken, 4 * FRAME_SIZE)
        .expect("address space free range self-test unmap failed");
}

fn assert_mprotect_allows_no_access_mappings(space: &mut AddressSpace) {
    const BASE: usize = 0x4100_0000;
    space
        .map_zero_page_with_protection(BASE, UserProtection::None)
        .expect("address space PROT_NONE map failed");
    if space.allows_user(BASE, 1, UserAccess::Read) {
        panic!("address space PROT_NONE mapping allowed read access");
    }
    space
        .protect_user_range(BASE, FRAME_SIZE, UserProtection::ReadWrite)
        .expect("address space PROT_NONE mprotect failed");
    if !space.allows_user(BASE, 1, UserAccess::Write) {
        panic!("address space PROT_NONE mprotect did not enable write access");
    }
    space
        .unmap_user_page(BASE)
        .expect("address space PROT_NONE cleanup failed");
}

fn assert_parent_cow_restore(space: &AddressSpace, page: usize) {
    let pte = unsafe { paging::get_pte_mut(space.p4, page) }
        .unwrap_or_else(|| panic!("address space COW restore self-test missing page"));
    let original_flags = *pte & !paging::ADDR_MASK;
    *pte =
        (*pte & paging::ADDR_MASK) | ((original_flags & !paging::WRITABLE_FLAG) | paging::COW_FLAG);
    unsafe {
        paging::flush(page);
    }

    space.restore_parent_page_flags(&[(page, original_flags)]);
    assert_user_page_writable(space, page, true, "parent COW restore");
}

fn assert_user_page_writable(space: &AddressSpace, page: usize, expected: bool, label: &str) {
    let pte = unsafe { paging::get_pte_mut(space.p4, page) }
        .unwrap_or_else(|| panic!("address space writable self-test missing {}", label));
    let actual = *pte & paging::WRITABLE_FLAG != 0;
    if actual != expected {
        panic!(
            "address space writable self-test {} expected {}, got {}",
            label, expected, actual
        );
    }
}
