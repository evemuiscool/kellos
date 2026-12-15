# NVIDIA driver files (610.43.02)

What `KELLOS_NVIDIA` builds need from NVIDIA, so nobody has to find or build it.
`tools/build-nvidia.sh` copies the binaries to `target/nvidia/`; `build.rs` compiles our
glue (`csrc/nvidia*`) against the sources here.

| Files | From | Licence |
|---|---|---|
| `nv-kernel.o`, `nv-modeset-kernel.o` | built from [open-gpu-kernel-modules](https://github.com/NVIDIA/open-gpu-kernel-modules) tag 610.43.02 | MIT (`COPYING`) |
| `kernel-open/`, `src/` | the same repository, a subset, unmodified | MIT (`COPYING`), except where a file says otherwise |
| `gsp_tu10x.bin`, `ucodes_tu10x.bin` | NVIDIA's 610.43.02 Linux driver, unmodified | NVIDIA Driver License Agreement (`LICENSE.firmware`): **not** open source |
| `undefined.txt`, `modeset-undefined.txt` | `nm -u` of the objects | |

In `nv-modeset-kernel.o`, symbols that `nv-kernel.o` also defines are made weak.

The firmware is for Turing GPUs (and TU11x), runs only on NVIDIA hardware, and may be
redistributed only unmodified, with its agreement, for use with open-source kernels.

To move to another release, change `NV_VERSION` in `tools/build-nvidia.sh` and run
`tools/build-nvidia.sh --update-prebuilt`.
