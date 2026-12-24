# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0
"""Check pagemap RSS counting and its agreement with smaps on stable mappings."""

import ctypes
import mmap
import os
from pathlib import Path

from host_tools.pagemap import (
    PAGE_SIZE,
    ProcessRss,
    _resident_pages,
    guest_memory_mappings,
)

THP_PMD_SIZE = Path("/sys/kernel/mm/transparent_hugepage/hpage_pmd_size")


def test_resident_pages(monkeypatch):
    """Count present pages, excluding zero pages and swap entries."""
    monkeypatch.setattr("host_tools.pagemap._zero_pfns", lambda: (42, 1024))
    monkeypatch.setattr("host_tools.pagemap._PMD_SIZE", 512 * PAGE_SIZE)
    present = (1 << 63) | (1 << 55)  # Present and soft-dirty.
    entries = [0, 1 << 61, (1 << 62) | 17]
    # PFN 42 is the small zero page; [1024, 1536) is the huge zero page.
    entries.extend(present | pfn for pfn in (42, 43, 1023, 1024, 1535, 1536))
    data = b"".join(entry.to_bytes(8, "little") for entry in entries)
    assert _resident_pages(b"") == 0
    assert _resident_pages(data) == 3  # PFNs 43, 1023 and 1536.


def test_guest_memory_mappings():
    """Find guest memory mapped from a memory file with anonymous memory over its holes."""
    # Two regions, of 6 and 2 pages of the file, each starting or ending with a hole, and
    # with anonymous memory of something else right after the second.
    maps = b"""\
01000-02000 rw-p 00000000 00:00 0
10000-11000 rw-p 00000000 00:00 0
11000-12000 rw-p 00001000 00:2a 77                       /jail/mem.src
12000-15000 ---p 00000000 00:00 0
15000-16000 rw-p 00005000 00:2a 77                       /jail/mem.src
18000-19000 rw-p 00000000 00:00 0
20000-21000 rw-p 00006000 00:2a 77                       /jail/mem.src
21000-22000 rw-p 00000000 00:00 0
22000-24000 r--p 00000000 00:00 0
24000-25000 rw-p 00000000 00:2a 78                       /jail/other
25000-26000 rw-p 00000000 00:00 0                        [heap]
""".splitlines()
    assert guest_memory_mappings(maps, 77, 0x8000) == {
        (0x10000, 0x11000),
        (0x11000, 0x12000),
        (0x12000, 0x15000),
        (0x15000, 0x16000),
        (0x20000, 0x21000),
        (0x21000, 0x22000),
    }
    assert guest_memory_mappings(maps, 79, 0x8000) == set()

    # The second region right below the first, as mmap places it, and other memory below.
    maps = b"""\
08000-10000 rw-p 00000000 00:00 0
10000-12000 rw-p 00006000 00:2a 77                       /jail/mem.src
12000-18000 rw-p 00000000 00:2a 77                       /jail/mem.src
18000-19000 rw-p 00000000 00:00 0
""".splitlines()
    assert guest_memory_mappings(maps, 77, 0x8000) == {
        (0x10000, 0x12000),
        (0x12000, 0x18000),
    }


def map_private(length, fileno=-1):
    """Map `length` bytes privately and return the mapping and its address."""
    mapping = mmap.mmap(fileno, length, flags=mmap.MAP_PRIVATE)
    # a flag Python's own allocations lack keeps the mapping in a VMA of its own
    mapping.madvise(mmap.MADV_DONTFORK)
    return mapping, ctypes.addressof(ctypes.c_char.from_buffer(mapping))


def smaps_rss(addr):
    """Return the smaps Rss of this process's mapping containing `addr`."""
    smaps = Path("/proc/self/smaps").read_text(encoding="utf-8", errors="replace")
    inside = False
    for line in smaps.splitlines():
        head = line.split(maxsplit=1)[0]
        if not head.endswith(":"):
            start, end = (int(bound, 16) for bound in head.split("-"))
            inside = start <= addr < end
        elif inside and head == "Rss:":
            return int(line.split()[1]) * 1024
    raise LookupError(hex(addr))


def test_pagemap_rss_matches_smaps(tmp_path):
    """
    Check ProcessRss against smaps where pagemap reports pages smaps does not
    count: read faults on anonymous memory map the zero page, or the huge zero
    page in a THP-advised range.
    """
    mappings = []

    anon, addr = map_private(16 * PAGE_SIZE)
    for page in range(16):
        _ = anon[page * PAGE_SIZE]
    anon[: 8 * PAGE_SIZE] = b"x" * (8 * PAGE_SIZE)
    mappings.append((anon, addr))

    if THP_PMD_SIZE.exists():
        pmd = int(THP_PMD_SIZE.read_text(encoding="ascii"))
        thp, base = map_private(2 * pmd)
        offset = -base % pmd
        thp.madvise(mmap.MADV_HUGEPAGE, offset, pmd)
        _ = thp[offset]
        mappings.append((thp, base + offset))

    backing = tmp_path / "backing"
    backing.write_bytes(b"y" * (64 * PAGE_SIZE))
    with backing.open("rb") as file:
        file_map, addr = map_private(64 * PAGE_SIZE, file.fileno())
    for page in range(32):
        _ = file_map[page * PAGE_SIZE]
    mappings.append((file_map, addr))

    rss = ProcessRss(os.getpid())
    try:
        for _, addr in mappings:
            sampled = rss.sample(lambda start, end, addr=addr: not start <= addr < end)
            assert sampled == smaps_rss(addr), hex(addr)
    finally:
        rss.close()
