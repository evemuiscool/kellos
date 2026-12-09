/* rust-os glue for NVIDIA's resource manager: capabilities, a minimal nv-caps.c.
 *
 * RM guards some features (MIG management, profiling, the IMEX fabric) with
 * "capabilities": entries in a tree under /driver/nvidia/capabilities. On Linux each
 * file entry is a /proc file naming a minor of the nvidia-caps character device, and
 * a process proves it holds a capability by passing RM an fd of that device.
 *
 * Here the tree lives in memory only: entries get the same paths and minors as on
 * Linux, but there are no /proc files or nvidia-caps device nodes yet, so no fd can
 * prove a capability (os_nv_cap_validate_and_dup_fd fails). Everyone is root in
 * rust-os, and RM lets administrators through without one. */
#include "nv-glue.h"

struct nv_cap {
    char *path;      /* e.g. /driver/nvidia/capabilities/mig/config */
    char *name;      /* the last component */
    int minor;       /* nvidia-caps minor (file entries), -1 for directories */
    int permissions;
};

/* Linux numbers the minors by walking fixed tables (nv-caps.c): the NVLink fabric
 * manager, the two MIG system files, 32 GPUs x 15 GPU instances x (1 + 8 compute
 * instances), then the system files. Same numbers here, computed instead of listed,
 * so user space that reads them sees what it would on Linux. */
#define CAP_ROOT "/driver/nvidia/capabilities/"
#define CAP_MIG_GPUS 32
#define CAP_MIG_GIS 15
#define CAP_MIG_CIS 8
#define CAP_MIG_GPU_BASE 3
#define CAP_PER_GI (1 + CAP_MIG_CIS)
#define CAP_PER_GPU (CAP_MIG_GIS * CAP_PER_GI)
#define CAP_SYS_BASE (CAP_MIG_GPU_BASE + CAP_MIG_GPUS * CAP_PER_GPU)

static const char *const cap_fixed[] = {
    "/driver/nvidia-nvlink/capabilities/fabric-mgmt",
    CAP_ROOT "mig/config",
    CAP_ROOT "mig/monitor",
};

static const char *const cap_sys[] = {
    CAP_ROOT "fabric-imex-mgmt",
    CAP_ROOT "profiler-device",
    CAP_ROOT "profiler-context",
    CAP_ROOT "trace-device",
};

/* Parse "<prefix><n>" at *s, advancing past it. */
static bool take_num(const char **s, const char *prefix, unsigned long max, unsigned long *n) {
    size_t len = strlen(prefix);
    if (strncmp(*s, prefix, len) != 0) return false;
    char *end;
    *n = simple_strtoul(*s + len, &end, 10);
    if (end == *s + len || *n >= max) return false;
    *s = end;
    return true;
}

static int cap_find_minor(const char *path) {
    for (size_t i = 0; i < ARRAY_SIZE(cap_fixed); i++)
        if (strcmp(path, cap_fixed[i]) == 0) return (int)i;
    for (size_t i = 0; i < ARRAY_SIZE(cap_sys); i++)
        if (strcmp(path, cap_sys[i]) == 0) return CAP_SYS_BASE + (int)i;

    /* CAP_ROOT gpu<g>/mig/gi<i>/access or CAP_ROOT gpu<g>/mig/gi<i>/ci<c>/access */
    const char *s = path;
    unsigned long gpu, gi, ci;
    if (strncmp(s, CAP_ROOT, strlen(CAP_ROOT)) != 0) return -1;
    s += strlen(CAP_ROOT);
    if (!take_num(&s, "gpu", CAP_MIG_GPUS, &gpu) || !take_num(&s, "/mig/gi", CAP_MIG_GIS, &gi)) return -1;
    int minor = CAP_MIG_GPU_BASE + (int)(gpu * CAP_PER_GPU + gi * CAP_PER_GI);
    if (strcmp(s, "/access") == 0) return minor;
    if (take_num(&s, "/ci", CAP_MIG_CIS, &ci) && strcmp(s, "/access") == 0) return minor + 1 + (int)ci;
    return -1;
}

static nv_cap_t *cap_alloc(const nv_cap_t *parent, const char *name, int mode, bool file) {
    nv_cap_t *cap = kzalloc(sizeof *cap, GFP_KERNEL);
    if (!cap) return NULL;
    cap->path = kasprintf(GFP_KERNEL, "%s/%s", parent ? parent->path : "", name);
    cap->name = kstrdup(name, GFP_KERNEL);
    cap->permissions = mode;
    cap->minor = file && cap->path ? cap_find_minor(cap->path) : -1;
    if (!cap->path || !cap->name || (file && cap->minor < 0)) {
        if (cap->path && file && cap->minor < 0) pr_err("NVRM: no capability minor for %s\n", cap->path);
        kfree(cap->path);
        kfree(cap->name);
        kfree(cap);
        return NULL;
    }
    return cap;
}

/* The root: "<path>/capabilities" (nv.c makes driver/nvidia). */
nv_cap_t *NV_API_CALL nv_cap_init(const char *path) {
    if (!path) return NULL;
    char *name = kasprintf(GFP_KERNEL, "%s/capabilities", path);
    if (!name) return NULL;
    nv_cap_t *cap = cap_alloc(NULL, name, 0555, false);
    kfree(name);
    return cap;
}

nv_cap_t *NV_API_CALL os_nv_cap_init(const char *path) { return nv_cap_init(path); }

nv_cap_t *NV_API_CALL os_nv_cap_create_dir_entry(nv_cap_t *parent, const char *name, int mode) {
    return parent && name ? cap_alloc(parent, name, mode, false) : NULL;
}

nv_cap_t *NV_API_CALL os_nv_cap_create_file_entry(nv_cap_t *parent, const char *name, int mode) {
    return parent && name ? cap_alloc(parent, name, mode, true) : NULL;
}

void NV_API_CALL os_nv_cap_destroy_entry(nv_cap_t *cap) {
    if (WARN_ON(cap == NULL)) return;
    kfree(cap->path);
    kfree(cap->name);
    kfree(cap);
}

/* No nvidia-caps device files exist, so no fd can carry a capability. */
int NV_API_CALL os_nv_cap_validate_and_dup_fd(const nv_cap_t *cap, int fd) { return -1; }
void NV_API_CALL os_nv_cap_close_fd(int fd) {}
