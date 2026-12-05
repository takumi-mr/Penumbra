/*
 * The guest ABI channel (ADR-0092): a second virtio console, /dev/hvc1 in the guest, that carries
 * the length-prefixed frames of the guest ABI (ADR-0066, as over virtio-vsock in a microVM). A
 * complete request goes to the host with guest_call, and the reply goes back as one frame.
 *
 * The protocol is request then reply. Anything else (an impossible length, a second request before
 * the first reply was delivered) leaves the stream with no known frame boundary, so the channel
 * fails and the front end ends the run.
 */
#include <stdlib.h>
#include <string.h>

#include "cutils.h"
#include "iomem.h"
#include "virtio.h"
#include "penumbra_hooks.h"

#define HOST(name) __attribute__((import_module("penumbra_emu_v2"), import_name(#name)))

HOST(guest_call) int32_t host_guest_call(const void *ptr, int32_t len);
HOST(guest_reply) int32_t host_guest_reply(void *ptr, int32_t cap);

#define PREFIX_LEN 4
/* The guest ABI's message limit (penumbra_guest_abi::wire::MAX_MESSAGE_BYTES). */
#define MAX_MESSAGE_BYTES (4u << 20)

static struct {
    VIRTIODevice *dev;
    CharacterDevice chardev;
    /* the request being received */
    uint8_t prefix[PREFIX_LEN];
    uint32_t prefix_got;
    uint8_t *request;
    uint32_t request_len, request_got;
    /* the reply being delivered, prefix included */
    uint8_t *reply;
    uint32_t reply_len, reply_sent;
    const char *error;
} ch;

static void answer(void)
{
    int32_t n;

    if (ch.reply) {
        ch.error = "a request arrived before the previous reply was delivered";
        return;
    }
    n = host_guest_call(ch.request, ch.request_len);
    if (n < 0) {
        ch.error = "the host refused the guest call";
        return;
    }
    ch.reply = malloc((size_t)n + PREFIX_LEN);
    if (!ch.reply) {
        ch.error = "out of memory for a reply";
        return;
    }
    put_le32(ch.reply, n);
    if (host_guest_reply(ch.reply + PREFIX_LEN, n) != n) {
        ch.error = "the host did not return the reply";
        return;
    }
    ch.reply_len = n + PREFIX_LEN;
    ch.reply_sent = 0;
}

/* Bytes written by the guest. */
static void channel_output(void *opaque, const uint8_t *buf, int len)
{
    while (len > 0 && !ch.error) {
        uint32_t n;

        if (ch.prefix_got < PREFIX_LEN) {
            ch.prefix[ch.prefix_got++] = *buf++;
            len--;
            if (ch.prefix_got < PREFIX_LEN)
                continue;
            ch.request_len = get_le32(ch.prefix);
            ch.request_got = 0;
            if (ch.request_len == 0 || ch.request_len > MAX_MESSAGE_BYTES) {
                ch.error = "a frame with an impossible length";
                return;
            }
            ch.request = malloc(ch.request_len);
            if (!ch.request)
                ch.error = "out of memory for a request";
            continue;
        }
        n = ch.request_len - ch.request_got;
        if (n > (uint32_t)len)
            n = len;
        memcpy(ch.request + ch.request_got, buf, n);
        ch.request_got += n;
        buf += n;
        len -= n;
        if (ch.request_got == ch.request_len) {
            answer();
            free(ch.request);
            ch.request = NULL;
            ch.prefix_got = 0;
        }
    }
}

static int channel_input(void *opaque, uint8_t *buf, int len)
{
    return 0; /* replies are pushed from the main loop */
}

void *penumbra_channel_init(void *bus)
{
    ch.chardev.write_data = channel_output;
    ch.chardev.read_data = channel_input;
    ch.dev = virtio_console_init(bus, &ch.chardev);
    return ch.dev;
}

int penumbra_channel_feed(void)
{
    int fed = 0;

    while (ch.reply && ch.dev && virtio_console_can_write_data(ch.dev)) {
        int room = virtio_console_get_write_len(ch.dev);
        int n = ch.reply_len - ch.reply_sent;

        if (n > room)
            n = room;
        if (n <= 0)
            break;
        virtio_console_write_data(ch.dev, ch.reply + ch.reply_sent, n);
        ch.reply_sent += n;
        fed += n;
        if (ch.reply_sent == ch.reply_len) {
            free(ch.reply);
            ch.reply = NULL;
        }
    }
    return fed;
}

int penumbra_channel_pending(void)
{
    return ch.reply != NULL;
}

const char *penumbra_channel_error(void)
{
    return ch.error;
}
