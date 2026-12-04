
/* Appended to TinyEMU's riscv_cpu.c, where the CPU state is visible (ADR-0091). */
void penumbra_cpu_advance64(struct RISCVCPUState *s, uint64_t instructions)
{
    s->insn_counter += instructions;
}
