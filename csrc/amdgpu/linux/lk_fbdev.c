// SPDX-License-Identifier: GPL-2.0
/*
 * Kellos's console and /dev/fb0 on a DRM display: what drm_fbdev_ttm does on Linux.
 *
 * When a driver takes the device the firmware's framebuffer is on (the aperture calls
 * below, before it touches the hardware), kellos's console lets go of that framebuffer:
 * its memory is the driver's now. When the driver is up it calls drm_fbdev_ttm_setup()
 * (our patch points that here): an in-kernel DRM client picks each display's mode, puts
 * one buffer on all of them, pins it in video memory, and hands it to the console. A
 * display server takes the screen by becoming DRM master, as usual; when the last DRM
 * file closes the console's buffer is shown again.
 *
 * The buffer stays until shutdown: programs have it mapped through /dev/fb0.
 */
#include <linux/aperture.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include <drm/drm_client.h>
#include <drm/drm_device.h>
#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_gem.h>
#include <drm/drm_modes.h>
#include <drm/drm_print.h>
#include <drm/ttm/ttm_bo.h>
#include <drm/ttm/ttm_placement.h>
#include <drm/ttm/ttm_resource.h>
#include "lk.h"

int aperture_remove_conflicting_pci_devices(struct pci_dev *pdev, const char *name)
{
	int bar;

	for (bar = 0; bar < PCI_STD_NUM_BARS; bar++)
		if (pci_resource_flags(pdev, bar) & IORESOURCE_MEM)
			aperture_remove_conflicting_devices(pci_resource_start(pdev, bar), pci_resource_len(pdev, bar), name);
	return 0;
}

int aperture_remove_conflicting_devices(resource_size_t base, resource_size_t size, const char *name)
{
	if (size && kl_console_detach(base, size))
		pr_info("kellos: %s takes the display from the boot framebuffer\n", name);
	return 0;
}

int devm_aperture_acquire_for_platform_device(struct platform_device *pdev, resource_size_t base,
					      resource_size_t size) { return 0; }

struct lk_fbdev {
	struct drm_client_dev client;
	struct drm_client_buffer *buffer;
	struct iosys_map map;
};

/* Show the buffer on every display the client has a mode for. -EBUSY while a DRM master
 * (a display server) has the screen, unless `force`. */
static int lk_fbdev_show(struct lk_fbdev *fb, bool force)
{
	struct drm_mode_set *set;

	mutex_lock(&fb->client.modeset_mutex);
	drm_client_for_each_modeset(set, &fb->client)
		set->fb = set->num_connectors ? fb->buffer->fb : NULL;
	mutex_unlock(&fb->client.modeset_mutex);
	return force ? drm_client_modeset_commit_locked(&fb->client) : drm_client_modeset_commit(&fb->client);
}

static int lk_fbdev_start(struct lk_fbdev *fb)
{
	struct drm_client_dev *client = &fb->client;
	unsigned int sw = 0, sh = 0, w = ~0, h = ~0;   /* the buffer; what every display shows */
	struct ttm_buffer_object *bo;
	struct drm_mode_set *set;
	int r;

	r = drm_client_modeset_probe(client, 0, 0);
	if (r)
		return r;
	mutex_lock(&client->modeset_mutex);
	drm_client_for_each_modeset(set, client) {
		if (!set->num_connectors || !set->mode)
			continue;
		sw = max_t(unsigned int, sw, set->x + set->mode->hdisplay);
		sh = max_t(unsigned int, sh, set->y + set->mode->vdisplay);
		w = min_t(unsigned int, w, set->mode->hdisplay);
		h = min_t(unsigned int, h, set->mode->vdisplay);
	}
	mutex_unlock(&client->modeset_mutex);
	if (!sw) {
		drm_info(client->dev, "kellos: no display connected; the console waits for one\n");
		return 0;
	}
	fb->buffer = drm_client_framebuffer_create(client, sw, sh, DRM_FORMAT_XRGB8888);
	if (IS_ERR(fb->buffer)) {
		r = PTR_ERR(fb->buffer);
		fb->buffer = NULL;
		return r;
	}
	/* Showing it has the driver place it where the hardware can scan it out. */
	r = lk_fbdev_show(fb, false);
	if (r)
		goto err;
	/* Then keep it there, also while somebody else has the display. Every driver here
	 * is a TTM one (the GEM object is the first member of the ttm_buffer_object). */
	bo = container_of(fb->buffer->gem, struct ttm_buffer_object, base);
	r = ttm_bo_reserve(bo, false, false, NULL);
	if (r)
		goto err;
	ttm_bo_pin(bo);
	ttm_bo_unreserve(bo);
	r = drm_client_buffer_vmap(fb->buffer, &fb->map);      /* sets the bus address */
	if (r)
		goto err_pin;
	if (!bo->resource->bus.is_iomem || !bo->resource->bus.offset ||
	    !(bo->resource->placement & TTM_PL_FLAG_CONTIGUOUS || bo->resource->mem_type == TTM_PL_VRAM)) {
		drm_warn(client->dev, "kellos: the console's buffer is not in video memory\n");
		r = -ENXIO;
		goto err_map;
	}
	r = kl_console_attach(bo->resource->bus.offset, w, h, fb->buffer->fb->pitches[0]);
	if (r)
		goto err_map;
	drm_info(client->dev, "kellos: console on a %ux%u buffer\n", sw, sh);
	return 0;

err_map:
	drm_client_buffer_vunmap(fb->buffer);
err_pin:
	ttm_bo_reserve(bo, false, false, NULL);
	ttm_bo_unpin(bo);
	ttm_bo_unreserve(bo);
err:
	drm_client_framebuffer_delete(fb->buffer);
	fb->buffer = NULL;
	return r;
}

/* At registration, and when a display is plugged in or out. */
static int lk_fbdev_hotplug(struct drm_client_dev *client)
{
	struct lk_fbdev *fb = container_of(client, struct lk_fbdev, client);
	int r;

	if (!fb->buffer) {
		r = lk_fbdev_start(fb);
		if (r == -EBUSY)
			return 0;               /* when the display server is gone: restore */
		if (r)
			drm_err(client->dev, "kellos: cannot put the console on this display: %d\n", r);
		return r;
	}
	r = drm_client_modeset_probe(client, fb->buffer->fb->width, fb->buffer->fb->height);
	if (!r)
		r = lk_fbdev_show(fb, false);
	return r == -EBUSY ? 0 : r;
}

static int lk_fbdev_restore(struct drm_client_dev *client, bool force)
{
	struct lk_fbdev *fb = container_of(client, struct lk_fbdev, client);

	return fb->buffer ? lk_fbdev_show(fb, force) : lk_fbdev_start(fb);
}

static const struct drm_client_funcs lk_fbdev_funcs = {
	.restore = lk_fbdev_restore,
	.hotplug = lk_fbdev_hotplug,
};

/* drm_fbdev_ttm_setup(), from the end of the driver's probe. */
void kellos_fbdev_setup(struct drm_device *dev, unsigned int preferred_bpp)
{
	struct lk_fbdev *fb;
	int r;

	if (kl_console_present())       /* on another device's framebuffer: it stays there */
		return;
	fb = kzalloc(sizeof(*fb), GFP_KERNEL);
	if (!fb)
		return;
	r = drm_client_init(dev, &fb->client, "kellos-console", &lk_fbdev_funcs);
	if (r) {
		drm_err(dev, "kellos: no DRM client for the console: %d\n", r);
		kfree(fb);
		return;
	}
	drm_client_register(&fb->client);
}
