/* Declarations shared by the Penumbra front end and the hooks appended to TinyEMU (ADR-0091). */
#ifndef PENUMBRA_HOOKS_H
#define PENUMBRA_HOOKS_H

#include <stdint.h>

struct RISCVCPUState;
struct VirtMachine;

/* Called by TinyEMU when the guest powers off, in place of exit(). */
void penumbra_poweroff(void);

/* Advances the instruction counter, which is the guest's only clock. */
void penumbra_cpu_advance64(struct RISCVCPUState *s, uint64_t instructions);

/*
 * For a CPU waiting in WFI: moves virtual time to the next timer interrupt and raises it.
 * Returns the number of instructions skipped, or -1 if no timer can wake the CPU.
 */
int64_t penumbra_machine_skip_idle(struct VirtMachine *m);

/* Instructions executed or skipped so far. */
uint64_t penumbra_machine_cycles(struct VirtMachine *m);

/*
 * The guest ABI channel (penumbra_channel.c, ADR-0092) and the clock console
 * (penumbra_clock.c, ADR-0103). The macro is expanded inside TinyEMU's machine setup,
 * before the device tree is built, and adds the next virtio devices there; their order makes them
 * /dev/hvc1 and /dev/hvc2 in the guest.
 */
#define PENUMBRA_ADD_DEVICE(s, vbus, irq_num, init)     \
    do {                                                \
        (vbus)->irq = &(s)->plic_irq[(irq_num)];        \
        init(vbus);                                     \
        (vbus)->addr += VIRTIO_SIZE;                    \
        (irq_num)++;                                    \
        (s)->virtio_count++;                            \
    } while (0)

#define PENUMBRA_ADD_CONSOLES(s, vbus, irq_num)                         \
    do {                                                                \
        PENUMBRA_ADD_DEVICE(s, vbus, irq_num, penumbra_channel_init);   \
        PENUMBRA_ADD_DEVICE(s, vbus, irq_num, penumbra_clock_init);     \
    } while (0)

/* Creates the channel's device on the bus (a VIRTIOBusDef) and returns it. */
void *penumbra_channel_init(void *bus);
/* Delivers as much of a pending reply as the guest has room for; returns the bytes delivered. */
int penumbra_channel_feed(void);
/* Whether a reply is still waiting to be delivered. */
int penumbra_channel_pending(void);
/* Why the channel failed, or NULL. */
const char *penumbra_channel_error(void);

/* Creates the clock console's device on the bus and returns it. */
void *penumbra_clock_init(void *bus);
/* Delivers as much of a pending reply as the guest has room for; returns the bytes delivered. */
int penumbra_clock_feed(void);
/* Whether a reply is still waiting to be delivered. */
int penumbra_clock_pending(void);

#endif
