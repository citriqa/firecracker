// Copyright 2026 citriqa
// SPDX-License-Identifier: Apache-2.0

//! The memory region of an ext2 pmem device (`PmemExt2Config`): an ext2 file system of a host
//! directory whose file data is the host's files, mapped read-only into the region, so that the
//! guest reads them from the host's page cache without a copy.
//!
//! The file system's metadata is either built when the device is created, by walking the
//! directory, or read from a layout prebuilt with the `mklayout` tool of the `ext2` crate. Either
//! way the result is a list of mappings (`ext2::Layout`), each a range of a file below the
//! directory or of the prebuilt metadata, mapped over a reservation of the whole region. The
//! files are opened one by one as they are mapped and closed right after: a directory can hold
//! more files than the process may keep open.

use std::ffi::OsString;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use ext2::{Layout, LayoutSource};
use userfaultfd::{Event as UffdEvent, IoctlFlags, Uffd, UffdBuilder};
use vmm_sys_util::eventfd::EventFd;

use crate::arch::host_page_size;
use crate::logger::{info, warn};
use crate::seccomp::{BpfProgram, apply_filter};
use crate::utils::u64_to_usize;
use crate::vmm_config::pmem::PmemExt2Config;

/// Blocks per block group, as crosvm's `--pmem-ext2` and `mklayout` default to: a file system
/// built at start then matches a layout of the same directory.
pub const BLOCKS_PER_GROUP: u32 = 4096;
/// Inodes per block group, as crosvm's `--pmem-ext2` and `mklayout` default to.
pub const INODES_PER_GROUP: u32 = 1024;
/// Size of a block group: the unit of a file system's size.
// The block size is 4096: the cast cannot truncate, and `try_from` is not available in a const.
#[allow(clippy::cast_possible_truncation)]
pub const BLOCK_GROUP_SIZE: u32 = ext2::BLOCK_SIZE as u32 * BLOCKS_PER_GROUP;

#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum Ext2DirError {
    /// Cannot build the ext2 file system: {0:#}
    Build(anyhow::Error),
    /// Cannot read the layout {0:?}: {1:#}
    ReadLayout(PathBuf, anyhow::Error),
    /// The layout {0:?} changed while it was read: its size is {1}, its header's was {2}
    LayoutChanged(PathBuf, u32, u32),
    /// Region size {0} is not a multiple of 2 MiB
    Unaligned(u32),
    /// The file system of {0} bytes does not fit the region of {1} bytes
    RegionTooSmall(u32, usize),
    /// Cannot reserve the region: {0}
    Reserve(std::io::Error),
    /// Cannot open {0:?}: {1}
    Open(PathBuf, std::io::Error),
    /// Mapping of {1} bytes at {0:#x} is not a page-aligned range of the region
    BadMapping(u64, u64),
    /// Cannot map {0:?}: {1}
    Map(PathBuf, std::io::Error),
    /// Cannot spawn the mapping thread: {0}
    Spawn(std::io::Error),
}

/// An ext2 region in this process's memory: unmapped when dropped, unless it is handed over with
/// `into_raw`.
#[derive(Debug)]
pub struct Ext2Region {
    ptr: *mut u8,
    len: usize,
}

impl Ext2Region {
    /// The region's start and length, for the caller to unmap.
    pub fn into_raw(self) -> (*mut u8, usize) {
        let raw = (self.ptr, self.len);
        std::mem::forget(self);
        raw
    }

    fn range(&self) -> RegionRange {
        RegionRange {
            ptr: self.ptr,
            len: self.len,
        }
    }
}

/// Where a region is, for the code that maps into it while its owner keeps it mapped.
#[derive(Debug, Clone, Copy)]
struct RegionRange {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the address of a mapping; the mapping thread uses it only while the region's owner
// keeps the region mapped (`Ext2Mapper` is stopped before the region is unmapped).
unsafe impl Send for RegionRange {}

impl Drop for Ext2Region {
    fn drop(&mut self) {
        // SAFETY: the region owns this mapping, and nothing refers to it any more.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// Where the region's metadata comes from.
enum Metadata {
    /// Built at start, in the region already.
    InRegion,
    /// The `metadata` file of a prebuilt layout.
    File(PathBuf, File),
}

/// What the mapping thread of a device needs, to map its files lazily.
#[derive(Debug)]
pub struct LazyMapping {
    /// The device's id, which names the thread.
    pub id: String,
    /// The thread's seccomp filter (the `pmem_mapper` category).
    pub seccomp_filter: Arc<BpfProgram>,
}

/// Creates the region of the ext2 file system of the directory `root`, with its files still to
/// map (`Ext2Files::map`). With a prebuilt layout, only the header of its `mappings` file is read
/// here, for the file system's size, which the region must fit (`reserve_layout`): the region can
/// be registered with KVM before the mappings are read, so that reading them overlaps the wait
/// for the SRCU grace period which the irqchip starts (see `KvmVm::create_vcpus`). A file system
/// built at start is built here.
pub fn reserve_region(
    root: &Path,
    config: &PmemExt2Config,
) -> Result<(Ext2Region, Ext2Files), Ext2DirError> {
    let (region, source) = match &config.layout {
        None => {
            let (region, layout) = build(root, config)?;
            (region, FilesSource::Built(layout))
        }
        Some(dir) => reserve_layout(Path::new(dir), config.region_size_mib)?,
    };
    let files = Ext2Files {
        root: root.to_path_buf(),
        region: region.range(),
        source,
    };
    Ok((region, files))
}

/// The files of a region from `reserve_region`, still to map.
#[derive(Debug)]
pub struct Ext2Files {
    root: PathBuf,
    region: RegionRange,
    source: FilesSource,
}

/// Where the mappings of a region come from.
#[derive(Debug)]
enum FilesSource {
    /// A file system built at start: its metadata is in the region, its files' layout is this.
    Built(Layout),
    /// A prebuilt layout: its directory, its `mappings` file, and the size of its file system,
    /// which that file's header gave.
    Prebuilt {
        dir: PathBuf,
        mappings_path: PathBuf,
        mappings: File,
        size: u32,
    },
}

impl Ext2Files {
    /// Reads and checks the region's layout and maps its files. With `lazy`, the region is
    /// registered with a userfaultfd and this returns at once, with the thread that maps the files
    /// (`Ext2Mapper`): on the first access to them, or in the background, whichever comes first.
    /// Without it, or if no userfaultfd can serve the region, every file is mapped before this
    /// returns.
    ///
    /// # Safety
    ///
    /// The region from `reserve_region` must stay mapped until this returns and, if it returns a
    /// mapper, until the mapper is dropped: both map files over it (`MAP_FIXED`).
    pub unsafe fn map(self, lazy: Option<LazyMapping>) -> Result<Option<Ext2Mapper>, Ext2DirError> {
        let region = self.region;
        let (layout, mut files) = self.open()?;
        if let Some(lazy) = lazy {
            match register_userfaultfd(region) {
                Ok(uffd) => return Ext2Mapper::spawn(uffd, region, layout, files, lazy).map(Some),
                Err(err) => warn!(
                    "pmem {}: mapping every file before the microVM runs, as no userfaultfd can \
                     serve the region: {err}",
                    lazy.id
                ),
            }
        }
        map_all(region, &layout, &mut files)?;
        Ok(None)
    }

    /// The region's layout, its mappings checked against the region, and the files they map.
    fn open(self) -> Result<(Layout, OpenFiles), Ext2DirError> {
        // The file system's size: a layout's may be smaller than its region, whose rest is no
        // part of it, and no mapping may reach there.
        let (layout, metadata, fs_len) = match self.source {
            FilesSource::Built(layout) => (layout, Metadata::InRegion, self.region.len),
            FilesSource::Prebuilt {
                dir,
                mappings_path,
                mappings,
                size,
            } => {
                let (layout, metadata) = read_layout(&dir, mappings_path, &mappings, size)?;
                (layout, metadata, size as usize)
            }
        };
        check_mappings(&layout, fs_len)?;
        let files = OpenFiles::new(self.root, metadata)?;
        Ok((layout, files))
    }
}

/// Maps every mapping of `layout` over `region`. The mappings must have passed `check_mappings`.
fn map_all(
    region: RegionRange,
    layout: &Layout,
    files: &mut OpenFiles,
) -> Result<(), Ext2DirError> {
    for m in &layout.mappings {
        map_over(region, layout, m, files)?;
    }
    Ok(())
}

/// A userfaultfd that sees the faults of KVM (kernel-mode faults) as well as of this process in
/// `region`, all of which is registered for missing pages.
fn register_userfaultfd(region: RegionRange) -> Result<Uffd, userfaultfd::Error> {
    let uffd = UffdBuilder::new()
        .close_on_exec(true)
        // The mapping thread reads the faults between mappings, without waiting for them.
        .non_blocking(true)
        // KVM's accesses to guest memory are kernel-mode faults.
        .user_mode_only(false)
        .require_ioctls(IoctlFlags::API | IoctlFlags::REGISTER)
        .create()?;
    let ioctls = uffd.register(region.ptr.cast(), region.len)?;
    let needed = IoctlFlags::WAKE | IoctlFlags::ZEROPAGE;
    if !ioctls.contains(needed) {
        return Err(userfaultfd::Error::UnsupportedIoctls(ioctls));
    }
    Ok(uffd)
}

/// The thread that maps the files of a region registered with a userfaultfd, and maps the file a
/// fault is on before the next. Until it is started (`Ext2MapperStart`) it maps only what faults;
/// then it maps every file in the background as well, the metadata first (`LazyFiles::run`). A
/// fault in free space, or past the file system's end, gets the zero page. Once every file is
/// mapped, the thread closes the userfaultfd, which releases what is left registered (the free
/// space and what lies past the end, which then faults as ordinary memory) and lets the faults
/// that came meanwhile retry, and ends.
///
/// Dropping the handle stops the thread and waits for it: the region must stay mapped until then.
#[derive(Debug)]
pub struct Ext2Mapper {
    stop: Arc<AtomicBool>,
    /// Starts the background mapping, and wakes the thread to stop.
    start: Arc<EventFd>,
    thread: Option<JoinHandle<()>>,
}

/// Starts an `Ext2Mapper`'s background mapping. Every `mmap` of it takes the process's
/// `mmap_lock`, which creating threads needs too (their stacks): started before the vCPU threads
/// are, it delayed starting 16 of them by 2 ms. Start it once they run.
#[derive(Debug)]
pub struct Ext2MapperStart(Arc<EventFd>);

impl Ext2MapperStart {
    /// Starts the background mapping, if the mapper still runs.
    pub fn start(&self) {
        if let Err(err) = self.0.write(1) {
            warn!("pmem: cannot start mapping in the background: {err}");
        }
    }
}

impl Ext2Mapper {
    /// A handle that starts the background mapping (`Ext2MapperStart`).
    pub fn start_handle(&self) -> Ext2MapperStart {
        Ext2MapperStart(self.start.clone())
    }

    fn spawn(
        uffd: Uffd,
        region: RegionRange,
        layout: Layout,
        files: OpenFiles,
        lazy: LazyMapping,
    ) -> Result<Self, Ext2DirError> {
        let stop = Arc::new(AtomicBool::new(false));
        let start = EventFd::new(libc::EFD_NONBLOCK).map_err(Ext2DirError::Spawn)?;
        let thread_start = start.try_clone().map_err(Ext2DirError::Spawn)?;
        let mut work = LazyFiles::new(
            uffd,
            region,
            layout,
            files,
            lazy.id.clone(),
            stop.clone(),
            thread_start,
        );
        let thread = std::thread::Builder::new()
            .name(format!("fc_pmem_{}", lazy.id))
            .spawn(move || {
                if let Err(err) = apply_filter(&lazy.seccomp_filter) {
                    panic!("Failed to apply seccomp filter on pmem mapper: {err}");
                }
                work.run();
            })
            .map_err(Ext2DirError::Spawn)?;
        Ok(Self {
            stop,
            start: Arc::new(start),
            thread: Some(thread),
        })
    }
}

impl Drop for Ext2Mapper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes the thread if it waits to be started.
        if let Err(err) = self.start.write(1) {
            warn!("pmem: cannot wake the mapping thread to stop it: {err}");
        }
        if let Some(thread) = self.thread.take() {
            // A panic of the thread has been reported by the panic hook already.
            let _ = thread.join();
        }
    }
}

/// The state of the mapping thread.
struct LazyFiles {
    uffd: Uffd,
    region: RegionRange,
    layout: Layout,
    files: OpenFiles,
    /// Whether each mapping of the layout is mapped.
    mapped: Vec<bool>,
    id: String,
    stop: Arc<AtomicBool>,
    /// Signalled to start the background mapping, or to stop (`Ext2Mapper`).
    start: EventFd,
}

impl LazyFiles {
    fn new(
        uffd: Uffd,
        region: RegionRange,
        layout: Layout,
        files: OpenFiles,
        id: String,
        stop: Arc<AtomicBool>,
        start: EventFd,
    ) -> Self {
        let mapped = vec![false; layout.mappings.len()];
        Self {
            uffd,
            region,
            layout,
            files,
            mapped,
            id,
            stop,
            start,
        }
    }

    /// Serves the faults until the background mapping is started, then maps every mapping,
    /// serving the faults that come meanwhile first. Returns when all are mapped or the thread is
    /// to stop; dropping `self` then closes the userfaultfd.
    fn run(&mut self) {
        let mut faults = self.serve_until_started();
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        let start = std::time::Instant::now();
        // The metadata first, which mounting and looking files up need before any file's data,
        // then the files, each in region order.
        let is_metadata = |m: &ext2::LayoutMapping| m.source == LayoutSource::Metadata;
        let metadata = self.layout.mappings.iter().enumerate();
        let metadata = metadata.filter(|(_, m)| is_metadata(m)).map(|(i, _)| i);
        let files = self.layout.mappings.iter().enumerate();
        let files = files.filter(|(_, m)| !is_metadata(m)).map(|(i, _)| i);
        let order: Vec<usize> = metadata.chain(files).collect();
        for i in order {
            faults += self.serve_faults();
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            self.map(i, false);
        }
        info!(
            "pmem {}: {} mappings done {} us after the start, {faults} faults served in all",
            self.id,
            self.layout.mappings.len(),
            start.elapsed().as_micros()
        );
    }

    /// Serves the faults as they come until the start event is signalled, and returns how many
    /// there were.
    fn serve_until_started(&mut self) -> usize {
        let mut faults = 0;
        loop {
            faults += self.serve_faults();
            match self.start.read() {
                Ok(_) => return faults,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("pmem {}: cannot read the start event: {err}", self.id),
            }
            let mut fds = [
                libc::pollfd {
                    fd: self.uffd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.start.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: two valid pollfds; no timeout, as either descriptor wakes it.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    panic!("pmem {}: cannot wait for faults: {err}", self.id);
                }
            }
        }
    }

    /// Serves the pending faults, and returns how many there were.
    fn serve_faults(&mut self) -> usize {
        let mut faults = 0;
        loop {
            let event = match self.uffd.read_event() {
                Ok(Some(event)) => event,
                Ok(None) => return faults,
                Err(err) => panic!("pmem {}: cannot read a userfaultfd event: {err}", self.id),
            };
            // Only missing-page faults are registered for.
            let UffdEvent::Pagefault { addr, .. } = event else {
                continue;
            };
            faults += 1;
            let offset = (addr as usize)
                .checked_sub(self.region.ptr as usize)
                .filter(|offset| *offset < self.region.len)
                .unwrap_or_else(|| {
                    panic!("pmem {}: fault at {addr:?} outside the region", self.id)
                });
            match self.containing(offset) {
                Some(i) => self.map(i, true),
                None => self.zero_page(offset),
            }
        }
    }

    /// The mapping whose pages contain `offset`, if one does. The layout has them in region order.
    fn containing(&self, offset: usize) -> Option<usize> {
        let page = host_page_size();
        let i = self
            .layout
            .mappings
            .partition_point(|m| u64_to_usize(m.mem_offset) <= offset)
            .checked_sub(1)?;
        let m = &self.layout.mappings[i];
        let end = u64_to_usize(m.mem_offset + m.length).next_multiple_of(page);
        (offset < end).then_some(i)
    }

    /// Maps mapping `i` unless it is mapped already, and with `wake`, wakes the faults on it. A
    /// mapping that fails panics: the guest's access to it could never complete.
    fn map(&mut self, i: usize, wake: bool) {
        let m = &self.layout.mappings[i];
        if !self.mapped[i] {
            if let Err(err) = map_over(self.region, &self.layout, m, &mut self.files) {
                panic!("pmem {}: {err}", self.id);
            }
            self.mapped[i] = true;
        }
        if wake {
            let len = u64_to_usize(m.length).next_multiple_of(host_page_size());
            // SAFETY: the range lies within the region (`check_mappings`).
            let start = unsafe { self.region.ptr.add(u64_to_usize(m.mem_offset)) };
            if let Err(err) = self.uffd.wake(start.cast(), len) {
                panic!("pmem {}: cannot wake a fault: {err}", self.id);
            }
        }
    }

    /// Fills the page at `offset`, free space of the file system or past its end, with zeros,
    /// and wakes the faults on it.
    fn zero_page(&mut self, offset: usize) {
        let page = host_page_size();
        // SAFETY: the page lies within the region (`serve_faults`).
        let start = unsafe { self.region.ptr.add(offset / page * page) };
        // SAFETY: the page is free space of the region (or past the file system), where nothing
        // is mapped and which nothing refers to.
        match unsafe { self.uffd.zeropage(start.cast(), page, true) } {
            Ok(_) => {}
            // Filled for an earlier fault on it, whose wake-up this fault came too late for.
            Err(userfaultfd::Error::ZeropageFailed(errno)) if errno as i32 == libc::EEXIST => {
                if let Err(err) = self.uffd.wake(start.cast(), page) {
                    panic!("pmem {}: cannot wake a fault: {err}", self.id);
                }
            }
            Err(err) => panic!("pmem {}: cannot fill free space: {err}", self.id),
        }
    }
}

/// Builds the file system's metadata in a region of its own. The files' layout lists their
/// mappings by path.
fn build(root: &Path, config: &PmemExt2Config) -> Result<(Ext2Region, Layout), Ext2DirError> {
    let size_mib = config
        .size_mib
        .expect("an ext2 config without a layout has a size");
    let builder = ext2::Builder {
        blocks_per_group: BLOCKS_PER_GROUP,
        inodes_per_group: INODES_PER_GROUP,
        // Validated against u32 by `PmemExt2Config::validate`.
        size: size_mib << 20,
        root_dir: Some(root.to_path_buf()),
        root_entries: config
            .root_entries
            .as_ref()
            .map(|names| names.iter().map(OsString::from).collect()),
        reproducible: None,
    };
    let (mem, layout) = builder
        .allocate_memory()
        .and_then(|region| region.build())
        .and_then(|region| region.into_file_layout())
        .map_err(Ext2DirError::Build)?;
    check_aligned(layout.size)?;
    let region = Ext2Region {
        ptr: mem.as_ptr(),
        len: mem.size(),
    };
    // The region unmaps it, as the mapping would.
    std::mem::forget(mem);
    Ok((region, layout))
}

/// Reserves the region of the prebuilt layout in the directory `dir`: of `region_size_mib`, if
/// given, which the file system must fit, or else of the file system's size, which the header of
/// its `mappings` file gives. The mappings are read later (`read_layout`).
fn reserve_layout(
    dir: &Path,
    region_size_mib: Option<u32>,
) -> Result<(Ext2Region, FilesSource), Ext2DirError> {
    let mappings_path = dir.join(ext2::MAPPINGS_FILE);
    let read_error = |e| Ext2DirError::ReadLayout(mappings_path.clone(), e);
    let mappings = File::open(&mappings_path).map_err(|e| read_error(e.into()))?;
    let (size, _) = Layout::read_header(&mappings).map_err(read_error)?;
    check_aligned(size)?;

    // Validated as a multiple of 2 MiB by `PmemExt2Config::validate`.
    let len = region_size_mib.map_or(size as usize, |mib| u64_to_usize(u64::from(mib) << 20));
    if size as usize > len {
        return Err(Ext2DirError::RegionTooSmall(size, len));
    }
    // Private anonymous memory: what no mapping covers, free space of the file system or what
    // lies past its end, reads as the zero page and takes no memory.
    // SAFETY: a new mapping at an address the kernel chooses; the result is checked.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(Ext2DirError::Reserve(std::io::Error::last_os_error()));
    }
    let region = Ext2Region {
        ptr: ptr.cast(),
        len,
    };
    let source = FilesSource::Prebuilt {
        dir: dir.to_path_buf(),
        mappings_path,
        mappings,
        size,
    };
    Ok((region, source))
}

/// Reads the mappings of the prebuilt layout in the directory `dir`, from its `mappings` file,
/// whose header gave the size `size` of its file system (`reserve_layout`), and opens its
/// metadata.
fn read_layout(
    dir: &Path,
    mappings_path: PathBuf,
    mappings: &File,
    size: u32,
) -> Result<(Layout, Metadata), Ext2DirError> {
    // SAFETY: the layout stays unchanged while the microVM runs, as the files it maps do
    // (`PmemExt2Config::layout`).
    let layout = match unsafe { Layout::map(mappings) } {
        Ok(layout) => layout,
        Err(e) => return Err(Ext2DirError::ReadLayout(mappings_path, e)),
    };
    // Read again with the mappings: a file changed since would describe another file system
    // than the one the region was reserved for.
    if layout.size != size {
        return Err(Ext2DirError::LayoutChanged(
            mappings_path,
            layout.size,
            size,
        ));
    }
    let metadata_path = dir.join(ext2::METADATA_FILE);
    let metadata =
        File::open(&metadata_path).map_err(|e| Ext2DirError::Open(metadata_path.clone(), e))?;
    Ok((layout, Metadata::File(metadata_path, metadata)))
}

/// The guest-physical address and size of a pmem region must be multiples of 2 MiB.
fn check_aligned(size: u32) -> Result<(), Ext2DirError> {
    if u64::from(size) % super::device::Pmem::ALIGNMENT != 0 {
        return Err(Ext2DirError::Unaligned(size));
    }
    Ok(())
}

/// The files a layout maps, opened as their mappings come: a file larger than 12 blocks has
/// several mappings one after another (only metadata, its indirect blocks, between them), and is
/// opened once for them.
struct OpenFiles {
    /// The directory the layout's paths are relative to, for messages.
    root: PathBuf,
    /// That directory, which the files are opened from (`Layout::open`).
    root_dir: File,
    metadata: Metadata,
    /// The file of the last mapping.
    last: Option<(PathBuf, File)>,
}

impl OpenFiles {
    /// The files below `root`, which is opened here.
    fn new(root: PathBuf, metadata: Metadata) -> Result<Self, Ext2DirError> {
        // Only to resolve paths from: no access to the directory's contents is needed.
        let root_dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(&root)
            .map_err(|e| Ext2DirError::Open(root.clone(), e))?;
        Ok(Self {
            root,
            root_dir,
            metadata,
            last: None,
        })
    }

    /// The path and file of a mapping of `layout` from `source`.
    fn get(
        &mut self,
        layout: &Layout,
        source: LayoutSource,
    ) -> Result<(&Path, &File), Ext2DirError> {
        match source {
            LayoutSource::Metadata => match &self.metadata {
                Metadata::File(path, file) => Ok((path, file)),
                // `ext2::MemRegionWithFiles::into_file_layout` lists files only.
                Metadata::InRegion => {
                    unreachable!("metadata mapping of a file system built at start")
                }
            },
            LayoutSource::File(p) => {
                let path = self.root.join(layout.path(p));
                if self.last.as_ref().is_none_or(|(last, _)| *last != path) {
                    // Below the root, not through a symlink: the kernel checks the path.
                    let file = layout
                        .open(&self.root_dir, p)
                        .map_err(|e| Ext2DirError::Open(path.clone(), e))?;
                    // Closes the previous file.
                    self.last = Some((path, file));
                }
                let (path, file) = self.last.as_ref().expect("set above");
                Ok((path, file))
            }
        }
    }
}

/// Checks that every mapping of `layout` is a page-aligned range of a region of `len` bytes, from
/// a page-aligned offset of its source, and that no two mappings share a page. A layout has its
/// mappings in region order, so one pass checks that each starts after the page the previous
/// ended in.
fn check_mappings(layout: &Layout, len: usize) -> Result<(), Ext2DirError> {
    let page = host_page_size() as u64;
    let mut previous_end = 0;
    for m in &layout.mappings {
        let bad = || Ext2DirError::BadMapping(m.mem_offset, m.length);
        let end = m.mem_offset.checked_add(m.length).ok_or_else(bad)?;
        if end > len as u64
            || m.length == 0
            || !m.mem_offset.is_multiple_of(page)
            || !m.file_offset.is_multiple_of(page)
            || libc::off_t::try_from(m.file_offset).is_err()
            || m.mem_offset < previous_end
        {
            return Err(bad());
        }
        previous_end = end.next_multiple_of(page);
    }
    Ok(())
}

/// Maps mapping `m` of `layout` over `region`, replacing what is there. The mapping must have
/// passed `check_mappings`.
fn map_over(
    region: RegionRange,
    layout: &Layout,
    m: &ext2::LayoutMapping,
    files: &mut OpenFiles,
) -> Result<(), Ext2DirError> {
    let (path, file) = files.get(layout, m.source)?;
    let file_offset = libc::off_t::try_from(m.file_offset).expect("checked by check_mappings");
    // SAFETY: the range lies within the region (`check_mappings`), which its owner keeps mapped;
    // `MAP_FIXED` replaces what is there, which nothing refers to but the region. The result is
    // checked.
    let ptr = unsafe {
        libc::mmap(
            region.ptr.add(u64_to_usize(m.mem_offset)).cast(),
            u64_to_usize(m.length),
            libc::PROT_READ,
            libc::MAP_SHARED | libc::MAP_FIXED,
            file.as_fd().as_raw_fd(),
            file_offset,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(Ext2DirError::Map(
            path.to_path_buf(),
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{FileExt, symlink};

    use vmm_sys_util::tempdir::TempDir;

    use super::*;

    /// A directory with an empty file, a small one, one with indirect blocks (several mappings)
    /// in a subdirectory, a symlink, and one entry left out by `root_entries`.
    fn source_dir() -> TempDir {
        let dir = TempDir::new().unwrap();
        let root = dir.as_path();
        std::fs::create_dir(root.join("a")).unwrap();
        std::fs::write(root.join("a/small"), b"hello").unwrap();
        let big: Vec<u8> = (0..20 * ext2::BLOCK_SIZE + 123)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        std::fs::write(root.join("a/big"), big).unwrap();
        File::create(root.join("empty")).unwrap();
        symlink("a/small", root.join("link")).unwrap();
        std::fs::write(root.join("excluded"), b"not here").unwrap();
        dir
    }

    /// The region of `config`, mapped at once, and its layout.
    fn map_eagerly(root: &Path, config: &PmemExt2Config) -> (Ext2Region, Layout) {
        let (region, files) = reserve_region(root, config).unwrap();
        let (layout, mut files) = files.open().unwrap();
        map_all(region.range(), &layout, &mut files).unwrap();
        (region, layout)
    }

    /// The region of `config` with its files mapped, as a pmem device has it. Bind both, region
    /// first: the mapper is then dropped before the region.
    fn map_region(
        root: &Path,
        config: &PmemExt2Config,
        lazy: Option<LazyMapping>,
    ) -> Result<(Ext2Region, Option<Ext2Mapper>), Ext2DirError> {
        let (region, files) = reserve_region(root, config)?;
        // SAFETY: the region is returned along with the mapper, which the caller drops first.
        let mapper = unsafe { files.map(lazy) }?;
        Ok((region, mapper))
    }

    fn entries() -> Option<Vec<String>> {
        Some(["a", "empty", "link"].map(String::from).to_vec())
    }

    /// The region's bytes.
    fn bytes(region: &Ext2Region) -> &[u8] {
        // SAFETY: the region is mapped readable for as long as it lives.
        unsafe { std::slice::from_raw_parts(region.ptr, region.len) }
    }

    /// Checks that each file mapping of `layout` shows the file's bytes in `region`, and returns
    /// how many file mappings there are.
    fn check_files(region: &Ext2Region, root: &Path, layout: &Layout) -> usize {
        let mut files = 0;
        for m in &layout.mappings {
            let LayoutSource::File(p) = m.source else {
                continue;
            };
            assert_ne!(layout.path(p), Path::new("excluded"));
            let mut expected = vec![0u8; u64_to_usize(m.length)];
            File::open(root.join(layout.path(p)))
                .unwrap()
                .read_exact_at(&mut expected, m.file_offset)
                .unwrap();
            let start = u64_to_usize(m.mem_offset);
            assert_eq!(&bytes(region)[start..start + expected.len()], &expected[..]);
            files += 1;
        }
        files
    }

    #[test]
    fn test_built_at_start() {
        let src = source_dir();
        let config = PmemExt2Config {
            size_mib: Some(16),
            root_entries: entries(),
            layout: None,
            region_size_mib: None,
        };
        let (region, layout) = map_eagerly(src.as_path(), &config);
        assert_eq!(region.len, 16 << 20);
        // One of "small", two of "big": its 12 direct blocks, and the rest through an indirect
        // block. Empty files and symlinks have none.
        assert_eq!(check_files(&region, src.as_path(), &layout), 3);
        // The superblock, at 1024 bytes into the region.
        assert_eq!(
            &bytes(&region)[1024 + 56..1024 + 58],
            &0xef53u16.to_le_bytes()
        );
    }

    #[test]
    fn test_prebuilt_layout() {
        let src = source_dir();
        let (out, expected) = prebuilt_layout(src.as_path());

        let config = layout_config(&out);
        let (region, layout) = map_eagerly(src.as_path(), &config);
        assert_eq!(check_files(&region, src.as_path(), &layout), 3);
        // Everything but the files is the metadata as built, free space included: zero.
        let mut region_bytes = bytes(&region).to_vec();
        let mut expected = expected;
        for m in &layout.mappings {
            if let LayoutSource::File(_) = m.source {
                let range = u64_to_usize(m.mem_offset)..u64_to_usize(m.mem_offset + m.length);
                region_bytes[range.clone()].fill(0);
                expected[range].fill(0);
            }
        }
        assert!(region_bytes == expected, "metadata differs from the build");
    }

    #[test]
    fn test_lazy() {
        let src = source_dir();
        let (out, _) = prebuilt_layout(src.as_path());
        let config = layout_config(&out);
        let (eager, _) = map_eagerly(src.as_path(), &config);

        let (region, mapper) = map_region(
            src.as_path(),
            &config,
            Some(LazyMapping {
                id: "lazy".into(),
                seccomp_filter: Arc::new(vec![]),
            }),
        )
        .unwrap();
        // Needs a userfaultfd that sees kernel-mode faults: access to /dev/userfaultfd, or
        // CAP_SYS_PTRACE.
        assert!(mapper.is_some(), "no userfaultfd, mapped eagerly");
        // Not started, the thread maps only what faults: reading every page faults on files,
        // metadata and free space alike.
        assert!(
            bytes(&region) == bytes(&eager),
            "lazily mapped region differs"
        );
        // Dropping it wakes the thread waiting to be started, and stops it.
        drop(mapper);
    }

    #[test]
    fn test_lazy_started() {
        let src = source_dir();
        let (out, _) = prebuilt_layout(src.as_path());
        let config = layout_config(&out);
        let (eager, _) = map_eagerly(src.as_path(), &config);

        let (region, mapper) = map_region(
            src.as_path(),
            &config,
            Some(LazyMapping {
                id: "started".into(),
                seccomp_filter: Arc::new(vec![]),
            }),
        )
        .unwrap();
        // As in `test_lazy`.
        let mapper = mapper.expect("no userfaultfd, mapped eagerly");
        mapper.start_handle().start();
        // Started, the thread maps every file by itself, then ends.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !mapper.thread.as_ref().unwrap().is_finished() {
            assert!(std::time::Instant::now() < deadline, "not done after 10 s");
            std::thread::yield_now();
        }
        assert!(
            bytes(&region) == bytes(&eager),
            "region mapped in the background differs"
        );
    }

    /// A layout of `source_dir`, written by the ext2 crate into a new directory, and the region
    /// the crate built for it, before any file is mapped.
    fn prebuilt_layout(src: &Path) -> (TempDir, Vec<u8>) {
        let out = TempDir::new().unwrap();
        let built = ext2::Builder {
            blocks_per_group: BLOCKS_PER_GROUP,
            inodes_per_group: INODES_PER_GROUP,
            size: BLOCK_GROUP_SIZE,
            root_dir: Some(src.to_path_buf()),
            root_entries: entries().map(|e| e.into_iter().map(OsString::from).collect()),
            reproducible: Some(ext2::ReproducibleMetadata {
                uid: 0,
                gid: 0,
                time: 1,
                uuid: [7; 16],
            }),
        }
        .allocate_memory()
        .unwrap()
        .build()
        .unwrap();
        built.write_layout(out.as_path()).unwrap();
        let (mem, _) = built.into_file_layout().unwrap();
        // SAFETY: `mem` is a valid mapping of its size, only read here.
        let mem = unsafe { std::slice::from_raw_parts(mem.as_ptr(), mem.size()) }.to_vec();
        (out, mem)
    }

    /// The configuration of a device from the layout in `out`.
    fn layout_config(out: &TempDir) -> PmemExt2Config {
        PmemExt2Config {
            size_mib: None,
            root_entries: None,
            layout: Some(out.as_path().to_str().unwrap().to_string()),
            region_size_mib: None,
        }
    }

    #[test]
    fn test_missing_layout_file() {
        let src = source_dir();
        let config = PmemExt2Config {
            size_mib: None,
            root_entries: None,
            layout: Some(src.as_path().join("nowhere").to_str().unwrap().to_string()),
            region_size_mib: None,
        };
        assert!(matches!(
            map_region(src.as_path(), &config, None).unwrap_err(),
            Ext2DirError::ReadLayout(..)
        ));
    }

    #[test]
    fn test_file_gone_after_layout() {
        let src = source_dir();
        let out = TempDir::new().unwrap();
        ext2::Builder {
            blocks_per_group: BLOCKS_PER_GROUP,
            inodes_per_group: INODES_PER_GROUP,
            size: BLOCK_GROUP_SIZE,
            root_dir: Some(src.as_path().to_path_buf()),
            root_entries: entries().map(|e| e.into_iter().map(OsString::from).collect()),
            reproducible: None,
        }
        .allocate_memory()
        .unwrap()
        .build()
        .unwrap()
        .write_layout(out.as_path())
        .unwrap();
        std::fs::remove_file(src.as_path().join("a/small")).unwrap();
        let config = PmemExt2Config {
            size_mib: None,
            root_entries: None,
            layout: Some(out.as_path().to_str().unwrap().to_string()),
            region_size_mib: None,
        };
        assert!(matches!(
            map_region(src.as_path(), &config, None).unwrap_err(),
            Ext2DirError::Open(path, _) if path.ends_with("a/small")
        ));
    }

    #[test]
    fn test_layout_changed_after_reserve() {
        let src = source_dir();
        let (out, _) = prebuilt_layout(src.as_path());
        let (region, files) = reserve_region(src.as_path(), &layout_config(&out)).unwrap();
        assert_eq!(region.len, BLOCK_GROUP_SIZE as usize);
        // The file system's size in the header (after the 8-byte magic) changes before the
        // mappings are read.
        let size = 2 * BLOCK_GROUP_SIZE;
        std::fs::OpenOptions::new()
            .write(true)
            .open(out.as_path().join(ext2::MAPPINGS_FILE))
            .unwrap()
            .write_all_at(&size.to_le_bytes(), 8)
            .unwrap();
        // SAFETY: the region lives until the end of the test; nothing is mapped over it.
        let err = unsafe { files.map(None) }.unwrap_err();
        assert!(
            matches!(
                err,
                Ext2DirError::LayoutChanged(_, s, was) if s == size && was == BLOCK_GROUP_SIZE
            ),
            "{err}"
        );
    }

    /// The layout of `out` in a region of `region_size_mib`.
    fn sized_layout_config(out: &TempDir, region_size_mib: u32) -> PmemExt2Config {
        PmemExt2Config {
            region_size_mib: Some(region_size_mib),
            ..layout_config(out)
        }
    }

    #[test]
    fn test_region_larger_than_layout() {
        let src = source_dir();
        let (out, _) = prebuilt_layout(src.as_path());
        let (fitting, _) = map_eagerly(src.as_path(), &layout_config(&out));
        let fs_len = fitting.len;
        let config = sized_layout_config(&out, 3 * (BLOCK_GROUP_SIZE >> 20));

        // The file system at the start of the region, zeros after it.
        let (eager, _) = map_eagerly(src.as_path(), &config);
        assert_eq!(eager.len, 3 * fs_len);
        assert!(bytes(&eager)[..fs_len] == bytes(&fitting)[..]);
        assert!(bytes(&eager)[fs_len..].iter().all(|b| *b == 0));

        // The mapping thread serves the faults past the file system's end as free space.
        let (region, mapper) = map_region(
            src.as_path(),
            &config,
            Some(LazyMapping {
                id: "larger".into(),
                seccomp_filter: Arc::new(vec![]),
            }),
        )
        .unwrap();
        // As in `test_lazy`.
        assert!(mapper.is_some(), "no userfaultfd, mapped eagerly");
        assert!(
            bytes(&region) == bytes(&eager),
            "lazily mapped region differs"
        );
        drop(mapper);
    }

    #[test]
    fn test_region_smaller_than_layout() {
        let src = source_dir();
        let (out, _) = prebuilt_layout(src.as_path());
        let region_mib = (BLOCK_GROUP_SIZE >> 20) - 2;
        assert!(matches!(
            map_region(src.as_path(), &sized_layout_config(&out, region_mib), None).unwrap_err(),
            Ext2DirError::RegionTooSmall(s, len)
                if s == BLOCK_GROUP_SIZE && len == u64_to_usize(u64::from(region_mib) << 20)
        ));
    }

    /// A layout of metadata mappings at `(mem_offset, length)`, in this order in its file.
    fn metadata_layout(mappings: &[(u64, u64)]) -> Layout {
        let mut bytes = b"cvext2l1".to_vec();
        bytes.extend_from_slice(&(16u32 << 20).to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(mappings.len()).unwrap().to_le_bytes());
        for &(mem_offset, length) in mappings {
            for field in [mem_offset, 0, length] {
                bytes.extend_from_slice(&field.to_le_bytes());
            }
            // An empty path: metadata.
            bytes.extend_from_slice(&0u32.to_le_bytes());
        }
        Layout::read(&bytes[..]).unwrap()
    }

    #[test]
    fn test_check_mappings_overlap() {
        let page = host_page_size() as u64;
        let len = 16 << 20;
        // Mappings in pages of their own pass, whichever order the file has them in.
        let apart = [(0, 100), (page, page)];
        check_mappings(&metadata_layout(&apart), len).unwrap();
        // The first one's second page is the second one's first.
        for overlapping in [[(0, page + 1), (page, 1)], [(page, 1), (0, page + 1)]] {
            assert!(matches!(
                check_mappings(&metadata_layout(&overlapping), len),
                Err(Ext2DirError::BadMapping(offset, 1)) if offset == page
            ));
        }
    }

    #[test]
    fn test_symlink_after_layout() {
        // A directory of the layout's paths replaced by a symlink to it: the paths would still
        // name the same files, but no path is resolved through a symlink.
        let src = source_dir();
        let (out, _) = prebuilt_layout(src.as_path());
        std::fs::rename(src.as_path().join("a"), src.as_path().join("a2")).unwrap();
        symlink("a2", src.as_path().join("a")).unwrap();
        let err = map_region(src.as_path(), &layout_config(&out), None).unwrap_err();
        assert!(
            matches!(
                &err,
                Ext2DirError::Open(path, e)
                    if path.starts_with(src.as_path().join("a"))
                        && e.raw_os_error() == Some(libc::ELOOP)
            ),
            "{err}"
        );
    }
}
