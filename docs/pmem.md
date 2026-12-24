# Using the Firecracker `virtio-pmem` device

> [!NOTE]
>
> Pmem devices are not available in a
> [Nitro Sandbox](nitro-sandboxes/README.md). Configuring one is rejected at
> `InstanceStart`.

## What is a persistent memory device

Persistent memory is a type of non-volatile, CPU accessible (with usual
load/store instructions) memory that does not lose its content on power loss. In
other words all writes to the memory persist over the power cycle. In hardware
this known as NVDIMM memory (Non Volatile Double Inline Memory Module).

## What is a `virtio-pmem` device:

[`virtio-pmem`](https://docs.oasis-open.org/virtio/virtio/v1.3/csd01/virtio-v1.3-csd01.html#x1-68900019)
is a device which emulates a persistent memory device without requiring a
physical NVDIMM device be present on the host system. `virtio-pmem` is backed by
a memory mapped file on the host side and is exposed to the guest kernel as a
region in the guest physical memory. This allows the guest to directly access
the host memory pages without a need to use guest driver or interact with VMM.
From guest user-space perspective `virtio-pmem` devices are presented as normal
block device like `/dev/pmem0`. This allows `virtio-pmem` to be used as rootfs
device and make VM boot from it.

> [!NOTE]
>
> Since `virtio-pmem` is located fully in memory, when used as a block device
> there is no need to use guest page cache for its operations. This behaviour
> can be configured by using `DAX` feature of the kernel.
>
> - To mount a device with `DAX` add `--options=dax` to the `mount` command.
> - To configure a root device with `DAX` append `rootflags=dax` to the kernel
>   arguments.
>
> `DAX` support is not uniform for all file systems. Check the kernel
> [documentation](https://github.com/torvalds/linux/blob/master/Documentation/filesystems/dax.rst)
> for more information.

## Prerequisites

In order to use `virtio-pmem` device, guest kernel needs to built with support
for it. The full list of configuration options needed for `virtio-pmem` and
`DAX`:

```
# Needed for DAX on aarch64. Will be ignored on x86_64
CONFIG_ARM64_PMEM=y

CONFIG_DEVICE_MIGRATION=y
CONFIG_ZONE_DEVICE=y
CONFIG_VIRTIO_PMEM=y
CONFIG_LIBNVDIMM=y
CONFIG_BLK_DEV_PMEM=y
CONFIG_ND_CLAIM=y
CONFIG_ND_BTT=y
CONFIG_BTT=y
CONFIG_ND_PFN=y
CONFIG_NVDIMM_PFN=y
CONFIG_NVDIMM_DAX=y
CONFIG_OF_PMEM=y
CONFIG_NVDIMM_KEYS=y
CONFIG_DAX=y
CONFIG_DEV_DAX=y
CONFIG_DEV_DAX_PMEM=y
CONFIG_DEV_DAX_KMEM=y
CONFIG_FS_DAX=y
CONFIG_FS_DAX_PMD=y
```

## Configuration

Firecracker implementation exposes these config options for the `virtio-pmem`
device:

- `id` - id of the device for internal use
- `path_on_host` - path to the backing file
- `root_device` - toggle to use this device as root device. Device will be
  marked as `rw` in the kernel arguments
- `read_only` - tells Firecracker to `mmap` the backing file in read-only mode.
  If this device is also configured as `root_device`, it will be marked as `ro`
  in the kernel arguments

> [!NOTE]
>
> Devices will be exposed to the guest in the order in which they are configured
> with sequential names in the form of `/dev/pmem{N}` like: `/dev/pmem0`,
> `/dev/pmem1` ...

> [!WARNING]
>
> Setting `virtio-pmem` device to `read-only` mode can lead to VM shutting down
> on any attempt to write to the device. This is because from guest kernel
> perspective `virtio-pmem` is always `read-write` capable. Use `read-only` mode
> only if you want to ensure the underlying file is never written to.
>
> To mount the `pmem` device with `read-only` options add `-o ro` to the `mount`
> command.
>
> The exact behaviour differs per platform:
>
> - x86_64 - if KVM is able to decode the write instruction used by the guest,
>   it will return a MMIO_WRITE to the Firecracker where it will be discarded
>   and the warning log will be printed.
> - aarch64 - the instruction emulation is much stricter. Writes will result in
>   an internal KVM error which will be returned to Firecracker in a form of an
>   `ENOSYS` error. This will make Firecracker stop the VM with appropriate log
>   message.

> [!WARNING]
>
> `virtio-pmem` requires for the guest exposed memory region to be 2MB aligned.
> This requirement is transitively carried to the backing file of the
> `virtio-pmem`. Firecracker allows users to configure `virtio-pmem` with
> backing file of any size and fills the memory gap between the end of the file
> and the 2MB boundary with empty `PRIVATE | ANONYMOUS` memory pages. Users must
> be careful to not write to this memory gap since it will not be synchronized
> with backing file. This is not an issue if `virtio-pmem` is configured in
> `read-only` mode.

### Config file

Configuration of the `virtio-pmem` device from config file follows similar
pattern to `virtio-block` section. Here is an example configuration for a single
`virtio-pmem` device:

```json
"pmem": [
    {
      "id": "pmem0",
      "path_on_host": "./some_file",
      "root_device": true,
      "read_only": false
    }
]
```

### API

Similar to other devices `virtio-pmem` can be configured with API calls. An
example of configuration request:

```console
curl --unix-socket $socket_location -i \
    -X PUT 'http://localhost/pmem/pmem0' \
    -H 'Accept: application/json' \
    -H 'Content-Type: application/json' \
    -d "{
         \"id\": \"pmem0\",
         \"path_on_host\": \"./some_file\",
         \"root_device\": true,
         \"read_only\": false
    }"
```

## Ext2 file systems of host directories

With the `ext2` option, `path_on_host` names a directory, and the device
presents it to the guest as an ext2 file system whose file data is the host's
files, mapped read-only into the device's memory: the guest reads them from the
host's page cache, without a disk image. The device must be `read_only`, and
cannot be hot-plugged.

The file system's metadata is either built when the device is created, by
walking the directory, or read from a layout prebuilt with the `mklayout` tool
of the [`ext2` crate](https://github.com/citriqa/crosvm-ext2):

- `size_mib` - size of the file system in MiB, a multiple of 16 below 4096;
  required when the file system is built at start
- `root_entries` - names of the entries of the directory to include when the
  file system is built at start; all of them if unset
- `layout` - host path of a prebuilt layout (the directory `mklayout` writes),
  which determines the size and the entries itself. A layout is only valid while
  the files below `path_on_host` keep the contents and sizes they had when it was
  built, and must itself stay unchanged while the microVM runs: it is mapped, not
  copied.
- `region_size_mib` - with a layout, the size of the device in MiB, a multiple
  of 2: at least the size of the layout's file system, the rest reading as
  zeros. By default the layout's size.

```json
"pmem": [
    {
      "id": "store",
      "path_on_host": "/srv/store",
      "read_only": true,
      "ext2": { "layout": "/srv/store-layout" }
    }
]
```

The files are mapped lazily: the region is registered with a userfaultfd when
the device is created, and a thread of its own (seccomp category
`pmem_mapper`) maps each file when the guest first accesses it, at any time
until the microVM ends. The userfaultfd must see KVM's accesses to the
region, which needs read and write access to `/dev/userfaultfd` (or, where that
device does not exist, `CAP_SYS_PTRACE` or the `vm.unprivileged_userfaultfd`
sysctl); without it, or without a `pmem_mapper` filter in a custom seccomp
filter file, every file is mapped before the microVM runs. If a file cannot be
mapped once the microVM runs (it was removed, for example), Firecracker panics:
the guest's access to it could never complete.

So everything the file system contains must stay in place and unchanged below
`path_on_host` until the microVM ends, also when the file system was built at
start. Firecracker does not check this when it opens a file: in place of a file
replaced before the guest first read it, the guest reads the new one's data
under the old one's metadata, and an access past the end of a shorter one ends
the microVM.

The files are opened one by one as they are mapped and closed right after, so a
directory may hold more files than the open-file limit allows. They are opened
with `openat2` from `path_on_host`, so that no path of a layout leads out of the
directory or through a symlink; a layout written by `mklayout` has no such path.
The number of memory mappings of the Firecracker process is limited by
`vm.max_map_count` (65530 by default). A file mapped amid ones that are not
takes two, as it splits the region's reservation, so a guest that reads about
32,000 scattered files can reach the limit, which ends the microVM as above.

A microVM with an ext2 device built at start cannot be snapshotted: a restore
would build the file system again, and its metadata could differ from what the
guest has cached. A device with a prebuilt layout is restored from the layout.

A snapshot can also be restored with another layout, given as `ext2_layout` of
a [pmem override](snapshotting/snapshot-support.md#overriding-host-resources)
along with the directory as its `path_on_host`. The device keeps the size it
had in the snapshot, so the new layout's file system must fit it: give the
device a `region_size_mib` of its own, as large as the largest file system it is
to present. This is only valid if nothing in the guest had read the file system
when the snapshot was taken: it was not mounted, and nothing held the device
open. Linux reads the first blocks of a block device when it probes it, to scan
for partitions, and drops them once it closes the device again. The result of
the scan stays: no partition table, for any layout written by `mklayout`, whose
first 1024 bytes (before the superblock) are zero. The guest's memory holds
the device's `struct page`s, so a snapshot of a guest that probed a large device
spares a restored microVM their initialization (about 2 ms per GiB).

### Naming the layout after the restore

A microVM can be restored before it is known which layout it is to present. With
`ext2_layout_open` instead of `ext2_layout`, a pmem override leaves the layout
open:

```json
"pmem_overrides": [
    {
      "id": "store",
      "path_on_host": "/srv/store",
      "ext2_layout_open": true
    }
]
```

The layout is then named while the microVM runs (or is paused), once:

```console
curl --unix-socket $socket_location -i \
    -X PATCH 'http://localhost/pmem/store' \
    -H 'Content-Type: application/json' \
    -d '{
         "id": "store",
         "ext2_layout": "/srv/store-layout"
    }'
```

The conditions of `ext2_layout` hold for the layout named later. In addition:

- The device in the snapshot must have a layout and a `region_size_mib`. Neither
  the layout nor `path_on_host` is read when the snapshot is loaded.
- The guest's accesses to the device wait until the layout is named; they never
  read anything else.
- Loading the snapshot fails if no userfaultfd can serve the device (see above),
  or without a `pmem_mapper` filter.
- The request that names the layout returns before the layout is read, by the
  device's `pmem_mapper` thread. If it cannot be used (it is missing or damaged,
  or its file system does not fit the device), Firecracker panics, as it does
  for a file that cannot be mapped.
- That thread applies its seccomp filter only once it has read the layout, as
  the filter does not allow what reading it takes. It handles no access of the
  guest before, but until then it is a thread of Firecracker's that no filter
  confines: name the layout before the guest runs anything untrusted.
- The microVM cannot be snapshotted while the layout is open. Once it is named,
  a snapshot records it.

## Security

It is not recommended to use the same backing file for `virtio-pmem` across
different VMs, as this causes the same physical pages to be mapped to different
VMs, which could be exploited as a side channel by an attacker inside the
microVM. Users that want to use `virtio-pmem` to share memory are encouraged to
carefully evaluate the security risk according to their threat model.

### Limiting `msync` write bandwidth

When a guest issues a flush request to the `virtio-pmem` device (via the
`VIRTIO_PMEM_REQ_TYPE_FLUSH`), Firecracker calls `msync(MS_SYNC)` on the backing
file to persist dirty pages to disk. A malicious guest can issue a high volume
of flush requests, leading to excessive host I/O usage.

There are two ways to mitigate this:

#### Firecracker rate limiter

The `virtio-pmem` device supports a built-in rate limiter, identical to the one
available for block devices. It throttles flush requests using two token
buckets:

- `bandwidth` — limits the total number of bytes sent to the `msync` per refill
  interval. Each flush consumes tokens equal to the **full backing file size**,
  because `msync` is called over the entire mapped region. For example, with a
  256 MiB backing file and `size` set to `268435456` (256 MiB), at most one
  flush is allowed per `refill_time` milliseconds.
- `ops` — limits the number of `msync` calls per refill interval (after
  coalescing multiple flush requests within a single queue notification into one
  call).

The rate limiter can be configured at device creation time. The following
example allows at most 1 flush per second for a 256 MiB backing file
(`bandwidth.size` = 256 MiB = 268435456 bytes), and at most 10 `msync`
operations per second:

```json
"pmem": [
    {
      "id": "pmem0",
      "path_on_host": "./backing_file_256m",
      "rate_limiter": {
        "bandwidth": { "size": 268435456, "refill_time": 1000 },
        "ops": { "size": 10, "refill_time": 1000 }
      }
    }
]
```

It can also be updated at runtime via the API:

```console
curl --unix-socket $socket_location -i \
    -X PATCH 'http://localhost/pmem/pmem0' \
    -H 'Content-Type: application/json' \
    -d '{
         "id": "pmem0",
         "rate_limiter": {
           "bandwidth": { "size": 268435456, "refill_time": 1000 },
           "ops": { "size": 10, "refill_time": 1000 }
         }
    }'
```

> [!NOTE]
>
> Since each flush always costs exactly one op and exactly `file_size` bytes,
> the `bandwidth` and `ops` buckets are correlated: setting `bandwidth.size` to
> `file_size` with a given `refill_time` is equivalent to setting `ops.size` to
> `1` with the same `refill_time` — both allow one flush per interval. In
> practice, configuring only one of the two buckets is sufficient. Use `ops` for
> a simple "N flushes per interval" limit, or `bandwidth` if you want to express
> the limit in terms of I/O throughput.

#### Cgroup v2 IO controller

Alternatively, the **cgroup v2 IO controller** can throttle write bandwidth on
the block device that hosts the `virtio-pmem` backing file:

```bash
# Identify the block device MAJOR:MINOR for the backing file
dev=$(stat -c '%d' /path/to/backing_file)
echo "$((dev >> 8)):$((dev & 0xff))"

# Enable the io controller
echo "+io" | sudo tee /sys/fs/cgroup/<vm_cgroup>/cgroup.subtree_control

# Limit write bandwidth (e.g. 10 MB/s) on device MAJOR:MINOR
echo "MAJOR:MINOR wbps=10485760" | sudo tee /sys/fs/cgroup/<vm_cgroup>/io.max
```

> [!NOTE]
>
> - This requires **cgroup v2** with a filesystem that supports cgroup-aware
>   writeback (e.g. ext4, btrfs).
> - The limit applies to all I/O from the cgroup to that device, not only
>   `msync` flushes.
> - When using the [Jailer](jailer.md), the Firecracker process is already
>   placed in a cgroup. You can configure `io.max` on that cgroup before
>   starting the microVM.

## Snapshot support

`virtio-pmem` works with snapshot functionality of Firecracker. Snapshot will
contain the configuration options provided by the user. During restoration
process, Firecracker will attempt to restore `virtio-pmem` device by opening
same backing file as it was configured in the first place. This means all
`virtio-pmem` backing files should be present in the same locations during
restore as they were during initial `virtio-pmem` configuration, unless they are
overridden with `pmem_overrides` as described in
[Overriding host resources](snapshotting/snapshot-support.md#overriding-host-resources).

## Performance

Even though `virtio-pmem` allows for the direct access of host pages from the
guest, the performance of the first access of each page will suffer from the
internal KVM page fault which will have to set up Guest physical address to Host
Virtual address translation. Consecutive accesses will not need to go through
this process again.

Since the number of page faults correlate to the size of the pages used to back
`virtio-pmem` memory, it is possible to use huge pages to reduce number of
required page fault. This can be done by using
[`tmpfs`](https://www.kernel.org/doc/html/latest/filesystems/tmpfs.html) with
transparent huge pages enabled or by using
[`hugetblfs`](https://www.kernel.org/doc/html/latest/admin-guide/mm/hugetlbpage.html)
if `virtio-pmem` is used for memory sharing.

## Memory usage

> [!NOTE]
>
> `virtio-pmem` memory can be paged out by the host, because it is backed by a
> file with `MAP_SHARED` mapping type. To prevent this from happening, you can
> use `vmtouch` or similar tool to lock file pages from being evicted.

`virtio-pmem` resides in host memory and does increase the maximum possible
memory usage of a VM since now VM can use all of its RAM and access all of the
`virtio-pmem` memory. In order to minimize the overhead, it is highly
recommended to use `DAX` mode to avoid unnecessary duplication of data in guest
page cache.

As an example, a single VM with 128MB of memory booted from `virtio-pmem` device
without `DAX` has `RSS` value of ~120MB, while with `DAX` it is ~96MB. The ~96MB
is similar to memory usage of a VM booted using `virtio-block` as a root device.

In the case where multiple VMs have `virtio-pmem` devices that point to the same
underlying file the memory overhead can be amortized since total maximum memory
usage will only include a single instance of `virtio-pmem` memory.

As an example 2 VMs configured with 128MB of RAM without `virtio-pmem` devices
can consume maximum of 128 + 128 = 256MB of host memory. If each of VMs will
have a 100MB `virtio-pmem` device attached with shared backing file, the maximum
memory consumption will be 128 + 128 + 100 = 356MB because 100MB of
`virtio-pmem` will be shared between VMs.
