/* vkdisplay: Vulkan straight to a monitor through VK_KHR_display (no window system).
 *
 *   vkdisplay [SECONDS] [WxH]
 *   vkdisplay --list          only list GPUs, displays, modes and planes
 *
 * Lists every display, mode and plane the driver reports, picks a display, its largest
 * mode (or WxH) and a plane that can show it, makes a display-plane surface and a
 * swapchain, and for SECONDS (default 10) presents frames: a background that cycles
 * through colours with a white bar sweeping across it, both drawn by clearing (no
 * shaders, so nothing needs compiling). Then it frees everything and prints frames
 * and frames per second.
 *
 * Unlike vkcube --wsi display (1.4.304 makes the surface before choosing the GPU and
 * calls vkGetPhysicalDeviceDisplayPropertiesKHR with a NULL device), the device is
 * chosen first. Every line also goes to /dev/kmsg so a bare-metal run ends up in the
 * USB-stick log. Exit status 0 when every frame was presented, 1 on any failure. */
#define _GNU_SOURCE
#include <vulkan/vulkan.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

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
        int m = snprintf(k, sizeof k, "vkdisplay: %.*s", n, line);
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
    C(VK_ERROR_UNKNOWN)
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

/* Background colour at time t: a slow trip around the hue circle. */
static void hue(double t, float rgb[3]) {
    double h = t * 60.0; /* degrees per second */
    h -= 360.0 * (int)(h / 360.0);
    double x = 1.0 - __builtin_fabs(__builtin_fmod(h / 60.0, 2.0) - 1.0);
    double r = 0, g = 0, b = 0;
    if (h < 60) { r = 1; g = x; } else if (h < 120) { r = x; g = 1; } else if (h < 180) { g = 1; b = x; }
    else if (h < 240) { g = x; b = 1; } else if (h < 300) { r = x; b = 1; } else { r = 1; b = x; }
    rgb[0] = 0.15f + 0.6f * r; rgb[1] = 0.15f + 0.6f * g; rgb[2] = 0.15f + 0.6f * b;
}

#define MAX_IMAGES 8
#define IN_FLIGHT 2

int main(int argc, char **argv) {
    int list_only = argc > 1 && strcmp(argv[1], "--list") == 0;
    if (list_only) { argc = 1; }
    double seconds = argc > 1 ? atof(argv[1]) : 10.0;
    unsigned want_w = 0, want_h = 0;
    if (argc > 2 && sscanf(argv[2], "%ux%u", &want_w, &want_h) != 2) { fprintf(stderr, "usage: vkdisplay [SECONDS] [WxH]\n"); return 2; }
    if (seconds <= 0) seconds = 10.0;
    kmsg = open("/dev/kmsg", O_WRONLY | O_CLOEXEC);

    /* ---- instance ---- */
    const char *iext[] = { VK_KHR_SURFACE_EXTENSION_NAME, VK_KHR_DISPLAY_EXTENSION_NAME };
    VkApplicationInfo app = { .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .pApplicationName = "vkdisplay",
                              .apiVersion = VK_API_VERSION_1_1 };
    VkInstanceCreateInfo ici = { .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app,
                                 .enabledExtensionCount = 2, .ppEnabledExtensionNames = iext };
    VkInstance inst;
    double t0 = now_s();
    CHECK(vkCreateInstance(&ici, NULL, &inst));
    say("instance created (%.0f ms)", (now_s() - t0) * 1e3);

    /* ---- physical device: the first one with a display connected ---- */
    uint32_t ngpu = 0;
    CHECK(vkEnumeratePhysicalDevices(inst, &ngpu, NULL));
    if (ngpu == 0) { say("FAIL no Vulkan physical devices"); vkDestroyInstance(inst, NULL); return 1; }
    VkPhysicalDevice gpus[8];
    if (ngpu > 8) ngpu = 8;
    CHECK(vkEnumeratePhysicalDevices(inst, &ngpu, gpus));
    VkPhysicalDevice gpu = VK_NULL_HANDLE;
    VkDisplayPropertiesKHR disps[16];
    uint32_t ndisp = 0;
    for (uint32_t i = 0; i < ngpu; i++) {
        VkPhysicalDeviceProperties p;
        vkGetPhysicalDeviceProperties(gpus[i], &p);
        uint32_t n = 0;
        VkResult r = vkGetPhysicalDeviceDisplayPropertiesKHR(gpus[i], &n, NULL);
        say("GPU %u: %s (Vulkan %u.%u.%u, driver %#x): %u display(s)%s", i, p.deviceName,
            VK_API_VERSION_MAJOR(p.apiVersion), VK_API_VERSION_MINOR(p.apiVersion), VK_API_VERSION_PATCH(p.apiVersion),
            p.driverVersion, n, r < 0 ? " (query failed)" : "");
        if (gpu == VK_NULL_HANDLE && r >= 0 && n > 0) {
            gpu = gpus[i];
            ndisp = n > 16 ? 16 : n;
            CHECK(vkGetPhysicalDeviceDisplayPropertiesKHR(gpu, &ndisp, disps));
        }
    }
    if (gpu == VK_NULL_HANDLE) { say("FAIL no GPU reports a connected display"); vkDestroyInstance(inst, NULL); return 1; }

    /* ---- displays and their modes: pick the largest mode (or WxH) on the first display
       that has one ---- */
    VkDisplayKHR disp = VK_NULL_HANDLE;
    VkDisplayModeKHR mode = VK_NULL_HANDLE;
    VkExtent2D ext = {0, 0};
    uint32_t refresh = 0;
    for (uint32_t d = 0; d < ndisp; d++) {
        VkDisplayPropertiesKHR *dp = &disps[d];
        say("display %u: \"%s\" %ux%u px, %ux%u mm, transforms %#x, persistent content %u", d,
            dp->displayName ? dp->displayName : "?", dp->physicalResolution.width, dp->physicalResolution.height,
            dp->physicalDimensions.width, dp->physicalDimensions.height, dp->supportedTransforms, dp->persistentContent);
        uint32_t nm = 0;
        CHECK(vkGetDisplayModePropertiesKHR(gpu, dp->display, &nm, NULL));
        VkDisplayModePropertiesKHR *modes = calloc(nm ? nm : 1, sizeof *modes);
        CHECK(vkGetDisplayModePropertiesKHR(gpu, dp->display, &nm, modes));
        for (uint32_t m = 0; m < nm; m++) {
            VkDisplayModeParametersKHR *pr = &modes[m].parameters;
            say("  mode %u: %ux%u @ %u.%03u Hz", m, pr->visibleRegion.width, pr->visibleRegion.height,
                pr->refreshRate / 1000, pr->refreshRate % 1000);
            if (disp != VK_NULL_HANDLE && disp != dp->display) continue;
            int fits = want_w ? (pr->visibleRegion.width == want_w && pr->visibleRegion.height == want_h) : 1;
            uint64_t area = (uint64_t)pr->visibleRegion.width * pr->visibleRegion.height;
            uint64_t best = (uint64_t)ext.width * ext.height;
            if (fits && (area > best || (area == best && pr->refreshRate > refresh))) {
                disp = dp->display; mode = modes[m].displayMode; ext = pr->visibleRegion; refresh = pr->refreshRate;
            }
        }
        free(modes);
    }
    if (mode == VK_NULL_HANDLE) { say("FAIL no display mode%s", want_w ? " of that size" : ""); vkDestroyInstance(inst, NULL); return 1; }
    say("using %ux%u @ %u.%03u Hz", ext.width, ext.height, refresh / 1000, refresh % 1000);

    /* ---- a plane that can show that display ---- */
    uint32_t nplane = 0;
    CHECK(vkGetPhysicalDeviceDisplayPlanePropertiesKHR(gpu, &nplane, NULL));
    VkDisplayPlanePropertiesKHR *planes = calloc(nplane ? nplane : 1, sizeof *planes);
    CHECK(vkGetPhysicalDeviceDisplayPlanePropertiesKHR(gpu, &nplane, planes));
    int plane = -1;
    VkDisplayPlaneAlphaFlagBitsKHR alpha = VK_DISPLAY_PLANE_ALPHA_OPAQUE_BIT_KHR;
    for (uint32_t i = 0; i < nplane; i++) {
        uint32_t ns = 0;
        CHECK(vkGetDisplayPlaneSupportedDisplaysKHR(gpu, i, &ns, NULL));
        VkDisplayKHR sup[16];
        if (ns > 16) ns = 16;
        CHECK(vkGetDisplayPlaneSupportedDisplaysKHR(gpu, i, &ns, sup));
        int ok = 0;
        for (uint32_t s = 0; s < ns; s++) ok |= sup[s] == disp;
        int busy = planes[i].currentDisplay != VK_NULL_HANDLE && planes[i].currentDisplay != disp;
        VkDisplayPlaneCapabilitiesKHR caps;
        CHECK(vkGetDisplayPlaneCapabilitiesKHR(gpu, mode, i, &caps));
        say("plane %u: stack index %u, %u display(s)%s%s, alpha modes %#x, dst up to %ux%u", i,
            planes[i].currentStackIndex, ns, ok ? " incl. ours" : "", busy ? ", in use elsewhere" : "",
            caps.supportedAlpha, caps.maxDstExtent.width, caps.maxDstExtent.height);
        if (plane < 0 && ok && !busy) {
            plane = i;
            static const VkDisplayPlaneAlphaFlagBitsKHR pref[] = { VK_DISPLAY_PLANE_ALPHA_OPAQUE_BIT_KHR,
                VK_DISPLAY_PLANE_ALPHA_GLOBAL_BIT_KHR, VK_DISPLAY_PLANE_ALPHA_PER_PIXEL_BIT_KHR,
                VK_DISPLAY_PLANE_ALPHA_PER_PIXEL_PREMULTIPLIED_BIT_KHR };
            for (unsigned a = 0; a < 4; a++) if (caps.supportedAlpha & pref[a]) { alpha = pref[a]; break; }
        }
    }
    if (list_only) { free(planes); vkDestroyInstance(inst, NULL); say("ok (listed)"); return 0; }
    if (plane < 0) { say("FAIL no free plane can show the display"); vkDestroyInstance(inst, NULL); return 1; }
    say("using plane %d (stack index %u), alpha mode %#x", plane, planes[plane].currentStackIndex, alpha);

    VkDisplaySurfaceCreateInfoKHR sci = { .sType = VK_STRUCTURE_TYPE_DISPLAY_SURFACE_CREATE_INFO_KHR,
        .displayMode = mode, .planeIndex = plane, .planeStackIndex = planes[plane].currentStackIndex,
        .transform = VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR, .globalAlpha = 1.0f, .alphaMode = alpha, .imageExtent = ext };
    free(planes);
    VkSurfaceKHR surf;
    CHECK(vkCreateDisplayPlaneSurfaceKHR(inst, &sci, NULL, &surf));
    say("display surface created");

    /* ---- device: one queue family that draws and presents ---- */
    uint32_t nq = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu, &nq, NULL);
    VkQueueFamilyProperties qf[16];
    if (nq > 16) nq = 16;
    vkGetPhysicalDeviceQueueFamilyProperties(gpu, &nq, qf);
    int fam = -1;
    for (uint32_t i = 0; i < nq && fam < 0; i++) {
        VkBool32 pres = VK_FALSE;
        CHECK(vkGetPhysicalDeviceSurfaceSupportKHR(gpu, i, surf, &pres));
        if (pres && (qf[i].queueFlags & VK_QUEUE_GRAPHICS_BIT)) fam = i;
    }
    if (fam < 0) { say("FAIL no graphics queue family can present to the display"); return 1; }
    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci = { .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = fam,
                                    .queueCount = 1, .pQueuePriorities = &prio };
    const char *dext[] = { VK_KHR_SWAPCHAIN_EXTENSION_NAME };
    VkDeviceCreateInfo dci = { .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1,
                               .pQueueCreateInfos = &qci, .enabledExtensionCount = 1, .ppEnabledExtensionNames = dext };
    VkDevice dev;
    t0 = now_s();
    CHECK(vkCreateDevice(gpu, &dci, NULL, &dev));
    say("device created, queue family %d (%.0f ms)", fam, (now_s() - t0) * 1e3);
    VkQueue q;
    vkGetDeviceQueue(dev, fam, 0, &q);

    /* ---- swapchain ---- */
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
    uint32_t nimg = sc.minImageCount + 1;
    if (sc.maxImageCount && nimg > sc.maxImageCount) nimg = sc.maxImageCount;
    if (nimg > MAX_IMAGES) nimg = MAX_IMAGES;
    VkExtent2D sext = sc.currentExtent.width == 0xFFFFFFFF ? ext : sc.currentExtent;
    say("surface: %u-%u images, extent %ux%u, %u format(s), using format %d, %u images",
        sc.minImageCount, sc.maxImageCount, sext.width, sext.height, nf, fmt.format, nimg);
    VkSwapchainCreateInfoKHR swci = { .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR, .surface = surf,
        .minImageCount = nimg, .imageFormat = fmt.format, .imageColorSpace = fmt.colorSpace, .imageExtent = sext,
        .imageArrayLayers = 1, .imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT,
        .imageSharingMode = VK_SHARING_MODE_EXCLUSIVE, .preTransform = VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR,
        .compositeAlpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR, .presentMode = VK_PRESENT_MODE_FIFO_KHR, .clipped = VK_TRUE };
    if (!(sc.supportedCompositeAlpha & VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR)) swci.compositeAlpha = VK_COMPOSITE_ALPHA_INHERIT_BIT_KHR;
    VkSwapchainKHR swap;
    t0 = now_s();
    CHECK(vkCreateSwapchainKHR(dev, &swci, NULL, &swap));
    VkImage imgs[MAX_IMAGES];
    CHECK(vkGetSwapchainImagesKHR(dev, swap, &nimg, NULL));
    if (nimg > MAX_IMAGES) { say("FAIL swapchain has %u images", nimg); return 1; }
    CHECK(vkGetSwapchainImagesKHR(dev, swap, &nimg, imgs));
    say("swapchain created: %u images (%.0f ms)", nimg, (now_s() - t0) * 1e3);

    /* ---- render pass that clears; frame buffers ---- */
    VkAttachmentDescription att = { .format = fmt.format, .samples = VK_SAMPLE_COUNT_1_BIT,
        .loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR, .storeOp = VK_ATTACHMENT_STORE_OP_STORE,
        .stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE, .stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED, .finalLayout = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR };
    VkAttachmentReference ref = { 0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL };
    VkSubpassDescription sub = { .pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS, .colorAttachmentCount = 1, .pColorAttachments = &ref };
    VkSubpassDependency dep = { .srcSubpass = VK_SUBPASS_EXTERNAL, .dstSubpass = 0,
        .srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, .dstStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
        .dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT };
    VkRenderPassCreateInfo rpci = { .sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO, .attachmentCount = 1, .pAttachments = &att,
                                    .subpassCount = 1, .pSubpasses = &sub, .dependencyCount = 1, .pDependencies = &dep };
    VkRenderPass rp;
    CHECK(vkCreateRenderPass(dev, &rpci, NULL, &rp));
    VkImageView views[MAX_IMAGES];
    VkFramebuffer fbs[MAX_IMAGES];
    for (uint32_t i = 0; i < nimg; i++) {
        VkImageViewCreateInfo vci = { .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = imgs[i],
            .viewType = VK_IMAGE_VIEW_TYPE_2D, .format = fmt.format,
            .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 } };
        CHECK(vkCreateImageView(dev, &vci, NULL, &views[i]));
        VkFramebufferCreateInfo fci = { .sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO, .renderPass = rp,
            .attachmentCount = 1, .pAttachments = &views[i], .width = sext.width, .height = sext.height, .layers = 1 };
        CHECK(vkCreateFramebuffer(dev, &fci, NULL, &fbs[i]));
    }

    /* ---- per-frame objects ---- */
    VkCommandPoolCreateInfo cpci = { .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, .queueFamilyIndex = fam };
    VkCommandPool pool;
    CHECK(vkCreateCommandPool(dev, &cpci, NULL, &pool));
    VkCommandBuffer cbs[IN_FLIGHT];
    VkCommandBufferAllocateInfo cbai = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = pool,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = IN_FLIGHT };
    CHECK(vkAllocateCommandBuffers(dev, &cbai, cbs));
    VkSemaphore acquired[IN_FLIGHT], rendered[MAX_IMAGES];
    VkFence fences[IN_FLIGHT];
    VkSemaphoreCreateInfo semci = { .sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO };
    VkFenceCreateInfo fci = { .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO, .flags = VK_FENCE_CREATE_SIGNALED_BIT };
    for (int i = 0; i < IN_FLIGHT; i++) {
        CHECK(vkCreateSemaphore(dev, &semci, NULL, &acquired[i]));
        CHECK(vkCreateFence(dev, &fci, NULL, &fences[i]));
    }
    /* One "rendered" semaphore per image: presentation may still hold the last one. */
    for (uint32_t i = 0; i < nimg; i++) CHECK(vkCreateSemaphore(dev, &semci, NULL, &rendered[i]));

    /* ---- frames ---- */
    say("presenting for %.0f s", seconds);
    double start = now_s(), last_report = start;
    unsigned frames = 0, suboptimal = 0;
    int fail = 0;
    uint32_t bar_w = sext.width / 16 ? sext.width / 16 : 1;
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

        VkCommandBuffer cb = cbs[f];
        CHECK(vkResetCommandBuffer(cb, 0));
        VkCommandBufferBeginInfo bi = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                                        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT };
        CHECK(vkBeginCommandBuffer(cb, &bi));
        VkClearValue bg;
        hue(t, bg.color.float32);
        bg.color.float32[3] = 1.0f;
        VkRenderPassBeginInfo rbi = { .sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO, .renderPass = rp,
            .framebuffer = fbs[idx], .renderArea = { {0, 0}, sext }, .clearValueCount = 1, .pClearValues = &bg };
        vkCmdBeginRenderPass(cb, &rbi, VK_SUBPASS_CONTENTS_INLINE);
        /* White bar sweeping left to right once every 2 s, and a frame counter strip
           (frame number in binary as white blocks) along the top. */
        VkClearAttachment white = { .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT, .colorAttachment = 0,
                                    .clearValue.color.float32 = {1, 1, 1, 1} };
        double phase = t / 2.0 - (int)(t / 2.0);
        int32_t x = (int32_t)(phase * (sext.width - bar_w));
        VkClearRect rects[17];
        uint32_t nr = 0;
        rects[nr++] = (VkClearRect){ { { x, (int32_t)(sext.height / 8) }, { bar_w, sext.height * 3 / 4 } }, 0, 1 };
        uint32_t cell = sext.height / 40 ? sext.height / 40 : 1;
        for (unsigned b = 0; b < 16 && (b + 1) * cell * 2 <= sext.width; b++)
            if (frames & (1u << b))
                rects[nr++] = (VkClearRect){ { { (int32_t)(b * cell * 2), 0 }, { cell, cell } }, 0, 1 };
        vkCmdClearAttachments(cb, 1, &white, nr, rects);
        vkCmdEndRenderPass(cb);
        CHECK(vkEndCommandBuffer(cb));

        VkPipelineStageFlags ws = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
        VkSubmitInfo si = { .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .waitSemaphoreCount = 1, .pWaitSemaphores = &acquired[f],
            .pWaitDstStageMask = &ws, .commandBufferCount = 1, .pCommandBuffers = &cb,
            .signalSemaphoreCount = 1, .pSignalSemaphores = &rendered[idx] };
        CHECK(vkQueueSubmit(q, 1, &si, fences[f]));
        VkPresentInfoKHR pi = { .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .waitSemaphoreCount = 1,
            .pWaitSemaphores = &rendered[idx], .swapchainCount = 1, .pSwapchains = &swap, .pImageIndices = &idx };
        r = vkQueuePresentKHR(q, &pi);
        if (r == VK_SUBOPTIMAL_KHR) suboptimal++;
        else if (r != VK_SUCCESS) { say("FAIL vkQueuePresentKHR: %s (%d) at frame %u", vkr(r), r, frames); fail = 1; break; }
        frames++;
        if (frames == 1) say("first frame presented (%.0f ms)", (now_s() - start) * 1e3);
        double n = now_s();
        if (n - last_report >= 2.0) { say("%u frames, %.1f fps", frames, frames / (n - start)); last_report = n; }
    }
    double el = now_s() - start;
    VkResult idle = vkDeviceWaitIdle(dev);
    if (idle != VK_SUCCESS) { say("FAIL vkDeviceWaitIdle: %s (%d)", vkr(idle), idle); fail = 1; }
    say("%u frames in %.2f s = %.1f fps%s", frames, el, el > 0 ? frames / el : 0.0,
        suboptimal ? " (some suboptimal)" : "");

    /* ---- tear down ---- */
    for (uint32_t i = 0; i < nimg; i++) vkDestroySemaphore(dev, rendered[i], NULL);
    for (int i = 0; i < IN_FLIGHT; i++) { vkDestroySemaphore(dev, acquired[i], NULL); vkDestroyFence(dev, fences[i], NULL); }
    vkDestroyCommandPool(dev, pool, NULL);
    for (uint32_t i = 0; i < nimg; i++) { vkDestroyFramebuffer(dev, fbs[i], NULL); vkDestroyImageView(dev, views[i], NULL); }
    vkDestroyRenderPass(dev, rp, NULL);
    vkDestroySwapchainKHR(dev, swap, NULL);
    vkDestroyDevice(dev, NULL);
    vkDestroySurfaceKHR(inst, surf, NULL);
    vkDestroyInstance(inst, NULL);
    if (fail || frames == 0) { say("FAIL"); return 1; }
    say("ok");
    return 0;
}
