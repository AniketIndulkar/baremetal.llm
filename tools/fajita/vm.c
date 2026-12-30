// A test machine for the 6T kernel, on macOS's Hypervisor.framework: eight cores that start at EL1 with the MMU off, and
// memory only where the 6T has it and Android may use it. Every access outside that memory is caught, so a stray one
// shows up here and not on the phone. It runs at the Mac's speed: speeds measured here say nothing about the phone.
//
// vm IMAGE DTB SCREEN.raw LOG.txt [MIDR|-] [MODEL]
// VM_USB=PORT gives it a USB port (usb.c).
// exit code 0: the kernel restarted the phone, 2: the watchdog did, 1: anything else
#include <Hypervisor/Hypervisor.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <stdbool.h>

#define CHECK(x) do { hv_return_t bad_ = (x); if (bad_) { fprintf(stderr, "%s: %#x\n", #x, bad_); exit(1); } } while (0)
static const uint64_t WDT = 0x17980000, DTB = 0x853fe000, LOAD = 0x80080000, SPLASH = 0x9d400000, MODEL = 0x100000000,
                      LOG = 0xac300000;
// As on the phone (seen on its screen) and in bootimg.py, without the part that belongs to the phone's firmware (0x85700000 to 0x97c00000).
static struct { uint64_t base, size; uint8_t *host; } ram[] = {
    {0x80000000, 0x5700000}, {0x97c00000, 0x68400000}, {0x100000000, 0x17c800000}};
enum { SHOWN = 1080 * 2340 * 4, SPLASH_SIZE = 0x2400000, CORES = 8 };

static uint8_t *host(uint64_t at) {
    for (int i = 0; i < 3; i++) if (at >= ram[i].base && at < ram[i].base + ram[i].size) return ram[i].host + (at - ram[i].base);
    fprintf(stderr, "no memory at %#llx\n", at); exit(1);
}
static size_t load(const char *path, uint64_t to) {
    int f = open(path, O_RDONLY);
    struct stat s;
    if (f < 0 || fstat(f, &s)) { perror(path); exit(1); }
    for (off_t n = 0; n < s.st_size;) {
        ssize_t r = pread(f, host(to) + n, s.st_size - n < 1 << 30 ? s.st_size - n : 1 << 30, n);
        if (r <= 0) { perror(path); exit(1); }
        n += r;
    }
    close(f);
    return s.st_size;
}
static double now(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1e9; }

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static uint32_t wdt[8];
static double start, pet;
static int pets, stray, started = 1;
static uint64_t midr;
static char **args;
struct core { int n; uint64_t pc, x0; };

static void finish(int code);
#include "usb.c"

static void finish(int code) { // with the lock held
    const uint8_t *splash = host(SPLASH);
    size_t beyond = 0, untouched = 0;
    for (size_t i = SHOWN; i < SPLASH_SIZE; i++) beyond += splash[i] != 0xa5;
    for (size_t i = 0; i < SHOWN; i += 4) untouched += *(uint32_t *)(splash + i) == 0xa5a5a5a5;
    printf("cores started %d, watchdog petted %d times, stray accesses %d, bytes written past the picture %zu, "
           "pixels never drawn %zu\n", started, pets, stray, beyond, untouched);
    heat_end();
    if (usb.port) printf("USB: %ld transfers, %ld ended early, %ld bytes to the phone, %ld from it\n", usb.transfers, usb.ended,
                         usb.out, usb.in);
    FILE *f = fopen(args[3], "wb");
    fwrite(splash, 1, SHOWN, f);
    fclose(f);
    const uint32_t *log = (const uint32_t *)host(LOG);
    f = fopen(args[4], "wb");
    if (log[0] == 0x43474244 && log[2] < 0x40000) fwrite(log + 3, 1, log[2], f);
    fclose(f);
    fflush(NULL);
    _exit(code);
}

static void *run(void *p) {
    struct core me = *(struct core *)p;
    hv_vcpu_t cpu;
    hv_vcpu_exit_t *why;
    CHECK(hv_vcpu_create(&cpu, &why, NULL));
    for (int r = 0; r < 31; r++) CHECK(hv_vcpu_set_reg(cpu, HV_REG_X0 + r, 0xdead0000beef0000 + r));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, me.pc));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_CPSR, 0x3c5));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X0, me.x0));
    CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_SCTLR_EL1, 0x30d00800));
    CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_MPIDR_EL1, 0x80000000 | me.n << 8));
    // The 6T's ids: four small cores, then four big ones. Neither kind has the dot product instructions.
    CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_MIDR_EL1, midr ? midr : me.n < 4 ? 0x517f803c : 0x516f802d));
    uint64_t isar;
    CHECK(hv_vcpu_get_sys_reg(cpu, HV_SYS_REG_ID_AA64ISAR0_EL1, &isar));
    CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_ID_AA64ISAR0_EL1, isar & ~(0xfull << 44)));
    for (;;) {
        CHECK(hv_vcpu_run(cpu));
        if (why->reason != HV_EXIT_REASON_EXCEPTION) continue;
        uint64_t esr = why->exception.syndrome, at = why->exception.physical_address, pc, v = 0;
        CHECK(hv_vcpu_get_reg(cpu, HV_REG_PC, &pc));
        unsigned class = esr >> 26 & 0x3f, reg = esr >> 16 & 31;
        pthread_mutex_lock(&lock);
        if (class == 1) { // WFI, or WFE if it is reported at all: a wait may always end early
            CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, pc + 4));
        } else if (class == 0x17) { // SMC: the firmware
            uint64_t x[4], result = -1;
            for (int i = 0; i < 4; i++) CHECK(hv_vcpu_get_reg(cpu, HV_REG_X0 + i, &x[i]));
            CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, pc + 4));
            if (x[0] == 0x84000009) {
                printf("restart asked for after %.1f s by core %d\n", now() - start, me.n);
                RULE(!usb.port || !clk.step, "restart at full speed");
                finish(0);
            }
            if (x[0] == 0x84000000) result = 0x10001;
            if (x[0] == 0xc4000003) {
                static uint8_t on[CORES] = {1};
                uint64_t n = x[1] >> 8;
                if (x[1] & 0xff || n >= CORES) result = -2;
                else if (on[n]) result = -4;
                else {
                    struct core *new = malloc(sizeof *new);
                    *new = (struct core){(int)n, x[2], x[3]};
                    pthread_t t;
                    on[n] = 1; started++; result = 0;
                    pthread_create(&t, NULL, run, new);
                }
            }
            CHECK(hv_vcpu_set_reg(cpu, HV_REG_X0, result));
        } else if (class == 0x24 && at >= WDT && at < WDT + 0x18 && esr & 1 << 24) {
            uint32_t *r = &wdt[(at - WDT) / 4];
            if (esr & 1 << 6) {
                if (reg != 31) CHECK(hv_vcpu_get_reg(cpu, HV_REG_X0 + reg, &v));
                *r = v;
                if (at == WDT + 4 || at == WDT + 8) pet = now();
                if (at == WDT + 4) pets++; else printf("watchdog +%#llx = %#llx\n", at - WDT, v);
            } else if (reg != 31) CHECK(hv_vcpu_set_reg(cpu, HV_REG_X0 + reg, *r));
            CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, pc + 4));
        } else if (class == 0x24 && esr & 1 << 24 && (esr >> 22 & 3) == 2 && ({
                bool writes = esr >> 6 & 1, there;
                if (writes && reg != 31) CHECK(hv_vcpu_get_reg(cpu, HV_REG_X0 + reg, &v));
                uint32_t word = v;
                if ((there = usb_access(at, writes, &word, cpu)) && !writes && reg != 31)
                    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X0 + reg, word));
                there; })) {
            CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, pc + 4));
        } else { // nothing there: the kernel gets a bus error, as on the phone
            printf("stray access: core %d class %#x address %#llx at image+%#llx\n", me.n, class, at, pc - LOAD);
            if (++stray > 3) finish(1);
            uint64_t vbar, cpsr;
            CHECK(hv_vcpu_get_sys_reg(cpu, HV_SYS_REG_VBAR_EL1, &vbar));
            CHECK(hv_vcpu_get_reg(cpu, HV_REG_CPSR, &cpsr));
            CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_ELR_EL1, pc));
            CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_SPSR_EL1, cpsr));
            CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_FAR_EL1, why->exception.virtual_address));
            CHECK(hv_vcpu_set_sys_reg(cpu, HV_SYS_REG_ESR_EL1, 0x25ull << 26 | 1 << 25 | 0x10));
            CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, vbar + 0x200));
            CHECK(hv_vcpu_set_reg(cpu, HV_REG_CPSR, 0x3c5));
        }
        pthread_mutex_unlock(&lock);
    }
}

int main(int argc, char **argv) {
    if (argc < 5) return 1;
    args = argv;
    midr = argc > 5 && argv[5][0] != '-' ? strtoull(argv[5], 0, 0) : 0;
    CHECK(hv_vm_create(NULL));
    for (int i = 0; i < 3; i++) {
        ram[i].host = mmap(0, ram[i].size, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE | MAP_NORESERVE, -1, 0);
        // As after a real boot, memory is not zero. (Not all of it: the Mac needs some too.)
        memset(ram[i].host, 0xa5, ram[i].size < 0x10000000 ? ram[i].size : 0x10000000);
        CHECK(hv_vm_map(ram[i].host, ram[i].base, ram[i].size, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
    }
    if (strstr(getenv("VM_USB") ?: "", ",silent")) { // the memory shared with the audio DSP, with nothing in it
        void *shared = mmap(0, 0x200000, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
        CHECK(hv_vm_map(shared, 0x86000000, 0x200000, HV_MEMORY_READ | HV_MEMORY_WRITE));
    }
    printf("image %zu bytes\n", load(argv[1], LOAD));
    load(argv[2], DTB);
    if (argc > 6) load(argv[6], MODEL);
    start = pet = now();
    struct core first = {0, LOAD, DTB};
    pthread_t t;
    pthread_create(&t, NULL, run, &first);
    usb_start(getenv("VM_USB"));
    for (;;) {
        usleep(50000);
        pthread_mutex_lock(&lock);
        if (wdt[2] && now() - pet > wdt[5] / 32768.0) { printf("watchdog bite after %.1f s\n", now() - pet); finish(2); }
        if (now() - start > 240) { printf("still running after 240 s\n"); finish(1); }
        pthread_mutex_unlock(&lock);
    }
}
