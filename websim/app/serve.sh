#!/usr/bin/env bash
# serve.sh — сборка и запуск SvelteKit-симулятора DRONE (drone-chain, Вариант B).
#
# Единая точка запуска: перенесена из platform/nts-1_mkii/serve.sh (тот удалён)
# + добавлено убийство процесса на порту перед стартом.
#
#   0. Убивает любой процесс, слушающий $PORT (предыдущий сервер).
#   1. Пересобирает WASM (drone-chain/sim), если DSP/glue исходники старше
#      артефактов (make wasm) и синхронизирует glue+wasm в app/static/.
#   2. Пересобирает SvelteKit app, если исходники/конфиг старше build/client.
#   3. relink-glue.mjs (re-copy static/ -> build/client/, убрать stale .br/.gz).
#   4. Пересобирает сервис фита (websim/wte-fit, cargo --release), если
#      исходники/крат старше бинарника, и поднимает wtefit-server на
#      $WTEFIT_PORT (по умолчанию 8001) — браузер шлёт туда POST /fit.
#   5. Запускает `node build` на $HOST:$PORT (adapter-node); сервис фита
#      живёт как sidecar и убивается вместе с ним.
#
# Usage:
#   ./serve.sh [PORT] [BIND]      # default: 8000 0.0.0.0
# Env:
#   WTEFIT_PORT   порт fit-сервиса (по умолчанию 8001)

set -euo pipefail

APP_DIR="$(cd "$(dirname "$0")" && pwd)"
# platform/nts-1_mkii sits two levels up from websim/app (repo root/platform/...).
PLATFORM_DIR="$(cd "$APP_DIR/../../platform/nts-1_mkii" && pwd)"
SERVE_MODULE="drone-chain"
SIM_DIR="$PLATFORM_DIR/$SERVE_MODULE/sim"
M="$PLATFORM_DIR/$SERVE_MODULE"

# Bind address / port: CLI args win over env; adapter-node honors HOST/PORT env.
PORT="${1:-${PORT:-8000}}"
HOST="${2:-${HOST:-0.0.0.0}}"

# ---- 0. Kill anything already listening on a port -------------------------
find_port_pids() {
  local port="$1"
  local pids=""
  pids=$(ss -ltnp 2>/dev/null | grep ":${port}" | grep -oP 'pid=\K[0-9]+' | sort -u || true)
  if [ -z "$pids" ]; then
    pids=$(fuser "${port}/tcp" 2>/dev/null | tr -s ' ' | tr ' ' '\n' | grep -E '^[0-9]+$' | sort -u || true)
  fi
  if [ -z "$pids" ]; then
    pids=$(lsof -ti "tcp:${port}" 2>/dev/null | sort -u || true)
  fi
  if [ -z "$pids" ] && [ "$port" = "$PORT" ]; then
    # Last resort only for the sim port: any leftover `node build` process.
    pids=$(ps -eo pid,comm,args 2>/dev/null | grep 'node build' | grep -v grep | awk '{print $1}' | sort -u || true)
  fi
  echo "$pids"
}
kill_port() {
  local port="$1" pids pids2
  pids="$(find_port_pids "$port")"
  if [ -n "$pids" ]; then
    echo "serve: killing PID(s) on :$port -> $pids"
    # shellcheck disable=SC2086
    kill $pids 2>/dev/null || true
    sleep 1
    pids2="$(find_port_pids "$port")"
    if [ -n "$pids2" ]; then
      echo "serve: force-killing survivors on :$port -> $pids2"
      # shellcheck disable=SC2086
      kill -9 $pids2 2>/dev/null || true
      sleep 1
    fi
  else
    echo "serve: port :$port is free"
  fi
}
kill_port "$PORT"

# ---- 1. Build the SvelteKit app if missing or stale -----------------------
APP_BUILD="$APP_DIR/build"
APP_SOURCES=(
  "$APP_DIR/src"
  "$APP_DIR/static"
  "$APP_DIR/scripts"
  "$APP_DIR/svelte.config.js"
  "$APP_DIR/vite.config.js"
  "$APP_DIR/vite.flyonui.js"
  "$APP_DIR/package.json"
)
app_stale=0
if [ ! -d "$APP_BUILD/client" ]; then
  app_stale=1
else
  for s in "${APP_SOURCES[@]}"; do
    [ -e "$s" ] || continue
    if [ "$s" -nt "$APP_BUILD/client" ] || \
       [ -n "$(find "$s" -newer "$APP_BUILD/client" -print -quit 2>/dev/null)" ]; then
      app_stale=1
      break
    fi
  done
fi

# ---- 2. Build the WASM simulator if missing or stale -----------------------
# Any change to the chain or to the sibling DSP modules (drone-osc/modfx/
# delfx/revfx headers) must rebuild the worklet.
if [ ! -f "$SIM_DIR/index.html" ] || [ ! -f "$SIM_DIR/index.wasm" ] || [ ! -f "$SIM_DIR/index.js" ] || \
   [ "$M/wasm.cc" -nt "$SIM_DIR/index.html" ] || \
   [ "$M/chain.h" -nt "$SIM_DIR/index.html" ] || \
   [ "$M/chain.cc" -nt "$SIM_DIR/index.html" ] || \
   [ "$M/header.c" -nt "$SIM_DIR/index.html" ] || \
   [ "$M/Makefile" -nt "$SIM_DIR/index.html" ] || \
   [ "$M/config.mk" -nt "$SIM_DIR/index.html" ] || \
   [ "$PLATFORM_DIR/drone-osc/osc.h" -nt "$SIM_DIR/index.html" ] || \
   [ "$PLATFORM_DIR/drone-modfx/modfx.h" -nt "$SIM_DIR/index.html" ] || \
   [ "$PLATFORM_DIR/drone-delfx/delay.h" -nt "$SIM_DIR/index.html" ] || \
   [ "$PLATFORM_DIR/drone-revfx/reverb.h" -nt "$SIM_DIR/index.html" ]; then
  echo "============================================"
  echo "Building WASM simulator ($SERVE_MODULE)..."
  echo "============================================"
  (cd "$PLATFORM_DIR/$SERVE_MODULE" && make wasm)
  echo ""
  app_stale=1
fi

# ---- 3. Build the SvelteKit app (if stale) --------------------------------
if [ "$app_stale" -eq 1 ]; then
  echo "============================================"
  echo "Building SvelteKit app (websim/app)..."
  echo "============================================"
  cd "$APP_DIR"
  if [ ! -d "$APP_DIR/node_modules" ]; then
    echo "serve: node_modules missing - running npm install..."
    npm install --no-audit --no-fund
  fi
  # Sync the emscripten glue + wasm into the app's static/ so the built client
  # serves them from the document root (/index.js, /index.wasm).
  mkdir -p "$APP_DIR/static"
  cp -p "$SIM_DIR/index.js" "$APP_DIR/static/index.js"
  cp -p "$SIM_DIR/index.wasm" "$APP_DIR/static/index.wasm"
  npm run build
  node "$APP_DIR/scripts/relink-glue.mjs"
  echo ""
fi

# ---- 4. Build the fit service (wtefit-server) if missing or stale ----------
# The browser's Fit button is an HTTP client of this NATIVE sidecar (the
# in-browser wasm fitter was retired 2026-12-03, REPORT §17): the fitter runs
# on the host CPU with a 4-thread pool (WTEFIT_THREADS) and is bit-identical
# to the sequential build.
FIT_DIR="$(cd "$APP_DIR/../wte-fit" && pwd)"
FIT_PORT="${WTEFIT_PORT:-8001}"
FIT_BIN="$FIT_DIR/target/release/wtefit-server"
fit_stale=0
if [ ! -x "$FIT_BIN" ]; then
  fit_stale=1
else
  for s in "$FIT_DIR/src" "$FIT_DIR/Cargo.toml"; do
    [ -e "$s" ] || continue
    if [ "$s" -nt "$FIT_BIN" ] || \
       [ -n "$(find "$s" -newer "$FIT_BIN" -print -quit 2>/dev/null)" ]; then
      fit_stale=1
      break
    fi
  done
fi
if [ "$fit_stale" -eq 1 ]; then
  echo "============================================"
  echo "Building fit service (wtefit-server)..."
  echo "============================================"
  (cd "$FIT_DIR" && cargo build --release)
  echo ""
fi

# ---- 5. Start the server (+ the fit service sidecar) -----------------------
echo "============================================"
echo "Serving $SERVE_MODULE web simulator (SvelteKit)"
echo "============================================"
echo "URL:       http://localhost:${PORT}/"
echo "App:       $APP_DIR/build (adapter-node)"
echo "Wasm:      $SIM_DIR"
echo "Fit:       http://127.0.0.1:${FIT_PORT}/  (wtefit-server, POST /fit)"
echo "Press Ctrl+C to stop the server (and the fit service)"
echo "============================================"

# COOP/COEP headers for the wasm audio worklet (SharedArrayBuffer) come from
# the app's server hooks (src/hooks.server.ts). adapter-node honors HOST/PORT.
cd "$APP_DIR"

# Fit service sidecar: kill a stale instance, start fresh, verify /health.
# It dies with the sim (same process group for Ctrl+C; the EXIT/INT/TERM
# trap covers node exiting on its own).
FIT_PID=""
if [ -x "$FIT_BIN" ]; then
  kill_port "$FIT_PORT"
  env WTEFIT_PORT="$FIT_PORT" "$FIT_BIN" &
  FIT_PID=$!
  sleep 0.5
  if curl -fsS "http://127.0.0.1:${FIT_PORT}/health" >/dev/null 2>&1; then
    echo "serve: fit service up (PID $FIT_PID): $(curl -fsS "http://127.0.0.1:${FIT_PORT}/health")"
  else
    echo "serve: WARNING fit service failed to start on :$FIT_PORT — the Fit button will report it"
  fi
fi
trap '[ -n "$FIT_PID" ] && kill "$FIT_PID" 2>/dev/null || true' EXIT INT TERM

env PORT="$PORT" HOST="$HOST" node build