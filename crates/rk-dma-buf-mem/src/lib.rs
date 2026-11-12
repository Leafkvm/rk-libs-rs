use nix::fcntl::{open, OFlag};
use nix::sys::mman::{mmap, munmap, MapFlags, ProtFlags};
use nix::sys::stat::Mode;
use std::ffi::c_void;
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut, Range};
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::os::unix::io::{AsFd, AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::slice;
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Standard cached, scatter-gather DMA heap for devices behind an IOMMU.
pub const DEFAULT_HEAP_PATH: &str = "/dev/dma_heap/system";

/// Process-wide allocation policy, read once on first allocation.
/// Set `RK_DMA_HEAP` before starting the process to select a board's contiguous
/// heap when its devices have no IOMMU.
pub fn default_heap_path() -> &'static Path {
    static HEAP_PATH: OnceLock<PathBuf> = OnceLock::new();
    HEAP_PATH.get_or_init(|| {
        let path = std::env::var_os("RK_DMA_HEAP")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_HEAP_PATH));
        log::info!("DMA buffer heap: {}", path.display());
        path
    })
}

// Define the necessary constants from the C header.
const DMA_HEAP_IOC_MAGIC: u8 = b'H';
const DMA_BUF_BASE: u8 = b'b';

const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_WRITE: u64 = 2;
const DMA_BUF_SYNC_RW: u64 = DMA_BUF_SYNC_READ | DMA_BUF_SYNC_WRITE;
const DMA_BUF_SYNC_START: u64 = 0 << 2;
const DMA_BUF_SYNC_END: u64 = 1 << 2;

// Define the ioctl request codes using the nix macro.
nix::ioctl_readwrite!(
    dma_heap_alloc,
    DMA_HEAP_IOC_MAGIC,
    0x0,
    DmaHeapAllocationData
);
nix::ioctl_write_ptr!(dma_buf_sync, DMA_BUF_BASE, 0, DmaBufSync);
// Rockchip CONFIG_DMABUF_PARTIAL ABI. Required: there is no whole-buffer fallback.
nix::ioctl_write_ptr!(dma_buf_sync_partial, DMA_BUF_BASE, 2, DmaBufSyncPartial);

#[repr(C)]
struct DmaBufSyncPartial {
    flags: u64,
    offset: u32,
    len: u32,
}
const _: () = assert!(std::mem::size_of::<DmaBufSyncPartial>() == 16);

#[repr(C)]
#[derive(Debug, Default)]
struct DmaHeapAllocationData {
    len: u64,
    fd: i32,
    fd_flags: u32,
    heap_flags: u64,
}

#[repr(C)]
#[derive(Debug, Default)]
struct DmaBufSync {
    flags: u64,
}

/// A DMA-BUF mapping which owns its FD. Imported mappings are read-only.
///
/// CPU slices are available only through access guards. Callers must arrange
/// device completion for the accessed cache lines and avoid submitting those
/// lines or recycling the buffer until all relevant guards have dropped. SYNC handles cache maintenance and
/// registered implicit fences, not arbitrary device ownership or buffer reuse.
#[derive(Debug)]
pub struct MappedDmaBuffer {
    fd: OwnedFd,
    ptr: NonNull<c_void>,
    size: usize,
    // Serialize read scopes too: one reader's END must not run while another
    // reader is still using the mapping. Separate mappings/FD aliases remain
    // the caller's responsibility.
    readers: Mutex<()>,
}

impl MappedDmaBuffer {
    /// Duplicates an imported FD and maps `size` bytes read-only.
    pub fn map_read_only(fd: std::os::fd::BorrowedFd<'_>, size: usize) -> std::io::Result<Self> {
        let fd = fd.try_clone_to_owned()?;
        Self::map_owned(fd, size, ProtFlags::PROT_READ).map_err(std::io::Error::from)
    }

    fn map_owned(fd: OwnedFd, size: usize, prot: ProtFlags) -> Result<Self, nix::Error> {
        let length = NonZeroUsize::new(size).ok_or(nix::errno::Errno::EINVAL)?;
        // SAFETY: the mapping owns the FD and unmaps exactly this region on drop.
        let ptr = unsafe { mmap(None, length, prot, MapFlags::MAP_SHARED, &fd, 0)? };
        Ok(Self {
            fd,
            ptr,
            size,
            readers: Mutex::new(()),
        })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// Begins a read scope. END runs on drop, including during unwinding.
    /// Do not nest read scopes on the same mapping: they are serialized.
    /// Persistent sync errors abort the process; EINTR/EAGAIN are retried.
    pub fn read(&self) -> CpuReadAccess<'_> {
        // This lock protects access scope ordering, not data that could become
        // inconsistent after a panic. The previous guard still issued END.
        let lock = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        self.sync(DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
        CpuReadAccess {
            mapping: self,
            _lock: lock,
        }
    }

    /// Begins a read scope covering only `N` ascending, non-overlapping byte
    /// ranges; the device may still write the rest of the buffer. The caller
    /// owns the cache lines touched by the ranges until the guard drops.
    /// Serialized with other read scopes like `read()`.
    /// Requires the kernel's `DMA_BUF_IOCTL_SYNC_PARTIAL`; aborts without it.
    pub fn read_ranges<const N: usize>(&self, ranges: [Range<usize>; N]) -> CpuReadRanges<'_, N> {
        self.check_ranges(&ranges);
        let lock = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        self.sync_ranges(DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ, &ranges);
        CpuReadRanges {
            mapping: self,
            ranges,
            _lock: lock,
        }
    }

    /// Ranges must be in bounds, ascending and non-overlapping; empty ones are allowed.
    fn check_ranges(&self, ranges: &[Range<usize>]) {
        let mut end = 0;
        for r in ranges {
            assert!(
                end <= r.start && r.start <= r.end && r.end <= self.size,
                "DMA-BUF range {r:?} out of bounds, unordered or overlapping (size {})",
                self.size
            );
            assert!(
                r.end <= u32::MAX as usize,
                "DMA-BUF range {r:?} beyond the u32 sync ABI"
            );
            end = r.end;
        }
    }

    fn sync_ranges(&self, flags: u64, ranges: &[Range<usize>]) {
        for r in ranges.iter().filter(|r| !r.is_empty()) {
            if let Err(e) = self.sync_range(flags, r) {
                self.sync_failed("DMA_BUF_IOCTL_SYNC_PARTIAL", flags, e);
            }
        }
    }

    fn sync_range(&self, flags: u64, r: &Range<usize>) -> Result<(), nix::errno::Errno> {
        let args = DmaBufSyncPartial {
            flags,
            offset: r.start as u32,
            len: (r.end - r.start) as u32,
        };
        loop {
            // SAFETY: owned fd, checked bounds and the kernel's 16-byte ABI.
            match unsafe { dma_buf_sync_partial(self.fd.as_raw_fd(), &args) } {
                Err(nix::errno::Errno::EINTR | nix::errno::Errno::EAGAIN) => continue,
                result => return result.map(|_| ()),
            }
        }
    }

    fn sync_failed(&self, operation: &str, flags: u64, err: nix::errno::Errno) -> ! {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr().lock(),
            "fatal {operation}: fd={}, flags={flags:#x}: {err}",
            self.fd.as_raw_fd()
        );
        std::process::abort();
    }

    fn sync(&self, flags: u64) {
        let sync_data = DmaBufSync { flags };
        loop {
            // SAFETY: the FD is owned and the ioctl argument has the UAPI layout.
            match unsafe { dma_buf_sync(self.fd.as_raw_fd(), &sync_data) } {
                Ok(_) => return,
                Err(nix::errno::Errno::EINTR | nix::errno::Errno::EAGAIN) => continue,
                Err(err) => self.sync_failed("DMA_BUF_IOCTL_SYNC", flags, err),
            }
        }
    }
}

impl AsRawFd for MappedDmaBuffer {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl AsFd for MappedDmaBuffer {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Drop for MappedDmaBuffer {
    fn drop(&mut self) {
        // SAFETY: guards borrow this mapping and cannot outlive it.
        if let Err(e) = unsafe { munmap(self.ptr, self.size) } {
            log::error!("Failed to unmap DMA buffer: {e}");
        }
    }
}

// SAFETY: the owned mapping can move between threads. Shared CPU access is
// read-only and serialized; writable access requires an exclusive borrow.
// Device access and other aliases must obey the ownership contract above.
unsafe impl Send for MappedDmaBuffer {}
unsafe impl Sync for MappedDmaBuffer {}

/// Read-only CPU access, ending before the borrowed mapping can be destroyed.
#[must_use = "keep the guard alive for the entire CPU access"]
pub struct CpuReadAccess<'a> {
    mapping: &'a MappedDmaBuffer,
    _lock: MutexGuard<'a, ()>,
}

impl Deref for CpuReadAccess<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: START completed; the slice is bounded by this guard's borrow.
        unsafe { slice::from_raw_parts(self.mapping.ptr.as_ptr().cast(), self.mapping.size) }
    }
}

impl Drop for CpuReadAccess<'_> {
    fn drop(&mut self) {
        // The lock is released after END, when fields are dropped.
        self.mapping.sync(DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
    }
}

/// Read-only CPU access to `N` synchronized, ascending, disjoint ranges.
#[must_use = "keep the guard alive for the entire CPU access"]
pub struct CpuReadRanges<'a, const N: usize> {
    mapping: &'a MappedDmaBuffer,
    ranges: [Range<usize>; N],
    _lock: MutexGuard<'a, ()>,
}

impl<const N: usize> CpuReadRanges<'_, N> {
    /// One slice per range, in the order given.
    pub fn slices(&self) -> [&[u8]; N] {
        let base = self.mapping.ptr.as_ptr().cast::<u8>();
        // SAFETY: ranges were checked to be in bounds after a successful
        // START, and the slices cannot outlive this guard's borrow.
        std::array::from_fn(|i| unsafe {
            let r = &self.ranges[i];
            slice::from_raw_parts(base.add(r.start), r.len())
        })
    }
}

impl<const N: usize> Drop for CpuReadRanges<'_, N> {
    fn drop(&mut self) {
        // The lock is released after END, when fields are dropped.
        self.mapping
            .sync_ranges(DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ, &self.ranges);
    }
}

/// Write-only CPU access to `N` synchronized, ascending, disjoint ranges.
#[must_use = "keep the guard alive for the entire CPU access"]
pub struct CpuWriteRanges<'a, const N: usize> {
    mapping: &'a mut MappedDmaBuffer,
    ranges: [Range<usize>; N],
}

impl<const N: usize> CpuWriteRanges<'_, N> {
    /// One mutable slice per range, in the order given. Like `write()`, do
    /// not read previous contents through them.
    pub fn slices(&mut self) -> [&mut [u8]; N] {
        let base = self.mapping.ptr.as_ptr().cast::<u8>();
        // SAFETY: ranges were checked to be in bounds and non-overlapping, and
        // the slices cannot outlive this guard's exclusive borrow.
        std::array::from_fn(|i| unsafe {
            let r = &self.ranges[i];
            slice::from_raw_parts_mut(base.add(r.start), r.len())
        })
    }
}

impl<const N: usize> Drop for CpuWriteRanges<'_, N> {
    fn drop(&mut self) {
        self.mapping
            .sync_ranges(DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE, &self.ranges);
    }
}

/// Writable CPU access. A write-only scope must not read previous contents;
/// use `read_write()` for read-modify-write operations or partial rendering.
#[must_use = "keep the guard alive for the entire CPU access"]
pub struct CpuWriteAccess<'a> {
    mapping: &'a mut MappedDmaBuffer,
    direction: u64,
}

impl Deref for CpuWriteAccess<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: START completed and this guard exclusively borrows the mapping.
        unsafe { slice::from_raw_parts(self.mapping.ptr.as_ptr().cast(), self.mapping.size) }
    }
}

impl DerefMut for CpuWriteAccess<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: the mutable slice cannot outlive the exclusive guard borrow.
        unsafe { slice::from_raw_parts_mut(self.mapping.ptr.as_ptr().cast(), self.mapping.size) }
    }
}

impl Drop for CpuWriteAccess<'_> {
    fn drop(&mut self) {
        self.mapping.sync(DMA_BUF_SYNC_END | self.direction);
    }
}

/// Heap-allocated DMA-BUF with a writable mapping and scoped CPU access.
///
/// Every access guard retries EINTR/EAGAIN on START and END. Other sync errors
/// abort the process, including on drop; allocation and mapping remain fallible.
#[derive(Debug)]
pub struct DmaBuffer {
    mapping: MappedDmaBuffer,
}

impl DmaBuffer {
    /// Allocates from the process-wide heap selected by [`default_heap_path`].
    pub fn new(size: usize) -> Result<Self, nix::Error> {
        Self::new_in_heap(default_heap_path(), size)
    }

    /// Allocates from an explicit DMA heap using the standard Linux heap ABI.
    pub fn new_in_heap(heap_path: &Path, size: usize) -> Result<Self, nix::Error> {
        Self::allocate(heap_path, size).map_err(|err| {
            log::error!(
                "DMA allocation: heap={}, size={size}: {err}",
                heap_path.display()
            );
            err
        })
    }

    fn allocate(heap_path: &Path, size: usize) -> Result<Self, nix::Error> {
        NonZeroUsize::new(size).ok_or(nix::errno::Errno::EINVAL)?;
        let heap_fd = open(heap_path, OFlag::O_RDWR | OFlag::O_CLOEXEC, Mode::empty())?;
        let mut alloc_data = DmaHeapAllocationData {
            len: size as u64,
            fd_flags: (OFlag::O_CLOEXEC | OFlag::O_RDWR).bits() as u32,
            ..Default::default()
        };
        // SAFETY: valid heap FD and allocation ioctl argument.
        unsafe {
            dma_heap_alloc(heap_fd.as_raw_fd(), &mut alloc_data)?;
        }
        // SAFETY: successful allocation transfers ownership of this new FD.
        let fd = unsafe { OwnedFd::from_raw_fd(alloc_data.fd) };
        let mapping =
            MappedDmaBuffer::map_owned(fd, size, ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)?;
        Ok(Self { mapping })
    }

    pub fn size(&self) -> usize {
        self.mapping.size()
    }

    pub fn read(&self) -> CpuReadAccess<'_> {
        self.mapping.read()
    }

    /// Begins write-only CPU access. Do not read previous contents through the
    /// returned slice. Device submission must follow the guard's drop.
    pub fn write(&mut self) -> CpuWriteAccess<'_> {
        self.access_mut(DMA_BUF_SYNC_WRITE)
    }

    /// Begins write-only CPU access to `N` ascending, non-overlapping byte
    /// ranges, leaving the rest of the buffer to the device. The caller owns
    /// the cache lines touched by the ranges until the guard drops; END
    /// publishes them before the caller may submit them to a device.
    /// Requires the kernel's `DMA_BUF_IOCTL_SYNC_PARTIAL`; aborts without it.
    pub fn write_ranges<const N: usize>(
        &mut self,
        ranges: [Range<usize>; N],
    ) -> CpuWriteRanges<'_, N> {
        self.mapping.check_ranges(&ranges);
        self.mapping
            .sync_ranges(DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE, &ranges);
        CpuWriteRanges {
            mapping: &mut self.mapping,
            ranges,
        }
    }

    /// Begins CPU access which may read and modify existing contents.
    pub fn read_write(&mut self) -> CpuWriteAccess<'_> {
        self.access_mut(DMA_BUF_SYNC_RW)
    }

    fn access_mut(&mut self, direction: u64) -> CpuWriteAccess<'_> {
        self.mapping.sync(DMA_BUF_SYNC_START | direction);
        CpuWriteAccess {
            mapping: &mut self.mapping,
            direction,
        }
    }
}

impl AsRawFd for DmaBuffer {
    fn as_raw_fd(&self) -> RawFd {
        self.mapping.as_raw_fd()
    }
}

impl AsFd for DmaBuffer {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.mapping.as_fd()
    }
}
