# Populating Guest Memory Before Boot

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

The ranges are not applied when restoring a snapshot, whose memory comes from
the snapshot. A failure to populate (for example `MADV_POPULATE_WRITE` not
being available, before Linux 5.14) is logged as a warning, and the guest
faults on the memory as without the option.
