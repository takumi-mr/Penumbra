/*
 * TinyEMU front end for the Penumbra emulator ABI, version 1 (ADR-0090 / ADR-0091).
 *
 * It replaces TinyEMU's temu.c and machine.c: the machine is described by the session's image
 * instead of a configuration file, the console goes to the host, and the disk lives in memory.
 * There is no clock, entropy, file or network: virtual time is the instruction count.
 *
 * Image format, version 1 (little endian), written by pack.py:
 *
 *   char     magic[8] = "PNMBRTE1"
 *   uint32_t ram_mib, bios_len, kernel_len, rootfs_len, cmdline_len, expect_len, input_len
 *   then the bytes of: bios, kernel, rootfs, cmdline, expect, input
 *
 * `input` is typed into the console once `expect` has appeared in the output (at once if
 * `expect` is empty).
 */
#include <inttypes.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "cutils.h"
#include "iomem.h"
#include "virtio.h"
/* machine.h uses the types of virtio.h without including it. */
#include "machine.h"
#include "penumbra_hooks.h"

#define HOST(name) __attribute__((import_module("penumbra_emu_v1"), import_name(#name)))

HOST(image_size) int64_t host_image_size(void);
HOST(image_read) int32_t host_image_read(int64_t offset, void *ptr, int32_t len);
HOST(console_write) int32_t host_console_write(const void *ptr, int32_t len);

/* Return values of penumbra_emu_v1_run. */
enum {
    EXIT_POWERED_OFF = 0,
    EXIT_BAD_IMAGE = 2,
    EXIT_STUCK = 3,
    EXIT_BAD_CHANNEL = 4,
};

#define MAGIC "PNMBRTE1"
#define HEADER_LEN (8 + 7 * 4)
#define MIN_RAM_MIB 32
#define MAX_RAM_MIB 512
#define MAX_CMDLINE 1024
#define SECTOR_SIZE 512
#define CYCLES_PER_SLICE 500000

static int powered_off;

void penumbra_poweroff(void)
{
    powered_off = 1;
}

static void report(const char *fmt, ...)
{
    char line[256];
    va_list ap;
    int n;

    va_start(ap, fmt);
    n = vsnprintf(line, sizeof(line), fmt, ap);
    va_end(ap);
    if (n > (int)sizeof(line) - 1)
        n = sizeof(line) - 1;
    if (n > 0)
        host_console_write(line, n);
}

/* TinyEMU's error reporter (machine.c, which is not built). */
void vm_error(const char *fmt, ...)
{
    char line[256];
    va_list ap;

    va_start(ap, fmt);
    vsnprintf(line, sizeof(line), fmt, ap);
    va_end(ap);
    report("[penumbra-tinyemu] %s\n", line);
}

/* ── wasi-libc ─────────────────────────────────────────────────────────────
 * The host refuses every import outside the emulator ABI, so the WASI calls that wasi-libc
 * still references are defined here. Output goes to the console; everything else fails.
 */
#define WASI_EBADF 8

struct ciovec {
    const void *buf;
    size_t len;
};

int32_t __imported_wasi_snapshot_preview1_fd_write(int32_t fd, int32_t iovs, int32_t count,
                                                   int32_t written)
{
    const struct ciovec *v = (const struct ciovec *)(uintptr_t)iovs;
    size_t total = 0;
    int i;

    if (fd != 1 && fd != 2)
        return WASI_EBADF;
    for (i = 0; i < count; i++) {
        host_console_write(v[i].buf, v[i].len);
        total += v[i].len;
    }
    *(size_t *)(uintptr_t)written = total;
    return 0;
}

int32_t __imported_wasi_snapshot_preview1_fd_close(int32_t fd)
{
    return WASI_EBADF;
}

int32_t __imported_wasi_snapshot_preview1_fd_seek(int32_t fd, int64_t offset, int32_t whence,
                                                  int32_t result)
{
    return WASI_EBADF;
}

int32_t __imported_wasi_snapshot_preview1_fd_fdstat_get(int32_t fd, int32_t stat)
{
    return WASI_EBADF;
}

int32_t __imported_wasi_snapshot_preview1_clock_time_get(int32_t id, int64_t precision,
                                                         int32_t result)
{
    return WASI_EBADF; /* only reachable with rtc_real_time, which is never set */
}

_Noreturn void __imported_wasi_snapshot_preview1_proc_exit(int32_t code)
{
    report("[penumbra-tinyemu] fatal: exit(%d)\n", (int)code);
    __builtin_trap();
}

/* ── disk in memory ──────────────────────────────────────────────────────── */

struct disk {
    uint8_t *data;
    uint64_t sectors;
};

static int64_t disk_sector_count(BlockDevice *bs)
{
    return ((struct disk *)bs->opaque)->sectors;
}

static int disk_in_range(const struct disk *d, uint64_t sector, int n)
{
    return n >= 0 && sector <= d->sectors && (uint64_t)n <= d->sectors - sector;
}

static int disk_read(BlockDevice *bs, uint64_t sector, uint8_t *buf, int n,
                     BlockDeviceCompletionFunc *cb, void *opaque)
{
    struct disk *d = bs->opaque;
    if (!disk_in_range(d, sector, n))
        return -1;
    memcpy(buf, d->data + sector * SECTOR_SIZE, (size_t)n * SECTOR_SIZE);
    return 0;
}

static int disk_write(BlockDevice *bs, uint64_t sector, const uint8_t *buf, int n,
                      BlockDeviceCompletionFunc *cb, void *opaque)
{
    struct disk *d = bs->opaque;
    if (!disk_in_range(d, sector, n))
        return -1;
    memcpy(d->data + sector * SECTOR_SIZE, buf, (size_t)n * SECTOR_SIZE);
    return 0;
}

/* ── console ─────────────────────────────────────────────────────────────── */

struct console {
    const char *expect;
    uint32_t expect_len;
    uint32_t matched;
    const uint8_t *input;
    uint32_t input_len;
    uint32_t input_pos;
    int armed;
};

static void console_output(void *opaque, const uint8_t *buf, int len)
{
    struct console *c = opaque;
    int i;

    host_console_write(buf, len);
    for (i = 0; i < len && !c->armed; i++) {
        if (buf[i] != (uint8_t)c->expect[c->matched])
            c->matched = 0;
        if (buf[i] == (uint8_t)c->expect[c->matched] && ++c->matched == c->expect_len)
            c->armed = 1;
    }
}

static int console_input(void *opaque, uint8_t *buf, int len)
{
    return 0; /* input is pushed from the main loop */
}

static int input_pending(const struct console *c)
{
    return c->armed && c->input_pos < c->input_len;
}

/* Returns the number of bytes the guest accepted. */
static int feed_input(VirtMachine *m, struct console *c)
{
    int n, room;

    if (!input_pending(c) || !m->console_dev || !virtio_console_can_write_data(m->console_dev))
        return 0;
    room = virtio_console_get_write_len(m->console_dev);
    n = c->input_len - c->input_pos;
    if (n > room)
        n = room;
    if (n <= 0)
        return 0;
    virtio_console_write_data(m->console_dev, c->input + c->input_pos, n);
    c->input_pos += n;
    return n;
}

/* ── image ───────────────────────────────────────────────────────────────── */

static uint8_t *read_section(int64_t *offset, uint32_t len)
{
    uint8_t *buf = malloc((size_t)len + 1);
    if (!buf)
        return NULL;
    if (len && host_image_read(*offset, buf, len) != (int32_t)len) {
        free(buf);
        return NULL;
    }
    buf[len] = 0;
    *offset += len;
    return buf;
}

__attribute__((export_name("penumbra_emu_v1_run"))) int32_t penumbra_emu_v1_run(void)
{
    static struct disk disk;
    static struct console con;
    static BlockDevice block;
    static CharacterDevice chardev;
    static VirtMachineParams params;
    uint8_t header[HEADER_LEN];
    uint32_t f[7];
    uint8_t *bios, *kernel, *rootfs, *cmdline, *expect, *input;
    int64_t offset = HEADER_LEN, total = HEADER_LEN, skipped = 0;
    VirtMachine *m;
    int i;

    if (host_image_read(0, header, HEADER_LEN) != HEADER_LEN || memcmp(header, MAGIC, 8)) {
        report("[penumbra-tinyemu] not a version 1 image\n");
        return EXIT_BAD_IMAGE;
    }
    memcpy(f, header + 8, sizeof(f));
    for (i = 1; i < 7; i++)
        total += f[i];
    /* Every length is bounded by the image's size, so later sums fit in 32 bits. */
    if (f[0] < MIN_RAM_MIB || f[0] > MAX_RAM_MIB || total != host_image_size() ||
        total > INT32_MAX || !f[1] || f[4] > MAX_CMDLINE) {
        report("[penumbra-tinyemu] inconsistent image header\n");
        return EXIT_BAD_IMAGE;
    }
    bios = read_section(&offset, f[1]);
    kernel = read_section(&offset, f[2]);
    rootfs = read_section(&offset, f[3]);
    cmdline = read_section(&offset, f[4]);
    expect = read_section(&offset, f[5]);
    input = read_section(&offset, f[6]);
    if (!bios || !kernel || !rootfs || !cmdline || !expect || !input) {
        report("[penumbra-tinyemu] out of memory while loading the image\n");
        return EXIT_BAD_IMAGE;
    }
    /* TinyEMU exits on these; check them first to report them properly. */
    if ((uint64_t)f[1] + f[2] + (4u << 20) > (uint64_t)f[0] << 20) {
        report("[penumbra-tinyemu] bios and kernel do not fit in RAM\n");
        return EXIT_BAD_IMAGE;
    }

    con.expect = (const char *)expect;
    con.expect_len = f[5];
    con.armed = f[5] == 0;
    con.input = input;
    con.input_len = f[6];
    chardev.opaque = &con;
    chardev.write_data = console_output;
    chardev.read_data = console_input;

    params.vmc = &riscv_machine_class;
    params.machine_name = "riscv64";
    params.ram_size = (uint64_t)f[0] << 20;
    params.rtc_real_time = FALSE;
    params.console = &chardev;
    params.cmdline = (char *)cmdline;
    params.files[VM_FILE_BIOS].buf = bios;
    params.files[VM_FILE_BIOS].len = f[1];
    params.files[VM_FILE_KERNEL].buf = kernel;
    params.files[VM_FILE_KERNEL].len = f[2];
    if (f[3]) {
        disk.data = rootfs;
        disk.sectors = f[3] / SECTOR_SIZE;
        block.opaque = &disk;
        block.get_sector_count = disk_sector_count;
        block.read_async = disk_read;
        block.write_async = disk_write;
        params.tab_drive[0].block_dev = &block;
        params.drive_count = 1;
    }

    m = riscv_machine_class.virt_machine_init(&params);
    if (!m)
        return EXIT_BAD_IMAGE;
    free(bios);
    free(kernel);

    while (!powered_off) {
        int64_t jumped;
        int fed = feed_input(m, &con);

        virt_machine_interp(m, CYCLES_PER_SLICE);
        if (penumbra_channel_error()) {
            report("\n[penumbra-tinyemu] guest ABI channel failed: %s\n",
                   penumbra_channel_error());
            return EXIT_BAD_CHANNEL;
        }
        /* Delivering raises an interrupt, so a waiting CPU wakes before any time is skipped. */
        fed += penumbra_channel_feed();
        jumped = penumbra_machine_skip_idle(m);
        if (jumped < 0) {
            if (!fed && !input_pending(&con) && !penumbra_channel_pending()) {
                report("\n[penumbra-tinyemu] the guest is idle and nothing can wake it\n");
                return EXIT_STUCK;
            }
        } else {
            skipped += jumped;
        }
    }

    report("\n[penumbra-tinyemu] powered off: instructions=%" PRIu64 " idle_skipped=%" PRId64 "\n",
           penumbra_machine_cycles(m) - (uint64_t)skipped, skipped);
    return EXIT_POWERED_OFF;
}
