/*
 * TinyEMU front end for the Penumbra emulator ABI, version 2 (ADR-0090 / ADR-0091 / ADR-0102).
 *
 * It replaces TinyEMU's temu.c and machine.c: the machine is described by the session's image
 * manifest instead of a configuration file, whose parts the host serves, and the console goes to
 * the host. Disks are read from the host as the guest asks for them, and what the guest writes
 * stays in memory. There is no entropy or network. Virtual time is the instruction count; the
 * host's clock reaches the guest only when it asks for it (penumbra_clock.c).
 *
 * The console input is typed once the `after` text has appeared in the output (at once if it is
 * empty).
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

#define HOST(name) __attribute__((import_module("penumbra_emu_v2"), import_name(#name)))

HOST(memory_mib) int32_t host_memory_mib(void);
HOST(part_size) int64_t host_part_size(int32_t part, int32_t index);
HOST(part_read)
int32_t host_part_read(int32_t part, int32_t index, int64_t offset, void *ptr, int32_t len);
HOST(console_write) int32_t host_console_write(const void *ptr, int32_t len);

/* Return values of penumbra_emu_v2_run. */
enum {
    EXIT_POWERED_OFF = 0,
    EXIT_BAD_IMAGE = 2,
    EXIT_STUCK = 3,
    EXIT_BAD_CHANNEL = 4,
};

/* The parts of an image (penumbra_wasm::emulator::parts). */
enum {
    PART_ARCH,
    PART_FIRMWARE,
    PART_KERNEL,
    PART_INITRD,
    PART_DISK,
    PART_BOOT_ARGS,
    PART_CONSOLE_AFTER,
    PART_CONSOLE_INPUT,
};

#define MIN_RAM_MIB 32
#define MAX_RAM_MIB 512
#define MAX_CMDLINE 1024
#define MAX_CONSOLE_TEXT (64 * 1024)
#define MAX_DISK_BYTES (64ull << 30)
#define CHUNK_BYTES (64u << 10)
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

/* ── disks ───────────────────────────────────────────────────────────────── */

/*
 * A disk is the host's image file with the guest's writes on top. Only chunks the guest has
 * written are held in memory; everything else is read from the host when asked for.
 */
struct disk {
    int index;
    uint64_t bytes;
    uint64_t sectors;
    uint8_t **chunks; /* NULL where the guest has written nothing */
};

static int read_host(int part, int index, uint64_t offset, uint8_t *buf, uint32_t len)
{
    return host_part_read(part, index, offset, buf, len) == (int32_t)len ? 0 : -1;
}

static int disk_in_range(const struct disk *d, uint64_t sector, int n)
{
    return n >= 0 && sector <= d->sectors && (uint64_t)n <= d->sectors - sector;
}

/* The guest's own copy of a chunk, made from the host's on the first write. */
static uint8_t *disk_chunk(struct disk *d, uint64_t chunk)
{
    uint64_t start = chunk * CHUNK_BYTES;
    uint32_t have = d->bytes - start < CHUNK_BYTES ? d->bytes - start : CHUNK_BYTES;
    uint8_t *copy = d->chunks[chunk];

    if (copy)
        return copy;
    copy = calloc(1, CHUNK_BYTES);
    if (!copy || read_host(PART_DISK, d->index, start, copy, have)) {
        free(copy);
        return NULL;
    }
    d->chunks[chunk] = copy;
    return copy;
}

static int64_t disk_sector_count(BlockDevice *bs)
{
    return ((struct disk *)bs->opaque)->sectors;
}

static int disk_read(BlockDevice *bs, uint64_t sector, uint8_t *buf, int n,
                     BlockDeviceCompletionFunc *cb, void *opaque)
{
    struct disk *d = bs->opaque;
    uint64_t at = sector * SECTOR_SIZE, left;

    if (!disk_in_range(d, sector, n))
        return -1;
    for (left = (uint64_t)n * SECTOR_SIZE; left;) {
        uint32_t within = at % CHUNK_BYTES;
        uint32_t len = left < CHUNK_BYTES - within ? left : CHUNK_BYTES - within;
        const uint8_t *copy = d->chunks[at / CHUNK_BYTES];

        if (copy)
            memcpy(buf, copy + within, len);
        else if (read_host(PART_DISK, d->index, at, buf, len))
            return -1;
        buf += len;
        at += len;
        left -= len;
    }
    return 0;
}

static int disk_write(BlockDevice *bs, uint64_t sector, const uint8_t *buf, int n,
                      BlockDeviceCompletionFunc *cb, void *opaque)
{
    struct disk *d = bs->opaque;
    uint64_t at = sector * SECTOR_SIZE, left;

    if (!disk_in_range(d, sector, n))
        return -1;
    for (left = (uint64_t)n * SECTOR_SIZE; left;) {
        uint32_t within = at % CHUNK_BYTES;
        uint32_t len = left < CHUNK_BYTES - within ? left : CHUNK_BYTES - within;
        uint8_t *copy = disk_chunk(d, at / CHUNK_BYTES);

        if (!copy)
            return -1;
        memcpy(copy + within, buf, len);
        buf += len;
        at += len;
        left -= len;
    }
    return 0;
}

static int disk_open(struct disk *d, BlockDevice *block, int index, int64_t size)
{
    if ((uint64_t)size > MAX_DISK_BYTES)
        return -1;
    d->index = index;
    d->sectors = size / SECTOR_SIZE;
    d->bytes = d->sectors * SECTOR_SIZE;
    d->chunks = calloc(d->bytes / CHUNK_BYTES + 1, sizeof(*d->chunks));
    if (!d->chunks)
        return -1;
    block->opaque = d;
    block->get_sector_count = disk_sector_count;
    block->read_async = disk_read;
    block->write_async = disk_write;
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

/*
 * A whole part in memory, followed by a zero byte; an absent part is empty. NULL if it is
 * larger than `max` or cannot be read.
 */
static uint8_t *load_part(int part, uint32_t max, uint32_t *len)
{
    int64_t size = host_part_size(part, 0);
    uint8_t *buf;

    if (size < 0)
        size = 0;
    if (size > max)
        return NULL;
    buf = malloc((size_t)size + 1);
    if (!buf)
        return NULL;
    if (size && read_host(part, 0, 0, buf, size)) {
        free(buf);
        return NULL;
    }
    buf[size] = 0;
    *len = size;
    return buf;
}

static int32_t bad_image(const char *why)
{
    report("[penumbra-tinyemu] %s\n", why);
    return EXIT_BAD_IMAGE;
}

__attribute__((export_name("penumbra_emu_v2_run"))) int32_t penumbra_emu_v2_run(void)
{
    static struct disk disks[MAX_DRIVE_DEVICE];
    static BlockDevice blocks[MAX_DRIVE_DEVICE];
    static struct console con;
    static CharacterDevice chardev;
    static VirtMachineParams params;
    uint8_t *arch, *bios, *kernel, *cmdline, *after, *input;
    uint32_t arch_len, bios_len, kernel_len, cmdline_len, after_len, input_len;
    uint32_t ram_mib = host_memory_mib();
    int64_t skipped = 0, size;
    VirtMachine *m;
    int i;

    if (ram_mib < MIN_RAM_MIB || ram_mib > MAX_RAM_MIB)
        return bad_image("this machine has 32 to 512 MiB of RAM");
    arch = load_part(PART_ARCH, 16, &arch_len);
    if (!arch || (arch_len && strcmp((char *)arch, "riscv64")))
        return bad_image("this emulator runs only riscv64 images");
    if (host_part_size(PART_INITRD, 0) >= 0)
        return bad_image("an initrd is not supported");
    bios = load_part(PART_FIRMWARE, ram_mib << 20, &bios_len);
    kernel = load_part(PART_KERNEL, ram_mib << 20, &kernel_len);
    cmdline = load_part(PART_BOOT_ARGS, MAX_CMDLINE, &cmdline_len);
    after = load_part(PART_CONSOLE_AFTER, MAX_CONSOLE_TEXT, &after_len);
    input = load_part(PART_CONSOLE_INPUT, MAX_CONSOLE_TEXT, &input_len);
    if (!bios || !kernel || !cmdline || !after || !input)
        return bad_image("cannot load the image: a part is too large or unreadable");
    if (!bios_len)
        return bad_image("the image needs firmware (a RISC-V boot loader)");
    /* TinyEMU exits on this; check it first to report it properly. */
    if ((uint64_t)bios_len + kernel_len + (4u << 20) > (uint64_t)ram_mib << 20)
        return bad_image("firmware and kernel do not fit in RAM");

    con.expect = (const char *)after;
    con.expect_len = after_len;
    con.armed = after_len == 0;
    con.input = input;
    con.input_len = input_len;
    chardev.opaque = &con;
    chardev.write_data = console_output;
    chardev.read_data = console_input;

    params.vmc = &riscv_machine_class;
    params.machine_name = "riscv64";
    params.ram_size = (uint64_t)ram_mib << 20;
    params.rtc_real_time = FALSE;
    params.console = &chardev;
    params.cmdline = (char *)cmdline;
    params.files[VM_FILE_BIOS].buf = bios;
    params.files[VM_FILE_BIOS].len = bios_len;
    params.files[VM_FILE_KERNEL].buf = kernel;
    params.files[VM_FILE_KERNEL].len = kernel_len;
    for (i = 0; (size = host_part_size(PART_DISK, i)) >= 0; i++) {
        if (i == MAX_DRIVE_DEVICE)
            return bad_image("too many disks");
        if (disk_open(&disks[i], &blocks[i], i, size))
            return bad_image("a disk is too large");
        params.tab_drive[i].block_dev = &blocks[i];
        params.drive_count = i + 1;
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
        fed += penumbra_clock_feed();
        jumped = penumbra_machine_skip_idle(m);
        if (jumped < 0) {
            if (!fed && !input_pending(&con) && !penumbra_channel_pending() &&
                !penumbra_clock_pending()) {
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
