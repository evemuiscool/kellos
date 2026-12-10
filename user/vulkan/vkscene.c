/* vkscene: a real 3D scene through Vulkan, straight to a monitor (VK_KHR_display).
 *
 *   vkscene [SECONDS] [WxH]                  draw on the display (default 20 s, largest mode)
 *   vkscene --offscreen FILE.ppm [WxH] [T]   draw one frame at time T into an image file
 *                                            (no display needed: for checking on a host)
 *
 * A GRID x GRID field of lit cubes whose heights ripple out from the centre, seen from
 * a camera circling the field. Unlike vkdisplay (clears only), this exercises the parts
 * of the driver a real renderer needs: SPIR-V shaders compiled into a graphics pipeline
 * (scene.vert / scene.frag, built into vkscene-shaders.h by tools/install-vulkan.sh),
 * a vertex buffer copied through a staging buffer into device-local memory, a uniform
 * buffer per frame in flight bound through descriptor sets, instanced drawing and a
 * depth buffer.
 *
 * Every line also goes to /dev/kmsg so a bare-metal run ends up in the USB-stick log.
 * Exit status 0 when every frame was presented (or the image written), 1 on failure. */
#define _GNU_SOURCE
#include <vulkan/vulkan.h>
#include <fcntl.h>
#include <math.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "vkscene-shaders.h" /* scene_vert[], scene_frag[] (uint32_t SPIR-V) */

#define GRID 32
#define MAX_IMAGES 8
#define IN_FLIGHT 2

static int kmsg = -1;

static void say(const char *fmt, ...) {
    char line[512];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(line, sizeof line - 1, fmt, ap);
    va_end(ap);
    if (n < 0) return;
    if (n > (int)sizeof line - 2) n = sizeof line - 2;
    line[n++] = '\n';
    fwrite(line, 1, n, stdout);
    fflush(stdout);
    if (kmsg >= 0) {
        char k[540];
        int m = snprintf(k, sizeof k, "vkscene: %.*s", n, line);
        if (m > 0) { ssize_t r = write(kmsg, k, m < (int)sizeof k ? m : (int)sizeof k - 1); (void)r; }
    }
}

static const char *vkr(VkResult r) {
    switch (r) {
#define C(x) case x: return #x;
    C(VK_SUCCESS) C(VK_NOT_READY) C(VK_TIMEOUT) C(VK_INCOMPLETE) C(VK_SUBOPTIMAL_KHR)
    C(VK_ERROR_OUT_OF_HOST_MEMORY) C(VK_ERROR_OUT_OF_DEVICE_MEMORY) C(VK_ERROR_INITIALIZATION_FAILED)
    C(VK_ERROR_DEVICE_LOST) C(VK_ERROR_MEMORY_MAP_FAILED) C(VK_ERROR_LAYER_NOT_PRESENT)
    C(VK_ERROR_EXTENSION_NOT_PRESENT) C(VK_ERROR_FEATURE_NOT_PRESENT) C(VK_ERROR_INCOMPATIBLE_DRIVER)
    C(VK_ERROR_TOO_MANY_OBJECTS) C(VK_ERROR_FORMAT_NOT_SUPPORTED) C(VK_ERROR_SURFACE_LOST_KHR)
    C(VK_ERROR_NATIVE_WINDOW_IN_USE_KHR) C(VK_ERROR_OUT_OF_DATE_KHR) C(VK_ERROR_INCOMPATIBLE_DISPLAY_KHR)
    C(VK_ERROR_INVALID_SHADER_NV) C(VK_ERROR_UNKNOWN)
#undef C
    default: return "VK_ERROR_?";
    }
}

#define CHECK(call) do { VkResult r_ = (call); if (r_ < 0) { say("FAIL %s: %s (%d)", #call, vkr(r_), r_); return 1; } } while (0)

static double now_s(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

/* ---------------- matrices (column-major, Vulkan clip space: y down, z in [0, 1]) ---------------- */

typedef struct { float x, y, z; } v3;
static v3 sub3(v3 a, v3 b) { return (v3){ a.x - b.x, a.y - b.y, a.z - b.z }; }
static float dot3(v3 a, v3 b) { return a.x * b.x + a.y * b.y + a.z * b.z; }
static v3 cross3(v3 a, v3 b) { return (v3){ a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x }; }
static v3 norm3(v3 a) { float l = sqrtf(dot3(a, a)); return (v3){ a.x / l, a.y / l, a.z / l }; }

static void mat_mul(float out[16], const float a[16], const float b[16]) {
    float r[16];
    for (int c = 0; c < 4; c++)
        for (int w = 0; w < 4; w++) {
            float s = 0;
            for (int k = 0; k < 4; k++) s += a[k * 4 + w] * b[c * 4 + k];
            r[c * 4 + w] = s;
        }
    memcpy(out, r, sizeof r);
}

static void look_at(float m[16], v3 eye, v3 at, v3 up) {
    v3 f = norm3(sub3(at, eye)), s = norm3(cross3(f, up)), u = cross3(s, f);
    float r[16] = { s.x, u.x, -f.x, 0,  s.y, u.y, -f.y, 0,  s.z, u.z, -f.z, 0,
                    -dot3(s, eye), -dot3(u, eye), dot3(f, eye), 1 };
    memcpy(m, r, sizeof r);
}

static void perspective(float m[16], float fovy, float aspect, float near, float far) {
    float f = 1.0f / tanf(fovy / 2);
    memset(m, 0, 16 * sizeof(float));
    m[0] = f / aspect;
    m[5] = -f; /* Vulkan's y points down */
    m[10] = far / (near - far);
    m[11] = -1;
    m[14] = near * far / (near - far);
}

/* The uniform block of scene.vert / scene.frag (std140). */
struct scene_ubo {
    float viewproj[16];
    float eye[4];
    float light[4];
    float time;
    int32_t grid;
    float pad[2];
};

static void scene_at(struct scene_ubo *u, double t, VkExtent2D ext) {
    float ang = (float)(t * 0.25);
    v3 eye = { 38.0f * cosf(ang), 19.0f + 4.0f * sinf((float)t * 0.3f), 38.0f * sinf(ang) };
    float view[16], proj[16];
    look_at(view, eye, (v3){ 0, 1.5f, 0 }, (v3){ 0, 1, 0 });
    perspective(proj, 50.0f * (float)M_PI / 180.0f, (float)ext.width / (float)ext.height, 0.5f, 200.0f);
    mat_mul(u->viewproj, proj, view);
    u->eye[0] = eye.x; u->eye[1] = eye.y; u->eye[2] = eye.z; u->eye[3] = 1;
    v3 l = norm3((v3){ 0.4f, 1.0f, 0.25f });
    u->light[0] = l.x; u->light[1] = l.y; u->light[2] = l.z; u->light[3] = 0;
    u->time = (float)t;
    u->grid = GRID;
}

/* ---------------- one unit cube: 36 vertices, position + normal ---------------- */

static void make_cube(float out[36][6]) {
    /* For each face: normal, and two in-plane axes. */
    static const float faces[6][3][3] = {
        { { 1, 0, 0 }, { 0, 1, 0 }, { 0, 0, 1 } }, { { -1, 0, 0 }, { 0, 0, 1 }, { 0, 1, 0 } },
        { { 0, 1, 0 }, { 0, 0, 1 }, { 1, 0, 0 } }, { { 0, -1, 0 }, { 1, 0, 0 }, { 0, 0, 1 } },
        { { 0, 0, 1 }, { 1, 0, 0 }, { 0, 1, 0 } }, { { 0, 0, -1 }, { 0, 1, 0 }, { 1, 0, 0 } },
    };
    static const float corner[6][2] = { { -1, -1 }, { 1, -1 }, { 1, 1 }, { -1, -1 }, { 1, 1 }, { -1, 1 } };
    int v = 0;
    for (int f = 0; f < 6; f++)
        for (int c = 0; c < 6; c++, v++)
            for (int k = 0; k < 3; k++) {
                out[v][k] = 0.5f * (faces[f][0][k] + corner[c][0] * faces[f][1][k] + corner[c][1] * faces[f][2][k]);
                out[v][3 + k] = faces[f][0][k];
            }
}

/* ---------------- memory ---------------- */

static VkPhysicalDeviceMemoryProperties memprops;

static int mem_type(uint32_t bits, VkMemoryPropertyFlags want) {
    for (uint32_t i = 0; i < memprops.memoryTypeCount; i++)
        if ((bits & (1u << i)) && (memprops.memoryTypes[i].propertyFlags & want) == want) return (int)i;
    return -1;
}

static VkResult make_buffer(VkDevice dev, VkDeviceSize size, VkBufferUsageFlags usage, VkMemoryPropertyFlags props,
                            VkBuffer *buf, VkDeviceMemory *mem) {
    VkBufferCreateInfo bci = { .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = size, .usage = usage,
                               .sharingMode = VK_SHARING_MODE_EXCLUSIVE };
    VkResult r = vkCreateBuffer(dev, &bci, NULL, buf);
    if (r < 0) return r;
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(dev, *buf, &req);
    int t = mem_type(req.memoryTypeBits, props);
    if (t < 0) { say("no memory type with flags %#x for buffer", props); return VK_ERROR_OUT_OF_DEVICE_MEMORY; }
    VkMemoryAllocateInfo mai = { .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = req.size, .memoryTypeIndex = t };
    r = vkAllocateMemory(dev, &mai, NULL, mem);
    if (r < 0) return r;
    return vkBindBufferMemory(dev, *buf, *mem, 0);
}

static VkResult make_image(VkDevice dev, VkExtent2D ext, VkFormat fmt, VkImageUsageFlags usage, VkImageAspectFlags aspect,
                           VkImage *img, VkDeviceMemory *mem, VkImageView *view) {
    VkImageCreateInfo ici = { .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, .imageType = VK_IMAGE_TYPE_2D, .format = fmt,
        .extent = { ext.width, ext.height, 1 }, .mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_OPTIMAL, .usage = usage, .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED };
    VkResult r = vkCreateImage(dev, &ici, NULL, img);
    if (r < 0) return r;
    VkMemoryRequirements req;
    vkGetImageMemoryRequirements(dev, *img, &req);
    int t = mem_type(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (t < 0) return VK_ERROR_OUT_OF_DEVICE_MEMORY;
    VkMemoryAllocateInfo mai = { .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = req.size, .memoryTypeIndex = t };
    if ((r = vkAllocateMemory(dev, &mai, NULL, mem)) < 0) return r;
    if ((r = vkBindImageMemory(dev, *img, *mem, 0)) < 0) return r;
    VkImageViewCreateInfo vci = { .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = *img,
        .viewType = VK_IMAGE_VIEW_TYPE_2D, .format = fmt, .subresourceRange = { aspect, 0, 1, 0, 1 } };
    return vkCreateImageView(dev, &vci, NULL, view);
}

/* ---------------- display setup (as in vkdisplay) ---------------- */

/* Pick the first GPU with a connected display, its largest mode (or WxH) and a free
 * plane, and make a display-plane surface. */
static int open_display(VkInstance inst, unsigned want_w, unsigned want_h, VkPhysicalDevice *gpu_out,
                        VkSurfaceKHR *surf, VkExtent2D *ext_out) {
    uint32_t ngpu = 0;
    CHECK(vkEnumeratePhysicalDevices(inst, &ngpu, NULL));
    VkPhysicalDevice gpus[8];
    if (ngpu > 8) ngpu = 8;
    CHECK(vkEnumeratePhysicalDevices(inst, &ngpu, gpus));
    VkPhysicalDevice gpu = VK_NULL_HANDLE;
    VkDisplayPropertiesKHR disps[16];
    uint32_t ndisp = 0;
    for (uint32_t i = 0; i < ngpu && gpu == VK_NULL_HANDLE; i++) {
        uint32_t n = 0;
        if (vkGetPhysicalDeviceDisplayPropertiesKHR(gpus[i], &n, NULL) >= 0 && n > 0) {
            gpu = gpus[i];
            ndisp = n > 16 ? 16 : n;
            CHECK(vkGetPhysicalDeviceDisplayPropertiesKHR(gpu, &ndisp, disps));
        }
    }
    if (gpu == VK_NULL_HANDLE) { say("FAIL no GPU reports a connected display"); return 1; }

    VkDisplayKHR disp = VK_NULL_HANDLE;
    VkDisplayModeKHR mode = VK_NULL_HANDLE;
    VkExtent2D ext = { 0, 0 };
    uint32_t refresh = 0;
    for (uint32_t d = 0; d < ndisp; d++) {
        uint32_t nm = 0;
        CHECK(vkGetDisplayModePropertiesKHR(gpu, disps[d].display, &nm, NULL));
        VkDisplayModePropertiesKHR *modes = calloc(nm ? nm : 1, sizeof *modes);
        CHECK(vkGetDisplayModePropertiesKHR(gpu, disps[d].display, &nm, modes));
        for (uint32_t m = 0; m < nm; m++) {
            VkDisplayModeParametersKHR *pr = &modes[m].parameters;
            if (disp != VK_NULL_HANDLE && disp != disps[d].display) continue;
            int fits = want_w ? (pr->visibleRegion.width == want_w && pr->visibleRegion.height == want_h) : 1;
            uint64_t area = (uint64_t)pr->visibleRegion.width * pr->visibleRegion.height, best = (uint64_t)ext.width * ext.height;
            if (fits && (area > best || (area == best && pr->refreshRate > refresh))) {
                disp = disps[d].display; mode = modes[m].displayMode; ext = pr->visibleRegion; refresh = pr->refreshRate;
            }
        }
        free(modes);
    }
    if (mode == VK_NULL_HANDLE) { say("FAIL no display mode%s", want_w ? " of that size" : ""); return 1; }
    say("display \"%s\", %ux%u @ %u.%03u Hz", disps[0].displayName ? disps[0].displayName : "?",
        ext.width, ext.height, refresh / 1000, refresh % 1000);

    uint32_t nplane = 0;
    CHECK(vkGetPhysicalDeviceDisplayPlanePropertiesKHR(gpu, &nplane, NULL));
    VkDisplayPlanePropertiesKHR *planes = calloc(nplane ? nplane : 1, sizeof *planes);
    CHECK(vkGetPhysicalDeviceDisplayPlanePropertiesKHR(gpu, &nplane, planes));
    int plane = -1;
    VkDisplayPlaneAlphaFlagBitsKHR alpha = VK_DISPLAY_PLANE_ALPHA_OPAQUE_BIT_KHR;
    for (uint32_t i = 0; i < nplane && plane < 0; i++) {
        uint32_t ns = 0;
        CHECK(vkGetDisplayPlaneSupportedDisplaysKHR(gpu, i, &ns, NULL));
        VkDisplayKHR sup[16];
        if (ns > 16) ns = 16;
        CHECK(vkGetDisplayPlaneSupportedDisplaysKHR(gpu, i, &ns, sup));
        int ok = 0;
        for (uint32_t s = 0; s < ns; s++) ok |= sup[s] == disp;
        if (!ok || (planes[i].currentDisplay != VK_NULL_HANDLE && planes[i].currentDisplay != disp)) continue;
        VkDisplayPlaneCapabilitiesKHR caps;
        CHECK(vkGetDisplayPlaneCapabilitiesKHR(gpu, mode, i, &caps));
        plane = i;
        static const VkDisplayPlaneAlphaFlagBitsKHR pref[] = { VK_DISPLAY_PLANE_ALPHA_OPAQUE_BIT_KHR,
            VK_DISPLAY_PLANE_ALPHA_GLOBAL_BIT_KHR, VK_DISPLAY_PLANE_ALPHA_PER_PIXEL_BIT_KHR,
            VK_DISPLAY_PLANE_ALPHA_PER_PIXEL_PREMULTIPLIED_BIT_KHR };
        for (unsigned a = 0; a < 4; a++) if (caps.supportedAlpha & pref[a]) { alpha = pref[a]; break; }
    }
    if (plane < 0) { free(planes); say("FAIL no free plane can show the display"); return 1; }
    VkDisplaySurfaceCreateInfoKHR sci = { .sType = VK_STRUCTURE_TYPE_DISPLAY_SURFACE_CREATE_INFO_KHR,
        .displayMode = mode, .planeIndex = plane, .planeStackIndex = planes[plane].currentStackIndex,
        .transform = VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR, .globalAlpha = 1.0f, .alphaMode = alpha, .imageExtent = ext };
    free(planes);
    CHECK(vkCreateDisplayPlaneSurfaceKHR(inst, &sci, NULL, surf));
    *gpu_out = gpu;
    *ext_out = ext;
    return 0;
}

/* Offscreen: the first discrete GPU, else the first one. */
static int pick_gpu(VkInstance inst, VkPhysicalDevice *gpu) {
    uint32_t ngpu = 0;
    CHECK(vkEnumeratePhysicalDevices(inst, &ngpu, NULL));
    VkPhysicalDevice gpus[8];
    if (ngpu > 8) ngpu = 8;
    CHECK(vkEnumeratePhysicalDevices(inst, &ngpu, gpus));
    if (ngpu == 0) { say("FAIL no Vulkan physical devices"); return 1; }
    *gpu = gpus[0];
    for (uint32_t i = 0; i < ngpu; i++) {
        VkPhysicalDeviceProperties p;
        vkGetPhysicalDeviceProperties(gpus[i], &p);
        if (p.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU) { *gpu = gpus[i]; break; }
    }
    return 0;
}

static int write_ppm(const char *path, const uint8_t *px, VkExtent2D ext, int bgra) {
    FILE *f = fopen(path, "wb");
    if (!f) { say("FAIL cannot write %s", path); return 1; }
    fprintf(f, "P6\n%u %u\n255\n", ext.width, ext.height);
    uint8_t *row = malloc(ext.width * 3);
    for (uint32_t y = 0; y < ext.height; y++) {
        const uint8_t *s = px + (size_t)y * ext.width * 4;
        for (uint32_t x = 0; x < ext.width; x++) {
            row[x * 3 + 0] = s[x * 4 + (bgra ? 2 : 0)];
            row[x * 3 + 1] = s[x * 4 + 1];
            row[x * 3 + 2] = s[x * 4 + (bgra ? 0 : 2)];
        }
        fwrite(row, 1, ext.width * 3, f);
    }
    free(row);
    return fclose(f) == 0 ? 0 : 1;
}

int main(int argc, char **argv) {
    const char *offscreen = NULL;
    double seconds = 20.0, at_time = 3.0;
    unsigned want_w = 0, want_h = 0;
    if (argc > 1 && strcmp(argv[1], "--offscreen") == 0) {
        if (argc < 3) { fprintf(stderr, "usage: vkscene --offscreen FILE.ppm [WxH] [T]\n"); return 2; }
        offscreen = argv[2];
        want_w = 1920; want_h = 1080;
        if (argc > 3 && sscanf(argv[3], "%ux%u", &want_w, &want_h) != 2) { fprintf(stderr, "bad size %s\n", argv[3]); return 2; }
        if (argc > 4) at_time = atof(argv[4]);
    } else {
        if (argc > 1) seconds = atof(argv[1]);
        if (argc > 2 && sscanf(argv[2], "%ux%u", &want_w, &want_h) != 2) { fprintf(stderr, "usage: vkscene [SECONDS] [WxH]\n"); return 2; }
        if (seconds <= 0) seconds = 20.0;
    }
    kmsg = open("/dev/kmsg", O_WRONLY | O_CLOEXEC);

    /* ---- instance, GPU, surface ---- */
    const char *iext[] = { VK_KHR_SURFACE_EXTENSION_NAME, VK_KHR_DISPLAY_EXTENSION_NAME };
    VkApplicationInfo app = { .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .pApplicationName = "vkscene",
                              .apiVersion = VK_API_VERSION_1_1 };
    VkInstanceCreateInfo ici = { .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app,
                                 .enabledExtensionCount = offscreen ? 0 : 2, .ppEnabledExtensionNames = iext };
    VkInstance inst;
    double t0 = now_s();
    CHECK(vkCreateInstance(&ici, NULL, &inst));
    say("instance created (%.0f ms)", (now_s() - t0) * 1e3);

    VkPhysicalDevice gpu;
    VkSurfaceKHR surf = VK_NULL_HANDLE;
    VkExtent2D ext = { want_w, want_h };
    if (offscreen ? pick_gpu(inst, &gpu) : open_display(inst, want_w, want_h, &gpu, &surf, &ext)) return 1;
    VkPhysicalDeviceProperties gp;
    vkGetPhysicalDeviceProperties(gpu, &gp);
    vkGetPhysicalDeviceMemoryProperties(gpu, &memprops);
    say("GPU: %s, %ux%u%s", gp.deviceName, ext.width, ext.height, offscreen ? " offscreen" : "");

    /* ---- device ---- */
    uint32_t nq = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu, &nq, NULL);
    VkQueueFamilyProperties qf[16];
    if (nq > 16) nq = 16;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu, &nq, qf);
    int fam = -1;
    for (uint32_t i = 0; i < nq && fam < 0; i++) {
        VkBool32 pres = VK_TRUE;
        if (!offscreen) CHECK(vkGetPhysicalDeviceSurfaceSupportKHR(gpu, i, surf, &pres));
        if (pres && (qf[i].queueFlags & VK_QUEUE_GRAPHICS_BIT)) fam = i;
    }
    if (fam < 0) { say("FAIL no graphics queue family%s", offscreen ? "" : " can present to the display"); return 1; }
    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci = { .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = fam,
                                    .queueCount = 1, .pQueuePriorities = &prio };
    const char *dext[] = { VK_KHR_SWAPCHAIN_EXTENSION_NAME };
    VkDeviceCreateInfo dci = { .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &qci, .enabledExtensionCount = offscreen ? 0 : 1, .ppEnabledExtensionNames = dext };
    VkDevice dev;
    t0 = now_s();
    CHECK(vkCreateDevice(gpu, &dci, NULL, &dev));
    say("device created (%.0f ms)", (now_s() - t0) * 1e3);
    VkQueue q;
    vkGetDeviceQueue(dev, fam, 0, &q);

    /* ---- colour targets: the swapchain's images, or one image to read back ---- */
    VkFormat cfmt = VK_FORMAT_B8G8R8A8_UNORM;
    VkSwapchainKHR swap = VK_NULL_HANDLE;
    VkImage imgs[MAX_IMAGES];
    VkDeviceMemory offmem = VK_NULL_HANDLE;
    VkImageView views[MAX_IMAGES];
    uint32_t nimg = 1;
    if (offscreen) {
        CHECK(make_image(dev, ext, cfmt, VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
                         VK_IMAGE_ASPECT_COLOR_BIT, &imgs[0], &offmem, &views[0]));
    } else {
        VkSurfaceCapabilitiesKHR sc;
        CHECK(vkGetPhysicalDeviceSurfaceCapabilitiesKHR(gpu, surf, &sc));
        uint32_t nf = 0;
        CHECK(vkGetPhysicalDeviceSurfaceFormatsKHR(gpu, surf, &nf, NULL));
        VkSurfaceFormatKHR fmts[32];
        if (nf > 32) nf = 32;
        CHECK(vkGetPhysicalDeviceSurfaceFormatsKHR(gpu, surf, &nf, fmts));
        if (nf == 0) { say("FAIL surface has no formats"); return 1; }
        VkSurfaceFormatKHR fmt = fmts[0];
        for (uint32_t i = 0; i < nf; i++)
            if (fmts[i].format == VK_FORMAT_B8G8R8A8_UNORM || fmts[i].format == VK_FORMAT_R8G8B8A8_UNORM) { fmt = fmts[i]; break; }
        cfmt = fmt.format;
        nimg = sc.minImageCount + 1;
        if (sc.maxImageCount && nimg > sc.maxImageCount) nimg = sc.maxImageCount;
        if (nimg > MAX_IMAGES) nimg = MAX_IMAGES;
        if (sc.currentExtent.width != 0xFFFFFFFF) ext = sc.currentExtent;
        VkSwapchainCreateInfoKHR swci = { .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR, .surface = surf,
            .minImageCount = nimg, .imageFormat = fmt.format, .imageColorSpace = fmt.colorSpace, .imageExtent = ext,
            .imageArrayLayers = 1, .imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT,
            .imageSharingMode = VK_SHARING_MODE_EXCLUSIVE, .preTransform = VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR,
            .compositeAlpha = (sc.supportedCompositeAlpha & VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR)
                              ? VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR : VK_COMPOSITE_ALPHA_INHERIT_BIT_KHR,
            .presentMode = VK_PRESENT_MODE_FIFO_KHR, .clipped = VK_TRUE };
        t0 = now_s();
        CHECK(vkCreateSwapchainKHR(dev, &swci, NULL, &swap));
        CHECK(vkGetSwapchainImagesKHR(dev, swap, &nimg, NULL));
        if (nimg > MAX_IMAGES) { say("FAIL swapchain has %u images", nimg); return 1; }
        CHECK(vkGetSwapchainImagesKHR(dev, swap, &nimg, imgs));
        for (uint32_t i = 0; i < nimg; i++) {
            VkImageViewCreateInfo vci = { .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = imgs[i],
                .viewType = VK_IMAGE_VIEW_TYPE_2D, .format = cfmt, .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
            CHECK(vkCreateImageView(dev, &vci, NULL, &views[i]));
        }
        say("swapchain: %u images, format %d (%.0f ms)", nimg, cfmt, (now_s() - t0) * 1e3);
    }

    /* ---- depth buffer ---- */
    VkFormat dfmt = VK_FORMAT_UNDEFINED;
    static const VkFormat dcands[] = { VK_FORMAT_D32_SFLOAT, VK_FORMAT_D32_SFLOAT_S8_UINT, VK_FORMAT_D24_UNORM_S8_UINT };
    for (unsigned i = 0; i < 3 && dfmt == VK_FORMAT_UNDEFINED; i++) {
        VkFormatProperties fp;
        vkGetPhysicalDeviceFormatProperties(gpu, dcands[i], &fp);
        if (fp.optimalTilingFeatures & VK_FORMAT_FEATURE_DEPTH_STENCIL_ATTACHMENT_BIT) dfmt = dcands[i];
    }
    if (dfmt == VK_FORMAT_UNDEFINED) { say("FAIL no depth format"); return 1; }
    VkImage depth;
    VkDeviceMemory depthmem;
    VkImageView depthview;
    CHECK(make_image(dev, ext, dfmt, VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT, VK_IMAGE_ASPECT_DEPTH_BIT,
                     &depth, &depthmem, &depthview));

    /* ---- render pass: clear colour + depth, draw, then present (or copy out) ---- */
    VkAttachmentDescription atts[2] = {
        { .format = cfmt, .samples = VK_SAMPLE_COUNT_1_BIT, .loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR,
          .storeOp = VK_ATTACHMENT_STORE_OP_STORE, .stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE,
          .stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE, .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
          .finalLayout = offscreen ? VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL : VK_IMAGE_LAYOUT_PRESENT_SRC_KHR },
        { .format = dfmt, .samples = VK_SAMPLE_COUNT_1_BIT, .loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR,
          .storeOp = VK_ATTACHMENT_STORE_OP_DONT_CARE, .stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE,
          .stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE, .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
          .finalLayout = VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL },
    };
    VkAttachmentReference cref = { 0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL };
    VkAttachmentReference dref = { 1, VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL };
    VkSubpassDescription sub = { .pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS, .colorAttachmentCount = 1,
                                 .pColorAttachments = &cref, .pDepthStencilAttachment = &dref };
    VkSubpassDependency deps[2] = {
        /* The previous frame's colour and depth writes (frames share the depth buffer). */
        { .srcSubpass = VK_SUBPASS_EXTERNAL, .dstSubpass = 0,
          .srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT | VK_PIPELINE_STAGE_LATE_FRAGMENT_TESTS_BIT,
          .srcAccessMask = VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT,
          .dstStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT | VK_PIPELINE_STAGE_EARLY_FRAGMENT_TESTS_BIT,
          .dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT | VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT },
        /* Offscreen: the copy out reads what was drawn. */
        { .srcSubpass = 0, .dstSubpass = VK_SUBPASS_EXTERNAL,
          .srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, .srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
          .dstStageMask = VK_PIPELINE_STAGE_TRANSFER_BIT, .dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT },
    };
    VkRenderPassCreateInfo rpci = { .sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO, .attachmentCount = 2, .pAttachments = atts,
        .subpassCount = 1, .pSubpasses = &sub, .dependencyCount = offscreen ? 2 : 1, .pDependencies = deps };
    VkRenderPass rp;
    CHECK(vkCreateRenderPass(dev, &rpci, NULL, &rp));
    VkFramebuffer fbs[MAX_IMAGES];
    for (uint32_t i = 0; i < nimg; i++) {
        VkImageView fv[2] = { views[i], depthview };
        VkFramebufferCreateInfo fci = { .sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO, .renderPass = rp,
            .attachmentCount = 2, .pAttachments = fv, .width = ext.width, .height = ext.height, .layers = 1 };
        CHECK(vkCreateFramebuffer(dev, &fci, NULL, &fbs[i]));
    }

    /* ---- command pool ---- */
    VkCommandPoolCreateInfo cpci = { .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, .queueFamilyIndex = fam };
    VkCommandPool pool;
    CHECK(vkCreateCommandPool(dev, &cpci, NULL, &pool));
    VkCommandBuffer cbs[IN_FLIGHT];
    VkCommandBufferAllocateInfo cbai = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = pool,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = IN_FLIGHT };
    CHECK(vkAllocateCommandBuffers(dev, &cbai, cbs));
    VkCommandBufferBeginInfo once = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                                      .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT };

    /* ---- vertex buffer: staging (host-visible) -> device-local ---- */
    float cube[36][6];
    make_cube(cube);
    t0 = now_s();
    VkBuffer stage, vbuf;
    VkDeviceMemory stagemem, vmem;
    CHECK(make_buffer(dev, sizeof cube, VK_BUFFER_USAGE_TRANSFER_SRC_BIT,
                      VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT, &stage, &stagemem));
    void *p;
    CHECK(vkMapMemory(dev, stagemem, 0, sizeof cube, 0, &p));
    memcpy(p, cube, sizeof cube);
    vkUnmapMemory(dev, stagemem);
    CHECK(make_buffer(dev, sizeof cube, VK_BUFFER_USAGE_TRANSFER_DST_BIT | VK_BUFFER_USAGE_VERTEX_BUFFER_BIT,
                      VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT, &vbuf, &vmem));
    CHECK(vkBeginCommandBuffer(cbs[0], &once));
    vkCmdCopyBuffer(cbs[0], stage, vbuf, 1, &(VkBufferCopy){ 0, 0, sizeof cube });
    CHECK(vkEndCommandBuffer(cbs[0]));
    CHECK(vkQueueSubmit(q, 1, &(VkSubmitInfo){ .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1,
                                               .pCommandBuffers = &cbs[0] }, VK_NULL_HANDLE));
    CHECK(vkQueueWaitIdle(q));
    vkDestroyBuffer(dev, stage, NULL);
    vkFreeMemory(dev, stagemem, NULL);
    say("vertex buffer uploaded to device-local memory (%.0f ms)", (now_s() - t0) * 1e3);

    /* ---- uniform buffers + descriptors, one per frame in flight ---- */
    VkBuffer ubufs[IN_FLIGHT];
    VkDeviceMemory umems[IN_FLIGHT];
    struct scene_ubo *umaps[IN_FLIGHT];
    for (int i = 0; i < IN_FLIGHT; i++) {
        CHECK(make_buffer(dev, sizeof(struct scene_ubo), VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT,
                          VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT, &ubufs[i], &umems[i]));
        CHECK(vkMapMemory(dev, umems[i], 0, sizeof(struct scene_ubo), 0, (void **)&umaps[i]));
    }
    VkDescriptorSetLayoutBinding bind = { 0, VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, 1,
                                          VK_SHADER_STAGE_VERTEX_BIT | VK_SHADER_STAGE_FRAGMENT_BIT, NULL };
    VkDescriptorSetLayoutCreateInfo dslci = { .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
                                              .bindingCount = 1, .pBindings = &bind };
    VkDescriptorSetLayout dsl;
    CHECK(vkCreateDescriptorSetLayout(dev, &dslci, NULL, &dsl));
    VkDescriptorPoolSize psize = { VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, IN_FLIGHT };
    VkDescriptorPoolCreateInfo dpci = { .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, .maxSets = IN_FLIGHT,
                                        .poolSizeCount = 1, .pPoolSizes = &psize };
    VkDescriptorPool dpool;
    CHECK(vkCreateDescriptorPool(dev, &dpci, NULL, &dpool));
    VkDescriptorSetLayout layouts[IN_FLIGHT];
    for (int i = 0; i < IN_FLIGHT; i++) layouts[i] = dsl;
    VkDescriptorSetAllocateInfo dsai = { .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO, .descriptorPool = dpool,
                                         .descriptorSetCount = IN_FLIGHT, .pSetLayouts = layouts };
    VkDescriptorSet sets[IN_FLIGHT];
    CHECK(vkAllocateDescriptorSets(dev, &dsai, sets));
    for (int i = 0; i < IN_FLIGHT; i++) {
        VkDescriptorBufferInfo dbi = { ubufs[i], 0, sizeof(struct scene_ubo) };
        VkWriteDescriptorSet w = { .sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = sets[i], .dstBinding = 0,
            .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, .pBufferInfo = &dbi };
        vkUpdateDescriptorSets(dev, 1, &w, 0, NULL);
    }

    /* ---- pipeline: here the driver compiles the SPIR-V for the GPU ---- */
    VkShaderModule vs, fs;
    CHECK(vkCreateShaderModule(dev, &(VkShaderModuleCreateInfo){ .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
        .codeSize = sizeof scene_vert, .pCode = scene_vert }, NULL, &vs));
    CHECK(vkCreateShaderModule(dev, &(VkShaderModuleCreateInfo){ .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
        .codeSize = sizeof scene_frag, .pCode = scene_frag }, NULL, &fs));
    VkPipelineLayoutCreateInfo plci = { .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, .setLayoutCount = 1, .pSetLayouts = &dsl };
    VkPipelineLayout pl;
    CHECK(vkCreatePipelineLayout(dev, &plci, NULL, &pl));
    VkPipelineShaderStageCreateInfo stages[2] = {
        { .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_VERTEX_BIT, .module = vs, .pName = "main" },
        { .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_FRAGMENT_BIT, .module = fs, .pName = "main" },
    };
    VkVertexInputBindingDescription vbind = { 0, 6 * sizeof(float), VK_VERTEX_INPUT_RATE_VERTEX };
    VkVertexInputAttributeDescription vattr[2] = { { 0, 0, VK_FORMAT_R32G32B32_SFLOAT, 0 },
                                                   { 1, 0, VK_FORMAT_R32G32B32_SFLOAT, 3 * sizeof(float) } };
    VkPipelineVertexInputStateCreateInfo vin = { .sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
        .vertexBindingDescriptionCount = 1, .pVertexBindingDescriptions = &vbind,
        .vertexAttributeDescriptionCount = 2, .pVertexAttributeDescriptions = vattr };
    VkPipelineInputAssemblyStateCreateInfo ia = { .sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
                                                  .topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST };
    VkPipelineViewportStateCreateInfo vp = { .sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
                                             .viewportCount = 1, .scissorCount = 1 };
    VkPipelineRasterizationStateCreateInfo rs = { .sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
        .polygonMode = VK_POLYGON_MODE_FILL, .cullMode = VK_CULL_MODE_NONE, .frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE,
        .lineWidth = 1.0f };
    VkPipelineMultisampleStateCreateInfo ms = { .sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
                                                .rasterizationSamples = VK_SAMPLE_COUNT_1_BIT };
    VkPipelineDepthStencilStateCreateInfo ds = { .sType = VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO,
        .depthTestEnable = VK_TRUE, .depthWriteEnable = VK_TRUE, .depthCompareOp = VK_COMPARE_OP_LESS };
    VkPipelineColorBlendAttachmentState cba = { .colorWriteMask = 0xF };
    VkPipelineColorBlendStateCreateInfo cb = { .sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
                                               .attachmentCount = 1, .pAttachments = &cba };
    VkDynamicState dyn[2] = { VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR };
    VkPipelineDynamicStateCreateInfo dy = { .sType = VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO,
                                            .dynamicStateCount = 2, .pDynamicStates = dyn };
    VkGraphicsPipelineCreateInfo gpci = { .sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO, .stageCount = 2,
        .pStages = stages, .pVertexInputState = &vin, .pInputAssemblyState = &ia, .pViewportState = &vp,
        .pRasterizationState = &rs, .pMultisampleState = &ms, .pDepthStencilState = &ds, .pColorBlendState = &cb,
        .pDynamicState = &dy, .layout = pl, .renderPass = rp, .subpass = 0 };
    VkPipeline pipe;
    t0 = now_s();
    CHECK(vkCreateGraphicsPipelines(dev, VK_NULL_HANDLE, 1, &gpci, NULL, &pipe));
    say("graphics pipeline created: shaders compiled (%.0f ms)", (now_s() - t0) * 1e3);

    /* ---- sync ---- */
    VkSemaphore acquired[IN_FLIGHT], rendered[MAX_IMAGES];
    VkFence fences[IN_FLIGHT];
    VkSemaphoreCreateInfo semci = { .sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO };
    VkFenceCreateInfo fnci = { .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO, .flags = VK_FENCE_CREATE_SIGNALED_BIT };
    for (int i = 0; i < IN_FLIGHT; i++) {
        CHECK(vkCreateSemaphore(dev, &semci, NULL, &acquired[i]));
        CHECK(vkCreateFence(dev, &fnci, NULL, &fences[i]));
    }
    for (uint32_t i = 0; i < nimg; i++) CHECK(vkCreateSemaphore(dev, &semci, NULL, &rendered[i]));

    VkClearValue clears[2] = { { .color.float32 = { 0.015f, 0.02f, 0.045f, 1.0f } }, { .depthStencil = { 1.0f, 0 } } };
    VkViewport viewport = { 0, 0, (float)ext.width, (float)ext.height, 0.0f, 1.0f };
    VkRect2D scissor = { { 0, 0 }, ext };

    /* ---- offscreen: one frame, read it back, write the image ---- */
    if (offscreen) {
        VkDeviceSize bytes = (VkDeviceSize)ext.width * ext.height * 4;
        VkBuffer rb;
        VkDeviceMemory rbmem;
        CHECK(make_buffer(dev, bytes, VK_BUFFER_USAGE_TRANSFER_DST_BIT,
                          VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT, &rb, &rbmem));
        scene_at(umaps[0], at_time, ext);
        VkCommandBuffer c = cbs[0];
        CHECK(vkResetCommandBuffer(c, 0));
        CHECK(vkBeginCommandBuffer(c, &once));
        VkRenderPassBeginInfo rbi = { .sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO, .renderPass = rp,
            .framebuffer = fbs[0], .renderArea = { { 0, 0 }, ext }, .clearValueCount = 2, .pClearValues = clears };
        vkCmdBeginRenderPass(c, &rbi, VK_SUBPASS_CONTENTS_INLINE);
        vkCmdBindPipeline(c, VK_PIPELINE_BIND_POINT_GRAPHICS, pipe);
        vkCmdSetViewport(c, 0, 1, &viewport);
        vkCmdSetScissor(c, 0, 1, &scissor);
        vkCmdBindDescriptorSets(c, VK_PIPELINE_BIND_POINT_GRAPHICS, pl, 0, 1, &sets[0], 0, NULL);
        VkDeviceSize zero = 0;
        vkCmdBindVertexBuffers(c, 0, 1, &vbuf, &zero);
        vkCmdDraw(c, 36, GRID * GRID, 0, 0);
        vkCmdEndRenderPass(c);
        VkBufferImageCopy bic = { .imageSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 },
                                  .imageExtent = { ext.width, ext.height, 1 } };
        vkCmdCopyImageToBuffer(c, imgs[0], VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, rb, 1, &bic);
        VkBufferMemoryBarrier hb = { .sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER, .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
            .dstAccessMask = VK_ACCESS_HOST_READ_BIT, .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .buffer = rb, .size = VK_WHOLE_SIZE };
        vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_HOST_BIT, 0, 0, NULL, 1, &hb, 0, NULL);
        CHECK(vkEndCommandBuffer(c));
        CHECK(vkResetFences(dev, 1, &fences[0]));
        t0 = now_s();
        CHECK(vkQueueSubmit(q, 1, &(VkSubmitInfo){ .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1,
                                                   .pCommandBuffers = &c }, fences[0]));
        CHECK(vkWaitForFences(dev, 1, &fences[0], VK_TRUE, 5000000000ull));
        say("frame at t=%.2f drawn and read back (%.1f ms)", at_time, (now_s() - t0) * 1e3);
        CHECK(vkMapMemory(dev, rbmem, 0, bytes, 0, &p));
        int bad = write_ppm(offscreen, p, ext, cfmt == VK_FORMAT_B8G8R8A8_UNORM);
        vkUnmapMemory(dev, rbmem);
        CHECK(vkDeviceWaitIdle(dev));
        vkDestroyBuffer(dev, rb, NULL);
        vkFreeMemory(dev, rbmem, NULL);
        if (bad) return 1;
        say("wrote %s", offscreen);
    }

    /* ---- on the display: frames for SECONDS ---- */
    unsigned frames = 0, suboptimal = 0;
    int fail = 0;
    if (!offscreen) {
        say("drawing %d cubes for %.0f s", GRID * GRID, seconds);
        double start = now_s(), last_report = start, worst = 0, prev = start;
        for (;;) {
            double t = now_s() - start;
            if (t >= seconds) break;
            int f = frames % IN_FLIGHT;
            CHECK(vkWaitForFences(dev, 1, &fences[f], VK_TRUE, 2000000000ull));
            uint32_t idx;
            VkResult r = vkAcquireNextImageKHR(dev, swap, 2000000000ull, acquired[f], VK_NULL_HANDLE, &idx);
            if (r == VK_SUBOPTIMAL_KHR) suboptimal++;
            else if (r != VK_SUCCESS) { say("FAIL vkAcquireNextImageKHR: %s (%d) at frame %u", vkr(r), r, frames); fail = 1; break; }
            CHECK(vkResetFences(dev, 1, &fences[f]));
            scene_at(umaps[f], t, ext);

            VkCommandBuffer c = cbs[f];
            CHECK(vkResetCommandBuffer(c, 0));
            CHECK(vkBeginCommandBuffer(c, &once));
            VkRenderPassBeginInfo rbi = { .sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO, .renderPass = rp,
                .framebuffer = fbs[idx], .renderArea = { { 0, 0 }, ext }, .clearValueCount = 2, .pClearValues = clears };
            vkCmdBeginRenderPass(c, &rbi, VK_SUBPASS_CONTENTS_INLINE);
            vkCmdBindPipeline(c, VK_PIPELINE_BIND_POINT_GRAPHICS, pipe);
            vkCmdSetViewport(c, 0, 1, &viewport);
            vkCmdSetScissor(c, 0, 1, &scissor);
            vkCmdBindDescriptorSets(c, VK_PIPELINE_BIND_POINT_GRAPHICS, pl, 0, 1, &sets[f], 0, NULL);
            VkDeviceSize zero = 0;
            vkCmdBindVertexBuffers(c, 0, 1, &vbuf, &zero);
            vkCmdDraw(c, 36, GRID * GRID, 0, 0);
            vkCmdEndRenderPass(c);
            CHECK(vkEndCommandBuffer(c));

            VkPipelineStageFlags ws = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
            VkSubmitInfo si = { .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .waitSemaphoreCount = 1, .pWaitSemaphores = &acquired[f],
                .pWaitDstStageMask = &ws, .commandBufferCount = 1, .pCommandBuffers = &c,
                .signalSemaphoreCount = 1, .pSignalSemaphores = &rendered[idx] };
            CHECK(vkQueueSubmit(q, 1, &si, fences[f]));
            VkPresentInfoKHR pi = { .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .waitSemaphoreCount = 1,
                .pWaitSemaphores = &rendered[idx], .swapchainCount = 1, .pSwapchains = &swap, .pImageIndices = &idx };
            r = vkQueuePresentKHR(q, &pi);
            if (r == VK_SUBOPTIMAL_KHR) suboptimal++;
            else if (r != VK_SUCCESS) { say("FAIL vkQueuePresentKHR: %s (%d) at frame %u", vkr(r), r, frames); fail = 1; break; }
            frames++;
            double n = now_s();
            if (frames > 1 && n - prev > worst) worst = n - prev;
            prev = n;
            if (frames == 1) say("first frame presented (%.0f ms)", (n - start) * 1e3);
            if (n - last_report >= 2.0) { say("%u frames, %.1f fps", frames, frames / (n - start)); last_report = n; }
        }
        double el = now_s() - start;
        say("%u frames in %.2f s = %.1f fps, slowest frame %.1f ms%s", frames, el, el > 0 ? frames / el : 0.0,
            worst * 1e3, suboptimal ? " (some suboptimal)" : "");
    }

    /* ---- tear down ---- */
    VkResult idle = vkDeviceWaitIdle(dev);
    if (idle != VK_SUCCESS) { say("FAIL vkDeviceWaitIdle: %s (%d)", vkr(idle), idle); fail = 1; }
    for (uint32_t i = 0; i < nimg; i++) vkDestroySemaphore(dev, rendered[i], NULL);
    for (int i = 0; i < IN_FLIGHT; i++) { vkDestroySemaphore(dev, acquired[i], NULL); vkDestroyFence(dev, fences[i], NULL); }
    vkDestroyPipeline(dev, pipe, NULL);
    vkDestroyPipelineLayout(dev, pl, NULL);
    vkDestroyShaderModule(dev, vs, NULL);
    vkDestroyShaderModule(dev, fs, NULL);
    vkDestroyDescriptorPool(dev, dpool, NULL);
    vkDestroyDescriptorSetLayout(dev, dsl, NULL);
    for (int i = 0; i < IN_FLIGHT; i++) { vkDestroyBuffer(dev, ubufs[i], NULL); vkFreeMemory(dev, umems[i], NULL); }
    vkDestroyBuffer(dev, vbuf, NULL);
    vkFreeMemory(dev, vmem, NULL);
    vkDestroyCommandPool(dev, pool, NULL);
    for (uint32_t i = 0; i < nimg; i++) { vkDestroyFramebuffer(dev, fbs[i], NULL); vkDestroyImageView(dev, views[i], NULL); }
    vkDestroyRenderPass(dev, rp, NULL);
    vkDestroyImageView(dev, depthview, NULL);
    vkDestroyImage(dev, depth, NULL);
    vkFreeMemory(dev, depthmem, NULL);
    if (offscreen) { vkDestroyImage(dev, imgs[0], NULL); vkFreeMemory(dev, offmem, NULL); }
    else vkDestroySwapchainKHR(dev, swap, NULL);
    vkDestroyDevice(dev, NULL);
    if (surf != VK_NULL_HANDLE) vkDestroySurfaceKHR(inst, surf, NULL);
    vkDestroyInstance(inst, NULL);
    if (fail || (!offscreen && frames == 0)) { say("FAIL"); return 1; }
    say("ok");
    return 0;
}
