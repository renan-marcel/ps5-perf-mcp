/*
 * ps5-perfd: PS5 hardware telemetry shim (process RSS, CPU count, uptime,
 * optional CPU/SoC temperature via dynamic symbol resolution).
 *
 * SPDX-License-Identifier: GPL-3.0-only
 */

#include <ctype.h>
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sysctl.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/user.h>
#include <unistd.h>

typedef struct {
    int32_t pid;
    uint64_t rss_bytes;
    uint64_t vsz_bytes;
    char name[24];
} Ps5PerfProc;

typedef int (*temp_fn_t)(int *out_temp);

static temp_fn_t g_cpu_temp_fn = NULL;
static temp_fn_t g_soc_temp_fn = NULL;
static int g_temps_probed = 0;

static void probe_temp_syms(void) {
    if (g_temps_probed) return;
    g_temps_probed = 1;
    g_cpu_temp_fn = (temp_fn_t)dlsym(RTLD_DEFAULT, "sceKernelGetCpuTemperature");
    g_soc_temp_fn = (temp_fn_t)dlsym(RTLD_DEFAULT, "sceKernelGetSocSensorTemperature");
}

int32_t ps5_perf_cpu_temp(void) {
    probe_temp_syms();
    if (!g_cpu_temp_fn) return -1;
    int t = -1;
    if (g_cpu_temp_fn(&t) != 0) return -1;
    return (int32_t)t;
}

int32_t ps5_perf_soc_temp(void) {
    probe_temp_syms();
    if (!g_soc_temp_fn) return -1;
    int t = -1;
    if (g_soc_temp_fn(&t) != 0) return -1;
    return (int32_t)t;
}

uint32_t ps5_perf_cpu_count(void) {
    int ncpu = 0;
    size_t sz = sizeof(ncpu);
    if (sysctlbyname("hw.ncpu", &ncpu, &sz, NULL, 0) == 0 && ncpu > 0) {
        return (uint32_t)ncpu;
    }
    return 16;
}

uint64_t ps5_perf_uptime_sec(void) {
    struct timeval boottime;
    size_t sz = sizeof(boottime);
    int mib[2] = {CTL_KERN, KERN_BOOTTIME};
    if (sysctl(mib, 2, &boottime, &sz, NULL, 0) == 0) {
        struct timeval now;
        if (gettimeofday(&now, NULL) == 0 && now.tv_sec >= boottime.tv_sec) {
            return (uint64_t)(now.tv_sec - boottime.tv_sec);
        }
    }
    return 0;
}

static int ci_contains(const char *hay, const char *needle) {
    if (!needle || !needle[0]) return 1;
    size_t nlen = strlen(needle);
    for (const char *p = hay; *p; p++) {
        size_t i = 0;
        while (i < nlen && p[i] && tolower((unsigned char)p[i]) == tolower((unsigned char)needle[i])) i++;
        if (i == nlen) return 1;
    }
    return 0;
}

static int cmp_rss_desc(const void *a, const void *b) {
    const Ps5PerfProc *pa = (const Ps5PerfProc *)a;
    const Ps5PerfProc *pb = (const Ps5PerfProc *)b;
    if (pb->rss_bytes > pa->rss_bytes) return 1;
    if (pb->rss_bytes < pa->rss_bytes) return -1;
    return pa->pid - pb->pid;
}

uint32_t ps5_perf_top_procs(
    const char *search,
    Ps5PerfProc *out,
    uint32_t max_out,
    uint32_t *total_procs_out
) {
    if (total_procs_out) *total_procs_out = 0;
    int mib[3] = {CTL_KERN, KERN_PROC, KERN_PROC_PROC};
    size_t sz = 0;
    if (sysctl(mib, 3, NULL, &sz, NULL, 0) != 0 || sz == 0) {
        return 0;
    }
    uint8_t *buf = (uint8_t *)malloc(sz);
    if (!buf) return 0;
    if (sysctl(mib, 3, buf, &sz, NULL, 0) != 0) {
        free(buf);
        return 0;
    }

    long page_sz = sysconf(_SC_PAGESIZE);
    if (page_sz <= 0) page_sz = 16384;

    Ps5PerfProc tmp[160];
    uint32_t matched = 0;
    uint32_t total = 0;
    size_t off = 0;
    while (off + sizeof(struct kinfo_proc) <= sz) {
        struct kinfo_proc *kp = (struct kinfo_proc *)(buf + off);
        if (kp->ki_structsize <= 0) break;
        total++;
        if (matched < 160 && ci_contains(kp->ki_comm, search)) {
            Ps5PerfProc *dst = &tmp[matched++];
            dst->pid = (int32_t)kp->ki_pid;
            dst->rss_bytes = kp->ki_rssize > 0 ? (uint64_t)kp->ki_rssize * (uint64_t)page_sz : 0;
            dst->vsz_bytes = (uint64_t)kp->ki_size;
            memset(dst->name, 0, sizeof(dst->name));
            snprintf(dst->name, sizeof(dst->name), "%s", kp->ki_comm);
        }
        off += (size_t)kp->ki_structsize;
    }
    free(buf);

    if (total_procs_out) *total_procs_out = total;
    if (matched > 1) {
        qsort(tmp, matched, sizeof(Ps5PerfProc), cmp_rss_desc);
    }
    uint32_t n = matched < max_out ? matched : max_out;
    if (out && n > 0) {
        memcpy(out, tmp, n * sizeof(Ps5PerfProc));
    }
    return n;
}
