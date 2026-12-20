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
use std::path::{Path, PathBuf};

use ext2::{Layout, LayoutSource};

use crate::arch::host_page_size;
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
    /// Region size {0} is not a multiple of 2 MiB
    Unaligned(u32),
    /// Cannot reserve the region: {0}
    Reserve(std::io::Error),
    /// Cannot open {0:?}: {1}
    Open(PathBuf, std::io::Error),
    /// Mapping of {1} bytes at {0:#x} is not a page-aligned range of the region
    BadMapping(u64, u64),
    /// Cannot map {0:?}: {1}
    Map(PathBuf, std::io::Error),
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
}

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

/// Creates the region of the ext2 file system of the directory `root` and maps all of it.
pub fn map_region(root: &Path, config: &PmemExt2Config) -> Result<Ext2Region, Ext2DirError> {
    let (region, layout, metadata) = prepare(root, config)?;
    map_all(&region, root, &layout, metadata)?;
    Ok(region)
}

/// The region with its metadata in place or the layout's to map, and the mappings to make.
fn prepare(
    root: &Path,
    config: &PmemExt2Config,
) -> Result<(Ext2Region, Layout, Metadata), Ext2DirError> {
    match &config.layout {
        None => build(root, config),
        Some(dir) => read_layout(Path::new(dir)),
    }
}

/// Maps every mapping of `layout` over `region`.
fn map_all(
    region: &Ext2Region,
    root: &Path,
    layout: &Layout,
    metadata: Metadata,
) -> Result<(), Ext2DirError> {
    let mut files = OpenFiles::new(root, metadata);
    for m in &layout.mappings {
        map_over(region, layout, m, &mut files)?;
    }
    Ok(())
}

/// Builds the file system's metadata in a region of its own. The files' layout lists their
/// mappings by path.
fn build(
    root: &Path,
    config: &PmemExt2Config,
) -> Result<(Ext2Region, Layout, Metadata), Ext2DirError> {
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
    Ok((region, layout, Metadata::InRegion))
}

/// Reads the prebuilt layout in the directory `dir`, and reserves its region.
fn read_layout(dir: &Path) -> Result<(Ext2Region, Layout, Metadata), Ext2DirError> {
    let mappings = dir.join(ext2::MAPPINGS_FILE);
    let layout = File::open(&mappings)
        .map_err(anyhow::Error::from)
        .and_then(ext2::Layout::read)
        .map_err(|e| Ext2DirError::ReadLayout(mappings, e))?;
    check_aligned(layout.size)?;
    let metadata_path = dir.join(ext2::METADATA_FILE);
    let metadata =
        File::open(&metadata_path).map_err(|e| Ext2DirError::Open(metadata_path.clone(), e))?;

    let len = layout.size as usize;
    // Private anonymous memory: what no mapping covers is free space of the file system, which
    // reads as the zero page and takes no memory.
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
    Ok((
        Ext2Region {
            ptr: ptr.cast(),
            len,
        },
        layout,
        Metadata::File(metadata_path, metadata),
    ))
}

/// The guest-physical address and size of a pmem region must be multiples of 2 MiB.
fn check_aligned(size: u32) -> Result<(), Ext2DirError> {
    if u64::from(size) % super::device::Pmem::ALIGNMENT != 0 {
        return Err(Ext2DirError::Unaligned(size));
    }
    Ok(())
}

/// The files a layout maps, opened as their mappings come: a file larger than 12 blocks has
/// several mappings one after another, and is opened once for them.
struct OpenFiles<'a> {
    root: &'a Path,
    metadata: Metadata,
    /// The file of the last mapping.
    last: Option<(PathBuf, File)>,
}

impl<'a> OpenFiles<'a> {
    fn new(root: &'a Path, metadata: Metadata) -> Self {
        Self {
            root,
            metadata,
            last: None,
        }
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
                    let file =
                        File::open(&path).map_err(|e| Ext2DirError::Open(path.clone(), e))?;
                    // Closes the previous file.
                    self.last = Some((path, file));
                }
                let (path, file) = self.last.as_ref().expect("set above");
                Ok((path, file))
            }
        }
    }
}

/// Maps mapping `m` of `layout` over `region`, replacing what is there.
fn map_over(
    region: &Ext2Region,
    layout: &Layout,
    m: &ext2::LayoutMapping,
    files: &mut OpenFiles,
) -> Result<(), Ext2DirError> {
    let page = host_page_size() as u64;
    let in_region = m
        .mem_offset
        .checked_add(m.length)
        .is_some_and(|end| end <= region.len as u64);
    if !in_region || !m.mem_offset.is_multiple_of(page) || !m.file_offset.is_multiple_of(page) {
        return Err(Ext2DirError::BadMapping(m.mem_offset, m.length));
    }
    let (path, file) = files.get(layout, m.source)?;
    let file_offset = libc::off_t::try_from(m.file_offset)
        .map_err(|_| Ext2DirError::BadMapping(m.mem_offset, m.length))?;
    // SAFETY: the range lies within the region, which owns it; `MAP_FIXED` replaces what is
    // there, which nothing refers to but the region. The result is checked.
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
        };
        let (region, layout, metadata) = prepare(src.as_path(), &config).unwrap();
        assert_eq!(region.len, 16 << 20);
        map_all(&region, src.as_path(), &layout, metadata).unwrap();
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
        let out = TempDir::new().unwrap();
        let built = ext2::Builder {
            blocks_per_group: BLOCKS_PER_GROUP,
            inodes_per_group: INODES_PER_GROUP,
            size: BLOCK_GROUP_SIZE,
            root_dir: Some(src.as_path().to_path_buf()),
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
        let (expected, _) = built.into_file_layout().unwrap();
        // SAFETY: `expected` is a valid mapping of its size, only read here.
        let expected = unsafe { std::slice::from_raw_parts(expected.as_ptr(), expected.size()) };

        let config = PmemExt2Config {
            size_mib: None,
            root_entries: None,
            layout: Some(out.as_path().to_str().unwrap().to_string()),
        };
        let (region, layout, metadata) = prepare(src.as_path(), &config).unwrap();
        map_all(&region, src.as_path(), &layout, metadata).unwrap();
        assert_eq!(check_files(&region, src.as_path(), &layout), 3);
        // Everything but the files is the metadata as built, free space included: zero.
        let mut region_bytes = bytes(&region).to_vec();
        let mut expected = expected.to_vec();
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
    fn test_missing_layout_file() {
        let src = source_dir();
        let config = PmemExt2Config {
            size_mib: None,
            root_entries: None,
            layout: Some(src.as_path().join("nowhere").to_str().unwrap().to_string()),
        };
        assert!(matches!(
            map_region(src.as_path(), &config).unwrap_err(),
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
        };
        assert!(matches!(
            map_region(src.as_path(), &config).unwrap_err(),
            Ext2DirError::Open(path, _) if path.ends_with("a/small")
        ));
    }
}
