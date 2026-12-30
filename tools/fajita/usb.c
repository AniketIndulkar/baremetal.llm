// The 6T's USB port for the test machine: the controller (DWC3), the SMMU in front of it, and the computer on the other
// end of the cable. The computer's side is a TCP port that speaks fastboot's own network protocol, so that the real
// fastboot program talks to the kernel through the pretended controller. Included by vm.c.
//
// It is stricter than the real thing: whatever the documents forbid ends the run with "USB RULE BROKEN". What it cannot
// show is timing, and anything in which the real controller differs from its documents.
//
// VM_USB=PORT[,adopt|,translating|,off|,replug|,dead|,hot|,blind|,held|,pin|,old|,mute]
//   As on the phone, the bootloader leaves the controller on and its PHY asleep.
//   adopt: the firmware left an SMMU entry for USB that lets it through; translating: one that does not (both: PHY awake)
//   dead: the PHY never wakes up
//   held: volume up is held from the start; pin: its pin is not an input; old: another version of the PMIC's arbiter;
//   mute: the arbiter never answers. Signals USR1 and USR2 to this program press the button and let it go.
//   off: the port has no power; replug: the cable is pulled and put back before every connection
#include <arpa/inet.h>
#include <libkern/OSByteOrder.h>
#include <libkern/OSCacheControl.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <sys/socket.h>

enum { GCC = 0x100000, PHY = 0x88e2000, CORE = 0xa600000, SMMU = 0x15000000, STREAM = 0x740, GROUPS = 76, BANKS = 45 };
static struct {
    int port;
    bool adopt, translating, off, replug, dead, hot, blind, pin, old, mute;
    uint32_t reg[0x400], general, hs, ss; // the controller from 0xc000, and its wrapper
    uint32_t smr[GROUPS], s2cr[GROUPS], cbar[BANKS], cba2r[BANKS], sctlr[BANKS];
    bool started, running;
    uint8_t phy[0x400];
    bool awake, held; // the PHY gives its clock; it is held in reset
    int locking;
    double since;
    int resetting, ring;
    uint64_t tables, mair; // of the core that last touched the controller
    struct ep {
        bool configured, resource, active, stalled, told;
        int busy, type, packet;
        uint64_t trb, buffer;
        uint32_t len, done, control;
    } ep[4];
    long in, out, transfers, ended;
} usb;
#define R(offset) usb.reg[((offset) - 0xc000) / 4]
#define RULE(ok, ...) do { if (!(ok)) { printf("USB RULE BROKEN: " __VA_ARGS__); printf("\n"); finish(1); } } while (0)

// The controller reaches for memory: through the SMMU, and to memory the kernel sees without caches.
static uint8_t *dma(uint64_t at, size_t len) {
    int hits = 0, n = 0;
    for (int i = 0; i < GROUPS; i++)
        if (usb.smr[i] >> 31 && !((usb.smr[i] ^ STREAM) & ~(usb.smr[i] >> 16) & 0x7fff)) hits++, n = i;
    int bank = usb.s2cr[n] & 0xff;
    RULE(hits == 1 && (usb.s2cr[n] >> 16 & 3) == 0 && bank < BANKS && !(usb.sctlr[bank] & 1) && usb.cbar[bank] == 1 << 16,
         "the SMMU refuses address %#llx: the phone would restart", at);
    RULE((usb.cba2r[bank] & 1) || at + len <= 1ull << 32, "the SMMU's bank takes 32-bit addresses only");
    for (uint64_t page = at & ~0x1fffffull; page < at + len; page += 0x200000) {
        uint64_t l2 = *(uint64_t *)(host(usb.tables) + 8 * (page >> 30)) & 0xfffffff000;
        uint64_t entry = *(uint64_t *)(host(l2) + 8 * (page >> 21 & 511));
        RULE((entry & 3) == 1 && (entry & 0xffffe00000) == page && (usb.mair >> 8 * (entry >> 2 & 7) & 0xff) == 0x44,
             "memory %#llx is shared with the controller but cached", at);
    }
    uint8_t *p = host(at);
    sys_dcache_flush(p, len); // the kernel writes past the Mac's caches
    return p;
}
static void put(uint64_t at, const void *from, size_t len) {
    uint8_t *to = dma(at, len);
    memcpy(to, from, len);
    sys_dcache_flush(to, len);
}

static void event(uint32_t raw) {
    uint32_t size = R(0xc408) & 0xffff;
    RULE(usb.running && size >= 256 && R(0xc40c) + 4 < size, "no room for an event");
    put(R(0xc400) + usb.ring, &raw, 4);
    usb.ring = (usb.ring + 4) % size;
    R(0xc40c) += 4;
}
static void device_event(int kind) { if (R(0xc708) >> kind & 1) event(1 | kind << 8); }
static void not_ready(int ep, int why) { event(ep << 1 | 3 << 6 | why << 12); }
static void complete(int ep) {
    struct ep *e = &usb.ep[ep];
    uint32_t tail[2] = {e->len - e->done, e->control & ~1u};
    put(e->trb + 8, tail, 8);
    e->active = false;
    usb.transfers++;
    event(ep << 1 | 1 << 6 | (e->done < e->len ? 2 : 0) << 12 | 1 << 15);
}

// What the phone's own device tree says to write into the PHY (qcom,qusb-phy-init-seq), but for its power switch.
static const struct { uint8_t value; uint16_t at; } recipe[] = {
    {0x03, 0x004}, {0x7c, 0x18c}, {0x80, 0x02c}, {0x0a, 0x184}, {0x19, 0x0b4}, {0x40, 0x194}, {0x12, 0x198}, {0x21, 0x214},
    {0x07, 0x220}, {0x58, 0x224}, {0x47, 0x240}, {0x2b, 0x244}, {0xca, 0x248}, {0x04, 0x24c}, {0x03, 0x250}, {0x00, 0x23c}};
static bool phy_access(uint32_t o, bool writes, uint32_t *v) {
    RULE(!usb.off && !usb.held, "PHY register %#x while it has no power or is in reset", o);
    if (!writes) {
        if (o == 0x1a0 && usb.locking && --usb.locking == 0) usb.awake = true;
        *v = (o == 0x1a0 ? 0x64 | usb.awake : usb.phy[o]) * 0x01010101u; // four times the same, as on the phone
        return true;
    }
    if (o == 0x210) {
        if (usb.phy[o] & 1 && !(*v & 1)) {
            for (size_t i = 0; i < sizeof recipe / sizeof *recipe; i++)
                RULE(usb.phy[recipe[i].at] == recipe[i].value, "PHY started with %#x in %#x", usb.phy[recipe[i].at], recipe[i].at);
            usb.locking = usb.dead ? 0 : 5;
        }
    } else RULE(usb.phy[0x210] & 1, "PHY setting %#x changed while it runs", o);
    usb.phy[o] = *v;
    return true;
}

static uint32_t command(int ep, uint32_t cmd, uint32_t p0, uint32_t p1) {
    struct ep *e = &usb.ep[ep];
    RULE(ep < 4, "command to endpoint %d", ep);
    RULE(!(R(0xc200) & (1 << 6 | 1 << 8)), "command while the PHY may sleep");
    RULE(!(R(0xc80c + 16 * ep) & 1 << 10), "command to endpoint %d before the last one ended", ep);
    // Without the PHY's clock only the first command ends (seen on the phone: command 1 stayed at 0x401).
    if (!usb.awake && (cmd & 0xf) != 9) { e->busy = 0; return 0; }
    e->busy = 3;
    switch (cmd & 0xf) {
    case 9:
        RULE(ep == 0 && !usb.running, "DEPSTARTCFG at the wrong time");
        usb.started = true;
        return 0;
    case 1:
        RULE(usb.started && (p1 >> 25 & 31) == ep, "configuration of the wrong endpoint");
        RULE((p0 >> 30) != 2 || e->configured, "change of an endpoint that is not set up");
        RULE(!e->active || ep < 2, "configuration of endpoint %d during a transfer", ep);
        RULE((p0 >> 17 & 31) == (ep & 1 ? ep >> 1 : 0), "wrong FIFO");
        RULE((p1 & 0x500) == 0x500, "events not asked for");
        e->type = p0 >> 1 & 3;
        e->packet = p0 >> 3 & 0x7ff;
        RULE(ep < 2 ? e->type == 0 && e->packet == 64 : e->type == 2 && e->packet == 512, "wrong kind of endpoint");
        e->configured = true;
        return 0;
    case 2:
        RULE(e->configured && p0 == 1, "transfer resource");
        e->resource = true;
        return 0;
    case 4: e->stalled = true; return 0;
    case 5: RULE(!e->active, "halt cleared during a transfer"); e->stalled = false; return 0;
    case 6: {
        RULE(e->resource && R(0xc720) >> ep & 1, "transfer on endpoint %d, which is off", ep);
        RULE(!e->active, "second transfer on endpoint %d", ep);
        uint32_t trb[4];
        RULE(!(p1 & 15) && !p0, "TRB address");
        memcpy(trb, dma(p1, 16), 16);
        *e = (struct ep){e->configured, e->resource, true, e->stalled, false, 3, e->type, e->packet, p1,
                         trb[0] | (uint64_t)trb[1] << 32, trb[2] & 0xffffff, 0, trb[3]};
        RULE(trb[3] & 1 && trb[3] & 2 && !(trb[2] >> 24), "TRB %#x %#x", trb[2], trb[3]);
        int kind = trb[3] >> 4 & 0x3f;
        RULE(ep > 1 ? kind == 1 : ep ? kind == 5 || kind == 3 : kind == 2 || kind == 4, "TRB kind %d on endpoint %d", kind, ep);
        RULE(ep != 2 || (e->len && e->len % 512 == 0), "length %u is not whole packets", e->len);
        RULE(kind != 2 || e->len == 8, "setup of %u bytes", e->len);
        if (e->len) dma(e->buffer, e->len);
        return (ep + 1) << 16;
    }
    case 8:
        RULE(e->active && (cmd >> 16 & 0x7f) == ep + 1, "end of a transfer that is not there");
        e->active = false;
        usb.ended++;
        return 0;
    }
    RULE(false, "unknown command %#x", cmd);
    return 0;
}

// The clock of the fast cores and the heat it makes. With ",hot" full speed would lead to 200 degrees; with ",blind" a
// sensor falls silent after a while of hurry. The kernel must never let either go on.
static struct { uint32_t step; long looks, quick; double heat, at, hurry, silent; } clk = {.heat = 35};
static const int MHZ[] = {825, 902, 979, 1056, 1209, 1286, 1363, 1459, 1536, 1612, 1689, 1766, 1843, 1920, 1996, 2092, 2169, 2246, 2323,
                          2400, 2476, 2553, 2707, 2803};
enum { ALL_CORES = 22, STEPS = 24 };
static void heat(void) {
    double t = now(), goal = 35 + clk.step * (usb.hot ? 7.5 : 0.5), d = clk.at ? t - clk.at : 0;
    // A busy Mac may stop this machine for 50 ms, which no phone does, and it heats up far faster than one. So a look
    // counts for 20 ms at most, and whether the kernel looks often enough is judged by most of its looks (heat_end).
    if (clk.step && d > 1e-3) clk.looks++, clk.quick += d < 0.04;
    if (d > 0.02) d = 0.02;
    clk.heat += (goal - clk.heat) * d;
    clk.at = t;
    if (!clk.step) clk.hurry = 0;
    else if (!clk.hurry) clk.hurry = t;
    if (usb.blind && !clk.silent && clk.hurry && t - clk.hurry > 0.5) clk.silent = t;
    RULE(clk.heat < 80, "%.1f degrees", clk.heat);
    RULE(!clk.silent || !clk.step || t - clk.silent < 0.2, "in a hurry without a sensor");
}

static void heat_end(void) {
    if (clk.looks) printf("looks at the heat: %ld, %ld of them within 40 ms\n", clk.looks, clk.quick);
    // Only ",hot" works long enough to judge; the others mostly load a model, with few looks.
    if (usb.hot && clk.quick * 2 < clk.looks) printf("USB RULE BROKEN: most looks at the heat come late\n");
}

// The volume button: a pin of the PMIC, which is reached through an arbiter (version 5). Only reading that pin is allowed.
static struct { volatile sig_atomic_t down; uint32_t data; int busy; long looks; } button;
enum { ARBITER = 0xc440000, OWNER = 0xc40a700, OBSERVER = 0xe600000, PIN = 203 };
static void press(int signal) { button.down = signal == SIGUSR1; }

static bool button_access(uint64_t at, bool writes, uint32_t *v) {
    if (at >= ARBITER && at < ARBITER + 0x1100 && !writes) {
        uint32_t o = at - ARBITER, n = (o - 0x900) / 4;
        // The pin three times: for others before and after ours. And the same pin number of another PMIC.
        *v = o == 0 ? (usb.old ? 0x30000000 : 0x50010000) : o < 0x900 ? 0 : n == PIN || n == 90 || n == 300 ? 0x0100c500 : n == 91 ? 0x0102c500 : n < 90 ? 0x01000100 + (n << 8) : 0;
        return true;
    }
    if (at >= OWNER && at < OWNER + 4 * 512 && !writes) return *v = (at - OWNER) / 4 == PIN ? 0 : 3, true;
    if (at < OBSERVER || at >= OBSERVER + 0x100000) return false;
    uint32_t o = at - OBSERVER;
    RULE(o / 0x80 == PIN, "PMIC channel %u is not the button's", o / 0x80);
    if (writes) {
        uint32_t reg = *v >> 4 & 0xff;
        RULE(o % 0x80 == 0 && *v >> 27 == 1 && !(*v & 0x07fff00f), "PMIC command %#x at %#x is not a read of one byte", *v, o);
        RULE(!button.busy, "PMIC command before the last one ended");
        RULE(reg == 5 || reg == 0x10 || reg == 0x40 || reg == 0x46, "PMIC register %#x", reg);
        button.data = reg == 5 ? 0x10 : reg == 0x10 ? !button.down : reg == 0x40 ? usb.pin : 0x80;
        button.busy = 3; button.looks++;
    } else if (o % 0x80 == 8) *v = usb.mute ? 0 : button.busy ? --button.busy == 0 : 1;
    else { RULE(o % 0x80 == 0x18 && !button.busy, "PMIC answer read too early"); *v = button.data; }
    return true;
}

// A register access of the kernel, with the lock held. False: nothing is there.
static bool usb_access(uint64_t at, bool writes, uint32_t *v, hv_vcpu_t cpu) {
    if (!usb.port) return false;
    if (at >= GCC && at < GCC + 0x90000) {
        if (at == GCC + 0x12000) { // the PHY's reset
            if (!writes) return *v = usb.held, true;
            RULE(*v & 1 || !usb.held || now() - usb.since >= 100e-6, "PHY reset too short");
            if (*v & 1) { memset(usb.phy, 0, sizeof usb.phy); usb.awake = false; usb.locking = 0; usb.since = now(); }
            usb.held = *v & 1;
            return true;
        }
        if (writes) return false;
        *v = usb.off ? (at == GCC + 0xf004 ? 1 : 0x80000000) : (at == GCC + 0xf004 ? 0x80000000 : 1);
        return true;
    }
    if (at >= PHY && at < PHY + 0x400) return phy_access(at - PHY, writes, v);
    if (at >= SMMU && at < SMMU + 0x80000) {
        uint32_t o = at - SMMU, n = (o & 0xfff) / 4, *r = NULL;
        if (o >= 0x800 && n - 0x200 < GROUPS && o < 0x1000) r = &usb.smr[n - 0x200];
        else if (o >= 0xc00 && n - 0x300 < GROUPS && o < 0x1000) r = &usb.s2cr[n - 0x300];
        else if (o >= 0x1000 && o < 0x1000 + 4 * BANKS) r = &usb.cbar[n];
        else if (o >= 0x1800 && o < 0x1800 + 4 * BANKS) r = &usb.cba2r[n - 0x200];
        else if (o >= 0x40000 && !(o & 0xfff)) r = &usb.sctlr[(o >> 12) - 64];
        if (writes) {
            RULE(r, "write to SMMU register %#x", o);
            *r = *v;
            if (r >= usb.s2cr && r < usb.s2cr + GROUPS && (*v >> 16 & 3) == 1) *r = 2 << 16; // as the hypervisor does
            for (int i = 0; i < GROUPS; i++)
                for (int k = 0; k < i; k++)
                    RULE(!(usb.smr[i] >> 31 && usb.smr[k] >> 31 &&
                           !((usb.smr[i] ^ usb.smr[k]) & ~(usb.smr[i] >> 16 | usb.smr[k] >> 16) & 0x7fff)),
                         "two SMMU entries for one stream");
        } else {
            *v = r ? *r : o == 0 ? 0x260406 : o == 0x20 ? 1 << 30 | 1 << 27 | GROUPS : o == 0x24 ? 5 << 28 | BANKS :
                 o == 0x28 ? 1 << 12 | 0x522 : 0;
        }
        return true;
    }
    if (button_access(at, writes, v)) return true;
    // Clocks of the caches and cores, and the temperature sensors: only the step of the fast cores may be changed.
    if ((at >= 0x17d41000 && at < 0x17d46c00) || (at >= 0xc263000 && at < 0xc263200)) {
        heat();
        if (writes) {
            RULE(at == 0x17d45800 + 0x920, "write to a clock or sensor, %#llx", at);
            RULE(*v < ALL_CORES && *v <= clk.step + 1, "step %u after %u", *v, clk.step);
            RULE(*v <= clk.step || (clk.heat < 75 && !clk.silent), "faster at %.1f degrees", clk.heat);
            return clk.step = *v, true;
        }
        uint32_t base = at >= 0x17d45800 ? 0x17d45800 : at >= 0x17d43000 ? 0x17d43000 : 0x17d41000, o = at - base;
        if (at < 0x10000000) *v = (at == 0xc2630a0 + 4 * 8 && clk.silent ? 0 : 1 << 21) | (at == 0xc2630a0 + 4 * 10 ? 0xfce : (int)(clk.heat * 10)); // one at -5.0
        else if (o >= 0x110 && !((o - 0x110) % 32)) {
            uint32_t step = (o - 0x110) / 32;
            if (base == 0x17d45800) step = step < STEPS ? step : STEPS - 1, *v = 1 << 30 | (step < ALL_CORES ? 4 : 1) << 16 | (int)(MHZ[step] / 19.2 + 0.9);
            else *v = step ? 1 << 30 | 4 << 16 | (step < 10 ? 20 + 8 * step : 100) : 4 << 16;
        } else *v = o == 0 ? 3 : o == 0x920 ? (base == 0x17d45800 ? clk.step : 3) : 0;
        return true;
    }
    if (at < CORE || at >= CORE + 0x100000) return false;
    uint32_t o = at - CORE, *w = o == 0xf8808 ? &usb.general : o == 0xf8810 ? &usb.hs : o == 0xf8830 ? &usb.ss : NULL;
    RULE(!usb.off, "register read without power: the phone would hang");
    CHECK(hv_vcpu_get_sys_reg(cpu, HV_SYS_REG_TTBR0_EL1, &usb.tables));
    CHECK(hv_vcpu_get_sys_reg(cpu, HV_SYS_REG_MAIR_EL1, &usb.mair));
    if (w) { if (writes) *w = *v; else *v = *w; return true; }
    if (o < 0xc000 || o >= 0xd000) return false;
    if (!writes) {
        *v = R(o);
        if (o == 0xc704 && usb.resetting && --usb.resetting == 0) R(0xc704) &= ~(1u << 30);
        if (o >= 0xc80c && o < 0xc84c && (o & 15) == 12) {
            struct ep *e = &usb.ep[(o - 0xc80c) / 16];
            if (e->busy && --e->busy == 0) R(o) &= ~(1u << 10); // a command takes a moment
            *v = R(o);
        }
        return true;
    }
    if (o == 0xc40c) {
        uint32_t n = *v & 0xfffc;
        RULE(n <= R(o), "%u bytes of events taken, %u there", n, R(o));
        R(o) -= n;
    } else if (o == 0xc704) {
        if (*v >> 30 & 1) {
            RULE(R(0xc70c) >> 22 & 1, "reset of a running controller");
            RULE((usb.general & 0x109) == 9, "reset without a clock from the PHY");
            uint32_t id = R(0xc120), a = R(0xc144), b = R(0xc14c);
            memset(usb.reg, 0, sizeof usb.reg);
            memset(usb.ep, 0, sizeof usb.ep);
            R(0xc120) = id; R(0xc144) = a; R(0xc14c) = b;
            R(0xc200) = 1 << 6 | 1 << 8 | 0x2400; R(0xc110) = 0x30c12004; R(0xc700) = 0x00080804; R(0xc70c) = 1 << 22;
            R(0xc704) = *v; usb.resetting = 3; usb.started = false; usb.ring = 0;
            return true;
        }
        bool run = *v >> 31;
        if (run && !usb.running) {
            RULE((R(0xc110) >> 12 & 3) == 2 && !(R(0xc700) & 0x3ff) && usb.started && (R(0xc720) & 3) == 3, "started too early");
            RULE((usb.hs & 0x10100000) == 0x10100000 && usb.ss >> 24 & 1, "started without VBUS");
            R(0xc70c) &= ~(1u << 22);
        }
        if (!run) {
            RULE(!usb.running || !R(0xc40c), "halt with events left"); // the real one just does not halt
            R(0xc70c) |= 1 << 22;
        }
        usb.running = run;
        R(o) = *v;
    } else if (o >= 0xc80c && o < 0xca00 && (o & 15) == 12) {
        RULE(*v & 1 << 10, "command without CMDACT");
        uint32_t result = command((o - 0xc80c) / 16, *v, R(o - 4), R(o - 8));
        R(o) = (*v & 0xffff) | result;
    } else R(o) = *v;
    return true;
}

// The computer. Every wait takes the lock and keeps it when what it waits for is there.
#define UNTIL(what, seconds) ({ double t_ = now(); bool ok_; \
    for (;;) { pthread_mutex_lock(&lock); ok_ = (what); if (ok_ || now() - t_ > (seconds)) break; \
               pthread_mutex_unlock(&lock); usleep(20); } ok_; })
#define DONE() pthread_mutex_unlock(&lock)

// A control transfer towards the computer or without data. Returns the length, or -1 if the kernel refused it.
static int control(uint8_t type, uint8_t request, uint16_t value, uint16_t index, uint16_t len, void *to) {
    uint8_t setup[8] = {type, request, value, value >> 8, index, index >> 8, len, len >> 8};
    struct ep *out = &usb.ep[0], *in = &usb.ep[1];
    RULE(UNTIL(out->active && (out->control >> 4 & 0x3f) == 2, 40), "nobody waits for a setup packet");
    put(out->buffer, setup, 8);
    out->done = 8;
    out->stalled = false;
    complete(0);
    int got = 0;
    if (len) {
        not_ready(1, 1);
        DONE();
        RULE(UNTIL(in->active || out->stalled, 5), "no answer to request %d", request);
        if (out->stalled) return DONE(), -1;
        RULE((in->control >> 4 & 0x3f) == 5 && in->len <= len, "answer of %u bytes to %u", in->len, len);
        got = in->len;
        RULE(got == len || got % 64, "a short answer of whole packets needs an empty one");
        memcpy(to, dma(in->buffer, got), got);
        in->done = got;
        complete(1);
    }
    int status = len ? 0 : 1;
    not_ready(status, 2);
    DONE();
    struct ep *e = &usb.ep[status];
    RULE(UNTIL(out->stalled || (e->active && (e->control >> 4 & 0x3f) == (len ? 4 : 3)), 5), "no status stage");
    if (out->stalled) return DONE(), -1;
    complete(status);
    DONE();
    return got;
}

static void enumerate(void) {
    uint8_t b[256];
    RULE(UNTIL(usb.running, 60), "the kernel never connected");
    usleep(1000);
    for (int i = 0; i < 2; i++) { // a computer resets a new device twice
        device_event(1);
        R(0xc70c) &= ~7u;
        device_event(2);
        DONE();
        RULE(control(0x80, 6, 0x100, 0, i ? 18 : 8, b) == (i ? 18 : 8), "device descriptor");
        pthread_mutex_lock(&lock);
    }
    DONE();
    RULE(b[0] == 18 && b[1] == 1 && b[7] == 64 && b[17] == 1, "device descriptor");
    RULE(control(0, 5, 7, 0, 0, 0) == 0 && UNTIL((R(0xc700) >> 3 & 0x7f) == 7, 1), "address");
    DONE();
    RULE(control(0x80, 6, 0x600, 0, 10, b) == 10, "device qualifier");
    RULE(control(0x80, 6, 0xf00, 0, 5, b) == -1, "a USB 2.0 device has no BOS descriptor");
    RULE(control(0x80, 6, 0x200, 0, 9, b) == 9, "configuration header");
    int total = b[2] | b[3] << 8;
    RULE(control(0x80, 6, 0x200, 0, 255, b) == total, "configuration");
    int endpoints = 0, at = 0;
    for (; at < total; at += b[at]) {
        RULE(b[at] >= 2, "descriptor length");
        if (b[at + 1] == 4) RULE(b[at + 5] == 0xff && b[at + 6] == 0x42 && b[at + 7] == 3, "not a fastboot interface");
        if (b[at + 1] == 5) {
            RULE((b[at + 2] == 1 || b[at + 2] == 0x81) && b[at + 3] == 2 && b[at + 5] == 2 && !b[at + 4], "endpoint");
            endpoints++;
        }
    }
    RULE(at == total && endpoints == 2, "configuration of %d bytes, %d endpoints", at, endpoints);
    printf("the computer sees:");
    for (int i = 1; i <= 3; i++) {
        int n = control(0x80, 6, 0x300 | i, 0x409, 255, b);
        RULE(n > 2 && b[0] == n && b[1] == 3, "name %d", i);
        printf(i > 1 ? ", " : " ");
        for (int c = 2; c < n; c += 2) putchar(b[c]);
    }
    printf("\n");
    RULE(control(0x80, 6, 0x3ee, 0, 18, b) == -1, "Windows' question");
    RULE(control(0, 9, 1, 0, 0, 0) == 0, "set configuration");
    RULE(control(0x80, 8, 0, 0, 1, b) == 1 && b[0] == 1, "get configuration");
    RULE(control(0x80, 0, 0, 0, 2, b) == 2, "get status");
}

static bool send_all(int s, const void *p, size_t n) {
    for (size_t at = 0; at < n;) {
        ssize_t r = send(s, (const char *)p + at, n - at, 0);
        if (r <= 0) return false;
        at += r;
    }
    return true;
}
static bool receive_all(int s, void *p, size_t n) {
    for (size_t at = 0; at < n;) {
        ssize_t r = recv(s, (char *)p + at, n - at, 0);
        if (r <= 0) return false;
        at += r;
    }
    return true;
}
// Sends what the kernel has for the computer. False if the program is gone. As on a real cable, a read of up to 1 MB ends
// when it is full, with a packet that is not, or with the last byte of a file whose length was told ("DATA").
static bool take(int s) {
    struct ep *e = &usb.ep[3];
    enum { READ = 1 << 20 };
    static uint8_t message[8 + READ + (1 << 19)];
    static size_t got, file;
    static int reader;
    if (reader != s) got = file = 0, reader = s;
    pthread_mutex_lock(&lock);
    size_t n = e->active ? e->len : 0;
    if (n) {
        RULE(n <= 1 << 19 && (n % 512 || file), "a reply of whole packets has no end");
        memcpy(message + 8 + got, dma(e->buffer, n), n);
        e->done = n;
        usb.in += n;
        got += n;
        complete(3);
    }
    DONE();
    if (!n) return true;
    file = file > n && n % 512 == 0 ? file - n : 0;
    if (file && got < READ) return true;
    if (got == 12 && !memcmp(message + 8, "DATA", 4)) {
        char size[9] = {0};
        memcpy(size, message + 12, 8);
        file = strtoul(size, NULL, 16);
    }
    RULE(got <= READ, "a read of %zu bytes", got);
    uint64_t length = OSSwapHostToBigInt64(got);
    memcpy(message, &length, 8);
    n = got;
    got = 0;
    return send_all(s, message, 8 + n);
}
static bool give(int s, const uint8_t *p, size_t n) {
    struct ep *e = &usb.ep[2];
    bool short_one = n % 512;
    while (n) {
        while (!UNTIL(e->active, 0.0005)) {
            if (!e->told && usb.running) not_ready(2, 0), e->told = true;
            DONE();
            if (!take(s)) return false;
        }
        size_t part = e->len - e->done < n ? e->len - e->done : n;
        put(e->buffer + e->done, p, part);
        e->done += part; p += part; n -= part;
        usb.out += part;
        if (e->done == e->len || (!n && short_one)) complete(2);
        DONE();
    }
    return true;
}

static void *computer(void *unused) {
    static uint8_t data[1 << 20];
    int door = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    struct sockaddr_in here = {.sin_family = AF_INET, .sin_port = htons(usb.port), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    setsockopt(door, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    enumerate();
    if (bind(door, (void *)&here, sizeof here) || listen(door, 4)) { perror("port"); _exit(1); }
    for (int first = 1;; first = 0) {
        int s = accept(door, NULL, NULL);
        setsockopt(s, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
        if (usb.replug && !first) {
            pthread_mutex_lock(&lock);
            device_event(0);
            DONE();
            usleep(20000);
            enumerate();
        }
        // As fastboot does on a Mac when it opens the device.
        RULE(control(2, 1, 0, 0x81, 0, 0) == 0 && control(2, 1, 0, 0x01, 0, 0) == 0, "clearing the halts");
        bool open = send_all(s, "FB01", 4) && receive_all(s, data, 4);
        while (open) {
            struct pollfd wait = {s, POLLIN, 0};
            if (!take(s)) break;
            if (poll(&wait, 1, 0) <= 0) { usleep(50); continue; }
            uint64_t left;
            if (!receive_all(s, &left, 8)) break;
            for (left = OSSwapBigToHostInt64(left); left && open;) {
                size_t part = left < sizeof data ? left : sizeof data;
                open = receive_all(s, data, part) && give(s, data, part);
                left -= part;
            }
        }
        close(s);
    }
    return unused;
}

static void usb_start(const char *how) {
    if (!how) return;
    usb.port = atoi(how);
    usb.adopt = strstr(how, ",adopt"); usb.translating = strstr(how, ",translating");
    usb.off = strstr(how, ",off"); usb.dead = strstr(how, ",dead"); usb.replug = strstr(how, ",replug");
    usb.hot = strstr(how, ",hot"); usb.blind = strstr(how, ",blind");
    usb.pin = strstr(how, ",pin"); usb.old = strstr(how, ",old"); usb.mute = strstr(how, ",mute");
    button.down = strstr(how, ",held") != NULL;
    signal(SIGUSR1, press); signal(SIGUSR2, press);
    usb.awake = usb.adopt || usb.translating;
    // What the bootloader leaves (numbers from the phone): a stopped controller, and an SMMU with a few devices in it, the last bank included.
    R(0xc120) = 0x5533300a; R(0xc144) = 0x0162493b; R(0xc14c) = 0x10420085; R(0xc70c) = 0xd3995c; R(0xc110) = 0x112000;
    R(0xc200) = 0x2400; R(0xc700) = 0x48080c; R(0xc704) = 0x10f00000; usb.general = 4;
    usb.smr[5] = 0x800f0100; usb.s2cr[5] = 2; usb.cbar[2] = 1 << 16;                       // storage
    usb.smr[0] = 0x80000880; usb.s2cr[0] = BANKS - 1; usb.cbar[BANKS - 1] = 1 << 16; usb.sctlr[BANKS - 1] = 1; // the display
    usb.sctlr[BANKS - 2] = 1;                                                             // in use, by no entry we know
    if (usb.adopt || usb.translating) { usb.smr[7] = 0x80000000 | STREAM; usb.s2cr[7] = 3; usb.cbar[3] = 1 << 16; }
    if (usb.translating) usb.sctlr[3] = 1;
    pthread_t t;
    if (!usb.off && !usb.dead) pthread_create(&t, NULL, computer, NULL);
}
