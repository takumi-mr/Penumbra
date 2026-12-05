/*
 * The clock console (ADR-0103): a third virtio console, /dev/hvc2 in the guest, through which the
 * guest asks for the host's wall clock. The host is not asked unless the guest asks, so a guest
 * that does not stays deterministic.
 *
 * Writing a byte requests one reply of REPLY_LEN bytes: milliseconds since the Unix epoch, as a
 * little-endian u64. Bytes written while a reply is still being delivered are ignored.
 */
#include "cutils.h"
#include "iomem.h"
#include "virtio.h"
#include "penumbra_hooks.h"

#define HOST(name) __attribute__((import_module("penumbra_emu_v2"), import_name(#name)))

HOST(clock_now_ms) int64_t host_clock_now_ms(void);

#define REPLY_LEN 8

static struct {
    VIRTIODevice *dev;
    CharacterDevice chardev;
    uint8_t reply[REPLY_LEN];
    int pending; /* bytes of the reply still to be delivered */
} clk;

static void clock_output(void *opaque, const uint8_t *buf, int len)
{
    if (len <= 0 || clk.pending)
        return;
    put_le64(clk.reply, host_clock_now_ms());
    clk.pending = REPLY_LEN;
}

static int clock_input(void *opaque, uint8_t *buf, int len)
{
    return 0; /* replies are pushed from the main loop */
}

void *penumbra_clock_init(void *bus)
{
    clk.chardev.write_data = clock_output;
    clk.chardev.read_data = clock_input;
    clk.dev = virtio_console_init(bus, &clk.chardev);
    return clk.dev;
}

int penumbra_clock_feed(void)
{
    int n, room;

    if (!clk.pending || !clk.dev || !virtio_console_can_write_data(clk.dev))
        return 0;
    room = virtio_console_get_write_len(clk.dev);
    n = clk.pending < room ? clk.pending : room;
    if (n <= 0)
        return 0;
    virtio_console_write_data(clk.dev, clk.reply + REPLY_LEN - clk.pending, n);
    clk.pending -= n;
    return n;
}

int penumbra_clock_pending(void)
{
    return clk.pending != 0;
}
