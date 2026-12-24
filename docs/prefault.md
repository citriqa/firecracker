# Populating Guest Memory

Firecracker can populate ranges of guest memory before the microVM runs, so that
the guest's first accesses to them do not have to wait for the host.

## Before boot

The guest's first access to a page of its RAM faults into the host, which
allocates and zeroes the page at that moment, on the vCPU's path. A booting
Linux guest touches the same ranges of its RAM at every boot, a few MiB at the
bottom and at the top. The `prefault` option of the machine configuration lists
such ranges: Firecracker populates them (`MADV_POPULATE_WRITE`) on a thread of
its own while it loads the kernel and creates the devices, and waits for the
thread before the vCPUs start, so populating never competes with the guest.

```console
curl --unix-socket /tmp/firecracker.socket -i \
    -X PUT 'http://localhost/machine-config' \
    -H 'Content-Type: application/json' \
    -d '{
        "vcpu_count": 1,
        "mem_size_mib": 256,
        "huge_pages": "Transparent",
        "prefault": [
            { "start_kib": 0, "size_kib": 16384 },
            { "start_kib": 256000, "size_kib": 6144 }
        ]
    }'
```

Each range is a guest-physical address and a size in KiB, both multiples of the
host page size, and must lie within guest RAM, or the boot fails. With huge
pages, a range covering part of one populates all of it, as the guest's access
would; without them, ranges can follow the guest's accesses page by page.

Populated memory stays allocated until the guest frees it and reports it (free
page reporting of a [balloon device](ballooning.md)): list only what the guest
touches at every boot. To find out what that is, read which pages of the guest
memory mapping of a booted microVM are present (`/proc/<pid>/pagemap`).

The ranges are not applied when restoring a snapshot, which has
[an option of its own](#when-loading-a-snapshot). A failure to populate (for
example `MADV_POPULATE_WRITE` not being available, before Linux 5.14) is logged
as a warning, and the guest faults on the memory as without the option.

## When loading a snapshot

The memory of a microVM restored with the `File` backend is a private mapping of
the memory file. The guest's first access to a page exits to the host, which
maps the file's page, or copies it if the guest writes. MicroVMs restored from
the same snapshot access much the same pages first. The `mem_prefault` field of
`PUT /snapshot/load` lists them:

```console
curl --unix-socket /tmp/firecracker.socket -i \
    -X PUT 'http://localhost/snapshot/load' \
    -H 'Content-Type: application/json' \
    -d '{
        "snapshot_path": "./snapshot_file",
        "mem_backend": {
            "backend_path": "./mem_file",
            "backend_type": "File"
        },
        "resume_vm": true,
        "mem_prefault": {
            "write": [{ "start_kib": 16384, "size_kib": 64 }],
            "read": [
                { "start_kib": 16448, "size_kib": 256 },
                { "start_kib": 20480, "size_kib": 4 }
            ]
        }
    }'
```

The ranges are as above, and those of either list are optional. While
Firecracker restores the devices and vCPUs, a thread copies the pages of the
`write` ranges and maps those of the `read` ranges. Before the vCPUs start,
Firecracker waits for the thread and has KVM map the pages for the guest too
(`KVM_PRE_FAULT_MEMORY`, on hosts with that capability), so that on x86_64, the
guest's first access to them does not exit at all. On arm64, some still do.

- A page that the guest writes should be in `write`: in `read`, its first write
  still exits and copies the page. A page in `write` takes memory in every
  microVM, whether its guest writes it or not.
- To find the pages, restore the snapshot once without the field, let the guest
  do what every restored one does first, and read the entries of guest memory in
  `/proc/<pid>/pagemap`. Pages that are present (bit 63) or swapped out (bit 62)
  were accessed, or lie next to one that was: the host maps some of a file's
  pages around an access. Of those, the guest wrote the ones that are not a
  file's (bit 61 clear) and either swapped out or mapped only there (bit 56).
- Each region of guest RAM is contiguous in Firecracker's address space, but
  `/proc/<pid>/maps` shows several mappings of it, as the memory file's larger
  holes have anonymous memory over them. The start address of any mapping of the
  file in the region, less its offset, is where the file would begin: a page's
  address less that is its offset in the file, in the holes too. The file holds
  the regions one after the other, so on x86_64, offsets are guest-physical
  addresses up to 3 GiB. On arm64, guest RAM starts at 2 GiB.
- The API server limits a request to 51200 bytes by default
  (`--http-api-max-payload-size`), which is room for about a thousand ranges.
- The next diff snapshot can contain pages that were only populated: with
  `track_dirty_pages` on x86_64, those of the `write` ranges, which count as
  dirty once KVM has mapped them; without it, those of both lists, as they are
  resident.
- If the pages of the memory file are not in the page cache, or were swapped out
  from tmpfs, the load waits for all pages listed to be read.
- The load fails if a range does not lie within guest RAM (hotplugged memory
  does not count), or with another backend than `File`. If the kernel cannot
  populate or map the memory, that is logged as a warning, and the guest faults
  on it as without the field.
