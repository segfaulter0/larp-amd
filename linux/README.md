# Running `larp-amd` (4.5.1) on Linux (Proton / Native Wayland / AMD RADV)

This directory contains the Linux cross-build scripts, Proton launchers, and optional Wine / `vkd3d-proton` source patches. **No game files or proprietary Windows/driver DLLs are included.**

## 1. Build `larp.exe` on Linux

```bash
./linux/build.sh              # release build (x86_64-pc-windows-msvc via cargo-xwin)
./linux/build.sh --diag       # diagnostics build
```

If your distro's `dxc` package lacks `libdxil.so` (required for DXIL validation/signing of replacement shaders), point `DXC` at Microsoft's official `linux_dxc` release binary:

```bash
DXC=/path/to/linux_dxc/bin/dxc ./linux/build.sh
```

## 2. Launch options

### Option A — Standard Steam Proton via `umu-run` (`linux/run.sh`)
```bash
cp linux/config.example.env "${XDG_CONFIG_HOME:-$HOME/.config}/larp/linux.env"
# Edit linux.env to set LARP_GAME_EXE (and optional LARP_WAYLAND=1, VRAM caps, etc.)
./linux/setup.sh
./linux/run.sh
```

### Option B — Direct native Wayland with GE-Proton (`linux/play-wayland.sh`)
Runs `GE-Proton` (`winewayland.drv`, `PROTON_ENABLE_WAYLAND=1`, `ntsync`) directly without `umu-run`, and supports plugging in a patched RB-tree `wineserver`, custom `vkd3d-proton`, custom Mesa RADV ICD, and 2 s VRAM/GTT/GPU telemetry (`LARP_STATS=1`):

```bash
PROTONPATH="$HOME/.local/share/Steam/compatibilitytools.d/GE-Proton11-7-x86_64" \
LARP_D3DCOMPILER_DLL="/path/to/d3dcompiler_47.dll" \
LARP_CARD_BUDGET=13000 LARP_KEPT_MIPS_MB=512 \
LARP_PIPELINE_HOLD=drawn \
./linux/play-wayland.sh /path/to/game_scarlett_master.exe
```

## 3. Recommended `larp-amd 4.5.1` Linux / AMD RADV settings
- **Alias-pool VRAM sharing (`LARP_ALIAS_SHARE=1`):** Enabled by default on AMD RADV in both `linux/run.sh` and `linux/play-wayland.sh` (override with `LARP_ALIAS_SHARE=0`). Shares alias-pool host copies as the title aliases pages, saving ~1–1.5 GiB permanent VRAM at ultrawide / 4K.
- **AMD VGPR register-pressure passes (`LARP_LOOP_EXIT=1`, `LARP_JOIN_EDGES=1`):** Enabled by default on AMD RADV in both `linux/run.sh` and `linux/play-wayland.sh` (override with `=0`). Cuts VGPR pressure and improves GPU frame times on Quality / high-resolution output with zero visual loss.
- **16 GiB VRAM headroom for long ultrawide / 4K sessions (`LARP_CARD_BUDGET=13000`, `LARP_KEPT_MIPS_MB=512`, `LARP_STREAM_BUDGET=default`):** Prefer host-side VRAM caps (`LARP_ALIAS_SHARE=1`, `--card-budget 13000`, `LARP_KEPT_MIPS_MB=512`) over lowering `--stream-budget` on 16 GiB cards. Lowering `--stream-budget` shrinks all 10 of the title's internal streaming category budgets and triggers aggressive title-side streaming evictions (which can cause `0xc0000005` crashes in the game's streaming worker). Reserve `--stream-budget` for 8–12 GiB GPUs.
- **Idle buffer orphan cleanup (`LARP_MEMORY_ORPHANS=0`):** Experimental (#468); leave off by default unless specifically testing host memory growth.
- **Fast startup pipeline hold (`LARP_PIPELINE_HOLD=drawn`):** Holds the menu only for pipelines actually drawn/dispatched in prior sessions (`drawn-pipelines.txt` / `dispatched-pipelines.txt`) and compiles the rest on lower-priority background workers once in-game.
- **FSR Frame Generation proxy (`LARP_FSR_FG_PROXY=1`):** Wraps the swap chain with AMD's FSR Frame Generation proxy swap chain so AMD's runtime generates and paces interpolated frames directly.
- **Sparse/tiled buffers:** D3D12 Tier 4 reserved (sparse) buffers stay enabled on AMD RADV under Wine/Proton.
- **FSR 4 (RDNA 4 / RADV 26.3+):** Place AMD's FidelityFX DLLs in `bin/fsr/` (or set `LARP_FSR_PATH`) and pass `LARP_AMD_FFX_DLL=/path/to/amdxcffx64.dll` with `FSR4_UPGRADE=1` / `PROTON_FSR4_UPGRADE=1`.
- **Hardware DXR 1.1 RT:** Requires a current native Windows `d3dcompiler_47.dll` (`setup.sh` installs it for `umu-run`, or pass `LARP_D3DCOMPILER_DLL` to `play-wayland.sh`).

## 4. Optional Proton / `vkd3d-proton` patches (`linux/patches/`)

### `wineserver-view-tree.patch` (strongly recommended)
Replaces `wineserver`'s O(N) linked-list walk over per-process mapped views (`server/mapping.c`) with an O(log N) red-black tree keyed by `(process, base)`, with automatic fallback if two views ever share a base. Cuts `wineserver` CPU usage from ~15–30% down to <1% when the title maps tens of thousands of 64 KiB GPU views.

> **Protocol matching:** A `wineserver` binary must be built from the **exact** Wine source tree matching your `PROTONPATH` (for example, GE-Proton11-7 uses server protocol `938` — never mix protocols across Proton versions).

1. Prepare the Wine source tree matching your Proton build (for GE-Proton, run its prep script in `wine/`).
2. Apply the patch:
   ```bash
   patch -p1 < /path/to/larp/linux/patches/wineserver-view-tree.patch
   ```
3. Build only `server/wineserver`:
   ```bash
   ../wine/configure --enable-win64 && make -j"$(nproc)" server/wineserver
   ```
4. Pass `LARP_WINESERVER=/path/to/build/server/wineserver` to `linux/play-wayland.sh` (or replace `files/bin/wineserver` in a copy of your Proton directory).

### `vkd3d-proton-aspect-fit.patch` (optional)
Adds `VKD3D_ASPECT_FIT=1` to `vkd3d-proton` (`libs/vkd3d/swapchain.c`) to cleanly pillarbox/letterbox 16:9 output on ultrawide monitors with black bars. Not needed when running native `3440×1440` (`resolution = 3440x1440` in `settings.ini`, `VKD3D_ASPECT_FIT=0`).
