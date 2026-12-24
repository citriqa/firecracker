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
//!
//! A device restored from a snapshot can also have its layout left open: the region is reserved
//! and registered with a userfaultfd, and accesses to it wait until a layout is named while the
//! microVM runs (`Ext2Mapper::name_layout`).

use std::ffi::OsString;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;

use ext2::{Layout, LayoutSource};
use userfaultfd::{Event as UffdEvent, IoctlFlags, Uffd, UffdBuilder};
use vmm_sys_util::eventfd::EventFd;

use crate::arch::host_page_size;
use crate::logger::warn;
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
    /// The layout cannot be left open without a userfaultfd that can serve the region: {0}
    OpenWithoutUserfaultfd(userfaultfd::Error),
    /// The layout cannot be left open without a seccomp filter for the pmem_mapper thread
    OpenWithoutFilter,
    /// The device has no open layout: it was not restored with one, or the layout is named already
    LayoutNotOpen,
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
/// built at start is built here. With an open layout (`PmemExt2Config::layout_is_open`), no file
/// is read.
pub fn reserve_region(
    root: &Path,
    config: &PmemExt2Config,
) -> Result<(Ext2Region, Ext2Files), Ext2DirError> {
    let (region, source) = match (&config.layout, config.region_size_mib) {
        (None, None) => {
            let (region, layout) = build(root, config)?;
            (region, Some(FilesSource::Built(layout)))
        }
        (None, Some(region_size_mib)) => (reserve(region_len(region_size_mib))?, None),
        (Some(dir), region_size_mib) => {
            let (region, layout) = reserve_layout(Path::new(dir), region_size_mib)?;
            (region, Some(FilesSource::Prebuilt(layout)))
        }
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
    /// `None` if the layout is open.
    source: Option<FilesSource>,
}

/// Where the mappings of a region come from.
#[derive(Debug)]
enum FilesSource {
    /// A file system built at start: its metadata is in the region, its files' layout is this.
    Built(Layout),
    /// A prebuilt layout.
    Prebuilt(PrebuiltLayout),
}

/// A prebuilt layout of which only the header is read.
#[derive(Debug)]
struct PrebuiltLayout {
    /// Its directory.
    dir: PathBuf,
    mappings_path: PathBuf,
    /// Its `mappings` file.
    mappings: File,
    /// The size of its file system, which that file's header gave.
    size: u32,
}

impl PrebuiltLayout {
    /// Opens the `mappings` file of the layout in the directory `dir` and reads its header.
    fn open(dir: &Path) -> Result<Self, Ext2DirError> {
        let mappings_path = dir.join(ext2::MAPPINGS_FILE);
        let read_error = |e| Ext2DirError::ReadLayout(mappings_path.clone(), e);
        let mappings = File::open(&mappings_path).map_err(|e| read_error(e.into()))?;
        let (size, _) = Layout::read_header(&mappings).map_err(read_error)?;
        check_aligned(size)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            mappings_path,
            mappings,
            size,
        })
    }

    /// Checks that the file system fits a region of `len` bytes.
    fn check_fits(&self, len: usize) -> Result<(), Ext2DirError> {
        if self.size as usize > len {
            return Err(Ext2DirError::RegionTooSmall(self.size, len));
        }
        Ok(())
    }
}

impl Ext2Files {
    /// Whether the region's layout is open: `map` then needs `lazy`.
    pub fn layout_is_open(&self) -> bool {
        self.source.is_none()
    }

    /// Reads and checks the region's layout and maps its files. With `lazy`, the region is
    /// registered with a userfaultfd and this returns at once, with the thread that maps the files
    /// on the first access to them (`Ext2Mapper`). Without it, or if no userfaultfd can serve the
    /// region, every file is mapped before this returns. If the layout is open, there is nothing to
    /// map yet: the thread waits for a layout (`Ext2Mapper::name_layout`), and without `lazy` or a
    /// userfaultfd this fails.
    ///
    /// # Safety
    ///
    /// The region from `reserve_region` must stay mapped until this returns and, if it returns a
    /// mapper, until the mapper is dropped: both map files over it (`MAP_FIXED`).
    pub unsafe fn map(self, lazy: Option<LazyMapping>) -> Result<Option<Ext2Mapper>, Ext2DirError> {
        let Self {
            root,
            region,
            source,
        } = self;
        let Some(source) = source else {
            let lazy = lazy.ok_or(Ext2DirError::OpenWithoutFilter)?;
            let uffd =
                register_userfaultfd(region).map_err(Ext2DirError::OpenWithoutUserfaultfd)?;
            return Ext2Mapper::spawn_open(uffd, region, root, lazy).map(Some);
        };
        let (layout, mut files) = source.open(root, region.len)?;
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
}

impl FilesSource {
    /// The layout of a region of `region_len` bytes, its mappings checked against the region, and
    /// the files below `root` they map.
    fn open(self, root: PathBuf, region_len: usize) -> Result<(Layout, OpenFiles), Ext2DirError> {
        // The file system's size: a layout's may be smaller than its region, whose rest is no
        // part of it, and no mapping may reach there.
        let (layout, metadata, fs_len) = match self {
            Self::Built(layout) => (layout, Metadata::InRegion, region_len),
            Self::Prebuilt(prebuilt) => {
                let fs_len = prebuilt.size as usize;
                let (layout, metadata) = read_layout(prebuilt)?;
                (layout, metadata, fs_len)
            }
        };
        check_mappings(&layout, fs_len)?;
        let files = OpenFiles::new(root, metadata)?;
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
        // The mapping thread reads faults until none is left, and then waits in poll.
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

/// The thread that serves the faults of a region registered with a userfaultfd, for as long as the
/// device exists: it maps the mapping a fault is on. A fault in free space, or past the file
/// system's end, gets the zero page.
///
/// It maps nothing before it is needed. A guest reads few of the files of a large directory, and
/// each `mmap` takes the process's `mmap_lock`, for which the vCPUs' own faults wait: mapping
/// the rest in the background delayed small programs by more than the faults it spared them, and
/// cost CPU time in all. A program that reads many files can start a little later without it.
///
/// So the files must exist as long as the microVM runs. The layout's files stay open or mapped
/// (`LazyFiles`) meanwhile, which keeps a Nix store path from being garbage collected, and with a
/// layout all that it refers to.
///
/// With an open layout, the thread first waits until one is named (`name_layout`), and leaves the
/// faults waiting meanwhile.
///
/// Dropping the handle stops the thread and waits for it: the region must stay mapped until then.
#[derive(Debug)]
pub struct Ext2Mapper {
    /// Takes the directory of the layout to the thread, as long as the layout is open. Dropping it
    /// unnamed ends the thread.
    open_layout: Option<Sender<PathBuf>>,
    /// Signalled to stop the thread once it serves faults.
    stop: EventFd,
    thread: Option<JoinHandle<()>>,
}

impl Ext2Mapper {
    /// Spawns the thread for a region with the given layout and files.
    fn spawn(
        uffd: Uffd,
        region: RegionRange,
        layout: Layout,
        files: OpenFiles,
        lazy: LazyMapping,
    ) -> Result<Self, Ext2DirError> {
        Self::spawn_with(uffd, region, lazy, None, || Some((layout, files)))
    }

    /// Spawns the thread for a region whose layout, of the directory `root`, is still open. A
    /// layout that is refused panics, as a file that cannot be mapped does: the guest's accesses
    /// to the region could never complete.
    fn spawn_open(
        uffd: Uffd,
        region: RegionRange,
        root: PathBuf,
        lazy: LazyMapping,
    ) -> Result<Self, Ext2DirError> {
        let (sender, receiver) = mpsc::channel::<PathBuf>();
        let id = lazy.id.clone();
        Self::spawn_with(uffd, region, lazy, Some(sender), move || {
            // Fails if the sender is dropped: the device is, with its layout still open.
            let dir = receiver.recv().ok()?;
            let opened = PrebuiltLayout::open(&dir).and_then(|layout| {
                layout.check_fits(region.len)?;
                FilesSource::Prebuilt(layout).open(root, region.len)
            });
            Some(opened.unwrap_or_else(|err| panic!("pmem {id}: {err}")))
        })
    }

    /// Spawns the thread, which first gets its layout and files from `open`, or ends if there are
    /// none. Its seccomp filter does not allow what reading a layout takes, so it applies the
    /// filter only after. Until then it takes no input from the guest: it reads the first fault
    /// from the userfaultfd later.
    fn spawn_with(
        uffd: Uffd,
        region: RegionRange,
        lazy: LazyMapping,
        open_layout: Option<Sender<PathBuf>>,
        open: impl FnOnce() -> Option<(Layout, OpenFiles)> + Send + 'static,
    ) -> Result<Self, Ext2DirError> {
        let LazyMapping { id, seccomp_filter } = lazy;
        let stop = EventFd::new(libc::EFD_NONBLOCK).map_err(Ext2DirError::Spawn)?;
        let thread_stop = stop.try_clone().map_err(Ext2DirError::Spawn)?;
        let thread = std::thread::Builder::new()
            .name(format!("fc_pmem_{id}"))
            .spawn(move || {
                let Some((layout, files)) = open() else {
                    return;
                };
                let mut work = LazyFiles {
                    uffd,
                    region,
                    mapped: vec![false; layout.mappings.len()],
                    layout,
                    files,
                    id,
                    stop: thread_stop,
                };
                if let Err(err) = apply_filter(&seccomp_filter) {
                    panic!("Failed to apply seccomp filter on pmem mapper: {err}");
                }
                work.run();
            })
            .map_err(Ext2DirError::Spawn)?;
        Ok(Self {
            open_layout,
            stop,
            thread: Some(thread),
        })
    }

    /// Names the open layout: hands the directory `dir` of a prebuilt layout to the thread,
    /// without waiting for it. Whether the thread can use the layout shows only later: it panics
    /// if not.
    pub fn name_layout(&mut self, dir: PathBuf) -> Result<(), Ext2DirError> {
        self.open_layout
            .take()
            .ok_or(Ext2DirError::LayoutNotOpen)?
            .send(dir)
            .expect("the pmem mapping thread ended before its layout was named");
        Ok(())
    }
}

impl Drop for Ext2Mapper {
    fn drop(&mut self) {
        // Ends the thread if its layout is still open.
        self.open_layout = None;
        // Only a full counter could make this fail, and nothing else writes to it.
        self.stop
            .write(1)
            .expect("cannot stop the pmem mapping thread");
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
    /// Signalled to stop (`Ext2Mapper`).
    stop: EventFd,
}

impl LazyFiles {
    /// Serves the faults as they come, until the thread is to stop. Dropping `self` then closes
    /// the userfaultfd.
    fn run(&mut self) {
        loop {
            let mut fds = [self.uffd.as_raw_fd(), self.stop.as_raw_fd()].map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            // SAFETY: two valid pollfds; no timeout, as either descriptor wakes it.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("pmem {}: cannot wait for faults: {err}", self.id);
            }
            if fds[1].revents != 0 {
                return;
            }
            self.serve_faults();
        }
    }

    /// Serves the pending faults.
    fn serve_faults(&mut self) {
        loop {
            let event = match self.uffd.read_event() {
                Ok(Some(event)) => event,
                Ok(None) => return,
                Err(err) => panic!("pmem {}: cannot read a userfaultfd event: {err}", self.id),
            };
            // Only missing-page faults are registered for.
            let UffdEvent::Pagefault { addr, .. } = event else {
                continue;
            };
            let offset = (addr as usize)
                .checked_sub(self.region.ptr as usize)
                .filter(|offset| *offset < self.region.len)
                .unwrap_or_else(|| {
                    panic!("pmem {}: fault at {addr:?} outside the region", self.id)
                });
            match self.containing(offset) {
                Some(i) => self.map(i),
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

    /// Maps mapping `i`, unless an earlier fault has, and wakes the faults on it. A mapping that
    /// fails panics: the guest's access to it could never complete.
    fn map(&mut self, i: usize) {
        let m = &self.layout.mappings[i];
        if !self.mapped[i] {
            if let Err(err) = map_over(self.region, &self.layout, m, &mut self.files) {
                panic!("pmem {}: {err}", self.id);
            }
            self.mapped[i] = true;
        }
        let len = u64_to_usize(m.length).next_multiple_of(host_page_size());
        // SAFETY: the range lies within the region (`check_mappings`).
        let start = unsafe { self.region.ptr.add(u64_to_usize(m.mem_offset)) };
        if let Err(err) = self.uffd.wake(start.cast(), len) {
            panic!("pmem {}: cannot wake a fault: {err}", self.id);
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
) -> Result<(Ext2Region, PrebuiltLayout), Ext2DirError> {
    let layout = PrebuiltLayout::open(dir)?;
    let len = region_size_mib.map_or(layout.size as usize, region_len);
    layout.check_fits(len)?;
    Ok((reserve(len)?, layout))
}

/// The length in bytes of a region of `region_size_mib`, which `PmemExt2Config::validate` checked
/// to be a multiple of 2 MiB.
fn region_len(region_size_mib: u32) -> usize {
    u64_to_usize(u64::from(region_size_mib) << 20)
}

/// Reserves a region of `len` bytes, to map a layout's files over.
fn reserve(len: usize) -> Result<Ext2Region, Ext2DirError> {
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
    Ok(Ext2Region {
        ptr: ptr.cast(),
        len,
    })
}

/// Reads the mappings of a prebuilt layout and opens its metadata.
fn read_layout(prebuilt: PrebuiltLayout) -> Result<(Layout, Metadata), Ext2DirError> {
    let PrebuiltLayout {
        dir,
        mappings_path,
        mappings,
        size,
    } = prebuilt;
    // SAFETY: the layout stays unchanged while the microVM runs, as the files it maps do
    // (`PmemExt2Config::layout`).
    let layout = match unsafe { Layout::map(&mappings) } {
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
        let source = files.source.expect("the layout is not open");
        let (layout, mut files) = source.open(files.root, region.len).unwrap();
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
        let (eager, layout) = map_eagerly(src.as_path(), &config);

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
        // How often this process maps the source's file `name`.
        let mapped = |name: &str| {
            let path = src.as_path().join(name);
            std::fs::read_to_string("/proc/self/maps")
                .unwrap()
                .lines()
                .filter(|line| line.ends_with(&format!(" {}", path.display())))
                .count()
        };
        // The eager region has one mapping of the small file, and two of the big one.
        assert_eq!((mapped("a/small"), mapped("a/big")), (1, 2));
        // Reading the small file maps it, and nothing else.
        let small = layout
            .mappings
            .iter()
            .find(|m| match m.source {
                LayoutSource::File(p) => layout.path(p) == Path::new("a/small"),
                LayoutSource::Metadata => false,
            })
            .unwrap();
        let start = u64_to_usize(small.mem_offset);
        assert_eq!(&bytes(&region)[start..start + 5], b"hello");
        assert_eq!((mapped("a/small"), mapped("a/big")), (2, 2));
        // Reading every page faults on files, metadata and free space alike.
        assert!(
            bytes(&region) == bytes(&eager),
            "lazily mapped region differs"
        );
        // Dropping it stops the thread, which waits for faults.
        drop(mapper);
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

    /// The region of a device of `region_size_mib` with an open layout, for the directory `root`,
    /// and its mapper, as a restore creates them. Bind both, region first, as with `map_region`.
    fn open_region(root: &Path, region_size_mib: u32) -> (Ext2Region, Ext2Mapper) {
        let config = PmemExt2Config {
            region_size_mib: Some(region_size_mib),
            ..Default::default()
        };
        let lazy = LazyMapping {
            id: "open".into(),
            seccomp_filter: Arc::new(vec![]),
        };
        let (region, mapper) = map_region(root, &config, Some(lazy)).unwrap();
        (region, mapper.expect("an open layout has a mapper"))
    }

    #[test]
    fn test_open_layout() {
        let src = source_dir();
        let (out, _) = prebuilt_layout(src.as_path());
        // Larger than the layout: the rest reads as zeros.
        let region_mib = 3 * (BLOCK_GROUP_SIZE >> 20);
        let (eager, _) = map_eagerly(src.as_path(), &sized_layout_config(&out, region_mib));

        let (region, mut mapper) = open_region(src.as_path(), region_mib);
        assert_eq!(region.len, eager.len);
        let region_bytes = bytes(&region);
        std::thread::scope(|s| {
            let reader = s.spawn(|| region_bytes.to_vec());
            // An access waits for the layout; it does not read zeros.
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!reader.is_finished(), "read a region without a layout");

            mapper.name_layout(out.as_path().to_path_buf()).unwrap();
            assert!(reader.join().unwrap() == bytes(&eager), "region differs");
        });

        // Named once and for all.
        assert!(matches!(
            mapper.name_layout(out.as_path().to_path_buf()),
            Err(Ext2DirError::LayoutNotOpen)
        ));
        drop(mapper);
    }

    #[test]
    fn test_open_layout_dropped_unnamed() {
        let src = source_dir();
        // Joins the waiting thread.
        let (_region, mapper) = open_region(src.as_path(), 2);
        drop(mapper);
    }

    #[test]
    fn test_open_layout_refused() {
        let src = source_dir();
        let (out, _) = prebuilt_layout(src.as_path());
        let fs_mib = BLOCK_GROUP_SIZE >> 20;
        let missing = out.as_path().join("nowhere");
        for (dir, region_mib, message) in [
            (missing.as_path(), fs_mib, "Cannot read the layout"),
            (out.as_path(), fs_mib - 2, "does not fit the region"),
        ] {
            let (_region, mut mapper) = open_region(src.as_path(), region_mib);
            mapper.name_layout(dir.to_path_buf()).unwrap();
            // The panic ends the process outside of tests, which unwind.
            let panic = mapper.thread.take().unwrap().join().unwrap_err();
            let panic = panic.downcast_ref::<String>().unwrap();
            assert!(panic.contains(message), "{panic}");
        }
    }

    #[test]
    fn test_open_layout_needs_lazy_mapping() {
        let src = source_dir();
        let config = PmemExt2Config {
            region_size_mib: Some(2),
            ..Default::default()
        };
        assert!(matches!(
            map_region(src.as_path(), &config, None).unwrap_err(),
            Ext2DirError::OpenWithoutFilter
        ));
    }

    #[test]
    fn test_name_layout_not_open() {
        let src = source_dir();
        let (out, _) = prebuilt_layout(src.as_path());
        let lazy = LazyMapping {
            id: "named".into(),
            seccomp_filter: Arc::new(vec![]),
        };
        let (_region, mapper) =
            map_region(src.as_path(), &layout_config(&out), Some(lazy)).unwrap();
        // As in `test_lazy`.
        let mut mapper = mapper.expect("no userfaultfd, mapped eagerly");
        assert!(matches!(
            mapper.name_layout(out.as_path().to_path_buf()),
            Err(Ext2DirError::LayoutNotOpen)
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
