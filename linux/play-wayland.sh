#!/usr/bin/env bash
# Direct native-Wayland GE-Proton/Wine launcher for larp (no umu-run required).
# Supports custom RB-tree wineserver, custom vkd3d-proton, sandboxed Mesa RADV ICD,
# AMD FSR 4 (amdxcffx64.dll), VRAM headroom caps, and optional VRAM/GPU telemetry.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
# shellcheck source=/dev/null
source "$SCRIPT_DIR/common.sh"

REPO_ROOT="$(larp_repo_root)"
larp_load_config "$REPO_ROOT"

DRY_RUN=0
PRINT_ENV=0
PROFILE="release"
CONSOLE="${LARP_CONSOLE:-series-x}"
INTRO=0
GAME_ARG=""
EXTRA_ARGS=()

usage() {
  cat <<'EOF'
Usage: linux/play-wayland.sh [options] [game_exe_or_dir] [-- extra game args...]

Launch an Xbox Series title via larp.exe directly under native Wayland Proton/Wine
(supports custom RB-tree wineserver, custom vkd3d-proton, and custom Mesa ICD).

Options:
  --dry-run                Prepare and bind imports without passing --execute
  --profile <name>         Binary profile: release (default), diag, or tracy
  --series-x | --series-s  Console preset (default: series-x)
  --intro                  Do not append -skipToIIS
  --print-env              Print resolved paths and environment, then exit
  -h, --help               Show this help message

Key environment variables (also configurable in ~/.config/larp/linux.env):
  PROTONPATH               GE-Proton / Proton directory (auto-detected if unset)
  LARP_WINESERVER          Optional patched RB-tree wineserver matching PROTONPATH protocol
  LARP_VKD3D_DIR           Optional custom vkd3d-proton x64 directory (d3d12.dll + d3d12core.dll)
  LARP_D3DCOMPILER_DLL     Optional native Windows d3dcompiler_47.dll (required for DXR 1.1 RT)
  LARP_AMD_FFX_DLL         Optional amdxcffx64.dll for RDNA 4 FSR 4 upgrades
  LARP_MESA_ICD            Optional custom Mesa Vulkan ICD JSON path
  LARP_FSR_PATH            Optional AMD FidelityFX / FSR DLL directory (auto-detected if beside larp.exe)
  LARP_ALIAS_SHARE         Optional (0|1) alias-pool sharing override (auto: off on >=12 GiB cards to avoid stale post-process tiles, on under 10 GiB)
  LARP_CARD_BUDGET         Optional --card-budget MB (e.g. 12500 for 16 GiB GPUs at ultrawide/4K)
  LARP_STREAM_BUDGET       Optional --stream-budget MB (e.g. 4200 for 16 GiB GPUs at ultrawide/4K)
  LARP_KEPT_MIPS_MB        Optional MiB cap on kept texture mip levels (e.g. 512)
  LARP_MEMORY_ORPHANS      Optional (1) release idle freed host buffer copies after 8 frames
  LARP_PIPELINE_HOLD       Optional (all | drawn) hold menu startup only for drawn pipelines
  LARP_FSR_FG_PROXY        Optional (1) wrap the swap chain with AMD's FSR Frame Generation proxy
  LARP_XESS_FG             Optional (2) Intel XeSS 2x Frame Generation (auto-caps base to 30 for 60 presented)
  LARP_FRAME_RATE          Base frame-rate cap (defaults to 30 when LARP_XESS_FG>=2, else 60)
  LARP_EVEN_PACING         Even base frame pacing (defaults to 1)
  LARP_UPSCALER_SCALE      Optional render scale override (e.g. 0.77 for Ultra Quality 2656x1104 at 3440x1440)
  LARP_DISPLAY_MODE        Window mode: borderless (default) or windowed
  LARP_STATS=1             Log 2 s VRAM / GTT / GPU busy / RSS / CPU telemetry alongside play.log
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) DRY_RUN=1; shift ;;
    --print-env) PRINT_ENV=1; shift ;;
    --series-s) CONSOLE="series-s"; shift ;;
    --series-x) CONSOLE="series-x"; shift ;;
    --intro) INTRO=1; shift ;;
    --profile)
      PROFILE="${2:?--profile requires an argument}"
      shift 2
      ;;
    -h|--help) usage; exit 0 ;;
    --) shift; EXTRA_ARGS+=("$@"); break ;;
    -*) EXTRA_ARGS+=("$1"); shift ;;
    *)
      if [[ -z "$GAME_ARG" ]]; then
        GAME_ARG="$1"
      else
        EXTRA_ARGS+=("$1")
      fi
      shift
      ;;
  esac
done

GAME_INPUT="${GAME_ARG:-${LARP_GAME_EXE:-}}"
if [[ -z "$GAME_INPUT" ]]; then
  printf 'error: no game executable specified. Pass /path/to/game_scarlett_master.exe or set LARP_GAME_EXE.\n' >&2
  exit 1
fi
if [[ -d "$GAME_INPUT" ]]; then
  if [[ -f "$GAME_INPUT/game_scarlett_master.exe" ]]; then
    GAME_EXE="$GAME_INPUT/game_scarlett_master.exe"
  elif [[ -f "$GAME_INPUT/game/game_scarlett_master.exe" ]]; then
    GAME_EXE="$GAME_INPUT/game/game_scarlett_master.exe"
  else
    printf 'error: game_scarlett_master.exe not found under %s\n' "$GAME_INPUT" >&2
    exit 1
  fi
else
  GAME_EXE="$GAME_INPUT"
fi
if [[ ! -f "$GAME_EXE" ]]; then
  printf 'error: game executable not found: %s\n' "$GAME_EXE" >&2
  exit 1
fi
GAME_EXE="$(cd "$(dirname "$GAME_EXE")" && pwd -P)/$(basename "$GAME_EXE")"
winpath() { printf 'Z:%s' "${1//\//\\}"; }

LARP_EXE="${LARP_EXE:-$REPO_ROOT/target/x86_64-pc-windows-msvc/$PROFILE/larp.exe}"
if [[ ! -f "$LARP_EXE" && -f "$REPO_ROOT/bin/larp.exe" ]]; then
  LARP_EXE="$REPO_ROOT/bin/larp.exe"
fi
if [[ ! -f "$LARP_EXE" ]]; then
  printf 'error: larp.exe not found at %s (build with linux/build.sh or set LARP_EXE)\n' "$LARP_EXE" >&2
  exit 1
fi
LARP_EXE="$(larp_abspath "$LARP_EXE")"
LARP_BIN_DIR="$(dirname "$LARP_EXE")"

PROTON_DIR="${PROTONPATH:-$(larp_find_proton || true)}"
if [[ -z "$PROTON_DIR" || ! -x "$PROTON_DIR/files/bin/wine" ]]; then
  printf 'error: Proton wine binary not found. Set PROTONPATH=/path/to/GE-Proton.\n' >&2
  exit 1
fi

WINE="$PROTON_DIR/files/bin/wine"
WINESERVER="${LARP_WINESERVER:-$PROTON_DIR/files/bin/wineserver}"
[[ -x "$WINESERVER" ]] || { printf 'error: wineserver not executable: %s\n' "$WINESERVER" >&2; exit 1; }

VKD3D_DIR="${LARP_VKD3D_DIR:-$PROTON_DIR/files/lib/wine/vkd3d-proton/x86_64-windows}"
DXVK_DIR="${LARP_DXVK_DIR:-$PROTON_DIR/files/lib/wine/dxvk/x86_64-windows}"

GPU_VENDOR="$(larp_detect_gpu)"
PFX="${WINEPREFIX:-$LARP_LINUX_DATA/wayland-pfx}"
STAGE="$LARP_LINUX_DATA/stage"
LOG_DIR="$LARP_LINUX_DATA/logs"
DATA_DIR="$LARP_LINUX_DATA/data"
CACHE_DIR="$LARP_LINUX_CACHE/larp"
VKD3D_CACHE="$LARP_LINUX_CACHE/vkd3d-proton"

SHADER_REPLACE_DIR="$REPO_ROOT/target/shader-replace"
[[ -d "$SHADER_REPLACE_DIR" ]] || SHADER_REPLACE_DIR="$LARP_BIN_DIR/shader-replace"
if [[ -d "$SHADER_REPLACE_DIR" && -z "${LARP_SHADER_REPLACE:-}" ]]; then
  export LARP_SHADER_REPLACE
  LARP_SHADER_REPLACE="$(larp_to_wine_path "$SHADER_REPLACE_DIR")"
fi

if [[ -z "${LARP_FSR_PATH:-}" && -d "$LARP_BIN_DIR/fsr" ]]; then
  export LARP_FSR_PATH
  LARP_FSR_PATH="$(larp_to_wine_path "$LARP_BIN_DIR/fsr")"
fi

export WINEPREFIX="$PFX"
export WINEFSYNC="${WINEFSYNC:-1}"
export PROTON_ENABLE_WAYLAND=1
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-1}"
unset DISPLAY

if [[ -n "${LARP_MESA_ICD:-}" ]]; then
  export VK_DRIVER_FILES="$LARP_MESA_ICD"
  export VK_ICD_FILENAMES="$LARP_MESA_ICD"
fi

if [[ "$GPU_VENDOR" == "amd" ]]; then
  export AMD_VULKAN_ICD="${AMD_VULKAN_ICD:-RADV}"
  export MESA_SHADER_CACHE_MAX_SIZE="${MESA_SHADER_CACHE_MAX_SIZE:-16G}"
  export FSR4_UPGRADE="${FSR4_UPGRADE:-1}"
  export PROTON_FSR4_UPGRADE="${PROTON_FSR4_UPGRADE:-1}"
  [[ -n "${LARP_ALIAS_SHARE:-}" ]] && export LARP_ALIAS_SHARE
  export LARP_LOOP_EXIT="${LARP_LOOP_EXIT:-1}"
  export LARP_JOIN_EDGES="${LARP_JOIN_EDGES:-1}"
  export LARP_PRELOAD_THREADS="${LARP_PRELOAD_THREADS:-$(nproc 2>/dev/null || echo 16)}"
fi

export VKD3D_CONFIG="${VKD3D_CONFIG:-pipeline_library_app_cache}"
export VKD3D_SHADER_CACHE_PATH="$(winpath "$VKD3D_CACHE")"
export VKD3D_ASPECT_FIT="${VKD3D_ASPECT_FIT:-0}"
export VKD3D_DEBUG="${VKD3D_DEBUG:-info}"
export DXVK_LOG_LEVEL="${DXVK_LOG_LEVEL:-info}"
export DXVK_LOG_PATH="$(winpath "$LOG_DIR")"
export WINEDEBUG="${WINEDEBUG:--all,err+module}"
export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:-d3d12,d3d12core,dxgi=n,b;d3dcompiler_47=n}"

export LARP_CACHE_DIR="${LARP_CACHE_DIR:-$(winpath "$CACHE_DIR")}"
export LARP_DATA_DIR="${LARP_DATA_DIR:-$(winpath "$DATA_DIR")}"
export LARP_AGILITY=0
export LARP_TITLE_WATCHDOG="${LARP_TITLE_WATCHDOG:-0}"
if [[ -z "${LARP_FRAME_RATE:-}" ]]; then
  if [[ "${LARP_XESS_FG:-0}" =~ ^[0-9]+$ ]] && (( ${LARP_XESS_FG:-0} >= 2 )); then
    LARP_FRAME_RATE=30
  else
    LARP_FRAME_RATE=60
  fi
fi
export LARP_FRAME_RATE
export LARP_EVEN_PACING="${LARP_EVEN_PACING:-1}"
export LARP_LOOP_EXIT="${LARP_LOOP_EXIT:-1}"
export LARP_JOIN_EDGES="${LARP_JOIN_EDGES:-1}"
export LARP_PIPELINE_WAIT_MS="${LARP_PIPELINE_WAIT_MS:-8}"
export LARP_DSTORAGE_STAGING_MB="${LARP_DSTORAGE_STAGING_MB:-128}"
export LARP_DSTORAGE_WORKERS="${LARP_DSTORAGE_WORKERS:-16}"
export LARP_DISPLAY_MODE="${LARP_DISPLAY_MODE:-borderless}"
[[ -n "${LARP_UPSCALER_SCALE:-}" ]] && export LARP_UPSCALER_SCALE
[[ -n "${LARP_KEPT_MIPS_MB:-}" ]] && export LARP_KEPT_MIPS_MB
[[ -n "${LARP_MEMORY_ORPHANS:-}" ]] && export LARP_MEMORY_ORPHANS
[[ -n "${LARP_PIPELINE_HOLD:-}" ]] && export LARP_PIPELINE_HOLD
[[ -n "${LARP_FSR_FG_PROXY:-}" ]] && export LARP_FSR_FG_PROXY
export LARP_DUALSENSE="${LARP_DUALSENSE:-1}"
export PROTON_NO_STEAMINPUT="${PROTON_NO_STEAMINPUT:-1}"
export PROTON_SONY_HIDRAW_XINPUT="${PROTON_SONY_HIDRAW_XINPUT:-0}"
[[ -n "${LARP_XESS_PATH:-}" ]] && export LARP_XESS_PATH
[[ -n "${LARP_XESS_FG:-}" ]] && export LARP_XESS_FG

RUN_ARGS=(run "$(winpath "$GAME_EXE")" --console "$CONSOLE")
if [[ -n "${LARP_CARD_BUDGET:-}" && "$LARP_CARD_BUDGET" != "default" && "$LARP_CARD_BUDGET" != "0" ]]; then
  RUN_ARGS+=(--card-budget "$LARP_CARD_BUDGET")
fi
if [[ -n "${LARP_STREAM_BUDGET:-}" && "$LARP_STREAM_BUDGET" != "default" && "$LARP_STREAM_BUDGET" != "0" ]]; then
  RUN_ARGS+=(--stream-budget "$LARP_STREAM_BUDGET")
fi
[[ "$DRY_RUN" -eq 0 ]] && RUN_ARGS+=(--execute)
if [[ ${#EXTRA_ARGS[@]} -gt 0 || "$INTRO" -eq 0 ]]; then
  RUN_ARGS+=(--)
  [[ "$INTRO" -eq 0 ]] && RUN_ARGS+=(-skipToIIS)
  [[ ${#EXTRA_ARGS[@]} -gt 0 ]] && RUN_ARGS+=("${EXTRA_ARGS[@]}")
fi

if [[ "$PRINT_ENV" -eq 1 ]]; then
  cat <<EOF
GPU_VENDOR:          $GPU_VENDOR
PROTON_DIR:          $PROTON_DIR
WINESERVER:          $WINESERVER
VKD3D_DIR:           $VKD3D_DIR
DXVK_DIR:            $DXVK_DIR
WINEPREFIX:          $PFX
LARP_EXE:            $LARP_EXE
GAME_EXE:            $GAME_EXE
LARP_CACHE_DIR:      $LARP_CACHE_DIR
LARP_DATA_DIR:       $LARP_DATA_DIR
LARP_SHADER_REPLACE: ${LARP_SHADER_REPLACE:-}
LARP_FSR_PATH:       ${LARP_FSR_PATH:-}
LARP_MESA_ICD:       ${LARP_MESA_ICD:-}
LARP_ALIAS_SHARE:    ${LARP_ALIAS_SHARE:-auto}
LARP_CARD_BUDGET:    ${LARP_CARD_BUDGET:-default}
LARP_STREAM_BUDGET:  ${LARP_STREAM_BUDGET:-default}
LARP_KEPT_MIPS_MB:   ${LARP_KEPT_MIPS_MB:-default}
LARP_MEMORY_ORPHANS: ${LARP_MEMORY_ORPHANS:-0}
LARP_PIPELINE_HOLD:  ${LARP_PIPELINE_HOLD:-all}
LARP_FSR_FG_PROXY:   ${LARP_FSR_FG_PROXY:-0}
LARP_XESS_FG:        ${LARP_XESS_FG:-0}
LARP_FRAME_RATE:     $LARP_FRAME_RATE
LARP_EVEN_PACING:    $LARP_EVEN_PACING
LARP_LOOP_EXIT:      $LARP_LOOP_EXIT
LARP_JOIN_EDGES:     $LARP_JOIN_EDGES
LARP_UPSCALER_SCALE: ${LARP_UPSCALER_SCALE:-settings.ini}
LARP_DISPLAY_MODE:   $LARP_DISPLAY_MODE
RUN_ARGS:            ${RUN_ARGS[*]}
EOF
  exit 0
fi

mkdir -p "$STAGE" "$CACHE_DIR" "$VKD3D_CACHE" "$DATA_DIR" "$LOG_DIR"
rm -f "$STAGE"/*.dll "$STAGE/larp.exe"
ln -sf "$LARP_EXE" "$STAGE/larp.exe"
[[ -f "$VKD3D_DIR/d3d12.dll" ]] && ln -sf "$VKD3D_DIR/d3d12.dll" "$STAGE/d3d12.dll"
[[ -f "$VKD3D_DIR/d3d12core.dll" ]] && ln -sf "$VKD3D_DIR/d3d12core.dll" "$STAGE/d3d12core.dll"
[[ -f "$DXVK_DIR/dxgi.dll" ]] && ln -sf "$DXVK_DIR/dxgi.dll" "$STAGE/dxgi.dll"
[[ -n "${LARP_D3DCOMPILER_DLL:-}" && -f "$LARP_D3DCOMPILER_DLL" ]] && ln -sf "$LARP_D3DCOMPILER_DLL" "$STAGE/d3dcompiler_47.dll"
for dll in vcruntime140.dll vcruntime140_1.dll msvcp140.dll; do
  [[ -f "$LARP_BIN_DIR/$dll" ]] && ln -sf "$LARP_BIN_DIR/$dll" "$STAGE/$dll"
done

"$PROTON_DIR/files/bin/wineserver" -k >/dev/null 2>&1 || true
"$WINESERVER" -k >/dev/null 2>&1 || true
"$WINESERVER" -p10

if [[ ! -f "$PFX/.wayland-ready" ]]; then
  mkdir -p "$PFX"
  WINEDEBUG=-all "$WINE" reg add 'HKCU\Software\Wine\Drivers' /v Graphics /t REG_SZ /d wayland /f >/dev/null 2>&1 || true
  WINEDEBUG=-all "$WINE" reg add 'HKCU\Software\Wine\Drivers' /v Audio /t REG_SZ /d pulse /f >/dev/null 2>&1 || true
  "$WINESERVER" -w || true
  touch "$PFX/.wayland-ready"
fi
if [[ -n "${LARP_AMD_FFX_DLL:-}" && -f "$LARP_AMD_FFX_DLL" ]]; then
  mkdir -p "$PFX/drive_c/windows/system32"
  ln -sf "$LARP_AMD_FFX_DLL" "$PFX/drive_c/windows/system32/amdxcffx64.dll"
fi

MON_PID=""
cleanup() {
  [[ -n "$MON_PID" ]] && kill "$MON_PID" 2>/dev/null || true
  "$WINESERVER" -k >/dev/null 2>&1 || true
}
trap cleanup EXIT

STAMP="$(date +%Y%m%d-%H%M%S)"
LOG="$LOG_DIR/play-$STAMP.log"
ln -sfn "$LOG" "$LOG_DIR/latest.log"

if [[ "$DRY_RUN" -eq 0 && "${LARP_STATS:-0}" == "1" ]]; then
  STATS="$LOG_DIR/stats-$STAMP.txt"
  ln -sfn "$STATS" "$LOG_DIR/latest-stats.txt"
  (
    card="$(dirname "$(ls /sys/class/drm/card*/device/mem_info_vram_used 2>/dev/null | head -1)")"
    echo "utc_time vram_mb gtt_mb gpu_busy rss_mb larp_cpu ws_cpu" >"$STATS"
    while true; do
      sleep 2
      lpid="$(pgrep -f '^Z:.*larp\.exe run' | head -1 || true)"
      [[ -n "$lpid" ]] || continue
      read -r rss lcpu < <(ps -o rss=,pcpu= -p "$lpid" 2>/dev/null || echo "0 0")
      wpid="$(pgrep -f 'wineserver' | head -1 || true)"
      wcpu="$([[ -n "$wpid" ]] && ps -o pcpu= -p "$wpid" 2>/dev/null | tr -d ' ' || echo "0")"
      vram="$(($(cat "$card/mem_info_vram_used" 2>/dev/null || echo 0) / 1048576))"
      gtt="$(($(cat "$card/mem_info_gtt_used" 2>/dev/null || echo 0) / 1048576))"
      busy="$(cat "$card/gpu_busy_percent" 2>/dev/null || echo 0)"
      printf '%s %s %s %s %s %s %s\n' "$(date -u +%T)" "$vram" "$gtt" "$busy" "$((rss / 1024))" "$lcpu" "${wcpu:-0}" >>"$STATS"
    done
  ) &
  MON_PID=$!
fi

printf 'Launching larp (%s) via native Wayland Proton -> %s\n' "$(basename "$LARP_EXE")" "$LOG"
cd "$STAGE"
set +e
"$WINE" "$(winpath "$STAGE/larp.exe")" "${RUN_ARGS[@]}" >"$LOG" 2>&1 </dev/null
rc=$?
set -e
printf 'larp exited with status %d (log: %s)\n' "$rc" "$LOG"
exit "$rc"
