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

#endif
