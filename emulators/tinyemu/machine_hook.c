
/* Appended to TinyEMU's riscv_machine.c, where the machine state is visible (ADR-0091). */
uint64_t penumbra_machine_cycles(VirtMachine *s1)
{
    return riscv_cpu_get_cycles(((RISCVMachine *)s1)->cpu_state);
}

/*
 * With rtc_real_time off, time is the instruction counter, which stands still while the CPU
 * waits in WFI. TinyEMU's native loop sleeps in real time there; here there is no clock, so we
 * jump to the next timer interrupt instead.
 */
int64_t penumbra_machine_skip_idle(VirtMachine *s1)
{
    RISCVMachine *m = (RISCVMachine *)s1;
    RISCVCPUState *s = m->cpu_state;
    uint64_t now, delta;

    if (!riscv_cpu_get_power_down(s))
        return 0;
    if (riscv_cpu_get_mip(s) & MIP_MTIP)
        return -1; /* the timer already fired and did not wake the CPU */
    now = rtc_get_time(m);
    delta = m->timecmp > now ? m->timecmp - now : 0;
    if (delta > (uint64_t)RTC_FREQ * 3600)
        return -1; /* no timer is armed within an hour of virtual time */
    penumbra_cpu_advance64(s, delta * RTC_FREQ_DIV);
    riscv_cpu_set_mip(s, MIP_MTIP);
    return (int64_t)(delta * RTC_FREQ_DIV);
}
